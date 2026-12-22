//! Serial-local tool batch: capture every direct tool call a response produced without
//! constructing any of them, then run them one at a time in the order the model emitted them.
//!
//! This is the deferral half of `agents.subagent_execution_mode = "serial_local"`. It exists
//! because `ToolCallRuntime::handle_tool_call` is a *sync* fn that returns a future: every eager
//! side effect (call-ID reservation, admission, lifecycle observers and the `AbortOnDropHandle`
//! that starts the handler task) runs when the future is **built**, not when it is polled. Thread
//! creation and slot admission happen inside the handler body, so only stopping construction stops
//! N children from existing. The dispatch closure built at `stream_events_utils.rs` already owns
//! the `ToolCall`, its per-call cancellation token and the `ToolCallRuntime`, so a deferred entry
//! is exactly that closure plus the identity a barrier needs; nothing borrows out of the turn.
//!
//! Invariants this module keeps:
//! - A batch is attempt-scoped. `StepContext` is `Clone` and is rebuilt for every attempt of
//!   `run_sampling_request`, so a batch (and the child-ID sink beside it) is created fresh per
//!   attempt: a stale publish from a retried attempt can never resolve a child to the wrong call.
//! - Sealing is one-shot. `seal` refuses a second batch and a late arrival is dispatched normally
//!   instead of being dropped.
//! - The batch, not the drain, owns the recorded calls. `seal` only marks the queue closed and the
//!   drain pops entries one at a time (`pop_entry` registers the popped call as the batch's current
//!   one in the same step), so a drain that is destroyed part-way through - force-aborted, panicked,
//!   cancelled - cannot take the remaining calls down with it. `note_current_output` keeps the
//!   bounded output the handler produced until the record actually lands, and `settle_current` is the
//!   only thing that closes a call: the history commit calls it synchronously as the output is
//!   inserted, before the recording future's later rollout and observer awaits can be cancelled, and
//!   the drain repeats it after `record_step_items` returns as a no-op.
//! - Every settled entry leaves exactly one bounded output under the original call ID. A skipped
//!   entry reuses the native `aborted_before_dispatch` output through the same closure, so the
//!   protocol shape is identical to an ordinary session's.
//! - A worker whose capacity the batch launched and has not freed yet is listed in
//!   `pending_releases` for as long as the wait is open, including a wait the teardown cut short, so
//!   [`settle_interrupted_serial_batch`] can finish releasing it instead of leaking the slot.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_history::ResponseItemEnvelope;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::ToolName;
use tokio_util::sync::CancellationToken;

use crate::agent::control::JoinOutcome;
use crate::agent::control::TERMINATE_WINDOW;
use crate::agent::types::AgentMetadata;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::stream_events_utils::InFlightFuture;
use crate::tools::handlers::multi_agents_spec::MULTI_AGENT_V1_NAMESPACE;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;

/// A deferred dispatch: the closure `stream_events_utils` would otherwise have called. Calling it
/// with `false` produces the native aborted output without touching the tool, which is how a
/// cancelled or disallowed entry still gets exactly one bounded result.
pub(crate) type DeferredInvoke = Box<dyn FnOnce(bool) -> InFlightFuture<'static> + Send + 'static>;

/// What a deferred call is, for the drain: a spawn needs a join and a release after it launches,
/// an ordinary tool just runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredKind {
    /// A registered collaboration `spawn_agent` call for this turn's multi-agent runtime.
    Spawn { version: MultiAgentVersion },
    /// Everything else, including a third-party tool whose name merely resembles a spawn.
    Ordinary,
}

impl DeferredKind {
    /// Static label for diagnostics: a batch counter may name what kind of call is running, never
    /// what the model asked it to do.
    fn label(&self) -> &'static str {
        match self {
            DeferredKind::Spawn { .. } => "spawn",
            DeferredKind::Ordinary => "tool",
        }
    }
}

/// Classifies a deferred call. Namespace-scoped on purpose: only the collaboration spawn tool of
/// this turn's runtime counts as a spawn, so a similarly named third-party tool keeps ordinary
/// sequential dispatch and never gets a join.
pub(crate) fn deferred_kind(
    tool_name: &ToolName,
    multi_agent_version: MultiAgentVersion,
    collaboration_namespace: &str,
    registered: bool,
) -> DeferredKind {
    let version_matches = match multi_agent_version {
        MultiAgentVersion::V1 => tool_name.namespace.as_deref() == Some(MULTI_AGENT_V1_NAMESPACE),
        MultiAgentVersion::V2 | MultiAgentVersion::V3 => {
            tool_name.namespace.as_deref() == Some(collaboration_namespace)
        }
        MultiAgentVersion::Disabled => false,
    };
    if registered && version_matches && tool_name.name == "spawn_agent" {
        DeferredKind::Spawn {
            version: multi_agent_version,
        }
    } else {
        DeferredKind::Ordinary
    }
}

/// One recorded call that has not been constructed yet.
pub(crate) struct DeferredToolCall {
    /// Position in the response: the drain walks entries in this order.
    pub(crate) ordinal: usize,
    /// The original call, whose ID the single bounded output must be recorded under.
    pub(crate) call: ToolCall,
    pub(crate) kind: DeferredKind,
    /// The per-call scope the dispatch closure captured. Turn-level stop, steer and preemption all
    /// cancel it; the arrival-time mailbox pre-cancel deliberately does not, because the drain
    /// re-evaluates that decision.
    pub(crate) cancel: CancellationToken,
    /// Built but never called until the entry reaches the head of the queue.
    pub(crate) invoke: DeferredInvoke,
    /// The child thread this spawn adopted, once it has one. `register_child` writes through this
    /// handle while the entry is the current one and the drain reads it after the entry's own
    /// future resolves, so a Stop that arrives mid-join can name the worker it is stopping even
    /// though the entry itself has already been moved out of the batch queue.
    pub(crate) child_slot: Arc<Mutex<Option<ThreadId>>>,
    /// Mail was already draining when this call arrived. The drain re-checks that decision instead
    /// of letting an arrival-time pre-cancel silently abort a call that is still valid.
    pub(crate) mail_blocked: bool,
}

/// The entry the drain is dispatching right now, plus the channel its spawn publishes through.
/// The batch popped it with `next_entry` but still owns the *record*: the entry stays here until
/// its output is in history, so the drain hands the identity and the entry's own `child_slot` to
/// the batch here and the batch writes through that handle. That is what keeps
/// `DeferredToolCall::child_slot` authoritative for a drain that never re-enters the queue, and
/// what keeps a call reachable after a drain that stopped in the middle of this entry.
struct CurrentEntry {
    ordinal: usize,
    call_id: String,
    kind: DeferredKind,
    child_slot: Arc<Mutex<Option<ThreadId>>>,
    /// The one bounded output the drain has produced for this call but not recorded yet: the
    /// handler's result as soon as dispatch returns, replaced by the composed join result before
    /// the record. A teardown between those two points still has the real result to record, so the
    /// call does not fall back to a stub that contradicts what the handler already did.
    output: Option<ResponseItemEnvelope>,
}

/// A recorded call that has reached no output in history, in whatever form the batch still holds it.
///
/// This is the ledger a teardown reads: an entry still queued (with its `ToolCall`, so the closure
/// is never run), the entry the drain was dispatching (with whatever output it had produced), or an
/// entry that would otherwise have been overwritten. Every one of these is a `function_call` sitting
/// in history with nothing to answer it.
pub(crate) struct UnsettledCall {
    pub(crate) ordinal: usize,
    pub(crate) call_id: String,
    pub(crate) kind: DeferredKind,
    /// The worker this call launched, when it had launched one.
    pub(crate) child: Option<ThreadId>,
    /// The bounded output already produced for this call, if the drain got that far.
    pub(crate) output: Option<ResponseItemEnvelope>,
    /// The recorded call itself, for the native aborted output when nothing was produced.
    pub(crate) call: Option<ToolCall>,
}

impl std::fmt::Debug for UnsettledCall {
    /// Reports which call is owed, never what it was about: the payload and the produced output are
    /// model and tool text, and this shows up in logs and test failures.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UnsettledCall")
            .field("ordinal", &self.ordinal)
            .field("call_id", &self.call_id)
            .field("kind", &self.kind)
            .field("child", &self.child)
            .field("has_output", &self.output.is_some())
            .field("has_call", &self.call.is_some())
            .finish()
    }
}

#[derive(Default)]
struct BatchState {
    queue: VecDeque<DeferredToolCall>,
    /// Recorded calls the drain popped and has not closed. Only reachable through
    /// `current` plus this list, which exists so an unexpected overwrite cannot lose a call.
    orphaned: Vec<UnsettledCall>,
    /// Child thread IDs published by spawn handlers, keyed by the originating call ID.
    children: HashMap<String, ThreadId>,
    /// The registration each published worker holds in the batch registry, keyed the same way. It
    /// is taken from spawn, not from the join: a worker's first model request can land before the
    /// drain ever reaches its join, and an attempt that arrived unattributed is a hole in the
    /// diagnostics gate G11 asks for. It is retired when the entry that owns it ends.
    workers: HashMap<String, WorkerRegistration>,
    /// The call the drain is currently dispatching, so a spawn handler can attribute the thread it
    /// just created without the call ID being threaded through every collaboration handler.
    current: Option<CurrentEntry>,
    /// Workers this batch launched and has not freed, with the call each belongs to. Registered
    /// before the release is awaited and retired only once the wait returns, so a wait a teardown
    /// cut short stays on the list instead of becoming an invisible leaked slot.
    pending_releases: Vec<(ThreadId, String)>,
    /// Workers whose release wait already returned, freed or leaked. Teardown must not start a
    /// second bounded wait for a child that appears both here and in the unsettled ledger.
    release_attempts: Vec<ThreadId>,
    next_ordinal: usize,
    sealed: bool,
}

/// A response-scoped queue plus the child-ID sink for the same sampling attempt.
pub(crate) struct SerialBatch {
    state: Mutex<BatchState>,
    /// Set once the response has entered mailbox draining; entries recorded after that point are
    /// marked so the drain re-evaluates them rather than aborting them.
    mail_draining: AtomicBool,
    /// Stop admitted while the response was still streaming. Deferred entries no longer appear in
    /// the `in_flight` set that the `stopping_tools` branch drives, so that branch records its
    /// decision here and the drain starts already stopped.
    stop_admission: AtomicBool,
    /// The cancellation scope this batch defers under. Every join token is a child of it, so
    /// cancelling it stops the queued calls and terminates the worker being joined.
    stop: Mutex<CancellationToken>,
    /// Sanitized scheduling counters for this batch (gate G11). Held by the batch registry while
    /// the batch is live, and by the registry's bounded recent list after it retires, so a
    /// diagnostic read after the turn still sees it.
    counters: Arc<BatchCounters>,
}

impl SerialBatch {
    pub(crate) fn new(
        thread_id: ThreadId,
        service: Option<String>,
        stop: CancellationToken,
    ) -> Self {
        let counters = BatchCounters::new(thread_id, service);
        register_batch(&counters);
        Self {
            state: Mutex::new(BatchState::default()),
            mail_draining: AtomicBool::new(false),
            stop_admission: AtomicBool::new(false),
            stop: Mutex::new(stop),
            counters,
        }
    }

    /// This batch's counters, for the drain and for the wire sites that attribute a model request
    /// to the session that owns the batch.
    pub(crate) fn counters(&self) -> &Arc<BatchCounters> {
        &self.counters
    }

    /// A fresh cancellation scope for one join: stopping it stops only the worker being joined,
    /// while the batch keeps the rest of the queue.
    pub(crate) fn join_scope(&self) -> CancellationToken {
        self.stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .child_token()
    }

    pub(crate) fn record_mail_drain(&self) {
        self.mail_draining.store(true, Ordering::Release);
    }

    pub(crate) fn mail_draining(&self) -> bool {
        self.mail_draining.load(Ordering::Acquire)
    }

    /// The `stopping_tools` branch of the response loop has no deferred futures to drive, so it
    /// records its decision here instead of relying on the queue being polled.
    pub(crate) fn note_stop_admission(&self) {
        self.stop_admission.store(true, Ordering::Release);
    }

    pub(crate) fn stop_admission(&self) -> bool {
        self.stop_admission.load(Ordering::Acquire)
    }

    /// Appends one entry in source order. Returns `false` if the batch was already sealed, which
    /// means the caller must dispatch the call the ordinary way instead of dropping it.
    pub(crate) fn push(
        &self,
        mail_blocked: bool,
        make: impl FnOnce(usize, bool) -> DeferredToolCall,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.sealed {
            return false;
        }
        // The batch assigns the ordinal, so source order is queue order and no caller can reorder
        // it.
        let ordinal = state.next_ordinal;
        state.next_ordinal += 1;
        state.queue.push_back(make(ordinal, mail_blocked));
        self.counters.note_recorded(ordinal);
        true
    }

    pub(crate) fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .len()
    }

    /// Test-only: production learns that a batch is sealed from `push` returning `false`, which is
    /// the point where it must dispatch the call the ordinary way.
    #[cfg(test)]
    pub(crate) fn sealed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sealed
    }

    /// Marks the queue closed and reports how many recorded calls the batch now owes the drain.
    ///
    /// Sealing deliberately does **not** hand the entries over. A drain that owns them would take
    /// them down with itself when the turn task is force-aborted, which is how a recorded
    /// `function_call` ends up with no output: the abort drops the drain's stack, not just its
    /// future. The batch keeps every entry until its output is actually in history.
    pub(crate) fn seal(&self) -> usize {
        let outstanding = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.sealed = true;
            state.queue.len() + usize::from(state.current.is_some()) + state.orphaned.len()
        };
        self.counters.note_sealed();
        outstanding
    }

    /// Hands the drain its next recorded call, in source order, and keeps the record of it.
    ///
    /// Popping and registering are one step on purpose. The drain has awaits between taking an entry
    /// and dispatching it - the mailbox re-check, the budget check - and a teardown in that gap would
    /// otherwise find a batch that has forgotten the call: `unsettled()` would read zero while a
    /// `function_call` sits in history unanswered. The popped entry is therefore `current` from the
    /// moment it leaves the queue until [`Self::settle_current`] says its output landed.
    pub(crate) fn pop_entry(&self) -> Option<DeferredToolCall> {
        let entry = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = state.queue.pop_front()?;
            if let Some(previous) = state.current.take() {
                tracing::error!(
                    call_id = previous.call_id.as_str(),
                    batch_entry = previous.ordinal,
                    "serial batch: took a new call before settling the previous one"
                );
                state.orphaned.push(UnsettledCall {
                    ordinal: previous.ordinal,
                    call_id: previous.call_id,
                    kind: previous.kind,
                    child: entry_child(&previous.child_slot),
                    output: previous.output,
                    call: None,
                });
            }
            state.current = Some(CurrentEntry {
                ordinal: entry.ordinal,
                call_id: entry.call.call_id.to_string(),
                kind: entry.kind,
                child_slot: Arc::clone(&entry.child_slot),
                output: None,
            });
            entry
        };
        self.counters
            .note_entry_begin(entry.ordinal, entry.kind.label());
        Some(entry)
    }

    /// Recorded calls with no output in history yet: queued, in flight, or orphaned.
    pub(crate) fn unsettled(&self) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.queue.len() + usize::from(state.current.is_some()) + state.orphaned.len()
    }

    /// Workers launched whose capacity is not yet known to be free.
    pub(crate) fn pending_releases(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_releases
            .len()
    }

    /// Every call this batch still owes an output, oldest first, removed from the batch so a second
    /// teardown cannot close the same call twice.
    pub(crate) fn take_unsettled(&self) -> Vec<UnsettledCall> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut calls = std::mem::take(&mut state.orphaned);
        for entry in std::mem::take(&mut state.queue) {
            calls.push(UnsettledCall {
                ordinal: entry.ordinal,
                call_id: entry.call.call_id.to_string(),
                kind: entry.kind,
                child: entry_child(&entry.child_slot),
                output: None,
                call: Some(entry.call),
            });
        }
        if let Some(current) = state.current.take() {
            calls.push(UnsettledCall {
                ordinal: current.ordinal,
                call_id: current.call_id,
                kind: current.kind,
                child: entry_child(&current.child_slot),
                output: current.output,
                call: None,
            });
        }
        calls.sort_by_key(|call| call.ordinal);
        calls
    }

    /// The bounded output the drain has produced for the entry it is dispatching. Called as soon as
    /// dispatch returns and again once the join result is composed, so the batch always holds the
    /// best available result for that call - which is what a teardown records instead of a stub.
    pub(crate) fn note_current_output(&self, envelope: &ResponseItemEnvelope) {
        if let Some(current) = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current
            .as_mut()
        {
            current.output = Some(envelope.clone());
        }
    }

    /// Ends the entry the drain was dispatching for scheduling purposes: its worker attribution goes
    /// and the batch reports nothing running. `skipped` is the drain's own verdict: the call was
    /// closed without being dispatched (cancelled, stopped, budget exhausted).
    ///
    /// This does **not** close the call. Only [`Self::settle_current`] does, because "the drain
    /// stopped working on it" and "history has its output" are different facts and only the second
    /// one makes the batch free to forget the call.
    pub(crate) fn end_entry(&self, skipped: bool) {
        let retired = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let call_id = state
                .current
                .as_ref()
                .map(|current| current.call_id.clone());
            call_id.and_then(|call_id| state.workers.remove(call_id.as_str()))
        };
        // Dropped outside the state lock: retiring a worker takes the registry lock.
        drop(retired);
        self.counters.note_entry_end(skipped);
    }

    /// Gives up on the entry the drain was dispatching without closing it: the dispatch failed, so
    /// nothing recorded the call. It goes to the ledger instead of being dropped, so whatever ends
    /// this turn still answers the `function_call` that is already in history.
    pub(crate) fn abandon_current(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = state.current.take() {
            state.orphaned.push(UnsettledCall {
                ordinal: current.ordinal,
                call_id: current.call_id,
                kind: current.kind,
                child: entry_child(&current.child_slot),
                output: current.output,
                call: None,
            });
        }
    }

    /// History has exactly one output for the call the drain was dispatching: the batch may forget
    /// it. The history commit calls this synchronously as the output lands, and the drain repeats
    /// it after `record_step_items` returns, so an abort in the trailing persistence or observer
    /// awaits cannot leave the already-recorded call in the teardown ledger.
    pub(crate) fn settle_current(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current = None;
    }

    /// Claims one worker's capacity for the batch before the release is awaited.
    pub(crate) fn note_pending_release(&self, child: ThreadId, call_id: &str) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.pending_releases.iter().any(|held| held.0 == child) {
            state.pending_releases.push((child, call_id.to_string()));
        }
    }

    /// Says the release of `child` finished, so nothing may still be held for it.
    pub(crate) fn retire_pending_release(&self, child: ThreadId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_releases.retain(|held| held.0 != child);
        if !state.release_attempts.contains(&child) {
            state.release_attempts.push(child);
        }
    }

    /// A release attempt returned, successfully or not. Once the bounded wait is over nothing
    /// should retry it behind the model's back, so the worker leaves `pending_releases` either
    /// way; only a freed worker is counted as released.
    pub(crate) fn finish_worker_release(&self, child: ThreadId, freed: bool) {
        self.retire_pending_release(child);
        if freed {
            self.counters.note_worker_released();
        }
    }

    /// Whether this batch already spent a bounded release wait on `child`.
    pub(crate) fn release_attempted(&self, child: ThreadId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release_attempts
            .contains(&child)
    }

    /// Workers whose capacity this batch still owes, taken so the taker can release them once.
    pub(crate) fn take_pending_releases(&self) -> Vec<(ThreadId, String)> {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_releases,
        )
    }

    /// Records the child a spawn handler launched, keyed to the entry the drain is dispatching, and
    /// writes it through that entry's own slot. The lock is taken and released here, so nothing is
    /// held across the handler's await points.
    pub(crate) fn register_child(&self, thread_id: ThreadId) -> Option<String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = state.current.as_ref()?;
        let call_id = current.call_id.clone();
        let child_slot = Arc::clone(&current.child_slot);
        state.children.insert(call_id.clone(), thread_id);
        *child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(thread_id);
        let registration = WorkerRegistration {
            counters: Arc::clone(&self.counters),
            child: thread_id,
        };
        state.workers.insert(call_id.clone(), registration);
        // The registry entry goes in at the same moment: from here on, the worker's model requests
        // and approval waits resolve to this batch.
        register_worker(&self.counters, thread_id);
        self.counters.note_trail("worker");
        Some(call_id)
    }

    pub(crate) fn child_for(&self, call_id: &str) -> Option<ThreadId> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .children
            .get(call_id)
            .copied()
    }
}

/// Unregisters one batch's worker; see [`SerialBatch::register_child`].
pub(crate) struct WorkerRegistration {
    counters: Arc<BatchCounters>,
    child: ThreadId,
}

impl Drop for WorkerRegistration {
    fn drop(&mut self) {
        retire_worker(&self.counters, self.child);
        self.counters.note_worker_joined();
    }
}

impl Drop for SerialBatch {
    fn drop(&mut self) {
        // The batch is done with: move its counters out of the live set and into the bounded
        // recent list, and stop attributing its threads' requests to it.
        retire_batch(&self.counters);
    }
}

/// Reads the worker one entry had launched, through the slot the entry carries.
fn entry_child(slot: &Arc<Mutex<Option<ThreadId>>>) -> Option<ThreadId> {
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Session {
    /// Registers the batch one sampling attempt just created, so the session can still close that
    /// attempt's recorded calls after the turn task that owned them is gone.
    ///
    /// Only serial local mode ever registers anything, so an ordinary session leaves this empty and
    /// never runs the teardown. Anything the previous attempt left fully settled is dropped here
    /// rather than accumulating, which keeps the ledger at one live batch per attempt.
    pub(crate) fn register_serial_batch(&self, batch: &Arc<SerialBatch>) {
        let mut ledger = self
            .serial_batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.retain(|owned| owned.unsettled() > 0 || owned.pending_releases() > 0);
        ledger.push(Arc::clone(batch));
    }

    /// Drops a batch the drain settled completely: every call has an output in history and every
    /// worker it launched is known to be free.
    pub(crate) fn retire_serial_batch(&self, batch: &SerialBatch) {
        let mut ledger = self
            .serial_batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ledger.retain(|owned| !std::ptr::eq(Arc::as_ref(owned), batch));
    }

    /// Takes every batch this session still owes anything for. Only the teardown does this: taking
    /// is what makes the settle single-shot, so two abort paths cannot record the same call twice.
    fn take_serial_batches(&self) -> Vec<Arc<SerialBatch>> {
        std::mem::take(
            &mut self
                .serial_batches
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The output text one recorded call already has, when the batch holds an envelope for it.
fn envelope_output_text(envelope: &ResponseItemEnvelope) -> Option<String> {
    match &envelope.item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => output.body.to_text(),
        _ => None,
    }
}

/// Whether this output is already a joined worker result, so a teardown must not join it again.
fn output_is_joined(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("status")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .is_some()
}

/// Moves text into an existing output envelope, keeping whatever else the handler put there.
fn replaced_output(
    envelope: &ResponseItemEnvelope,
    text: &str,
    success: bool,
) -> ResponseItemEnvelope {
    let mut copy = envelope.clone();
    match &mut copy.item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.body = codex_protocol::models::FunctionCallOutputBody::Text(text.to_string());
            output.success = Some(success);
        }
        other => {
            tracing::warn!(item = ?other, "serial batch teardown: unexpected output shape");
        }
    }
    copy
}

/// A standalone bounded output for a call the batch has no envelope for.
fn text_output(call_id: &str, text: &str, success: bool) -> ResponseItemEnvelope {
    let item: ResponseItem = ResponseInputItem::FunctionCallOutput {
        call_id: call_id.to_string(),
        output: codex_protocol::models::FunctionCallOutputPayload {
            body: codex_protocol::models::FunctionCallOutputBody::Text(text.to_string()),
            success: Some(success),
        },
    }
    .into();
    ResponseItemEnvelope::new(item)
}

/// The spawn handler's own identity fields, rebuilt from the child's registration and the spawn
/// runtime version, for a worker whose handler had not yet returned its result when the drain died.
/// Without these the model could see that the spawn was interrupted but not address the child it
/// created.
fn spawn_identity_body(
    version: MultiAgentVersion,
    child: ThreadId,
    metadata: Option<&AgentMetadata>,
    hide_agent_metadata: bool,
) -> Option<String> {
    match version {
        MultiAgentVersion::V1 => Some(
            serde_json::json!({
                "agent_id": child.to_string(),
                "nickname": metadata.and_then(|metadata| metadata.agent_nickname.clone()),
            })
            .to_string(),
        ),
        MultiAgentVersion::V2 | MultiAgentVersion::V3 => metadata.and_then(|metadata| {
            metadata.agent_path.as_ref().map(|path| {
                if hide_agent_metadata {
                    serde_json::json!({ "task_name": path.to_string() })
                } else {
                    serde_json::json!({
                        "task_name": path.to_string(),
                        "nickname": metadata.agent_nickname.clone(),
                    })
                }
                .to_string()
            })
        }),
        MultiAgentVersion::Disabled => None,
    }
}

/// The one bounded output a torn-down batch owes one recorded call.
///
/// The rule is "the best result that actually exists, in the shape history would have carried":
/// what the drain had already produced, joined if the join had not run yet; for a worker that was
/// launched but never answered, the drain's own interrupted wording composed onto the identity the
/// handler would have returned; and for a call that never reached dispatch, the native
/// `aborted_before_dispatch` stub, which is exactly what the drain would have recorded for it.
/// Nothing here invents a result.
fn settled_output(
    call: &UnsettledCall,
    file_backed_tool_audio: bool,
    identity: Option<&AgentMetadata>,
    hide_agent_metadata: bool,
) -> ResponseItemEnvelope {
    if let Some(envelope) = call.output.as_ref() {
        let joined = match (call.kind, call.child, envelope_output_text(envelope)) {
            (DeferredKind::Spawn { .. }, Some(child), Some(text)) if !output_is_joined(&text) => {
                let (text, success) = worker_result_output(
                    &call.call_id,
                    &JoinOutcome::Interrupted { thread_id: child },
                    Some(text.as_str()),
                );
                Some((text, success))
            }
            _ => None,
        };
        return match joined {
            Some((text, success)) => replaced_output(envelope, &text, success),
            None => envelope.clone(),
        };
    }
    if let DeferredKind::Spawn { version } = call.kind {
        if let Some(child) = call.child {
            let body = spawn_identity_body(version, child, identity, hide_agent_metadata);
            let (text, success) = worker_result_output(
                &call.call_id,
                &JoinOutcome::Interrupted { thread_id: child },
                body.as_deref(),
            );
            return text_output(&call.call_id, &text, success);
        }
    }
    // A call that never left the queue is exactly what the drain would have closed it with. A call
    // the drain had already taken can no longer claim that, so it says what actually happened.
    match call.call.as_ref() {
        Some(tool_call) => ToolCallRuntime::aborted_before_dispatch(tool_call)
            .into_response(file_backed_tool_audio),
        None => text_output(
            &call.call_id,
            "the turn ended before this call produced a result",
            false,
        ),
    }
}

/// Closes the history a torn-down serial turn left open, and frees the worker capacity it still held.
///
/// A turn task can die without finishing its drain: `Op::Interrupt` gives it
/// `GRACEFULL_INTERRUPTION_TIMEOUT_MS` and then hard-aborts it, the drain can panic, and budget or
/// preemption can cut it short. Whatever the reason, every `function_call` that call recorded is
/// already in history, so each one still needs exactly one bounded output before this turn ends -
/// the same guarantee the drain makes when it runs to completion. This runs from the turn-abort path,
/// after the task is gone and before the terminal event, so the history the next request is built
/// from is legal.
///
/// Order matters and is the drain's own: close the cheap history first, then release capacity, so a
/// slow worker teardown can never be the reason a call goes unanswered. Every child a still-unsettled
/// spawn launched is released too, even when the drain died before it could enter `pending_releases`
/// or reach the release step. A release that cannot finish inside `TERMINATE_WINDOW` is reported, not
/// retried behind the model's back.
///
/// A no-op for an ordinary session: it never created a batch, so the ledger is empty.
pub(crate) async fn settle_interrupted_serial_batch(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
) {
    let batches = sess.take_serial_batches();
    if batches.is_empty() {
        return;
    }
    let model_info = turn_context.capture_current_model_info();
    let file_backed_tool_audio = turn_context
        .config
        .features
        .enabled(codex_features::Feature::FileBackedToolAudio);
    let hide_agent_metadata = turn_context.config.multi_agent_v2.hide_spawn_agent_metadata;
    let control = sess.services.local_agent_runtime.control(sess.session_id());
    for batch in batches {
        let calls = batch.take_unsettled();
        let mut releases = batch.take_pending_releases();
        for call in &calls {
            if matches!(call.kind, DeferredKind::Spawn { .. })
                && let Some(child) = call.child
                && !releases.iter().any(|(held, _)| *held == child)
                && !batch.release_attempted(child)
            {
                releases.push((child, call.call_id.clone()));
            }
        }
        if calls.is_empty() && releases.is_empty() {
            continue;
        }
        for call in &calls {
            tracing::warn!(
                conversation.id = %sess.thread_id,
                turn.id = %turn_context.sub_id,
                call_id = call.call_id.as_str(),
                batch_entry = call.ordinal,
                worker = call.child.map(|child| child.to_string()).unwrap_or_default(),
                "serial batch: turn ended with a recorded call still unsettled; closing it here"
            );
            let identity = call
                .child
                .and_then(|child| control.get_agent_metadata(child));
            let envelope = settled_output(
                call,
                file_backed_tool_audio,
                identity.as_ref(),
                hide_agent_metadata,
            );
            sess.record_annotated_conversation_items(
                turn_context,
                model_info.as_ref(),
                vec![envelope],
            )
            .await;
        }
        for (child, call_id) in releases {
            match tokio::time::timeout(TERMINATE_WINDOW, control.release_worker_capacity(child))
                .await
            {
                Ok(Ok(_release)) => {
                    batch.counters().note_worker_released();
                }
                Ok(Err(err)) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                    // Another actor already freed it; that is not a leak.
                    batch.counters().note_worker_released();
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        conversation.id = %sess.thread_id,
                        turn.id = %turn_context.sub_id,
                        agent.id = %child,
                        call_id = call_id.as_str(),
                        "serial batch teardown could not release this worker, capacity may still be held: {err}"
                    );
                }
                Err(_elapsed) => {
                    tracing::warn!(
                        conversation.id = %sess.thread_id,
                        turn.id = %turn_context.sub_id,
                        agent.id = %child,
                        call_id = call_id.as_str(),
                        bound = ?TERMINATE_WINDOW,
                        "serial batch teardown release did not finish, capacity may still be held"
                    );
                }
            }
        }
    }
}

/// The sanitized inference service a serial batch's requests go to, for
/// [`SerialBatchStats::service`], or `None` when the provider resolves its endpoint somewhere
/// other than `base_url` (a built-in backend). The label is the same origin string the generation
/// gate is keyed by, so batch and service counters join on it, and it cannot carry a credential,
/// a query parameter or a path.
pub(crate) fn serial_service_label(config: &crate::config::Config) -> Option<String> {
    config
        .model_provider
        .base_url
        .as_deref()
        .map(crate::serial_generation::service_key)
}

/// How many retired batches `serial_batch_stats()` still reports. Bounded and small: this is a
/// diagnostic tail, not a history.
const RECENT_BATCHES: usize = 16;

/// Monotonic id for one serial batch, so two batches from the same session are distinguishable in
/// a diagnostic read.
static NEXT_BATCH_ID: AtomicU64 = AtomicU64::new(1);

/// Sanitized, read-only scheduling counters for one serial batch (gate G11).
///
/// Nothing in here can carry prompt text, an authorization header, a file body or command output:
/// every value is a count, a thread id, a sanitized service label, or a static label plus this
/// batch's own ordinal. The trail entries are built from a fixed vocabulary, never from anything
/// the model, a tool or a header supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialBatchStats {
    /// Process-unique id for this batch.
    pub batch: u64,
    /// The session that owns the batch.
    pub thread: String,
    /// Sanitized `scheme://host[:port]` of the inference service this batch's requests go to, or
    /// `None` when the provider resolves its endpoint somewhere other than `base_url`.
    pub service: Option<String>,
    /// Direct tool calls this batch recorded (deferred, in source order).
    pub recorded: usize,
    /// Recorded calls that have not reached a terminal state. This includes the entry reported by
    /// `running`: `pending - (running ? 1 : 0)` is what is still queued behind it. Counting the
    /// running one here is what makes `settled + pending == recorded` hold at every read, so a
    /// diagnostic cannot show a call that fell out of the batch.
    pub pending: usize,
    /// What is running right now, as a static label plus its ordinal (`spawn#0`, `tool#1`), or
    /// `None` when the batch holds nothing.
    pub running: Option<String>,
    /// Recorded calls that reached a terminal state.
    pub settled: usize,
    /// Recorded calls closed without dispatch (cancelled, stopped, budget exhausted).
    pub skipped: usize,
    /// The response is sealed: no further call can join this batch.
    pub sealed: bool,
    /// Workers this batch joined.
    pub workers_joined: usize,
    /// Workers this batch released.
    pub workers_released: usize,
    /// Approval or review waits this batch has entered.
    pub approval_waits: u64,
    /// Whether one of those waits is open right now.
    pub approval_wait: bool,
    /// Model requests started for the threads this batch owns.
    pub model_requests_started: u64,
    /// Model requests that ended, whatever ended them.
    pub model_requests_ended: u64,
    /// Requests this batch sent. Every retry is its own attempt.
    pub attempts: u64,
    /// Attempts the inference service answered, so a generation that actually started on the
    /// server. `attempts >= generations_started`, which is how a retry or a silently queued
    /// request stays visible instead of hiding behind a server-side queue.
    pub generations_started: u64,
    /// Highest number of generations this batch had open at once.
    pub peak_active_generations: usize,
    /// Still owned by a live batch, as opposed to reported from the bounded recent list.
    pub live: bool,
    /// Last few batch events, oldest first. Static labels: `record:N`, `start:N:<kind>`,
    /// `end:N`, `skip:N`, `seal`, `worker` (a spawn published a thread this batch now owns),
    /// `join` (that worker settled and was unregistered), `release`, `approval:wait`,
    /// `approval:clear`, `admit`, `generation`, `request:end`.
    pub recent: Vec<String>,
}

/// The counters behind [`SerialBatchStats`]. Cheap: every counter is an atomic, and the two locks
/// (the trail and the running label) are taken once per batch event - never per token, per item or
/// per request byte.
#[derive(Debug)]
pub(crate) struct BatchCounters {
    batch: u64,
    thread: ThreadId,
    service: Option<String>,
    recorded: AtomicUsize,
    settled: AtomicUsize,
    skipped: AtomicUsize,
    sealed: AtomicBool,
    workers_joined: AtomicUsize,
    workers_released: AtomicUsize,
    approval_waits: AtomicU64,
    /// How many approval or review waits are open for this batch at once, nested ones included.
    /// Only the outermost one is reported as "the batch is waiting on an approval".
    approval_depth: AtomicUsize,
    approval_wait: AtomicBool,
    attempts: AtomicU64,
    generations_started: AtomicU64,
    model_requests_ended: AtomicU64,
    active_generations: AtomicUsize,
    peak_active_generations: AtomicUsize,
    running: Mutex<Option<String>>,
    recent: Mutex<VecDeque<String>>,
}

/// How many batch events to keep. Bounded, and every entry is a label plus an ordinal.
const BATCH_TRAIL: usize = 24;

impl BatchCounters {
    fn new(thread: ThreadId, service: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            batch: NEXT_BATCH_ID.fetch_add(1, Ordering::Relaxed),
            thread,
            service,
            recorded: AtomicUsize::new(0),
            settled: AtomicUsize::new(0),
            skipped: AtomicUsize::new(0),
            sealed: AtomicBool::new(false),
            workers_joined: AtomicUsize::new(0),
            workers_released: AtomicUsize::new(0),
            approval_waits: AtomicU64::new(0),
            approval_depth: AtomicUsize::new(0),
            approval_wait: AtomicBool::new(false),
            attempts: AtomicU64::new(0),
            generations_started: AtomicU64::new(0),
            model_requests_ended: AtomicU64::new(0),
            active_generations: AtomicUsize::new(0),
            peak_active_generations: AtomicUsize::new(0),
            running: Mutex::new(None),
            recent: Mutex::new(VecDeque::new()),
        })
    }

    /// Appends one trail entry, oldest-first and bounded.
    fn note_trail(&self, event: &str) {
        let mut recent = self
            .recent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        recent.push_back(event.to_string());
        while recent.len() > BATCH_TRAIL {
            recent.pop_front();
        }
    }

    fn note_recorded(&self, ordinal: usize) {
        self.recorded.fetch_add(1, Ordering::Relaxed);
        self.note_trail(&format!("record:{ordinal}"));
    }

    fn note_sealed(&self) {
        self.sealed.store(true, Ordering::Release);
        self.note_trail("seal");
    }

    fn note_entry_begin(&self, ordinal: usize, kind: &'static str) {
        *self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(format!("{kind}#{ordinal}"));
        self.note_trail(&format!("start:{ordinal}:{kind}"));
    }

    fn note_entry_end(&self, skipped: bool) {
        *self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.settled.fetch_add(1, Ordering::Relaxed);
        if skipped {
            self.skipped.fetch_add(1, Ordering::Relaxed);
        }
        self.note_trail(if skipped { "skip" } else { "end" });
    }

    fn note_worker_joined(&self) {
        self.workers_joined.fetch_add(1, Ordering::Relaxed);
        self.note_trail("join");
    }

    /// A joined worker's capacity was handed back.
    pub(crate) fn note_worker_released(&self) {
        self.workers_released.fetch_add(1, Ordering::Relaxed);
        self.note_trail("release");
    }

    /// Opens one approval or review wait. Nested waits (a Guardian review that ends in a manual
    /// prompt, say) deepen the count; only the outermost one is reported as the batch waiting, and
    /// only it counts as a new wait.
    fn note_approval_wait(&self) {
        let depth = self.approval_depth.fetch_add(1, Ordering::SeqCst) + 1;
        if depth == 1 {
            self.approval_waits.fetch_add(1, Ordering::Relaxed);
            self.approval_wait.store(true, Ordering::Release);
            self.note_trail("approval:wait");
        }
    }

    fn note_approval_clear(&self) {
        // Every clear belongs to a guard that opened a wait, so the count cannot go negative; the
        // outermost one (the transition to zero) is what ends the reported wait.
        let previous = self.approval_depth.fetch_sub(1, Ordering::SeqCst);
        if previous == 1 {
            self.approval_wait.store(false, Ordering::Release);
            self.note_trail("approval:clear");
        }
    }

    /// A generation attempt for a thread this batch owns: counted as a model request started and
    /// as an active generation, by the generation gate itself, so the count cannot drift from the
    /// admission it belongs to.
    pub(crate) fn note_generation_admitted(&self) {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        self.note_trail("admit");
        let active = self.active_generations.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_active_generations
            .fetch_max(active, Ordering::SeqCst);
    }

    /// The service answered: a generation started on the server.
    pub(crate) fn note_generation_started(&self) {
        self.generations_started.fetch_add(1, Ordering::Relaxed);
        self.note_trail("generation");
    }

    /// The transport for one of this batch's requests ended.
    pub(crate) fn note_model_request_end(&self) {
        self.model_requests_ended.fetch_add(1, Ordering::Relaxed);
        // One end per admitted request, so this cannot underflow; the guard against zero is there
        // because a diagnostic counter must never panic on the way out of a transport.
        if self.active_generations.load(Ordering::SeqCst) > 0 {
            self.active_generations.fetch_sub(1, Ordering::SeqCst);
        }
        self.note_trail("request:end");
    }

    fn snapshot(&self, live: bool) -> SerialBatchStats {
        let recorded = self.recorded.load(Ordering::Relaxed);
        let settled = self.settled.load(Ordering::Relaxed);
        SerialBatchStats {
            batch: self.batch,
            thread: self.thread.to_string(),
            service: self.service.clone(),
            running: self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            recorded,
            pending: recorded.saturating_sub(settled),
            settled,
            skipped: self.skipped.load(Ordering::Relaxed),
            sealed: self.sealed.load(Ordering::Acquire),
            workers_joined: self.workers_joined.load(Ordering::Relaxed),
            workers_released: self.workers_released.load(Ordering::Relaxed),
            approval_waits: self.approval_waits.load(Ordering::Relaxed),
            approval_wait: self.approval_wait.load(Ordering::Acquire),
            model_requests_started: self.attempts.load(Ordering::Relaxed),
            model_requests_ended: self.model_requests_ended.load(Ordering::Relaxed),
            attempts: self.attempts.load(Ordering::Relaxed),
            generations_started: self.generations_started.load(Ordering::Relaxed),
            peak_active_generations: self.peak_active_generations.load(Ordering::Relaxed),
            live,
            recent: self
                .recent
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .cloned()
                .collect(),
        }
    }
}

/// One live or recently retired batch, keyed by thread so a model request or an approval wait can
/// find the batch that owns the session making it.
#[derive(Default)]
struct BatchRegistry {
    /// The batch each session thread runs itself, keyed by that thread.
    by_thread: HashMap<ThreadId, Arc<BatchCounters>>,
    /// Worker thread to the thread whose batch launched it. A worker is a full session: it may open
    /// a batch of its own, and its own entry in `by_thread` would otherwise win the lookup and
    /// report an empty batch while the parent's queue - the thing gate G11 is about - stayed blind
    /// to the worker's requests and approval waits. Ownership is therefore a chain, resolved at
    /// read time, rather than an overwrite.
    owned_by: HashMap<ThreadId, ThreadId>,
    live: Vec<Arc<BatchCounters>>,
    recent: VecDeque<Arc<BatchCounters>>,
}

fn batch_registry() -> &'static Mutex<BatchRegistry> {
    static REGISTRY: OnceLock<Mutex<BatchRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(BatchRegistry::default()))
}

fn lock_registry() -> std::sync::MutexGuard<'static, BatchRegistry> {
    batch_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn register_batch(counters: &Arc<BatchCounters>) {
    let mut registry = lock_registry();
    registry
        .by_thread
        .insert(counters.thread, Arc::clone(counters));
    registry.live.push(Arc::clone(counters));
}

fn register_worker(counters: &Arc<BatchCounters>, worker: ThreadId) {
    lock_registry().owned_by.insert(worker, counters.thread);
}

fn retire_worker(counters: &Arc<BatchCounters>, worker: ThreadId) {
    let mut registry = lock_registry();
    if registry
        .owned_by
        .get(&worker)
        .is_some_and(|owner| *owner == counters.thread)
    {
        registry.owned_by.remove(&worker);
    }
}

fn retire_batch(counters: &Arc<BatchCounters>) {
    let mut registry = lock_registry();
    registry
        .by_thread
        .retain(|_, owned| !Arc::ptr_eq(owned, counters));
    // A stale ownership entry would outlive the batch it pointed at and hide whatever the worker
    // thread runs next, so it goes with the batch that made it.
    registry
        .owned_by
        .retain(|_, owner| *owner != counters.thread);
    registry.live.retain(|live| !Arc::ptr_eq(live, counters));
    registry.recent.push_back(Arc::clone(counters));
    while registry.recent.len() > RECENT_BATCHES {
        registry.recent.pop_front();
    }
}

/// The batch that owns `thread`, if any. `None` for a session in native mode, which is the point:
/// nothing outside serial local mode reaches these counters.
pub(crate) fn counters_for_thread(thread: ThreadId) -> Option<Arc<BatchCounters>> {
    const MAX_OWNER_HOPS: u32 = /*hops*/ 8;
    let registry = lock_registry();
    let mut thread = thread;
    for _ in 0..MAX_OWNER_HOPS {
        if let Some(owner) = registry.owned_by.get(&thread).copied() {
            thread = owner;
            continue;
        }
        return registry.by_thread.get(&thread).cloned();
    }
    // A cycle is impossible by construction (a worker is launched by a batch that already exists,
    // and ownership only ever points at an earlier batch), but a diagnostic must never hang on a
    // bookkeeping bug, so the walk is bounded and gives up rather than spinning.
    None
}

/// Opens an approval or review wait for the session that owns `thread`, if that session is running
/// a serial batch. Returns `None` when there is no batch to report.
pub(crate) fn note_approval_wait(thread: ThreadId) -> Option<ApprovalWaitGuard> {
    let counters = counters_for_thread(thread)?;
    counters.note_approval_wait();
    Some(ApprovalWaitGuard { counters })
}

/// A held approval or review wait; its `Drop` closes the wait. See [`note_approval_wait`].
pub(crate) struct ApprovalWaitGuard {
    counters: Arc<BatchCounters>,
}

impl Drop for ApprovalWaitGuard {
    fn drop(&mut self) {
        self.counters.note_approval_clear();
    }
}

/// Every serial batch this process has run, oldest first: live batches then the bounded list of
/// recently retired ones. Read-only and sanitized by construction (see [`SerialBatchStats`]).
pub fn serial_batch_stats() -> Vec<SerialBatchStats> {
    let registry = lock_registry();
    let mut stats = registry
        .live
        .iter()
        .map(|counters| counters.snapshot(/*live*/ true))
        .collect::<Vec<_>>();
    stats.extend(
        registry
            .recent
            .iter()
            .map(|counters| counters.snapshot(/*live*/ false)),
    );
    stats.sort_by_key(|stat| stat.batch);
    stats
}

/// Upper bound on the worker answer text carried into the parent's history. The answer is
/// untrusted model output; the parent needs it, not an unbounded copy of a child's rollout.
pub(crate) const MAX_WORKER_ANSWER_CHARS: usize = 8_000;

/// The join's own status label and whether it counts as a success, for tool output and logging.
pub(crate) fn outcome_status(outcome: &JoinOutcome) -> (&'static str, bool) {
    match outcome {
        JoinOutcome::Completed { .. } => ("completed", true),
        JoinOutcome::Errored { .. } => ("errored", false),
        JoinOutcome::Interrupted { .. } => ("interrupted", false),
        JoinOutcome::Shutdown { .. } => ("shutdown", false),
        JoinOutcome::NotFound { .. } => ("not found", false),
        JoinOutcome::Uncertain { .. } => ("uncertain", false),
    }
}

/// The one bounded, model-visible result for a joined worker: a status line naming the call it
/// belongs to, then the captured answer or error, truncated with an explicit marker.
pub(crate) fn worker_result_text(call_id: &str, outcome: &JoinOutcome) -> (String, bool) {
    let (status, success) = outcome_status(outcome);
    let mut text = format!("subagent worker for call {call_id} {status}");
    if let Some(message) = outcome.answer() {
        let (kept, truncated) = truncate_chars(message, MAX_WORKER_ANSWER_CHARS);
        text.push('\n');
        text.push_str(kept);
        if truncated {
            text.push_str(&format!(
                "\n[answer truncated at {MAX_WORKER_ANSWER_CHARS} characters]"
            ));
        }
    } else if let JoinOutcome::Errored { message, .. } = outcome {
        text.push_str(": ");
        text.push_str(message);
    }
    (text, success)
}

/// The model-visible result for a joined worker, merged into what the spawn handler already
/// returned rather than replacing it.
///
/// The handler's fields are the model's only handle on the worker: `agent_id` in V1,
/// `task_name` and (unless V2 hides agent metadata) `nickname` in V2. A follow-up `send_message`,
/// `wait_agent` or `close_agent` addressed to that worker needs them, so a join that overwrote
/// the handler result left the model holding an output with nothing to point at. Hidden-metadata
/// V2 stays hidden: this only ever adds the join's own status, bounded answer and truncation
/// marker to the object the handler produced.
///
/// A handler output that is not a JSON object - a scoped error from a rejected call, or an
/// aborted-before-dispatch stub - keeps its text and gets the status line appended.
pub(crate) fn worker_result_output(
    call_id: &str,
    outcome: &JoinOutcome,
    handler_body: Option<&str>,
) -> (String, bool) {
    let (status, success) = outcome_status(outcome);
    let parsed = handler_body
        .map(str::trim)
        .filter(|body| !body.is_empty())
        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
    if let Some(serde_json::Value::Object(mut fields)) = parsed {
        fields.insert("status".to_string(), serde_json::json!(status));
        if let Some(answer) = outcome.answer() {
            let (kept, truncated) = truncate_chars(answer, MAX_WORKER_ANSWER_CHARS);
            fields.insert("answer".to_string(), serde_json::json!(kept));
            fields.insert("answer_truncated".to_string(), serde_json::json!(truncated));
        }
        if let JoinOutcome::Errored { message, .. } = outcome {
            fields.insert("error".to_string(), serde_json::json!(message));
        }
        return (serde_json::Value::Object(fields).to_string(), success);
    }
    let (mut text, _) = worker_result_text(call_id, outcome);
    if let Some(body) = handler_body.filter(|body| !body.trim().is_empty()) {
        text.push('\n');
        text.push_str(body);
    }
    (text, success)
}

fn truncate_chars(text: &str, limit: usize) -> (&str, bool) {
    match text.char_indices().nth(limit) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

#[cfg(test)]
#[path = "serial_batch_tests.rs"]
mod tests;

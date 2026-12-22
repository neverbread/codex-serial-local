//! Joins one child task to a terminal outcome, then releases the capacity it held.
//!
//! A join must register *before* the child can finish. No race-free whole-task notification
//! exists: the detached watcher in `control.rs::maybe_start_completion_watcher` is
//! fire-and-forget, subscribes only after input admission, and bails when tree shutdown is
//! already requested, so a child that finishes or is unloaded in between is never reported.
//! This join instead relies on `watch.rs` publishing the current status as the first item of a
//! subscription: an already terminal child is observable from that snapshot, with no second
//! lookup that a completion could slip between.
//!
//! Invariants this module keeps:
//! - The terminal status and its answer text are captured *before* any teardown. `Op::Shutdown`
//!   drives the status to `Shutdown` and discards `Completed(last_agent_message)`
//!   (`agent/status.rs`), so a release that runs first destroys the result.
//! - No residency pin is taken (`LocalAgentRuntime::pin_v2_residency` parks eviction on a read
//!   guard, which makes the next spawn report `AgentLimitReached` with
//!   `AgentErrorContext::ResidencyCapacity`), and no registry, mailbox or `threads` guard is
//!   held across an await.
//! - The wait is subscription driven. Every path that cannot observe a final status is bounded
//!   and returns `JoinOutcome::Uncertain` or terminates the child explicitly; the join never
//!   awaits an update that may never be published.
//! - `AgentStatus::Interrupted` is not final (`agent/status.rs`), so an interrupted child is
//!   settled by waiting for its own active turn to unwind, not by trusting the status alone. An
//!   interrupted child that is still running is *working* (a long tool yield, a user-input wait),
//!   so nothing in the wait terminates it: only caller cancellation does.

use super::LocalAgentControl;
use super::StatusSubscription;
use crate::agent::AgentStatus;
use crate::agent::status::is_final;
use crate::codex_thread::CodexThread;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result as CodexResult;
use futures::StreamExt;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Upper bound on waiting for an aborted child turn to finish unwinding.
///
/// This is the only time bound in the wait, and it is derived, not invented: the longest wait a
/// child can legitimately still be inside when it is interrupted is an inline exec yield, which
/// the executor clamps to `unified_exec::MAX_YIELD_TIME_MS` (30s). Twice that covers the yield
/// returning plus the session loop's own teardown. A `request_user_input` wait has no child-side
/// deadline at all, which is exactly why exceeding this bound must **not** terminate the child:
/// the join reports `Uncertain` and the batch stops, so a join never kills work nobody asked to
/// stop. Only the caller's cancellation (`Op::Interrupt`, Stop, steer, preemption) tears a live
/// child down, and that path stays prompt.
const TURN_UNWIND_BOUND: Duration =
    Duration::from_millis(crate::unified_exec::MAX_YIELD_TIME_MS * 2);
/// How often the unwind wait re-reads the child's active-turn slot and status. Both are local
/// lock/watch reads, and the wait ends on the child's own state, not on this interval.
const UNWIND_POLL: Duration = Duration::from_millis(/*millis*/ 25);
/// Upper bound on the explicit terminate request used when a child is wedged or the caller
/// cancelled. Releasing a live runtime waits for its session loop to exit, which can outlive a
/// stalled turn, so the join bounds that wait instead of inheriting it.
///
/// The foreground drain releases a joined worker through the same call, so it bounds that wait
/// with this same window: a release that cannot finish means capacity is still held, and the
/// batch stops there rather than starting a spawn that would be rejected.
pub(crate) const TERMINATE_WINDOW: Duration = Duration::from_secs(/*secs*/ 10);

/// Terminal observation for one child task: everything a parent barrier needs to record a
/// result before the worker's runtime is torn down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinOutcome {
    /// The child reached `AgentStatus::Completed`. `answer` is its final assistant message,
    /// captured from the status snapshot itself and therefore still readable after release.
    Completed {
        thread_id: ThreadId,
        answer: Option<String>,
    },
    /// The child reached `AgentStatus::Errored`.
    Errored {
        thread_id: ThreadId,
        message: String,
    },
    /// The child's turn was aborted and unwound, leaving it parked in
    /// `AgentStatus::Interrupted`, or it was terminated because the caller cancelled the join.
    Interrupted { thread_id: ThreadId },
    /// Another actor already tore the child down; the status is `AgentStatus::Shutdown`, so no
    /// answer survives.
    Shutdown { thread_id: ThreadId },
    /// No agent with this ID is known to this tree.
    NotFound { thread_id: ThreadId },
    /// The child was known but its runtime disappeared, or its turn was still running past
    /// `TURN_UNWIND_BOUND`, with no terminal status observed. The join itself leaves the child
    /// running in the second case. This is never a success and never carries a child result:
    /// callers must stop the batch and report the affected ID and uncertainty rather than invent
    /// an answer, while the serial drain records an `uncertain` failure output for the call and
    /// releases the worker afterwards.
    Uncertain {
        thread_id: ThreadId,
        last_status: Option<AgentStatus>,
    },
}

impl JoinOutcome {
    /// The status a parent should record for this child, for tool output and activity events.
    pub fn status(&self) -> AgentStatus {
        match self {
            Self::Completed { answer, .. } => AgentStatus::Completed(answer.clone()),
            Self::Errored { message, .. } => AgentStatus::Errored(message.clone()),
            Self::Interrupted { .. } => AgentStatus::Interrupted,
            Self::Shutdown { .. } => AgentStatus::Shutdown,
            Self::NotFound { .. } => AgentStatus::NotFound,
            Self::Uncertain {
                last_status: Some(status),
                ..
            } => status.clone(),
            Self::Uncertain { .. } => AgentStatus::NotFound,
        }
    }

    pub fn thread_id(&self) -> ThreadId {
        match self {
            Self::Completed { thread_id, .. }
            | Self::Errored { thread_id, .. }
            | Self::Interrupted { thread_id }
            | Self::Shutdown { thread_id }
            | Self::NotFound { thread_id }
            | Self::Uncertain { thread_id, .. } => *thread_id,
        }
    }

    /// Final answer text, when the child produced one before any teardown.
    pub fn answer(&self) -> Option<&str> {
        match self {
            Self::Completed {
                answer: Some(answer),
                ..
            } => Some(answer.as_str()),
            _ => None,
        }
    }
}

/// Result of waiting for an interrupted child's own turn to unwind.
enum Unwind {
    /// The child's active turn ended: it is parked in `Interrupted` with nothing running.
    Parked,
    /// The caller stopped waiting, which is the one event that may stop the child.
    Cancelled,
    /// The child published a terminal status while its turn was unwinding.
    Settled(AgentStatus),
    /// The bound passed with the child still holding a turn. The child is left running: nothing
    /// asked it to stop, so the join reports it instead of ending it.
    StillRunning(AgentStatus),
}

/// What releasing one joined worker freed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRelease {
    /// The live runtime was stopped and removed; its registration and residency went with it.
    Stopped { thread_id: ThreadId },
    /// No runtime is loaded for this agent, so only its registered slot was released.
    ReleasedSlot { thread_id: ThreadId },
    /// Nothing in this tree holds capacity for this ID.
    NotFound { thread_id: ThreadId },
}

impl LocalAgentControl {
    /// Waits for one child task in this tree to settle and captures its outcome.
    ///
    /// `cancel` stops the join, not the child: on cancellation this requests the child's
    /// termination so a serial worker is never left running unowned, then reports what
    /// authoritative state says about it. A caller that only wants to stop waiting should
    /// cancel and then treat the worker as `JoinOutcome::Uncertain`.
    pub(crate) async fn join_agent(
        &self,
        thread_id: ThreadId,
        cancel: &CancellationToken,
    ) -> JoinOutcome {
        if cancel.is_cancelled() {
            return JoinOutcome::Uncertain {
                thread_id,
                last_status: None,
            };
        }
        // Ownership is checked while resolving the runtime, so a child of another session is
        // reported as unknown here instead of being joined.
        let thread = match self.owned_live_thread(thread_id).await {
            Ok(thread) => thread,
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                // An unloaded child reports no status (`AgentInfo::Unloaded`), so membership
                // is the only authority available: reconcile against it and fail explicitly.
                return self.unknown_child(thread_id);
            }
            Err(err) => {
                warn!("agent join could not resolve runtime {thread_id}: {err}");
                return JoinOutcome::Uncertain {
                    thread_id,
                    last_status: None,
                };
            }
        };
        let mut updates = self.subscribe_thread_status(Arc::clone(&thread)).await;
        // The first item is the snapshot taken before any update could be missed, so a child
        // that finished before this join existed still settles here.
        let initial = match updates.next().await {
            Some(Ok(info)) => info,
            Some(Err(err)) => {
                warn!("agent join subscription failed for {thread_id}: {err}");
                return self.reconcile(thread_id, &thread, None).await;
            }
            None => return self.reconcile(thread_id, &thread, None).await,
        };
        // The subscription's first item always carries a loaded status; `None` here would mean
        // the snapshot contract changed, which is not a child result.
        let mut status = initial.status().cloned().unwrap_or(AgentStatus::NotFound);
        if is_final(&status) {
            return settle(thread_id, status);
        }

        // Anchored at the first observation of `Interrupted` and kept across re-entries, so the
        // bound measures one unwind rather than restarting every time a status update arrives.
        let mut unwind_deadline: Option<tokio::time::Instant> = None;
        loop {
            if matches!(status, AgentStatus::Interrupted) {
                let deadline = *unwind_deadline
                    .get_or_insert_with(|| tokio::time::Instant::now() + TURN_UNWIND_BOUND);
                match self
                    .wait_for_turn_unwind(&thread, &mut updates, deadline, cancel)
                    .await
                {
                    Unwind::Parked => return JoinOutcome::Interrupted { thread_id },
                    // The caller stopped waiting: stopping the join is the parent's decision, and
                    // it stops the worker with it so no serial worker is left unowned.
                    Unwind::Cancelled => {
                        return self.terminate_and_report(thread_id, &thread).await;
                    }
                    // The child is still running and nothing asked it to stop. Report it instead
                    // of killing it; the caller must stop the batch and name the ID.
                    Unwind::StillRunning(elapsed_status) => {
                        warn!(
                            "agent join left a live interrupted child {thread_id} unowned after \
                             {TURN_UNWIND_BOUND:?}: {elapsed_status:?}"
                        );
                        return JoinOutcome::Uncertain {
                            thread_id,
                            last_status: Some(elapsed_status),
                        };
                    }
                    Unwind::Settled(final_status) => return settle(thread_id, final_status),
                }
            }

            let update = tokio::select! {
                biased;
                _ = cancel.cancelled() => return self.terminate_and_report(thread_id, &thread).await,
                update = updates.next() => update,
            };
            let info = match update {
                Some(Ok(info)) => info,
                // The subscription closed: this runtime is no longer observed. Reconcile
                // against the status the runtime itself still reports.
                Some(Err(err)) => {
                    warn!("agent join lost the status stream for {thread_id}: {err}");
                    return self.reconcile(thread_id, &thread, Some(&status)).await;
                }
                None => {
                    return self.reconcile(thread_id, &thread, Some(&status)).await;
                }
            };
            status = info.status().cloned().unwrap_or(AgentStatus::NotFound);
            if is_final(&status) {
                return settle(thread_id, status);
            }
        }
    }

    /// Frees everything one joined worker still holds, without closing its spawn edge.
    ///
    /// `shutdown_live_thread` is the right release for a serial worker, and it is the one that
    /// works: it flushes rollout, submits `Op::Shutdown`, waits for the session loop to exit,
    /// removes the runtime and releases the registration (`legacy.rs`). Removal goes through
    /// `ThreadRegistry::remove`, which forgets V2 residency, and the V2 execution guard drops
    /// with the child's running task when its loop ends, so all three accountings free with no
    /// manual counter edits. `close_agent` would also persist
    /// `ThreadSpawnEdgeStatus::Closed` and cascade to descendants, which makes the worker
    /// unresumable and is not what a serial batch wants; that stays an explicit model-facing
    /// `close_agent` operation. For an already unloaded child, the matching operation is
    /// `close_unloaded_agent`, which releases the slot without writing the edge status.
    pub(crate) async fn release_worker_capacity(
        &self,
        thread_id: ThreadId,
    ) -> CodexResult<WorkerRelease> {
        let state = self.runtime.upgrade()?;
        match self.owned_live_thread(thread_id).await {
            Ok(thread) => {
                self.shutdown_live_thread(&state, &thread).await?;
                Ok(WorkerRelease::Stopped { thread_id })
            }
            Err(err) if matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) => {
                if self
                    .runtime
                    .registry
                    .agent_metadata_for_thread(thread_id)
                    .is_some()
                {
                    self.release_agent_registration(thread_id);
                    Ok(WorkerRelease::ReleasedSlot { thread_id })
                } else {
                    Ok(WorkerRelease::NotFound { thread_id })
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Distinguishes an unknown ID from a known child whose runtime is gone.
    fn unknown_child(&self, thread_id: ThreadId) -> JoinOutcome {
        if self
            .runtime
            .registry
            .agent_metadata_for_thread(thread_id)
            .is_some()
        {
            JoinOutcome::Uncertain {
                thread_id,
                last_status: None,
            }
        } else {
            JoinOutcome::NotFound { thread_id }
        }
    }

    /// Reads authoritative status after a closed subscription. `CodexThread` owns the status
    /// channel, so a runtime that left the manager can still report the status it last
    /// published; only a status that is still non-final leaves the outcome uncertain.
    async fn reconcile(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
        last_status: Option<&AgentStatus>,
    ) -> JoinOutcome {
        let status = thread.agent_status().await;
        if is_final(&status) {
            settle(thread_id, status)
        } else {
            JoinOutcome::Uncertain {
                thread_id,
                last_status: Some(last_status.cloned().unwrap_or(status)),
            }
        }
    }

    /// Waits for an aborted child turn to release its active-turn slot.
    ///
    /// A child parked in `Interrupted` publishes no further status, so waiting on the status
    /// subscription alone would hang forever; the child's own turn state is the authority, and the
    /// turn can only end because the child finished the work it was interrupted mid-way through.
    /// The interval below is how that state is *observed*, never how long the child is allowed to
    /// work: the wait ends when the child's turn ends. It gives up only when the caller cancels or
    /// when `TURN_UNWIND_BOUND` passes without the turn ending, and neither case terminates the
    /// child - the caller is told, and a live worker stays live.
    ///
    /// The status stream is polled in the same select so a child that moved to a terminal status
    /// while its turn unwound is still joined to that status.
    async fn wait_for_turn_unwind(
        &self,
        thread: &Arc<CodexThread>,
        updates: &mut StatusSubscription,
        deadline: tokio::time::Instant,
        cancel: &CancellationToken,
    ) -> Unwind {
        loop {
            if !thread.has_active_turn().await {
                return Unwind::Parked;
            }
            if cancel.is_cancelled() {
                return Unwind::Cancelled;
            }
            let status = thread.agent_status().await;
            if is_final(&status) {
                return Unwind::Settled(status);
            }
            if tokio::time::Instant::now() >= deadline {
                return Unwind::StillRunning(status);
            }
            enum Wait {
                Cancelled,
                Tick,
                StreamClosed,
                Update(Option<AgentStatus>),
            }
            let waited = tokio::select! {
                biased;
                _ = cancel.cancelled() => Wait::Cancelled,
                update = updates.next() => match update {
                    None => Wait::StreamClosed,
                    Some(Err(err)) => {
                        warn!("agent join lost the status stream while unwinding: {err}");
                        Wait::Tick
                    }
                    Some(Ok(info)) => Wait::Update(info.status().cloned()),
                },
                _ = tokio::time::sleep(UNWIND_POLL) => Wait::Tick,
            };
            match waited {
                Wait::Cancelled => return Unwind::Cancelled,
                Wait::Tick => {}
                Wait::Update(Some(status)) if is_final(&status) => {
                    return Unwind::Settled(status);
                }
                Wait::Update(_) | Wait::StreamClosed => {}
            }
        }
    }

    /// Stops the join from waiting on a child that will not settle on its own. The child is
    /// asked to terminate explicitly, and the status observed before and after that teardown
    /// decides the reported outcome; the answer text is already gone by then, which is why the
    /// pre-shutdown read matters and why this never reports success.
    async fn terminate_and_report(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) -> JoinOutcome {
        // Read before teardown: `Op::Shutdown` replaces `Completed(answer)` with `Shutdown`, so
        // a child that settled while this join was bounded has to be captured here.
        let before = thread.agent_status().await;
        match tokio::time::timeout(TERMINATE_WINDOW, self.release_worker_capacity(thread_id)).await
        {
            Ok(Ok(_release)) => {}
            Ok(Err(err)) => warn!("agent join could not release {thread_id}: {err}"),
            Err(_) => warn!("agent join terminate timed out for {thread_id}"),
        }
        let after = thread.agent_status().await;
        if is_final(&after) && !matches!(after, AgentStatus::Shutdown | AgentStatus::NotFound) {
            settle(thread_id, after)
        } else if is_final(&before) && !matches!(before, AgentStatus::NotFound) {
            // Teardown replaced a terminal status that was already authoritative.
            settle(thread_id, before)
        } else if matches!(before, AgentStatus::Interrupted)
            || matches!(after, AgentStatus::Interrupted)
        {
            JoinOutcome::Interrupted { thread_id }
        } else {
            JoinOutcome::Uncertain {
                thread_id,
                last_status: Some(before),
            }
        }
    }
}

fn settle(thread_id: ThreadId, status: AgentStatus) -> JoinOutcome {
    match status {
        AgentStatus::Completed(answer) => JoinOutcome::Completed { thread_id, answer },
        AgentStatus::Errored(message) => JoinOutcome::Errored { thread_id, message },
        AgentStatus::Interrupted => JoinOutcome::Interrupted { thread_id },
        AgentStatus::Shutdown => JoinOutcome::Shutdown { thread_id },
        AgentStatus::NotFound => JoinOutcome::NotFound { thread_id },
        status => JoinOutcome::Uncertain {
            thread_id,
            last_status: Some(status),
        },
    }
}

#[cfg(test)]
#[path = "join_tests.rs"]
mod tests;

//! One active model generation per physical inference service, in process
//! (gate G9 of `docs/SERIAL_SUBAGENT_GATES.md`).
//!
//! A local single-generation server (llama.cpp, Ollama, vLLM with one slot) starts one
//! decode at a time and either queues or rejects the rest *inside* the server, where Codex
//! cannot see it. This module makes the same guarantee on the client side, so a serial batch
//! never has two wire requests open at once and never depends on the server's queue policy.
//!
//! # Where the permit lives
//!
//! `ModelClient` clones share one `Arc<ModelClientState>` (`client.rs`), so a semaphore on
//! that state would cover clones but not the sessions that build their own client: every
//! child session and every Guardian reviewer does exactly that
//! (`session/session.rs`, and `memories/write/src/runtime.rs` for detached memory work).
//! The gate therefore lives in a process-wide registry keyed by the **resolved** inference
//! endpoint, reached through the `ModelProvider` each request already resolves. A
//! `ModelClient` only decides whether it consults the gate at all, from
//! `Config::subagent_execution_mode`.
//!
//! Why not `model-provider/src/shared_state.rs::process_shared_state()`, the process-wide
//! host that already exists? It is keyed on *credential* equality (`ModelProviderAuthInfo`,
//! `GatewayAuthConfig`, `ModelProviderAwsAuthInfo`), which is the wrong equivalence for this
//! gate: two provider entries that name the same base URL with different auth, or the same
//! provider under different ids, are one physical service and must share one permit. Its
//! entries are `Weak` and garbage-collected when the last credential holder dies, which would
//! silently reset the permit mid-run and let two generations overlap. And it is `pub(crate)`
//! credential state; inference scheduling has a different lifetime and needs the counters
//! below. So this is a separate `OnceLock` keyed by normalized endpoint, whose entries are
//! `Arc` and never evicted (bounded by the number of distinct endpoints the process dials).
//!
//! # Scope key
//!
//! The key is the resolved request endpoint, not the provider id, the model name or the
//! thread: `service_key` normalizes scheme (`ws`/`wss` fold onto `http`/`https`), lowercases
//! the host, drops default ports, credentials, query and fragment, and trims a trailing `/`.
//! Aliases of one provider (`model_provider`, `oss_provider`, `--local-provider`), a second
//! `[model_providers.*]` entry pointing at the same server, and different model names served
//! by one base URL therefore all land on one gate. The sanitized `scheme://host[:port]/path`
//! form is also what diagnostics print, so no prompt, authorization header, file content or
//! command output can reach a counter label.
//!
//! # Admission policy (deadlock rule)
//!
//! The gate hands out one fair, cancellation-aware permit, and **ownership always moves into
//! the transport reader task** (`map_response_events` in `client.rs`): the task that issues a
//! request never holds a permit, so it cannot wait on one it already holds, and it is never
//! parked on a tool, a child, a human decision or a retry backoff while holding one. Two
//! admission classes:
//!
//! - [`GenerationClass::Generation`] - anything that starts a decode on the server. It joins
//!   a FIFO queue (`tokio::sync::Semaphore` delivers permits in arrival order) and is
//!   cancellable: dropping the request future, or a supplied `CancellationToken`, removes the
//!   waiter rather than leaking its place in the queue.
//! - [`GenerationClass::Speculative`] - a `generate=false` connection warmup, which starts no
//!   decode at all. It never queues: `try_acquire`, and when the permit is busy the warmup is
//!   skipped. This is what keeps `prewarm_websocket` from parking in front of the first real
//!   turn, which is one of the deadlock pairs in `docs/SERIAL_SUBAGENT_TRACE.md`.
//!
//! The first rule is structural rather than checked at run time: tokio task identity is only
//! available under `tokio_unstable`, and any scope-based proxy for it (turn id, thread id)
//! false-positives on legitimate retries that re-enter while the previous transport is still
//! draining. So the acquirer *hands the permit away* before it can wait on anything, and the
//! pairs listed in `docs/SERIAL_SUBAGENT_TRACE.md` section 4 are pinned by
//! `serial_local_gate_deadlock_pairs_never_self_wait` here plus the parent/child,
//! waiting-on-tool and retry tests in `core/tests/suite/serial_local_generation.rs`. The one
//! way to break the rule is to take a permit from inside the reader task itself; nothing in
//! this crate does, and the tests fail loudly if a refactor starts.
//!
//! # Not covered here
//!
//! The registry is a process-wide static and the permit is a `tokio` semaphore, so what this
//! module guarantees is **one active generation per endpoint per process**, not per machine. Two
//! app-server processes - what two VS Code windows are - each take their own permit on one
//! endpoint: measured peak 2 concurrent generations at two processes and peak 3 at three, against
//! an endpoint that counts open streams (`tools/serial_local_dev/g13_two_process.py`). Gate G13 is
//! narrowed in writing rather than closed - see `docs/SERIAL_SUBAGENT_GATES.md`, "G13: the gate is
//! per process" - because no OS object available here can carry *this* permit's lifetime
//! crash-safely (a semaphore count leaks on process exit, a mutex is abandoned per thread rather
//! than per stream, a byte-range lock has no cancellable queue), and a gate that only
//! participants honour cannot bound an endpoint other clients dial. A machine-local arbiter or a
//! one-generation server queue is the follow-up; either could sit behind `generation_gate()`
//! without changing a caller. Note that a second process's generations are invisible to
//! [`generation_gate_stats`], so a rendered counter can read `active: 1` while the service is
//! mid-second-decode. Nothing here logs request content.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Instant;

use codex_protocol::error::CodexErr;

use crate::session::serial_batch::BatchCounters;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Permits per physical inference service. The plan's one-server local deployment needs one;
/// raising it would still be one shared gate per service, never one per client or thread.
const SERVICE_PERMITS: usize = 1;

/// Whether an admission starts a decode on the service, and therefore whether it may queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenerationClass {
    /// A generation request: it starts a decode, so it waits its turn in a fair queue.
    Generation,
    /// A `generate=false` connection warmup: it starts nothing, so it never queues.
    Speculative,
}

/// What one admission attempt decided.
///
/// "No gate applies here" and "the service is busy, skip this" must stay distinct: a caller
/// that conflates them would drop a websocket warmup (or a whole request) in native mode,
/// where nothing is gated at all.
#[derive(Debug)]
pub(crate) enum GenerationAdmission {
    /// Send the request. The permit is `Some` when the gate is in force and `None` when this
    /// client does not consult it (native mode).
    Send(Option<GenerationPermit>),
    /// A speculative warmup found the service generating: do not send it.
    Deferred,
}

/// Read-only snapshot of one service's gate, for diagnostics (gate G11 renders these).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationGateStats {
    /// Sanitized `scheme://host[:port]/path` of the inference service this gate scopes.
    pub service: String,
    /// Permits the service allows at once.
    pub permits: usize,
    /// Generations currently admitted.
    pub active: usize,
    /// Admissions waiting for the permit.
    pub pending: usize,
    /// Highest `active` this gate has ever reached.
    pub peak_active: usize,
    /// Generation admissions this process asked for, including ones that were abandoned by
    /// cancellation and ones the service never acknowledged. This is the **client-side attempt**
    /// count (gate G11): every retry is its own attempt. `attempts >= admitted >=
    /// generations_started`, so a server-side queue cannot hide a client that retried.
    pub attempts: u64,
    /// Attempts the service answered: the first event of a response stream arrived, so a decode
    /// genuinely started on the server. Anything in `admitted` but not here was sent and failed
    /// before the service acknowledged it.
    pub generations_started: u64,
    /// Generations that were admitted. Retries count again, so this is client attempts that
    /// obtained the permit.
    pub admitted: u64,
    /// Permits returned, whatever ended the transport.
    pub released: u64,
    /// Speculative admissions refused a permit because the service was busy.
    pub deferred: u64,
    /// Waiting admissions abandoned by cancellation.
    pub cancelled_waits: u64,
    /// Highest `pending` this gate has ever reached.
    pub peak_pending: usize,
    /// Purpose label of the current holder, if any. Static label, diagnostics only.
    pub holder: Option<String>,
    /// Last few gate events, oldest first: `queue:<purpose>`, `admit:<purpose>`,
    /// `release:<purpose>`, `defer:<purpose>`, `cancel:<purpose>`.
    pub recent: Vec<String>,
}

/// How many gate events to keep for diagnostics. Bounded, and every entry is a static
/// purpose label plus a counter - never request content.
const RECENT_EVENTS: usize = 24;

#[derive(Debug, Default)]
struct GateCounters {
    /// Bounded trail of gate events (`queue:responses_http`, `admit:...`, `release:...`),
    /// newest last. Gate G11 renders the counters; a failing test renders this trail.
    recent: Mutex<VecDeque<String>>,
    active: AtomicUsize,
    peak_active: AtomicUsize,
    pending: AtomicUsize,
    max_pending: AtomicUsize,
    attempts: AtomicU64,
    started: AtomicU64,
    admitted: AtomicU64,
    released: AtomicU64,
    deferred: AtomicU64,
    cancelled_waits: AtomicU64,
}

impl GateCounters {
    /// Records one gate event for diagnostics. Static labels only.
    fn note(&self, event: &str) {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent.push_back(event.to_string());
        while recent.len() > RECENT_EVENTS {
            recent.pop_front();
        }
    }

    fn snapshot(&self, service: &str, holder: Option<String>) -> GenerationGateStats {
        GenerationGateStats {
            service: service.to_string(),
            permits: SERVICE_PERMITS,
            active: self.active.load(Ordering::Relaxed),
            pending: self.pending.load(Ordering::Relaxed),
            peak_active: self.peak_active.load(Ordering::Relaxed),
            attempts: self.attempts.load(Ordering::Relaxed),
            generations_started: self.started.load(Ordering::Relaxed),
            admitted: self.admitted.load(Ordering::Relaxed),
            released: self.released.load(Ordering::Relaxed),
            deferred: self.deferred.load(Ordering::Relaxed),
            cancelled_waits: self.cancelled_waits.load(Ordering::Relaxed),
            peak_pending: self.max_pending.load(Ordering::Relaxed),
            holder,
            recent: self
                .recent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .cloned()
                .collect(),
        }
    }
}

/// What is holding the service permit, for diagnostics only. Ownership is not enforced
/// here: it is enforced by where the permit is *moved* (into the transport reader task), and
/// by the tests beside this module and in `core/tests/suite/serial_local_generation.rs`.
#[derive(Debug, Clone)]
struct Holder {
    purpose: &'static str,
    since: Instant,
}

#[derive(Debug)]
pub(crate) struct GenerationGate {
    service: String,
    semaphore: Arc<Semaphore>,
    counters: Arc<GateCounters>,
    holder: Arc<Mutex<Option<Holder>>>,
}

impl GenerationGate {
    fn new(service: String) -> Self {
        Self {
            service,
            semaphore: Arc::new(Semaphore::new(SERVICE_PERMITS)),
            counters: Arc::default(),
            holder: Arc::default(),
        }
    }

    fn lock_holder(&self) -> std::sync::MutexGuard<'_, Option<Holder>> {
        self.holder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A speculative admission the busy service refused: counted, logged by label only, and
    /// the caller must not send the request.
    fn deferred(&self, purpose: &'static str) -> GenerationAdmission {
        self.counters.deferred.fetch_add(1, Ordering::Relaxed);
        self.counters.note(&format!("defer:{purpose}"));
        tracing::debug!(
            service = %self.service,
            purpose,
            "serial generation: speculative warmup skipped, service busy"
        );
        GenerationAdmission::Deferred
    }

    fn granted(
        &self,
        permit: OwnedSemaphorePermit,
        purpose: &'static str,
        batch: Option<Arc<BatchCounters>>,
    ) -> GenerationPermit {
        self.counters.note(&format!("admit:{purpose}"));
        let active = self.counters.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.counters
            .peak_active
            .fetch_max(active, Ordering::SeqCst);
        self.counters.admitted.fetch_add(1, Ordering::Relaxed);
        *self.lock_holder() = Some(Holder {
            purpose,
            since: Instant::now(),
        });
        // Gate G11: the batch this attempt belongs to, when the requesting session is running one.
        if let Some(batch) = batch.as_ref() {
            batch.note_generation_admitted();
        }
        GenerationPermit {
            _permit: permit,
            counters: Arc::clone(&self.counters),
            holder: Arc::clone(&self.holder),
            batch,
        }
    }

    /// [`GenerationClass::Speculative`] is the only class that can answer
    /// [`GenerationAdmission::Deferred`]; its caller must skip the request rather than wait.
    ///
    /// `batch` attributes a *generation* admission to the requesting session's serial batch for
    /// diagnostics; a speculative warmup starts no decode, so it is never attributed.
    pub(crate) async fn acquire(
        &self,
        class: GenerationClass,
        purpose: &'static str,
        cancel: Option<&CancellationToken>,
        batch: Option<Arc<BatchCounters>>,
    ) -> Result<GenerationAdmission, CodexErr> {
        if class == GenerationClass::Speculative {
            return match self.semaphore.clone().try_acquire_owned() {
                Ok(permit) => Ok(GenerationAdmission::Send(Some(
                    self.granted(permit, purpose, /*batch*/ None),
                ))),
                Err(_) => Ok(self.deferred(purpose)),
            };
        }

        // A generation attempt, whether or not it is granted and whether or not the service ever
        // answers it. `attempts >= admitted >= generations_started` is what keeps a retry-visible
        // in the diagnostics (gate G11).
        self.counters.attempts.fetch_add(1, Ordering::Relaxed);
        let _pending = PendingWait::new(&self.counters);
        self.counters.note(&format!("queue:{purpose}"));
        let permit = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        self.counters.cancelled_waits.fetch_add(1, Ordering::Relaxed);
                        self.counters.note(&format!("cancel:{purpose}"));
                        tracing::debug!(
                            service = %self.service,
                            purpose,
                            "serial generation: cancelled while queued"
                        );
                        return Err(CodexErr::TurnAborted);
                    }
                    permit = self.semaphore.clone().acquire_owned() => permit,
                }
            }
            // Callers without a token cancel by dropping this future; `acquire_owned` is
            // cancellation-safe, so a dropped request leaves the queue.
            None => self.semaphore.clone().acquire_owned().await,
        }
        .map_err(|_| CodexErr::TurnAborted)?;
        Ok(GenerationAdmission::Send(Some(
            self.granted(permit, purpose, batch),
        )))
    }

    fn stats(&self) -> GenerationGateStats {
        let holder = self
            .holder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|holder| holder.purpose.to_string());
        self.counters.snapshot(&self.service, holder)
    }
}

/// Counts an admission that is waiting, so a stuck queue is visible and a cancelled waiter
/// stops being counted the moment its future goes away.
struct PendingWait<'a> {
    counters: &'a GateCounters,
}

impl<'a> PendingWait<'a> {
    fn new(counters: &'a GateCounters) -> Self {
        let pending = counters.pending.fetch_add(1, Ordering::SeqCst) + 1;
        counters.max_pending.fetch_max(pending, Ordering::SeqCst);
        Self { counters }
    }
}

impl Drop for PendingWait<'_> {
    fn drop(&mut self) {
        // Leaving the queue - admitted, cancelled, or the request future dropped - stops the
        // wait being counted.
        self.counters.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The permit, held by whoever owns the transport reader. Releasing is the reader task
/// finishing, by terminal event, error, EOF or a dropped consumer - never the caller that
/// received the stream handle, the first token or a tool item.
#[derive(Debug)]
pub(crate) struct GenerationPermit {
    /// Read only by its own `Drop`, which is the whole point: returning this value to a
    /// caller ends the service's generation exactly when the transport reader ends.
    _permit: OwnedSemaphorePermit,
    counters: Arc<GateCounters>,
    holder: Arc<Mutex<Option<Holder>>>,
    /// The serial batch that owns this attempt, for gate G11's per-batch counters. `None` when the
    /// requesting session runs no batch (native mode, or a client with no serial step behind it).
    batch: Option<Arc<BatchCounters>>,
}

impl GenerationPermit {
    /// The service answered this attempt, so a decode started on the server. Counted separately
    /// from the attempt itself: an attempt that failed before the first event, or that the server
    /// silently dropped, is not a generation that started.
    pub(crate) fn note_generation_started(&self) {
        self.counters.started.fetch_add(1, Ordering::Relaxed);
        if let Some(batch) = self.batch.as_ref() {
            batch.note_generation_started();
        }
    }
}

impl Drop for GenerationPermit {
    fn drop(&mut self) {
        // The transport ended: close the per-batch model request (gate G11) and stop counting the
        // generation this batch had active.
        if let Some(batch) = self.batch.as_ref() {
            batch.note_model_request_end();
        }
        // Clear the holder before the semaphore permit goes back, so the next admission can
        // never observe a permit that is both free and held.
        let released = {
            let mut holder = self.holder.lock().unwrap_or_else(PoisonError::into_inner);
            let released = holder
                .take()
                .map(|holder| (holder.purpose, holder.since.elapsed()));
            self.counters.active.fetch_sub(1, Ordering::SeqCst);
            self.counters.released.fetch_add(1, Ordering::Relaxed);
            released
        };
        if let Some((purpose, held)) = released.as_ref() {
            self.counters.note(&format!("release:{purpose}"));
            tracing::debug!(
                purpose = %purpose,
                held_ms = held.as_millis() as u64,
                "serial generation: permit released"
            );
        }
        // The owned semaphore permit is returned by its own Drop, after this body.
    }
}

/// Normalized identity of the physical inference service behind `base_url`: one host and port is
/// one gate, whatever the path, provider id, alias or model name.
///
/// The path is deliberately **not** part of the key. A local server is one device no matter which
/// route a provider config happens to point at: Ollama answers on `/api`, an OpenAI-compatible
/// wrapper on `/v1`, and llama.cpp's server on `/v1` plus `/completion` - two provider entries
/// naming the same box with different base paths would otherwise open two gates and let that
/// device run two generations at once, which is exactly the case Milestone 4 calls out
/// ("including aliases and different model names served by the same device"). Credentials, query
/// and fragment are dropped so the value is safe to log.
pub(crate) fn service_key(base_url: &str) -> String {
    let trimmed = base_url.trim();
    let parsed = match url::Url::parse(trimmed) {
        Ok(mut url) => {
            // A WebSocket and an HTTPS endpoint on one host are one physical service.
            match url.scheme() {
                "ws" => {
                    let _ = url.set_scheme("http");
                }
                "wss" => {
                    let _ = url.set_scheme("https");
                }
                _ => {}
            }
            let _ = url.set_username("");
            let _ = url.set_password(None);
            let _ = url.set_query(None);
            let _ = url.set_fragment(None);
            let origin = url.origin().ascii_serialization();
            if origin != "null" {
                // An http(s)-like origin: scheme + host + port, default port folded away.
                origin
            } else if let Some(host) = url.host_str() {
                // A scheme the URL crate treats as opaque has no `Origin`; build the same
                // scheme/host/port identity by hand rather than collapse every such endpoint onto
                // the single string "null".
                let host = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.to_string()
                };
                match url.port_or_known_default() {
                    Some(port) => format!("{}:{host}:{port}", url.scheme()),
                    None => format!("{}:{host}", url.scheme()),
                }
            } else {
                // No host at all: keep the secret-stripped URL so distinct endpoints stay distinct.
                url.as_str().trim_end_matches('/').to_string()
            }
        }
        // An endpoint the provider built that `Url` rejects still needs one stable key, and the
        // key is safe to log on this path too: no credentials, query or fragment survives it.
        Err(_) => strip_unparsed_endpoint_secrets(trimmed),
    };
    parsed.to_ascii_lowercase()
}

/// Drops credentials, query and fragment from a URL `Url` refuses to parse, preserving the scheme,
/// host, invalid port marker and path so distinct endpoints remain distinct.
fn strip_unparsed_endpoint_secrets(endpoint: &str) -> String {
    let endpoint = endpoint.split('#').next().unwrap_or_default();
    let endpoint = endpoint.split('?').next().unwrap_or_default();
    let endpoint = endpoint.trim_end_matches('/');
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        let split = endpoint.find('/').unwrap_or(endpoint.len());
        let authority = &endpoint[..split];
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        return format!("{host}{}", &endpoint[split..]);
    };
    let (authority, path) = match rest.find('/') {
        Some(split) => (&rest[..split], &rest[split..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{path}")
}

/// One process-wide registry, shared by admission and by diagnostics: a gate that vanished
/// between a request and a report would let a second generation start unnoticed.
fn gate_registry() -> &'static Mutex<HashMap<String, Arc<GenerationGate>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<GenerationGate>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The gate for one resolved inference endpoint, created on first use and kept for the life
/// of the process. Entries are never evicted: dropping one mid-run would hand a second
/// generation to a service that is already decoding.
pub(crate) fn generation_gate(base_url: &str) -> Arc<GenerationGate> {
    let mut gates = gate_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let key = service_key(base_url);
    if let Some(gate) = gates.get(&key) {
        return Arc::clone(gate);
    }
    let gate = Arc::new(GenerationGate::new(key.clone()));
    gates.insert(key, Arc::clone(&gate));
    gate
}

/// Every gate this process has opened, for diagnostics. Ordered by service label so a
/// rendered table is stable.
pub fn generation_gate_stats() -> Vec<GenerationGateStats> {
    let gates = gate_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut stats = gates
        .iter()
        .map(|(_, gate)| gate.stats())
        .collect::<Vec<_>>();
    stats.sort_by(|left, right| left.service.cmp(&right.service));
    stats
}

#[cfg(test)]
#[path = "serial_generation_tests.rs"]
mod tests;

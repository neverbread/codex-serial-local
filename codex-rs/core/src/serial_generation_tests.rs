//! Unit coverage for the serial-generation gate (gate G9). Every endpoint here is a fake
//! loopback URL. The gate is keyed by the service **origin**, so a distinct path is *not* a
//! distinct service; isolation between tests that run in parallel therefore comes from giving
//! each test name its own port, not its own path.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use codex_protocol::error::CodexErrorDetails;
use tokio::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::GenerationAdmission;
use super::GenerationClass;
use super::generation_gate;
use super::service_key;

/// Admits and unwraps, which keeps the tests about the gate rather than about its shape.
/// Panics if the gate errored; returns `None` for a deferred speculative admission.
async fn admit(
    gate: &super::GenerationGate,
    class: GenerationClass,
    purpose: &'static str,
) -> Option<super::GenerationPermit> {
    match gate
        .acquire(class, purpose, /*cancel*/ None, /*batch*/ None)
        .await
        .expect("admission should not error")
    {
        GenerationAdmission::Send(permit) => permit,
        GenerationAdmission::Deferred => None,
    }
}

/// Long enough that a slow-but-correct admission passes, short enough that a real deadlock
/// fails the test fast instead of stalling the suite.
const DEADLINE: Duration = Duration::from_secs(/*secs*/ 5);

/// A fake loopback endpoint for one test's gate.
///
/// The key is the origin, so distinct paths under one port name one service. Each test name gets
/// its own port, handed out on first use and memoized for the life of the process, so two lookups
/// of the same name always build the same URL and no two tests can share a gate. No socket is
/// ever opened on these ports.
fn url(name: &str) -> String {
    static PORTS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, u16>>> =
        std::sync::OnceLock::new();
    let ports = PORTS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut ports = ports
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let next = FIRST_TEST_PORT + ports.len() as u16;
    let port = *ports.entry(name.to_string()).or_insert(next);
    format!("http://127.0.0.1:{port}/v1")
}

const FIRST_TEST_PORT: u16 = 41_000;

fn gate(name: &str) -> Arc<super::GenerationGate> {
    generation_gate(&url(name))
}

fn stats(name: &str) -> super::GenerationGateStats {
    let key = service_key(&url(name));
    super::generation_gate_stats()
        .into_iter()
        .find(|stat| stat.service == key)
        .unwrap_or_else(|| panic!("no gate registered for {key}"))
}

/// Waits until `pending` reaches `want`, which is how these tests prove a request actually
/// tried to send and was blocked, instead of sleeping and hoping.
async fn wait_for_pending(name: &str, want: usize) {
    tokio::time::timeout(DEADLINE, async {
        while stats(name).pending < want {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("gate {name} never reached {want} queued admissions"));
}

#[test]
fn serial_local_service_key_folds_aliases_and_drops_secrets() {
    // One server addressed several ways is one service: trailing slash, case, and the
    // WebSocket form of the same origin.
    let plain = service_key("http://127.0.0.1:8080/v1/");
    assert_eq!(plain, service_key("http://127.0.0.1:8080/v1"));
    assert_eq!(plain, service_key("HTTP://127.0.0.1:8080/v1"));
    assert_eq!(plain, service_key("ws://127.0.0.1:8080/v1"));
    assert_eq!(
        service_key("wss://example.test/v1"),
        service_key("https://example.test/v1")
    );
    assert_eq!(
        service_key("https://example.test:443/v1"),
        service_key("https://example.test/v1")
    );
    // Another port is another service; another path on the same port is not. A local server that
    // answers on `/api` for one provider and `/v1` for another is one device, and the plan
    // requires one gate for it.
    assert_ne!(plain, service_key("http://127.0.0.1:9090/v1"));
    assert_ne!(plain, service_key("https://127.0.0.1:8080/v1"));
    assert_eq!(plain, service_key("http://127.0.0.1:8080/api"));
    assert_eq!(plain, service_key("http://127.0.0.1:8080/v2/completion"));
    assert_eq!(plain, service_key("http://127.0.0.1:8080"));
    // Nothing a diagnostic must not print survives the key.
    let secret = service_key("http://user:hunter2@127.0.0.1:8080/v1?api_key=sk-secret#frag");
    assert_eq!(secret, plain);
    for leak in ["hunter2", "sk-secret", "user@", "api_key", "#"] {
        assert!(!secret.contains(leak), "key {secret} leaks {leak}");
    }
    // Three spellings of one device - a provider alias, a deeper API root, and the bare origin -
    // resolve to one gate object, because the gate is the device.
    let base = url("shared");
    let root = base.trim_end_matches("/v1").to_string();
    let deeper = format!("{base}/extra");
    let a = generation_gate(&base);
    let b = generation_gate(&deeper);
    let c = generation_gate(&root);
    assert!(
        Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&a, &c),
        "one device behind {base}, {deeper} and {root} opened more than one gate"
    );
}

#[test]
fn serial_local_service_key_drops_secrets_from_unparseable_endpoints() {
    let malformed = "http://user:hunter2@127.0.0.1:not-a-port/v1/?api_key=sk-secret#frag";
    assert!(
        url::Url::parse(malformed).is_err(),
        "the fixture must take the parse-failure fallback"
    );
    let key = service_key(malformed);
    assert_eq!(key, "http://127.0.0.1:not-a-port/v1");
    for leak in ["hunter2", "sk-secret", "user@", "api_key", "#", "?"] {
        assert!(!key.contains(leak), "key {key} leaks {leak}");
    }
    assert_ne!(
        service_key("http://user:hunter2@127.0.0.1:not-a-port"),
        service_key("http://user:hunter2@127.0.0.1:not-a-port/api"),
        "distinct unparseable endpoints must keep distinct keys"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_queues_waiters_in_arrival_order() {
    let gate = gate("fifo");
    let held = admit(&gate, GenerationClass::Generation, "sampling")
        .await
        .expect("a generation admission is always granted");
    assert_eq!(stats("fifo").active, 1);

    let order = Arc::new(Mutex::new(Vec::<usize>::new()));
    let mut handles = Vec::new();
    for index in 0..2 {
        let gate = Arc::clone(&gate);
        let order = Arc::clone(&order);
        handles.push(tokio::spawn(async move {
            gate.acquire(
                GenerationClass::Generation,
                "sampling",
                None,
                /*batch*/ None,
            )
            .await
            .expect("queued admission");
            order.lock().await.push(index);
        }));
        // Park this waiter before the next one arrives, so arrival order is a fact.
        wait_for_pending("fifo", index + 1).await;
    }
    assert_eq!(stats("fifo").active, 1, "queued waiters hold nothing");

    drop(held);
    for handle in handles {
        tokio::time::timeout(DEADLINE, handle)
            .await
            .expect("a queued admission must be granted")
            .expect("waiter task");
    }
    assert_eq!(
        *order.lock().await,
        vec![0, 1],
        "permits must be delivered in arrival order"
    );
    let stat = stats("fifo");
    assert_eq!(stat.peak_active, 1);
    assert_eq!(stat.admitted, 3);
    assert_eq!(stat.released, 3);
    assert_eq!(stat.pending, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_abandoned_wait_leaves_the_queue() {
    let gate = gate("cancel");
    let held = admit(&gate, GenerationClass::Generation, "sampling")
        .await
        .expect("a generation admission is always granted");

    // Cancellation through an explicit token.
    let token = CancellationToken::new();
    let waiter = {
        let gate = Arc::clone(&gate);
        let token = token.clone();
        tokio::spawn(async move {
            gate.acquire(
                GenerationClass::Generation,
                "review",
                Some(&token),
                /*batch*/ None,
            )
            .await
        })
    };
    wait_for_pending("cancel", 1).await;
    token.cancel();
    let outcome = tokio::time::timeout(DEADLINE, waiter)
        .await
        .expect("a cancelled waiter must not stay parked")
        .expect("waiter task");
    let shown = format!("{outcome:?}");
    assert!(
        matches!(outcome, Err(err) if matches!(err.details(), CodexErrorDetails::TurnAborted)),
        "a cancelled wait reports the abort: {shown}"
    );
    assert_eq!(stats("cancel").pending, 0);
    assert_eq!(stats("cancel").cancelled_waits, 1);

    // The other half of the same rule: dropping the request future, which is how every
    // `or_cancel(cancellation)` caller in `session/turn.rs` abandons a send.
    let abandoned = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move {
            gate.acquire(
                GenerationClass::Generation,
                "sampling",
                None,
                /*batch*/ None,
            )
            .await
        })
    };
    wait_for_pending("cancel", 1).await;
    abandoned.abort();
    wait_for_pending_zero("cancel").await;

    // The queue still works afterwards.
    let next = {
        let gate = Arc::clone(&gate);
        tokio::spawn(async move {
            gate.acquire(
                GenerationClass::Generation,
                "sampling",
                None,
                /*batch*/ None,
            )
            .await
        })
    };
    drop(held);
    let granted = tokio::time::timeout(DEADLINE, next)
        .await
        .expect("a fresh admission after the release must be granted")
        .expect("waiter task");
    let shown = format!("{granted:?}");
    assert!(
        matches!(granted, Ok(GenerationAdmission::Send(Some(_)))),
        "the queued admission should be granted: {shown}"
    );
    assert_eq!(stats("cancel").peak_active, 1);
}

async fn wait_for_pending_zero(name: &str) {
    tokio::time::timeout(DEADLINE, async {
        while stats(name).pending > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("gate {name} still has a queued admission"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_speculative_warmup_is_deferred_not_queued() {
    let gate = gate("warmup");
    // The pair from `docs/SERIAL_SUBAGENT_TRACE.md`: a prewarm parked in front of the first
    // turn would hold startup hostage. It never queues.
    let held = admit(&gate, GenerationClass::Generation, "sampling")
        .await
        .expect("a generation admission is always granted");
    let deferred = gate
        .acquire(
            GenerationClass::Speculative,
            "websocket_warmup",
            None,
            /*batch*/ None,
        )
        .await
        .expect("a speculative admission cannot fail");
    let shown = format!("{deferred:?}");
    assert!(
        matches!(deferred, GenerationAdmission::Deferred),
        "the warmup must be skipped, not parked: {shown}"
    );
    let stat = stats("warmup");
    assert_eq!(stat.pending, 0, "a warmup must not join the queue");
    assert_eq!(stat.deferred, 1, "{stat:?}");
    drop(deferred);

    drop(held);
    let warmed = gate
        .acquire(
            GenerationClass::Speculative,
            "websocket_warmup",
            None,
            /*batch*/ None,
        )
        .await
        .expect("speculative admission");
    let shown = format!("{warmed:?}");
    assert!(
        matches!(warmed, GenerationAdmission::Send(Some(_))),
        "the warmup is admitted once the service is idle: {shown}"
    );
    assert_eq!(stats("warmup").peak_active, 1);
}

/// Every pair listed in `docs/SERIAL_SUBAGENT_TRACE.md` section 4, run against one gate.
///
/// The shape is the real one: the task that issues a request hands the permit to the task
/// that reads the transport (here: a `oneshot` that stands in for the terminal event), so the
/// issuing task is never the holder while it waits for anything. The partner then needs a
/// generation of its own. If any pair deadlocks, the `DEADLINE` fires and says which pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn serial_local_gate_deadlock_pairs_never_self_wait() {
    // (holder purpose, partner purpose, partner class)
    const PAIRS: [(&str, &str, GenerationClass); 5] = [
        // parent sampling vs a blocking Guardian review
        ("sampling", "guardian_review", GenerationClass::Generation),
        // parent sampling vs a delegate turn
        ("sampling", "delegate_turn", GenerationClass::Generation),
        // foreground stream vs background compaction
        (
            "sampling",
            "background_compaction",
            GenerationClass::Generation,
        ),
        // live approval vs shadow reviewer
        (
            "approval_review",
            "shadow_review",
            GenerationClass::Generation,
        ),
        // prewarm while the first turn is generating
        ("sampling", "websocket_warmup", GenerationClass::Speculative),
    ];

    for (holder, partner, partner_class) in PAIRS {
        let name = format!("pair-{partner}");
        let gate = gate(&name);
        let (release_tx, release_rx) = oneshot::channel::<()>();

        // The request path: acquire, then move the permit to the reader task.
        let permit = admit(&gate, GenerationClass::Generation, holder)
            .await
            .expect("a generation admission is always granted");
        let reader = tokio::spawn(async move {
            let _permit = permit; // ownership lives here, exactly like `map_response_events`
            let _ = release_rx.await; // the transport ends here, by any exit
        });

        let partner_task = {
            let gate = Arc::clone(&gate);
            tokio::spawn(async move {
                gate.acquire(partner_class, partner, None, /*batch*/ None)
                    .await
            })
        };
        // The two classes are waited on in a different order, and that order is the assertion. A
        // Generation partner can only answer once the holder's transport has ended, so it is
        // awaited after the release. A Speculative warmup has to answer while the transport is
        // still open - a warmup that queued would be the deadlock this pair is about, and would
        // time out below instead.
        let outcome = match partner_class {
            GenerationClass::Speculative => {
                let outcome = tokio::time::timeout(DEADLINE, partner_task)
                    .await
                    .unwrap_or_else(|_| {
                        panic!(
                            "pair {holder} vs {partner}: a speculative warmup queued behind the \
                             holder's transport instead of answering at once"
                        )
                    })
                    .expect("partner task");
                release_tx
                    .send(())
                    .expect("the reader task should still be waiting");
                outcome
            }
            GenerationClass::Generation => {
                // Prove the partner actually tried to send and was excluded, not skipped.
                wait_for_pending(&name, /*want*/ 1).await;
                assert_eq!(stats(&name).active, 1, "pair {holder} vs {partner}");
                // The first transport finishes; only then may the partner's generation start.
                release_tx
                    .send(())
                    .expect("the reader task should still be waiting");
                tokio::time::timeout(DEADLINE, partner_task)
                    .await
                    .unwrap_or_else(|_| {
                        panic!("deadlock in the pair {holder} vs {partner}: no terminal outcome")
                    })
                    .expect("partner task")
            }
        };
        let shown = format!("{outcome:?}");
        match partner_class {
            GenerationClass::Generation => assert!(
                matches!(outcome, Ok(GenerationAdmission::Send(Some(_)))),
                "pair {holder} vs {partner} never got the permit: {shown}"
            ),
            GenerationClass::Speculative => assert!(
                matches!(outcome, Ok(GenerationAdmission::Deferred)),
                "a speculative warmup met a busy service and must be deferred, not queued or \
                 fatal: {shown}"
            ),
        }
        tokio::time::timeout(DEADLINE, reader)
            .await
            .expect("the reader task must finish once released")
            .expect("reader task");
        // The partner's own permit goes back before the accounting is checked: an open permit
        // here is the partner's generation, not a leak.
        drop(outcome);

        let stat = stats(&name);
        assert_eq!(stat.peak_active, 1, "pair {holder} vs {partner} overlapped");
        assert_eq!(
            stat.pending, 0,
            "pair {holder} vs {partner} leaked a waiter"
        );
        assert_eq!(stat.active, 0, "pair {holder} vs {partner} leaked a permit");
        if partner_class == GenerationClass::Speculative {
            // Nothing of the warmup reached the wire: the holder's generation is the only one
            // this service counted, and the warmup is counted as deferred instead.
            assert_eq!(stat.admitted, 1, "pair {holder} vs {partner}: {stat:?}");
            assert_eq!(stat.deferred, 1, "pair {holder} vs {partner}: {stat:?}");
        }
    }
}

/// Retries re-enter the gate: each attempt is its own admission, released before the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_counts_each_retry_as_a_new_admission() {
    let gate = gate("retry");
    for attempt in 0..3 {
        let permit = admit(&gate, GenerationClass::Generation, "responses_http")
            .await
            .expect("a generation admission is always granted");
        assert_eq!(stats("retry").active, 1, "attempt {attempt}");
        drop(permit);
    }
    let stat = stats("retry");
    assert_eq!(stat.admitted, 3);
    assert_eq!(stat.released, 3);
    assert_eq!(stat.peak_active, 1);
    assert_eq!(stat.active, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_is_shared_across_independent_clients() {
    // Two lookups stand in for two sessions that each built their own `ModelClient`.
    let client_a = gate("shared-client");
    let client_b = gate("shared-client");
    assert!(Arc::ptr_eq(&client_a, &client_b));
    let held = admit(&client_a, GenerationClass::Generation, "sampling")
        .await
        .expect("a generation admission is always granted");
    let partner = {
        let client_b = Arc::clone(&client_b);
        tokio::spawn(async move {
            client_b
                .acquire(
                    GenerationClass::Generation,
                    "delegate_turn",
                    None,
                    /*batch*/ None,
                )
                .await
        })
    };
    wait_for_pending("shared-client", /*want*/ 1).await;
    drop(held);
    let granted = tokio::time::timeout(DEADLINE, partner)
        .await
        .expect("the second client must be admitted once the first releases")
        .expect("waiter task");
    let shown = format!("{granted:?}");
    assert!(
        matches!(granted, Ok(GenerationAdmission::Send(Some(_)))),
        "the queued admission should be granted: {shown}"
    );
    assert_eq!(stats("shared-client").peak_active, 1);
}

/// Gate G11: "we sent an attempt", "the gate admitted it" and "the service started a decode" are
/// three separate counts. A retry that the service never answered stays visible instead of hiding
/// behind a server-side queue, and a speculative warmup is neither an attempt nor a generation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_gate_separates_attempts_from_started_generations() {
    let gate = gate("attempts");
    // Attempt 1: admitted and answered - a generation that really started on the server.
    let permit = admit(&gate, GenerationClass::Generation, "responses_http")
        .await
        .expect("a generation admission is always granted");
    permit.note_generation_started();
    drop(permit);
    // Attempt 2: admitted, but the transport failed before the service sent a first event.
    let permit = admit(&gate, GenerationClass::Generation, "responses_http")
        .await
        .expect("a retry re-enters the gate");
    drop(permit);
    // A speculative warmup with nothing running is granted, but starts no decode, so it must not
    // land in either of the two generation counters.
    let warmup = admit(&gate, GenerationClass::Speculative, "websocket_warmup")
        .await
        .expect("a warmup on an idle service is granted");
    drop(warmup);

    let stat = stats("attempts");
    assert_eq!(stat.attempts, 2, "two generation attempts: {stat:?}");
    assert_eq!(stat.admitted, 3, "both attempts plus the warmup: {stat:?}");
    assert_eq!(
        stat.generations_started, 1,
        "only one attempt was answered by the service: {stat:?}"
    );
    assert!(
        stat.attempts > stat.generations_started,
        "an unanswered attempt must stay visible: {stat:?}"
    );
    assert_eq!(stat.released, 3, "{stat:?}");
    assert_eq!(stat.active, 0, "{stat:?}");
}

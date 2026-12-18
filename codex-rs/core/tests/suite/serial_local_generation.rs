//! Serial-local generation gate (gate G9): one active model generation per physical inference
//! service, in process, for `agents.subagent_execution_mode = "serial_local"`.
//!
//! Every assertion here is a mock request boundary or a gate counter - never model prose, and
//! never a sleep that a test passes *because* it slept. Waiting devices are:
//! - `ResponseMock::wait_for_request` / `requests()` for what reached the wire and how often;
//! - `mount_response_handler` with a counter, to answer attempt N differently from attempt N+1;
//! - `sse_response(..).set_delay(..)`, which keeps a response unstarted at the mock, so the
//!   client's transport is provably open while the gate says what it is doing;
//! - `codex_core::generation_gate_stats()` for the in-process view (pending/active/peak), which
//!   is how "it tried to send and was excluded" is proven without a timed guess.
//!
//! Two `TestCodex` sessions on one mock server stand for two clients of one local server: a
//! child session and a Guardian reviewer each build their own `ModelClient`
//! (`core/src/session/session.rs`), so a gate that was per-client would let both through.

use anyhow::Result;
use codex_config::config_toml::SubagentExecutionMode;
use codex_core::TurnInputRequest;
use codex_core::generation_gate_stats;
use codex_protocol::config_types::CollaborationMode;
use codex_protocol::config_types::ModeKind;
use codex_protocol::config_types::Settings;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::local;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_with_timeout;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

const V1_NAMESPACE: &str = "multi_agent_v1";
const PARENT_PROMPT: &str = "serial parent prompt";
const PARTNER_PROMPT: &str = "serial partner prompt";
const TASK_A: &str = "serial generation task alpha";
const TASK_B: &str = "serial generation task beta";
const PARENT_ANSWER: &str = "parent answered after the batch";

/// How long one mock response stays unstarted, which is how long the client's transport for it
/// stays open. Long enough that the queued partner is provably queued inside this window.
const HELD_OPEN: Duration = Duration::from_secs(/*secs*/ 6);
/// How long the partner may take to reach the wire before native mode fails the overlap test,
/// and how long any bounded wait gets. Strictly shorter than HELD_OPEN.
const TOOL_HOLD: Duration = Duration::from_secs(/*secs*/ 4);
/// How long the slow tool in `serial_local_generation_tool_wait_does_not_hold_permit` runs, and
/// the number the command below actually sleeps: the two are one constant, so the
/// `tool_phase >= TOOL_RUNTIME` assertion is a real lower bound rather than slack. Comfortably
/// longer than a mocked turn takes, so "the partner generated while the holder was still parked on
/// its tool" is a duration the test can rely on rather than guess at. Kept under the harness's 10s
/// per-event wait so the holder's own follow-up turn is still observable after the tool ends.
const TOOL_RUNTIME: Duration = Duration::from_secs(/*secs*/ 6);
const DEADLINE: Duration = Duration::from_secs(/*secs*/ 25);

/// A session in the mode under test. V1 is pinned because the packaged catalog decides the
/// multi-agent version per slug regardless of the feature flag.
fn serial_local() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
            config.agent_max_threads = Some(/*max_threads*/ 1);
        })
}

/// The same session with the mode absent, for the regression half.
fn native() -> TestCodexBuilder {
    test_codex().with_model_info_override("gpt-5.5", |model| {
        model.multi_agent_version = Some(MultiAgentVersion::V1);
    })
}

/// The service label this mock server's origin owns. The gate is keyed by origin alone, so the
/// `/v1` route the provider config adds is part of the endpoint, not part of the service.
fn service_label(server: &MockServer) -> String {
    server.uri().to_ascii_lowercase()
}

/// The gate this mock server owns, by its sanitized service label. Panics if none was opened,
/// which is itself the assertion for "native mode consulted no gate".
fn gate_for(server: &MockServer) -> codex_core::GenerationGateStats {
    let label = service_label(server);
    generation_gate_stats()
        .into_iter()
        .find(|stat| stat.service == label)
        .unwrap_or_else(|| {
            panic!(
                "no generation gate registered for {label}: {:?}",
                generation_gate_stats()
                    .iter()
                    .map(|stat| stat.service.clone())
                    .collect::<Vec<_>>()
            )
        })
}

fn expect_no_gate(server: &MockServer) {
    let label = service_label(server);
    assert!(
        !generation_gate_stats()
            .iter()
            .any(|stat| stat.service == label),
        "native mode must not consult the serial-generation gate at {label}"
    );
}

/// Waits until `want` admissions are queued on this service's gate. This is the proof that a
/// request actually tried to reach the wire and was excluded, not that it had not started yet.
async fn wait_for_pending(server: &MockServer, want: usize) {
    tokio::time::timeout(DEADLINE, async {
        loop {
            let stat = gate_for(server);
            if stat.pending >= want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "gate never reached {want} queued admissions: {:?}",
            gate_for(server)
        )
    });
}

fn body_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    body_json(request).to_string().contains(text)
}

fn answer_events(answer: &str) -> Vec<Value> {
    vec![
        ev_response_created("resp-answer"),
        ev_assistant_message("msg-answer", answer),
        ev_completed("resp-answer"),
    ]
}

fn spawn_call(call_id: &str, task: &str) -> Value {
    ev_function_call_with_namespace(
        call_id,
        V1_NAMESPACE,
        "spawn_agent",
        &json!({ "message": task, "fork_context": false }).to_string(),
    )
}

fn shell_command(cmd: &str) -> Value {
    // `login: false` keeps the shell start-up from reading the user profile; the long yield is
    // what makes the tool phase run inline in the turn instead of backgrounding after a second.
    json!({ "cmd": cmd, "login": false, "yield_time_ms": 30_000 })
}

/// A command that occupies the tool phase without touching the network or the sandbox policy:
/// it just takes a few seconds, which is what the gate must not be held for.
fn slow_shell_command() -> String {
    // No network, no file writes, no approval question: just wall time in the tool phase, and the
    // wall time is `TOOL_RUNTIME` itself rather than a number written down twice.
    // `powershell -Command Start-Sleep` is launchable from cmd, PowerShell and bash alike, so
    // the wait does not depend on which shell the executor picked.
    let secs = TOOL_RUNTIME.as_secs();
    #[cfg(target_os = "windows")]
    {
        format!("powershell -NoProfile -Command \"Start-Sleep -Seconds {secs}\"")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("sleep {secs}")
    }
}

/// Starts a turn in the session's local environment, with a permission profile that never asks,
/// and returns while the turn is still running.
///
/// The harness helpers named `submit_turn_with_*` all wait for `TurnComplete`
/// (`core/tests/common/test_codex.rs`), which cannot express "this turn is still parked in its
/// tool". The fields below are the ones those helpers pass, taken from the same place.
async fn start_turn_in_local_env(test: &TestCodex, prompt: &str) -> Result<()> {
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::Disabled, test.config.cwd.as_path());
    let session_model = test.session_configured.model.clone();
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: prompt.into(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                environments: Some(TurnEnvironmentRequests::new(
                    test.config.cwd.clone(),
                    vec![local(test.config.cwd.clone()).into_request()],
                )),
                approval_policy: Some(AskForApproval::Never),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                collaboration_mode: Some(CollaborationMode {
                    mode: ModeKind::Default,
                    settings: Settings {
                        model: session_model,
                        reasoning_effort: None,
                        developer_instructions: None,
                    },
                }),
                ..Default::default()
            }),
        )
        .await?;
    Ok(())
}

/// Gate G9 requirement 1 and 5: a second session's generation cannot start while the first
/// session's stream is still open, and it does start as soon as that transport completes.
/// Two sessions, so the permit must be process-wide rather than per-`ModelClient`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_partner_waits_for_open_transport() -> Result<()> {
    let server = start_mock_server().await;
    // The parent's response stays unstarted for HELD_OPEN: its transport, and therefore the
    // service's one generation, is provably open the whole time.
    let parent = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARENT_PROMPT),
        sse_response(sse(answer_events("held parent answer"))).set_delay(HELD_OPEN),
    )
    .await;
    let partner = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARTNER_PROMPT),
        sse_response(sse(answer_events("partner answer"))),
    )
    .await;

    let parent_session = serial_local().build(&server).await?;
    // A second, independent session: its own `Session`, its own `ModelClient`, one service.
    let partner_session = serial_local().build(&server).await?;

    parent_session.start_text_turn(PARENT_PROMPT).await?;
    tokio::time::timeout(DEADLINE, async {
        while parent.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .expect("the parent request should reach the mock");
    assert_eq!(
        gate_for(&server).active,
        1,
        "the open stream owns the generation"
    );

    partner_session.start_text_turn(PARTNER_PROMPT).await?;
    wait_for_pending(&server, /*want*/ 1).await;
    // The partner reached the gate and was excluded: nothing of its reached the wire.
    assert_eq!(
        partner.requests().len(),
        0,
        "the partner sent while the parent streamed: {:?}",
        gate_for(&server)
    );
    assert_eq!(parent.requests().len(), 1);
    assert_eq!(gate_for(&server).active, 1, "{:?}", gate_for(&server));
    assert_eq!(gate_for(&server).pending, 1, "{:?}", gate_for(&server));

    // The parent's transport ends; the partner's generation is then admitted.
    wait_for_event(&parent_session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    partner.wait_for_request(/*index*/ 0).await;
    wait_for_event(&partner_session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let stat = gate_for(&server);
    assert_eq!(
        stat.peak_active, 1,
        "two sessions, one generation at a time"
    );
    assert_eq!(stat.active, 0, "{stat:?}");
    assert_eq!(stat.pending, 0, "{stat:?}");
    assert_eq!(stat.admitted, stat.released, "no permit leaked: {stat:?}");
    Ok(())
}

/// Gate G9 requirement 2: across a whole serial batch - parent, two workers, parent follow-up,
/// every attempt - the highest number of generations this process ever had open on the service
/// is one, and every admission was released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_peak_one_across_batch() -> Result<()> {
    let server = start_mock_server().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let observed = mount_response_handler(&server, {
        let attempts = Arc::clone(&attempts);
        move |request: ResponsesRequest| {
            attempts.fetch_add(1, Ordering::SeqCst);
            let body = request.body_json();
            let text = body.to_string();
            let events = if text.contains(PARENT_PROMPT) {
                // The parent turn emits two spawns; later it is resumed with their outputs.
                if text.contains("function_call_output") {
                    answer_events(PARENT_ANSWER)
                } else {
                    vec![
                        ev_response_created("resp-parent"),
                        spawn_call("call-a", TASK_A),
                        spawn_call("call-b", TASK_B),
                        ev_completed("resp-parent"),
                    ]
                }
            } else if text.contains(TASK_A) {
                answer_events("alpha worker answer")
            } else if text.contains(TASK_B) {
                answer_events("beta worker answer")
            } else {
                answer_events("unexpected request")
            };
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_raw(sse(events), "text/event-stream")
        }
    })
    .await;

    let session = serial_local().build(&server).await?;
    session.start_text_turn(PARENT_PROMPT).await?;
    wait_for_event(&session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let stat = gate_for(&server);
    let wire_attempts = observed.requests().len();
    // Which turn each attempt belongs to, by marker only: a wire attempt that skipped the
    // gate has to be identifiable without printing the prompt it carried.
    let markers: Vec<&str> = observed
        .requests()
        .iter()
        .map(|request| {
            let text = request.body_json().to_string();
            if text.contains("function_call_output") {
                "parent-follow-up"
            } else if text.contains(PARENT_PROMPT) {
                "parent"
            } else if text.contains(TASK_A) {
                "worker-a"
            } else if text.contains(TASK_B) {
                "worker-b"
            } else {
                "unmarked"
            }
        })
        .collect();
    assert_eq!(
        wire_attempts, stat.admitted as usize,
        "every wire attempt went through the gate: attempts {markers:?}, {stat:?}"
    );
    assert!(
        wire_attempts >= 4,
        "parent + two workers + parent follow-up is at least 4 generations, saw {wire_attempts}"
    );
    assert_eq!(
        stat.peak_active,
        1,
        "peak concurrent generations observed on {label} was {peak}, expected 1",
        label = stat.service,
        peak = stat.peak_active,
    );
    assert_eq!(stat.active, 0, "{stat:?}");
    assert_eq!(stat.admitted, stat.released, "a permit was never released");
    Ok(())
}

/// Gate G9 requirement 3: a turn that is parked on a tool holds no permit, so another session
/// can generate while it waits.
///
/// The ordering is proven entirely at the mock, and so is the length of the wait: the request
/// that carries the tool output cannot exist before the command exits, so the moment it arrives
/// is a measured lower bound on the tool phase. The partner's request is observed strictly
/// between the holder's tool call and that resumption, which is the overlap claim. Every wait is
/// bounded by `DEADLINE` or by `TOOL_RUNTIME / 2`; nothing here passes because it slept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_tool_wait_does_not_hold_permit() -> Result<()> {
    let server = start_mock_server().await;
    // The turn that runs the slow tool: first request emits the call, the second (the one that
    // carries the tool output) is what may only arrive once the tool finished.
    let holder = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            body_contains(request, PARENT_PROMPT)
                && !body_json(request)
                    .to_string()
                    .contains("function_call_output")
        },
        sse_response(sse(vec![
            ev_response_created("resp-holder"),
            ev_exec_command_call_with_args("call-slow", &shell_command(&slow_shell_command())),
            ev_completed("resp-holder"),
        ])),
    )
    .await;
    let holder_followup = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            body_contains(request, PARENT_PROMPT)
                && body_json(request)
                    .to_string()
                    .contains("function_call_output")
        },
        sse_response(sse(answer_events("holder finished the tool"))),
    )
    .await;
    let partner = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARTNER_PROMPT),
        sse_response(sse(answer_events("partner answer"))),
    )
    .await;

    let holder_session = serial_local().build(&server).await?;
    let partner_session = serial_local().build(&server).await?;

    // A real command needs a real environment and a profile that does not ask; the mocked
    // model never sees either, only the tool phase does. The submission has to be one that does
    // not wait, because the whole point is to observe the turn while it is still parked.
    start_turn_in_local_env(&holder_session, PARENT_PROMPT).await?;
    // `t0` is where the holder's transport - and its permit - began, and every later instant is
    // reported relative to it, so a failure names the order things happened in.
    let t0 = Instant::now();
    tokio::time::timeout(DEADLINE, async {
        while holder.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .expect("the holder request should reach the mock");
    // The permit is already back at this point - the holder's stream ended when its response
    // completed - so what is being tested is that the *tool phase* never re-takes it.
    partner_session.start_text_turn(PARTNER_PROMPT).await?;
    // The command needs at least TOOL_RUNTIME, so a partner request that reaches the mock inside
    // TOOL_RUNTIME / 2 of that transport arriving came while the holder was parked in its tool.
    let submit_at = t0.elapsed();
    let admitted_in_time =
        tokio::time::timeout(TOOL_RUNTIME / 2, partner.wait_for_request(/*index*/ 0))
            .await
            .is_ok();
    let partner_at = t0.elapsed();
    let stat = gate_for(&server);
    let timeline = format!(
        "holder transport at 0, partner turn submitted at {submit_at:?}, partner request at the \
         mock by {partner_at:?}, holder follow-up requests {}, partner requests {}, gate {:?}",
        holder_followup.requests().len(),
        partner.requests().len(),
        stat,
    );

    assert!(
        admitted_in_time,
        "the partner's generation never reached the wire while the holder was parked on its \
         tool: {timeline}"
    );
    // The partner generated while the holder was parked on its tool: the follow-up request
    // that carries the tool output has not been made yet, so the tool phase was still running.
    assert!(
        holder_followup.requests().is_empty(),
        "the holder's follow-up (which carries the tool output) was already on the wire when the \
         partner's generation reached the mock: {timeline}"
    );
    assert_eq!(
        stat.recent
            .iter()
            .filter(|event| event.starts_with("admit:"))
            .count(),
        2,
        "the partner was admitted by the gate while the holder's tool ran: {timeline}"
    );
    assert_eq!(
        stat.pending, 0,
        "nobody queued behind a permit the holder no longer owns: {timeline}"
    );
    assert!(
        stat.active <= 1,
        "one generation at a time, whatever else is happening: {timeline}"
    );
    assert_eq!(
        stat.peak_active, 1,
        "never two generations at once: {timeline}"
    );

    // The tool phase, measured at the mock: this request carries the tool output, so it cannot
    // appear before the command exits. Its arrival time is therefore a lower bound on the wait,
    // taken from the same clock as the partner's admission above.
    let resumed = tokio::time::timeout(DEADLINE, holder_followup.wait_for_request(/*index*/ 0))
        .await
        .is_ok();
    let tool_phase = t0.elapsed();
    assert!(
        resumed,
        "the holder never resumed on the wire after its tool: {timeline}"
    );
    assert!(
        tool_phase >= TOOL_RUNTIME,
        "the holder resumed on the wire {tool_phase:?} after its request reached the mock, \
         shorter than TOOL_RUNTIME, so nothing was really waiting on a tool here and the \
         overlap above would prove nothing: {timeline}"
    );
    // The partner's generation was observed at the mock this long before the holder got its tool
    // output back: the two overlapped instead of one following the other.
    let after_partner = tool_phase - partner_at;
    assert!(
        after_partner >= TOOL_RUNTIME / 2,
        "the holder got its tool output back {after_partner:?} after the partner's request \
         reached the mock, so the partner's generation did not fit inside the tool wait: \
         {timeline}"
    );

    wait_for_event_with_timeout(
        &holder_session.codex,
        |event| matches!(event, EventMsg::TurnComplete(_)),
        DEADLINE,
    )
    .await;
    wait_for_event_with_timeout(
        &partner_session.codex,
        |event| matches!(event, EventMsg::TurnComplete(_)),
        DEADLINE,
    )
    .await;
    assert_eq!(
        holder_followup.requests().len(),
        1,
        "the holder resumed on the wire once its tool finished"
    );
    let stat = gate_for(&server);
    assert_eq!(
        stat.admitted, 3,
        "holder + holder follow-up + partner: {stat:?}"
    );
    assert_eq!(stat.admitted, stat.released, "{stat:?}");
    Ok(())
}

/// Gate G9 requirement 4: a retry re-enters the gate instead of deadlocking, and the retried
/// request is a distinct attempt at both the wire and the gate. The retry budget is one
/// stream-level retry, so the turn re-enters the request loop once (`responses_retry.rs` ->
/// `session/turn.rs`) rather than a socket reconnect hiding inside one admission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_retry_reacquires_permit() -> Result<()> {
    let server = start_mock_server().await;
    let sequence = mount_response_sequence(
        &server,
        vec![
            // Attempt 1: transient upstream failure, the case the retry budget exists for.
            ResponseTemplate::new(504),
            // Attempt 2: answers, so the turn completes on the retried request.
            sse_response(sse(answer_events("answered after a retry"))),
        ],
    )
    .await;

    // Keep the retry decision at the turn loop, where the gate is, rather than inside the
    // transport, where one admission would cover several socket attempts.
    let mut builder = serial_local().with_config(|config| {
        config.model_provider.request_max_retries = Some(/*retries*/ 0);
        config.model_provider.stream_max_retries = Some(/*retries*/ 1);
    });
    let session = builder.build(&server).await?;
    session.start_text_turn(PARENT_PROMPT).await?;
    wait_for_event(&session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    assert_eq!(
        sequence.requests().len(),
        2,
        "the retried request must be a second wire attempt"
    );
    let stat = gate_for(&server);
    assert_eq!(
        stat.admitted, 2,
        "the retry must take a fresh permit, not reuse the first: {stat:?}"
    );
    assert_eq!(stat.released, 2, "{stat:?}");
    assert_eq!(
        stat.recent
            .iter()
            .filter(|event| event.starts_with("admit:"))
            .count(),
        2,
        "both attempts were admitted by the gate: {stat:?}"
    );
    assert_eq!(
        stat.peak_active, 1,
        "the two attempts never overlapped: {stat:?}"
    );
    assert_eq!(stat.pending, 0, "{stat:?}");
    Ok(())
}

/// Gate G9 requirement 6: a cancelled turn drops its stream, which releases the permit through
/// the reader task's dropped-consumer arm, and the next request then succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_cancelled_stream_releases_permit() -> Result<()> {
    let server = start_mock_server().await;
    let cancelled = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARENT_PROMPT),
        sse_response(sse(answer_events("never finished"))).set_delay(HELD_OPEN),
    )
    .await;
    let partner = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARTNER_PROMPT),
        sse_response(sse(answer_events("partner after cancel"))),
    )
    .await;

    let cancelling = serial_local().build(&server).await?;
    let partner_session = serial_local().build(&server).await?;

    cancelling.start_text_turn(PARENT_PROMPT).await?;
    tokio::time::timeout(DEADLINE, async {
        while cancelled.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .expect("the cancelled turn's request should reach the mock");
    partner_session.start_text_turn(PARTNER_PROMPT).await?;
    wait_for_pending(&server, /*want*/ 1).await;
    assert_eq!(gate_for(&server).active, 1, "{:?}", gate_for(&server));

    cancelling.codex.submit(Op::Interrupt).await?;
    wait_for_event(&cancelling.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_))
    })
    .await;

    // The abandoned stream's reader ended, so the queued partner is admitted now.
    partner.wait_for_request(/*index*/ 0).await;
    wait_for_event(&partner_session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let stat = gate_for(&server);
    assert_eq!(stat.active, 0, "a dropped stream must release its permit");
    assert_eq!(stat.pending, 0, "{stat:?}");
    assert_eq!(stat.peak_active, 1, "{stat:?}");
    assert_eq!(stat.admitted, 2, "cancelled attempt + partner attempt");
    assert_eq!(stat.admitted, stat.released);
    Ok(())
}

/// Gate G9 requirement 7: with the mode absent nothing is gated - the partner's request reaches
/// the wire while the first session's stream is still open, and no gate is opened at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_generation_native_mode_does_not_gate() -> Result<()> {
    let server = start_mock_server().await;
    let held = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARENT_PROMPT),
        sse_response(sse(answer_events("held answer"))).set_delay(HELD_OPEN),
    )
    .await;
    let partner = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, PARTNER_PROMPT),
        sse_response(sse(answer_events("partner answer"))),
    )
    .await;

    let held_session = native().build(&server).await?;
    let partner_session = native().build(&server).await?;

    held_session.start_text_turn(PARENT_PROMPT).await?;
    tokio::time::timeout(DEADLINE, async {
        while held.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .expect("the held request should reach the mock");
    partner_session.start_text_turn(PARTNER_PROMPT).await?;

    // Both transports are open at once: the partner's request reached the wire inside
    // TOOL_HOLD, which is strictly shorter than HELD_OPEN, so the held turn was still
    // streaming. That overlap is exactly what serial_local removes and native keeps.
    tokio::time::timeout(TOOL_HOLD, partner.wait_for_request(/*index*/ 0))
        .await
        .expect("native mode must let a second generation start while one is open");

    wait_for_event(&held_session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    wait_for_event(&partner_session.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    expect_no_gate(&server);
    Ok(())
}

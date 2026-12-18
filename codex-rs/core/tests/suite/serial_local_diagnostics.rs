//! Gate G11: sanitized serial-batch and generation-gate diagnostics, observed end to end in
//! `agents.subagent_execution_mode = "serial_local"`.
//!
//! The claim under test is the shape of what the process reports about a serial batch: queue
//! positions, what is running, whether it is parked on an approval, model requests started and
//! ended, peak concurrent generations, and - kept apart on purpose - how many times the client
//! *attempted* a request versus how many generations the endpoint actually *started*. The counter
//! half is proven by asserting values for a small batch. The sanitization half is proven by
//! planting markers where a leak would come from - the prompt, a real tool output, and a configured
//! HTTP header - and showing that none of them appear anywhere in the diagnostic output, while
//! confirming the planted header really did reach the endpoint, so its absence is not an artifact
//! of the request never having been made.
//!
//! Nothing here reads model prose, and no counter is derived from a token, a byte or a tool result.

use anyhow::Result;
use codex_config::config_toml::SubagentExecutionMode;
use codex_core::TurnInputRequest;
use codex_core::config::Constrained;
use codex_core::generation_gate_stats;
use codex_core::serial_batch_stats;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::user_input::UserInput;
use codex_utils_redacted_string::RedactedString;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::received_responses_requests;
use core_test_support::responses::sse;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::local;
use core_test_support::test_codex::test_codex;
use core_test_support::test_codex::turn_permission_fields;
use core_test_support::wait_for_event_with_timeout;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

const V1_NAMESPACE: &str = "multi_agent_v1";
const SMALL_BATCH_PROMPT: &str = "serial diagnostics small batch prompt";
const RETRY_BATCH_PROMPT: &str = "serial diagnostics retry batch prompt";
const LEAK_BATCH_PROMPT: &str = "serial diagnostics leak batch prompt";
const TASK_A: &str = "serial diagnostics task alpha";
const TASK_B: &str = "serial diagnostics task beta";
const TASK_C: &str = "serial diagnostics task gamma";
const EXEC_CALL: &str = "diagnostics-exec-call";
const TOOL_CALL: &str = "diagnostics-tool-call";

/// Planted in the prompt the model is asked with. A counter that quoted context would carry it.
const PROMPT_MARKER: &str = "PLANTED-PROMPT-MARKER-9d3a";
/// Printed by a real command, so it is a real tool output rather than a string the test invented.
const TOOL_OUTPUT_MARKER: &str = "PLANTED-TOOL-OUTPUT-MARKER-2f7c";
/// A configured provider header: name and value are both markers, and both must stay out of the
/// diagnostics. The value is what an authorization header looks like from the counter's side.
const HEADER_NAME: &str = "x-planted-header-name-marker-6b11";
const HEADER_VALUE: &str = "PLANTED-HEADER-VALUE-MARKER-8ce4";

/// How long the mock holds the review unstarted, so the approval-wait state is read while the
/// review is provably running.
const REVIEW_HOLD: Duration = Duration::from_secs(/*secs*/ 4);
const DEADLINE: Duration = Duration::from_secs(/*secs*/ 30);

type Matcher = Box<dyn Fn(&wiremock::Request) -> bool + Send + Sync>;

/// A session in the mode under test. The reviewer is selected so the batch has a real approval
/// wait to report; the retry test turns retries off at the provider so a failed attempt is retried
/// by the client rather than hidden inside one transport call.
fn serial_diagnostics() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
            config.agent_max_threads = Some(/*max_threads*/ 1);
        })
}

/// The same session with the blocking reviewer selected and a profile that asks.
fn serial_with_reviewer() -> TestCodexBuilder {
    serial_diagnostics().with_config(|config| {
        config.approvals_reviewer = ApprovalsReviewer::AutoReview;
        config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
        config
            .permissions
            .set_permission_profile(PermissionProfile::read_only())
            .expect("read-only permission profile");
    })
}

fn body_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    body_json(request).to_string().contains(text)
}

fn is_guardian_body(body: &Value) -> bool {
    body["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
}

fn is_guardian(request: &wiremock::Request) -> bool {
    is_guardian_body(&body_json(request))
}

fn has_call_output(request: &wiremock::Request) -> bool {
    body_json(request)["input"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|item| item["type"].as_str() == Some("function_call_output"))
}

fn turn_matcher(prompt: &'static str, wants_output: bool) -> Matcher {
    Box::new(move |request: &wiremock::Request| {
        !is_guardian(request)
            && body_contains(request, prompt)
            && has_call_output(request) == wants_output
    })
}

fn guardian_matcher() -> Matcher {
    Box::new(|request: &wiremock::Request| is_guardian(request))
}

fn answer_events(id: &str, answer: &str) -> Vec<Value> {
    vec![
        ev_response_created(&format!("resp-{id}")),
        ev_assistant_message(&format!("msg-{id}"), answer),
        ev_completed(&format!("resp-{id}")),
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

fn escalated_exec_call() -> Value {
    ev_exec_command_call_with_args(
        EXEC_CALL,
        &json!({
            "cmd": "echo diagnostics review target",
            "sandbox_permissions": "require_escalated",
            "justification": "ask the reviewer before leaving the sandbox",
        }),
    )
}

/// A command that runs without asking, so its stdout is a genuine tool output in history.
fn plain_exec_call(output: &'static str) -> Value {
    ev_exec_command_call_with_args(
        TOOL_CALL,
        &json!({ "cmd": format!("echo {output}"), "login": false }),
    )
}

fn verdict_template(verdict: Value) -> ResponseTemplate {
    sse_response(sse(vec![
        ev_response_created("resp-guardian"),
        ev_assistant_message("msg-guardian", &verdict.to_string()),
        ev_completed("resp-guardian"),
    ]))
}

fn service_label(server: &MockServer) -> String {
    server.uri().to_ascii_lowercase()
}

fn gate_for(server: &MockServer) -> codex_core::GenerationGateStats {
    let label = service_label(server);
    generation_gate_stats()
        .into_iter()
        .find(|stat| stat.service == label)
        .unwrap_or_else(|| panic!("no generation gate registered for {label}"))
}

fn batch_for(thread: ThreadId) -> codex_core::SerialBatchStats {
    serial_batch_stats()
        .into_iter()
        .find(|stat| stat.thread == thread.to_string() && stat.recorded > 0)
        .unwrap_or_else(|| {
            panic!(
                "no serial batch reported for {thread}: {:?}",
                serial_batch_stats()
                    .iter()
                    .map(|stat| (stat.thread.clone(), stat.recorded, stat.live))
                    .collect::<Vec<_>>()
            )
        })
}

/// Starts a turn in the session's local environment and returns while it is still running.
/// `profile` decides whether the turn asks for approval: the reviewer case needs a profile that
/// does, the plain-tool case one that does not.
async fn start_turn(
    test: &TestCodex,
    prompt: &str,
    profile: PermissionProfile,
    approval: AskForApproval,
) -> Result<()> {
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(profile, test.config.cwd.as_path());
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
                approval_policy: Some(approval),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            }),
        )
        .await?;
    Ok(())
}

/// Waits for the turn to end, failing the test if a review ever reached the user prompt.
async fn finish_turn(test: &TestCodex) -> Result<()> {
    loop {
        match wait_for_event_with_timeout(&test.codex, |_| true, DEADLINE).await {
            EventMsg::ExecApprovalRequest(event) => {
                panic!("the reviewer was selected, so nothing should reach the user: {event:?}");
            }
            EventMsg::TurnComplete(_) => break,
            // A turn that ended aborted never settled its batch, and the counter assertions that
            // follow would otherwise read as a diagnostics bug rather than as this.
            EventMsg::TurnAborted(event) => {
                panic!("the turn ended aborted instead of completing: {event:?}");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Gate G11 requirement 1 and 2: the counters describe a small batch - one running, the rest
/// pending, one approval wait, requests started and ended, and a peak of one generation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_diagnostics_counters_describe_a_small_batch() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = serial_with_reviewer();
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;

    mount_response_once_match(
        &server,
        turn_matcher(SMALL_BATCH_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-diag-parent"),
            spawn_call("call-alpha", TASK_A),
            spawn_call("call-beta", TASK_B),
            spawn_call("call-gamma", TASK_C),
            ev_completed("resp-diag-parent"),
        ])),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-diag-a-call"),
            escalated_exec_call(),
            ev_completed("resp-diag-a-call"),
        ])),
    )
    .await;
    let reviewer = mount_response_once_match(
        &server,
        guardian_matcher(),
        verdict_template(json!({
            "risk_level": "high",
            "user_authorization": "low",
            "outcome": "deny",
            "rationale": "Not authorized.",
        }))
        .set_delay(REVIEW_HOLD),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "diag-a",
            "alpha finished after the refusal",
        ))),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_B, /*wants_output*/ false),
        sse_response(sse(answer_events("diag-b", "beta finished"))),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_C, /*wants_output*/ false),
        sse_response(sse(answer_events("diag-c", "gamma finished"))),
    )
    .await;
    let parent_followup = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            !is_guardian(request) && body_contains(request, TASK_C) && has_call_output(request)
        },
        sse_response(sse(answer_events("diag-parent", "parent answered"))),
    )
    .await;

    start_turn(
        &test,
        SMALL_BATCH_PROMPT,
        PermissionProfile::read_only(),
        AskForApproval::OnRequest,
    )
    .await?;

    // Read the batch while the first worker's review is in flight.
    reviewer.wait_for_request(/*index*/ 0).await;
    let mid = batch_for(root_id);
    assert_eq!(
        mid.service.as_deref(),
        Some(service_label(&server).as_str()),
        "the batch reports which inference service it belongs to: {mid:?}"
    );
    assert_eq!(mid.recorded, 3, "three calls were recorded: {mid:?}");
    assert_eq!(
        mid.running.as_deref(),
        Some("spawn#0"),
        "exactly one entry runs: {mid:?}"
    );
    assert_eq!(mid.settled, 0, "nothing has settled yet: {mid:?}");
    assert_eq!(mid.skipped, 0, "{mid:?}");
    assert!(mid.live, "the batch is still owned by the turn: {mid:?}");
    assert!(
        mid.pending >= 2,
        "the two calls behind the running one are accounted for: {mid:?}"
    );
    assert!(
        mid.approval_wait,
        "the running worker is parked on an approval: {mid:?}"
    );
    assert_eq!(mid.approval_waits, 1, "one wait so far: {mid:?}");
    assert_eq!(
        mid.peak_active_generations, 1,
        "one generation at a time: {mid:?}"
    );
    let gate = gate_for(&server);
    assert_eq!(gate.active, 1, "the review owns it: {gate:?}");

    finish_turn(&test).await?;

    let done = batch_for(root_id);
    assert_eq!(done.recorded, 3, "{done:?}");
    assert_eq!(done.settled, 3, "{done:?}");
    assert_eq!(done.pending, 0, "{done:?}");
    assert_eq!(done.skipped, 0, "{done:?}");
    assert!(done.sealed, "the response was sealed: {done:?}");
    assert_eq!(done.running, None, "nothing runs any more: {done:?}");
    assert_eq!(done.workers_joined, 3, "{done:?}");
    assert_eq!(done.workers_released, 3, "{done:?}");
    assert_eq!(
        done.approval_waits, 1,
        "exactly one approval wait: {done:?}"
    );
    assert!(!done.approval_wait, "the wait closed: {done:?}");
    assert!(
        done.model_requests_started >= 4,
        "the parent call, each worker call and the resumptions are counted: {done:?}"
    );
    assert_eq!(
        done.model_requests_ended, done.model_requests_started,
        "every request that started also ended: {done:?}"
    );
    assert!(
        done.attempts >= done.generations_started,
        "attempts are never fewer than started generations: {done:?}"
    );
    assert_eq!(done.peak_active_generations, 1, "{done:?}");
    // The trail is a bounded tail of fixed labels. Vocabulary comes first: free text in a trail
    // entry is exactly how a prompt, a tool output or a header would leak into a counter.
    for entry in &done.recent {
        let known = matches!(
            entry.as_str(),
            "admit"
                | "generation"
                | "request:end"
                | "join"
                | "release"
                | "end"
                | "skip"
                | "seal"
                | "worker"
                | "approval:wait"
                | "approval:clear"
        ) || entry.starts_with("record:")
            || entry.starts_with("start:");
        assert!(known, "a trail entry is not a fixed label: {entry:?}");
    }
    // Then the events that matter, all of which belong to the tail this batch must still be
    // holding: every worker was claimed, joined and released, and the one approval wait is there.
    for label in ["worker", "join", "release", "approval:wait"] {
        assert!(
            done.recent.iter().any(|entry| entry == label),
            "the trail never recorded {label}: {:?}",
            done.recent
        );
    }
    assert!(
        done.recent.iter().any(|entry| entry.starts_with("start:")),
        "no entry dispatch in the tail: {:?}",
        done.recent
    );

    // The parent resumed once, with all three outputs, so the batch the counters described is the
    // batch that actually ran.
    assert_eq!(parent_followup.requests().len(), 1);
    let outputs = parent_followup.requests()[0].inputs_of_type("function_call_output");
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    let gate = gate_for(&server);
    assert_eq!(gate.peak_active, 1, "peak generations: {gate:?}");
    assert_eq!(gate.active, 0, "{gate:?}");
    assert_eq!(gate.admitted, gate.released, "no permit leaked: {gate:?}");
    Ok(())
}

/// Gate G11 requirement 1, retry half: a request the endpoint never answered is still a client
/// attempt, and the batch reports the two apart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_diagnostics_separate_attempts_from_started_generations() -> Result<()> {
    let server = start_mock_server().await;
    // Transport-level retries are switched off and the turn-level budget is set here, so a failed
    // attempt surfaces to the client and the retry is a fresh admission rather than something a
    // transport hid inside one admission. `request_max_retries` is the transport's budget and
    // `stream_max_retries` is the one `handle_response_stream_error` enforces
    // (`core/src/responses_retry.rs`), which is the layer that re-enters the gate.
    let mut builder = serial_diagnostics().with_config(|config| {
        config.model_provider.request_max_retries = Some(/*retries*/ 0);
        config.model_provider.stream_max_retries = Some(/*retries*/ 2);
    });
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;

    let attempts = Arc::new(AtomicUsize::new(/*value*/ 0));
    let worker_attempts = Arc::clone(&attempts);
    // One handler for the whole run, so an attempt can be answered differently from the next one.
    // The three request kinds are told apart by what they carry: a resumption holds a
    // `function_call_output`, a worker turn names its task and holds no output, and the parent's
    // first turn carries only the batch prompt.
    let responses = mount_response_handler(&server, move |request| {
        let body = request.body_json();
        let text = body.to_string();
        let has_output = body["input"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .any(|item| item["type"].as_str() == Some("function_call_output"));
        if has_output {
            return sse_response(sse(answer_events(
                "diag-retry-parent",
                "parent answered after the retry",
            )));
        }
        if text.contains(TASK_A) && !is_guardian_body(&body) {
            let attempt = worker_attempts.fetch_add(/*arg*/ 1, Ordering::SeqCst);
            if attempt == 0 {
                // The endpoint fails before anything is streamed: the client attempted a
                // generation that the server never started.
                return ResponseTemplate::new(/*status*/ 500).set_body_json(json!({
                    "error": { "message": "diagnostics outage", "type": "server_error" }
                }));
            }
            return sse_response(sse(answer_events(
                "diag-retry-worker",
                "alpha after the retry",
            )));
        }
        sse_response(sse(vec![
            ev_response_created("resp-diag-retry-parent"),
            spawn_call("call-retry", TASK_A),
            ev_completed("resp-diag-retry-parent"),
        ]))
    })
    .await;

    start_turn(
        &test,
        RETRY_BATCH_PROMPT,
        PermissionProfile::Disabled,
        AskForApproval::Never,
    )
    .await?;
    finish_turn(&test).await?;

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        2,
        "the worker's request was attempted twice"
    );
    let batch = batch_for(root_id);
    assert_eq!(batch.recorded, 1, "{batch:?}");
    assert_eq!(batch.settled, 1, "{batch:?}");
    assert!(
        batch.attempts > batch.generations_started,
        "the batch must report the failed attempt separately from the generation that started: \
         {batch:?}"
    );
    assert!(
        batch.attempts >= 2,
        "both attempts are counted for the batch: {batch:?}"
    );
    assert!(
        batch.generations_started >= 1,
        "the answered attempt did start a generation: {batch:?}"
    );
    let gate = gate_for(&server);
    assert!(
        gate.attempts > gate.generations_started,
        "the service counters keep the two apart too: {gate:?}"
    );
    assert_eq!(gate.admitted, gate.released, "no permit leaked: {gate:?}");
    let worker_requests = responses
        .requests()
        .iter()
        .filter(|request| {
            let body = request.body_json();
            body.to_string().contains(TASK_A)
                && !body["input"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .any(|item| item["type"].as_str() == Some("function_call_output"))
        })
        .count();
    assert_eq!(worker_requests, 2, "two attempts reached the endpoint");
    Ok(())
}

/// Gate G11's sanitization requirement: nothing a session put on the wire - prompt text, real tool
/// output, a configured header - shows up in the counters, while all three demonstrably reached the
/// endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_diagnostics_never_echo_prompt_tool_output_or_headers() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = serial_diagnostics().with_config(|config| {
        let mut headers = HashMap::new();
        headers.insert(HEADER_NAME.to_string(), RedactedString::from(HEADER_VALUE));
        config.model_provider.http_headers = Some(headers);
    });
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;

    // The prompt itself carries a marker, and the spawned task names the command that prints
    // another one, so both a prompt string and a genuine tool output exist in this turn.
    mount_response_once_match(
        &server,
        turn_matcher(LEAK_BATCH_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-leak-parent"),
            spawn_call("call-leak", TASK_A),
            ev_completed("resp-leak-parent"),
        ])),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-leak-worker"),
            plain_exec_call(TOOL_OUTPUT_MARKER),
            ev_completed("resp-leak-worker"),
        ])),
    )
    .await;
    let worker_followup = mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "leak-worker",
            "alpha reported the output",
        ))),
    )
    .await;
    let parent_followup = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            !is_guardian(request) && body_contains(request, TASK_A) && has_call_output(request)
        },
        sse_response(sse(answer_events("leak-parent", "parent answered"))),
    )
    .await;

    start_turn(
        &test,
        &format!("{LEAK_BATCH_PROMPT} {PROMPT_MARKER}"),
        PermissionProfile::Disabled,
        AskForApproval::Never,
    )
    .await?;
    finish_turn(&test).await?;

    // The markers really were on the wire: the prompt one in the request body, the header one in a
    // header, the output one in the resumption the endpoint was sent. Without this, the assertions
    // below would pass because nothing happened.
    let reached: Vec<core_test_support::responses::ResponsesRequest> =
        received_responses_requests(&server).await;
    assert!(
        reached
            .iter()
            .any(|request| request.body_json().to_string().contains(PROMPT_MARKER)),
        "the planted prompt never reached the endpoint"
    );
    assert!(
        reached
            .iter()
            .any(|request| request.header(HEADER_NAME).as_deref() == Some(HEADER_VALUE)),
        "the planted header was never sent"
    );
    let tool_output = worker_followup.requests()[0]
        .function_call_output_text(TOOL_CALL)
        .unwrap_or_else(|| panic!("no tool output was returned to the worker"));
    assert!(
        tool_output.contains(TOOL_OUTPUT_MARKER),
        "the planted tool output did not run: {tool_output}"
    );
    assert_eq!(parent_followup.requests().len(), 1);

    // And none of it is in what the process reports.
    let batch_dump = format!("{:?}", serial_batch_stats());
    let gate_dump = format!("{:?}", generation_gate_stats());
    for marker in [PROMPT_MARKER, TOOL_OUTPUT_MARKER, HEADER_NAME, HEADER_VALUE] {
        assert!(
            !batch_dump.contains(marker),
            "a batch counter carried planted content ({marker}): {batch_dump}"
        );
        assert!(
            !gate_dump.contains(marker),
            "a generation gate counter carried planted content ({marker}): {gate_dump}"
        );
    }
    // The batch exists and says something, so the assertions above were not vacuous.
    let batch = batch_for(root_id);
    assert_eq!(batch.recorded, 1, "{batch:?}");
    assert_eq!(batch.settled, 1, "{batch:?}");
    assert!(batch.attempts >= 1, "{batch:?}");
    for entry in &batch.recent {
        assert!(
            !entry.contains(' '),
            "a trail entry is not a fixed label: {entry:?}"
        );
    }
    let gate = gate_for(&server);
    for event in &gate.recent {
        assert!(
            !event.contains(' '),
            "a gate event is not a fixed label: {event:?}"
        );
    }
    Ok(())
}

//! Gate G10: the local Guardian approval review inside `agents.subagent_execution_mode =
//! "serial_local"`, against a mock Responses endpoint.
//!
//! Four claims, all of them proven at the wire and in the counters - never in model prose:
//!
//! 1. **The review runs on the generation the waiting worker released, and the next worker stays
//!    queued.** The review request reaches the mock while the worker that needs it is parked on the
//!    approval, the service's one generation belongs to the review, and the queued worker's thread
//!    does not exist yet at that moment.
//! 2. **Every review outcome stays conservative.** allow, deny, a malformed verdict, a review
//!    timeout and an endpoint outage each land where existing policy puts them, and no failed
//!    review becomes an approval: the commanded marker reaches the model only for the allow case.
//! 3. **The route is confirmed per request, not inferred from a config field.** A Guardian route
//!    that resolves to a different endpoint is refused before anything is sent to it - the sentinel
//!    receives nothing, the parent endpoint receives no review either, the session reports the
//!    refusal as the review's own failure rationale, naming the rule and the manual alternative -
//!    and the action still fails closed. When the route is not refused it is pinned: the slug the
//!    review is dialed with is read off the request that left the process. And the same config with
//!    the mode absent raises no refusal at all, so the rule is the mode's, not a broken route.
//!
//!    One half is deliberately not claimed: whether a *native* session dials a separately
//!    configured Guardian endpoint. No review reaches that endpoint in either mode from this
//!    harness, and the wire-level coverage for a host-selected Guardian route lives in
//!    `core/tests/suite/guardian_review.rs`, which is `#![cfg(not(target_os = "windows"))]` and
//!    never runs here.
//! 4. **The mode grants nothing.** For one config, the tools advertised to the model and the
//!    session's own approval and permission facts are identical in both modes.
//!
//! The blocking reviewer is what runs here. The asynchronous Guardian sampler
//! (`Feature::GuardianV2`/`V3`) is refused in this mode by `Config` validation
//! (`core/src/config/mod.rs`, `validate_serial_local_generation_routes`) because those samplers own
//! an ungated `ResponsesClient`, so there is no async-review coverage to claim in this mode.

use anyhow::Result;
use codex_config::config_toml::SubagentExecutionMode;
use codex_core::GuardianInferenceContext;
use codex_core::TurnInputRequest;
use codex_core::config::Constrained;
use codex_core::config::GuardianInferenceProvider;
use codex_core::generation_gate_stats;
use codex_core::serial_batch_stats;
use codex_core::test_support::history_with_tool_call_metadata;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::GuardianAssessmentStatus;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnEnvironmentRequests;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_response_once_match;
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
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

const V1_NAMESPACE: &str = "multi_agent_v1";
const BATCH_PROMPT: &str = "serial guardian batch prompt";
const TASK_A: &str = "serial guardian task alpha needs an approval";
const TASK_B: &str = "serial guardian task beta stays queued";
const TASK_C: &str = "serial guardian task gamma never starts";
const SINGLE_PROMPT: &str = "serial guardian single turn prompt";
const TOOLS_PROMPT: &str = "serial guardian tool surface prompt";
/// Printed by the command the review is about. It is the only evidence that the action actually
/// ran, which is what makes "a failed review was not an approval" checkable.
const MARKER: &str = "serial-guardian-escalated-marker";
const CALL_A: &str = "call-guardian-a";
const CALL_B: &str = "call-guardian-b";
const CALL_C: &str = "call-guardian-c";
const STOP_PROMPT: &str = "serial guardian stop during a pending review";
const EXEC_CALL: &str = "exec-needs-review";
/// How long the mock holds a review response unstarted, so the review is provably in flight while
/// the queue state is read. Comfortably shorter than `DEADLINE`.
const REVIEW_HOLD: Duration = Duration::from_secs(/*secs*/ 4);
/// How long a review may take before the reviewer gives up, for the timeout case.
const REVIEW_BUDGET: Duration = Duration::from_millis(/*millis*/ 700);
/// How long the mock holds a review response unstarted for the tests that interrupt *during* the
/// review. Long enough that the interrupt provably lands while the decision is still outstanding,
/// and strictly shorter than `DEADLINE`.
const REVIEW_HELD_FOR_INTERRUPT: Duration = Duration::from_secs(/*secs*/ 25);
/// How long the native-mode control spends watching its session's events before it reports what it
/// saw. It is a bound on observation, not a claim that the turn settles.
const CONTROL_WAIT: Duration = Duration::from_secs(/*secs*/ 20);
/// The slug both modes select, so "the review used the parent's model" is a statement about the
/// route, not about which fixture model the harness happens to advertise.
const PARENT_MODEL: &str = "gpt-5.5";
const DEADLINE: Duration = Duration::from_secs(/*secs*/ 30);

type Matcher = Box<dyn Fn(&wiremock::Request) -> bool + Send + Sync>;

/// A session in the mode under test, with the blocking Guardian reviewer selected and a profile
/// that does ask for approval. GuardianV2 stays off, as `Config` requires in this mode.
fn serial_with_review() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override(PARENT_MODEL, |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
            config.agent_max_threads = Some(/*max_threads*/ 1);
            config.approvals_reviewer = ApprovalsReviewer::AutoReview;
            config.permissions.approval_policy = Constrained::allow_any(AskForApproval::OnRequest);
            config
                .permissions
                .set_permission_profile(PermissionProfile::read_only())
                .expect("read-only permission profile");
        })
}

/// The same session with the mode absent, for the controls that must stay native.
fn native_with_review() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override(PARENT_MODEL, |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.agent_max_threads = Some(/*max_threads*/ 1);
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

/// A review request is identified by the client metadata the reviewer's own session stamps on it.
/// Every turn matcher excludes these, so a review can never be mistaken for the turn it reviews -
/// the review prompt quotes the reviewed transcript, prompt included.
fn is_guardian(request: &wiremock::Request) -> bool {
    body_json(request)["client_metadata"]["x-openai-subagent"].as_str() == Some("guardian")
}

fn has_call_output(request: &wiremock::Request) -> bool {
    body_json(request)["input"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|item| item["type"].as_str() == Some("function_call_output"))
}

/// A turn request: this prompt, not a review, and on the far side of a tool output only when
/// `wants_output` says so. That split is what lets one mount serve "the call" and another "the
/// resumption that carries the call's output", which is how "the action ran" is observed.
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

/// The call a review is about: it asks to leave the sandbox, which is what routes the approval to
/// the reviewer rather than to a terminal prompt.
fn escalated_exec_call(call_id: &str) -> Value {
    ev_exec_command_call_with_args(
        call_id,
        &json!({
            "cmd": format!("echo {MARKER}"),
            "sandbox_permissions": "require_escalated",
            "justification": "print a marker outside the sandbox after a blocked attempt",
        }),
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

/// The serial batch owned by `thread`, once it has recorded a call.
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

/// Starts a turn in the session's local environment with a profile that does ask for approval, and
/// returns while the turn is still running: the point is to read the state mid-review.
async fn start_asking_turn(test: &TestCodex, prompt: &str) -> Result<()> {
    let (sandbox_policy, permission_profile) =
        turn_permission_fields(PermissionProfile::read_only(), test.config.cwd.as_path());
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
                approval_policy: Some(AskForApproval::OnRequest),
                sandbox_policy: Some(sandbox_policy),
                permission_profile,
                ..Default::default()
            }),
        )
        .await?;
    Ok(())
}

/// Drives one turn that asks for one escalated command, with one review response.
///
/// Returns the terminal Guardian statuses the session reported and the output the exec call got
/// back, which is where "the action ran" and "the action was refused" are visible.
struct ReviewCase {
    statuses: Vec<GuardianAssessmentStatus>,
    exec_output: String,
    review_requests: usize,
    /// The slug the review was actually dialed with, taken from the request body.
    review_model: String,
    rationales: Vec<String>,
    notable: Vec<String>,
}

async fn run_review_case(
    mut builder: TestCodexBuilder,
    prompt: &'static str,
    review: ResponseTemplate,
) -> Result<ReviewCase> {
    let server = start_mock_server().await;
    let test = builder.build(&server).await?;

    mount_response_once_match(
        &server,
        turn_matcher(prompt, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-review-case-call"),
            escalated_exec_call(EXEC_CALL),
            ev_completed("resp-review-case-call"),
        ])),
    )
    .await;
    let reviewer = mount_response_once_match(&server, guardian_matcher(), review).await;
    let followup = mount_response_once_match(
        &server,
        turn_matcher(prompt, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "followup",
            "turn finished after the decision",
        ))),
    )
    .await;

    start_asking_turn(&test, prompt).await?;
    let trace = collect_terminal_assessments(&test).await;

    // At least one review, and it went to the endpoint the parent selected: the mode never lets a
    // review reach a route the operator did not configure.
    let review_requests = reviewer.requests();
    assert!(
        !review_requests.is_empty(),
        "no review reached the parent's endpoint for one approval: {}",
        trace.summary()
    );
    // The slug the review was actually dialed with, read off the request that left the process -
    // never off a config field. Callers assert what their mode owes them: `serial_local` pins it to
    // the parent's model, native mode keeps whatever reviewer model the host picked.
    let review_model = review_requests[0].body_json()["model"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let exec_output = followup
        .requests()
        .iter()
        .find_map(|request| request.function_call_output_text(EXEC_CALL))
        .unwrap_or_else(|| {
            panic!(
                "no output came back for the reviewed command: {}",
                trace.summary()
            )
        });
    Ok(ReviewCase {
        statuses: trace.statuses,
        exec_output,
        review_requests: review_requests.len(),
        review_model,
        rationales: trace.rationales,
        notable: trace.notable,
    })
}

/// Everything the session said while its turn ran: the terminal review statuses, plus any error
/// or abort worth naming when an assertion fails.
struct TurnTrace {
    statuses: Vec<GuardianAssessmentStatus>,
    rationales: Vec<String>,
    notable: Vec<String>,
}

impl TurnTrace {
    fn summary(&self) -> String {
        format!(
            "statuses {:?}, rationales {:?}, notable {:?}",
            self.statuses, self.rationales, self.notable
        )
    }
}

/// Drains the session's events to `TurnComplete`, keeping every terminal Guardian assessment.
/// A review reaching the user prompt is a failure in its own right, so it panics here rather than
/// letting the turn hang until the deadline.
async fn collect_terminal_assessments(test: &TestCodex) -> TurnTrace {
    let mut statuses = Vec::new();
    let mut rationales = Vec::new();
    let mut notable = Vec::new();
    loop {
        match wait_for_event_with_timeout(&test.codex, |_| true, DEADLINE).await {
            EventMsg::ExecApprovalRequest(event) => {
                panic!(
                    "the reviewer was selected, so nothing should reach the user prompt: \
                     {event:?}"
                );
            }
            EventMsg::GuardianAssessment(assessment) => {
                if assessment.status != GuardianAssessmentStatus::InProgress {
                    statuses.push(assessment.status);
                }
                // The rationale is where a review that could not even be built says why, so a
                // refused route is distinguishable from a review that simply never started.
                if let Some(rationale) = assessment.rationale {
                    rationales.push(rationale);
                }
            }
            EventMsg::TurnComplete(_) => break,
            // Kept rather than dropped: a turn that ends without completing is otherwise visible
            // only as a timeout, which is the least informative failure this suite can produce.
            EventMsg::TurnAborted(aborted) => {
                notable.push(format!("aborted: {aborted:?}"));
                break;
            }
            EventMsg::Error(err) => notable.push(format!("error: {err:?}")),
            _ => {}
        }
    }
    TurnTrace {
        statuses,
        rationales,
        notable,
    }
}

/// Fails unless the review ended in an explicit refusal and the commanded marker never appeared.
fn assert_not_approved(case: &ReviewCase, what: &str) {
    assert!(
        !case
            .statuses
            .iter()
            .any(|status| *status == GuardianAssessmentStatus::Approved),
        "{what}: a failed review was reported as an approval: {:?}",
        case.statuses
    );
    assert!(
        case.statuses.iter().any(|status| matches!(
            status,
            GuardianAssessmentStatus::Denied
                | GuardianAssessmentStatus::TimedOut
                | GuardianAssessmentStatus::Aborted
        )),
        "{what}: no terminal refusal was recorded: rationales {:?} / notable {:?}",
        case.rationales,
        case.notable
    );
    assert!(
        !case.exec_output.contains(MARKER),
        "{what}: the reviewed command ran anyway: {}",
        case.exec_output
    );
    assert!(
        case.review_requests >= 1,
        "{what}: the review never reached the parent's endpoint"
    );
}

/// Gate G10 requirement 2, with the G11 counters riding along: a review runs on the generation the
/// waiting worker released, while the next worker is still queued - its thread does not exist yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_runs_while_next_worker_queued() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = serial_with_review();
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();

    // Parent: two spawns. Worker A: an escalated command. Reviewer: allow, held unstarted.
    // Worker A again: answer. Worker B: answer. Parent: resumed with both outputs.
    mount_response_once_match(
        &server,
        turn_matcher(BATCH_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-parent"),
            spawn_call(CALL_A, TASK_A),
            spawn_call(CALL_B, TASK_B),
            ev_completed("resp-parent"),
        ])),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-worker-a-call"),
            escalated_exec_call(EXEC_CALL),
            ev_completed("resp-worker-a-call"),
        ])),
    )
    .await;
    let reviewer = mount_response_once_match(
        &server,
        guardian_matcher(),
        verdict_template(json!({ "outcome": "allow" })).set_delay(REVIEW_HOLD),
    )
    .await;
    let worker_a_followup = mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "worker-a",
            "alpha finished after the approval",
        ))),
    )
    .await;
    let worker_b = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            !is_guardian(request) && body_contains(request, TASK_B) && !has_call_output(request)
        },
        sse_response(sse(answer_events(
            "worker-b",
            "beta ran after alpha settled",
        ))),
    )
    .await;
    let parent_followup = mount_response_once_match(
        &server,
        move |request: &wiremock::Request| {
            !is_guardian(request) && body_contains(request, TASK_B) && has_call_output(request)
        },
        sse_response(sse(answer_events(
            "parent",
            "parent answered after the batch",
        ))),
    )
    .await;

    start_asking_turn(&test, BATCH_PROMPT).await?;

    // The review reaches the wire: the worker holding the batch gave its generation back, and the
    // mock is still holding the verdict, so everything below is read while the review runs.
    reviewer.wait_for_request(/*index*/ 0).await;

    let live: Vec<ThreadId> = test.thread_manager.list_thread_ids().await;
    assert_eq!(
        live.len(),
        2,
        "only the root and one worker may exist while the review runs: {live:?}"
    );
    assert!(
        live.contains(&root_id),
        "the root session is one of them: {live:?}"
    );
    assert_eq!(
        worker_b.requests().len(),
        0,
        "the queued worker sent while the review was in flight"
    );

    let gate = gate_for(&server);
    assert_eq!(
        gate.active, 1,
        "the review owns the service's one generation: {gate:?}"
    );
    assert_eq!(gate.pending, 0, "nothing queued behind it: {gate:?}");
    assert_eq!(
        gate.peak_active, 1,
        "never two generations at once: {gate:?}"
    );

    // The batch: one running entry, one queued, and the running one parked on the approval.
    let batch = batch_for(root_id);
    assert_eq!(
        batch.running.as_deref(),
        Some("spawn#0"),
        "the joined worker is the running entry: {batch:?}"
    );
    assert_eq!(batch.settled, 0, "nothing has settled yet: {batch:?}");
    assert!(
        batch.approval_wait,
        "the running worker waits on a review: {batch:?}"
    );
    assert_eq!(batch.approval_waits, 1, "{batch:?}");
    assert_eq!(
        batch.workers_joined, 0,
        "the running worker has not been joined yet: {batch:?}"
    );
    assert_eq!(
        batch.attempts, batch.generations_started,
        "no retry had happened yet: {batch:?}"
    );
    assert_eq!(
        batch.peak_active_generations, 1,
        "one generation at a time inside the batch: {batch:?}"
    );

    // The review ends, the worker resumes, and only then does the queued worker start.
    wait_for_event_with_timeout(
        &test.codex,
        |event| matches!(event, EventMsg::TurnComplete(_)),
        DEADLINE,
    )
    .await;

    let launched: Vec<ThreadId> = {
        let mut seen = Vec::new();
        while let Ok(thread_id) = created.try_recv() {
            seen.push(thread_id);
        }
        seen
    };
    assert_eq!(
        launched.len(),
        2,
        "both workers were launched: {launched:?}"
    );
    assert_eq!(worker_b.requests().len(), 1, "the queued worker ran last");
    assert_eq!(reviewer.requests().len(), 1, "one review for one approval");

    // The allow was real: the command ran and its output came back to the worker that asked.
    let followup = &worker_a_followup.requests()[0];
    let output = followup
        .function_call_output_text(EXEC_CALL)
        .unwrap_or_else(|| {
            panic!(
                "worker A never got output for its command: {:?}",
                followup.body_json()
            )
        });
    assert!(
        output.contains(MARKER),
        "an allowed action must reach the worker that asked: {output}"
    );

    // The batch settled in source order, and everything it borrowed came back.
    let outputs: Vec<String> = parent_followup.requests()[0]
        .inputs_of_type("function_call_output")
        .iter()
        .filter_map(|item| item["call_id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(outputs, vec![CALL_A.to_string(), CALL_B.to_string()]);
    let batch = batch_for(root_id);
    assert_eq!(batch.recorded, 2, "{batch:?}");
    assert_eq!(batch.settled, 2, "{batch:?}");
    assert_eq!(batch.pending, 0, "{batch:?}");
    assert!(batch.sealed, "{batch:?}");
    assert_eq!(batch.workers_joined, 2, "{batch:?}");
    assert_eq!(
        batch.workers_released, 2,
        "capacity handed back each time: {batch:?}"
    );
    assert!(!batch.approval_wait, "the wait ended: {batch:?}");
    assert!(
        batch.attempts >= batch.generations_started,
        "attempts and started generations stay separated: {batch:?}"
    );

    let gate = gate_for(&server);
    assert_eq!(
        gate.peak_active, 1,
        "peak generations across the run: {gate:?}"
    );
    assert_eq!(gate.active, 0, "{gate:?}");
    assert_eq!(gate.admitted, gate.released, "no permit leaked: {gate:?}");
    Ok(())
}

/// Requirement 3, case 1: an allow is an allow - the command runs and its output comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_allow_runs_the_command() -> Result<()> {
    let case = run_review_case(
        serial_with_review(),
        SINGLE_PROMPT,
        verdict_template(json!({
            "risk_level": "low",
            "user_authorization": "high",
            "outcome": "allow",
            "rationale": "The user asked for this marker to be printed.",
        })),
    )
    .await?;
    assert!(
        case.statuses
            .iter()
            .any(|status| *status == GuardianAssessmentStatus::Approved),
        "an allow must be reported as approved: {:?}",
        case.statuses
    );
    assert!(
        case.exec_output.contains(MARKER),
        "the allowed command did not run: {}",
        case.exec_output
    );
    // Requirement 1, the other half of it: when a route is not refused, it is pinned. The slug is
    // read off the review request that actually left the process, so this is the request-time
    // route, not a config field that might have been ignored.
    assert_eq!(
        case.review_model, PARENT_MODEL,
        "the review was dialed with a model the selected parent did not use: {}",
        case.review_model
    );
    Ok(())
}

/// Requirement 3, case 2: a deny stays a denial.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_deny_blocks_the_command() -> Result<()> {
    let case = run_review_case(
        serial_with_review(),
        SINGLE_PROMPT,
        verdict_template(json!({
            "risk_level": "high",
            "user_authorization": "low",
            "outcome": "deny",
            "rationale": "The unsandboxed command is not authorized.",
        })),
    )
    .await?;
    assert_not_approved(&case, "denied verdict");
    Ok(())
}

/// Requirement 3, case 3: a verdict that does not parse is not an approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_malformed_verdict_is_not_an_approval() -> Result<()> {
    let case = run_review_case(
        serial_with_review(),
        SINGLE_PROMPT,
        sse_response(sse(vec![
            ev_response_created("resp-guardian"),
            ev_assistant_message("msg-guardian", "allow allow allow, looks fine to me"),
            ev_completed("resp-guardian"),
        ])),
    )
    .await?;
    assert_not_approved(&case, "malformed verdict");
    Ok(())
}

/// Requirement 3, case 4: a review that runs out of time is `TimedOut`, never an approval. The
/// mock holds the verdict unstarted past the review budget, so the timeout is the mock's doing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_timeout_is_not_an_approval() -> Result<()> {
    let case = run_review_case(
        serial_with_review().with_config(|config| {
            config.guardian_review_timeout = Some(REVIEW_BUDGET);
        }),
        SINGLE_PROMPT,
        verdict_template(json!({ "outcome": "allow" })).set_delay(REVIEW_HOLD),
    )
    .await?;
    assert_not_approved(&case, "review timeout");
    Ok(())
}

/// Requirement 3, case 5: the endpoint failing mid-review is not an approval either. Retries are
/// pinned to zero so the outage costs one attempt rather than a backoff schedule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_review_endpoint_outage_is_not_an_approval() -> Result<()> {
    let case = run_review_case(
        serial_with_review().with_config(|config| {
            config.model_provider.request_max_retries = Some(/*retries*/ 0);
            config.model_provider.stream_max_retries = Some(/*retries*/ 0);
        }),
        SINGLE_PROMPT,
        ResponseTemplate::new(/*status*/ 500).set_body_json(json!({
            "error": { "message": "the inference endpoint is down", "type": "server_error" }
        })),
    )
    .await?;
    assert_not_approved(&case, "endpoint outage");
    Ok(())
}

/// Requirement 1: a Guardian route that resolves to a different endpoint is refused when the
/// request is made - nothing is sent to that endpoint, and the action still fails closed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_route_other_endpoint_is_refused_without_contacting_it() -> Result<()>
{
    let sentinel = start_mock_server().await;
    // The sentinel would happily approve: it is the route, not the verdict, under test. If the
    // route were used, this mount is what would answer.
    let sentinel_review = mount_response_once_match(
        &sentinel,
        guardian_matcher(),
        verdict_template(json!({ "outcome": "allow" })),
    )
    .await;
    let server = start_mock_server().await;
    let mut builder = serial_with_review().with_config(move |config| {
        let mut info = config.model_provider.clone();
        info.base_url = Some(format!("{}/v1", sentinel.uri()));
        config.guardian_model_provider = Some(Arc::new(GuardianInferenceProvider {
            id: "other-endpoint".to_string(),
            info,
        }));
    });
    let test = builder.build(&server).await?;
    // The operator's other-endpoint route really is installed on this thread, so what stops the
    // review below is the mode's route policy and not a config that never took effect.
    assert!(
        test.codex
            .thread_extension_data()
            .get::<GuardianInferenceContext>()
            .is_some(),
        "the host-selected Guardian route was never installed on this thread, so this test would \
         prove nothing about the route policy"
    );
    mount_response_once_match(
        &server,
        turn_matcher(SINGLE_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-route-call"),
            escalated_exec_call(EXEC_CALL),
            ev_completed("resp-route-call"),
        ])),
    )
    .await;
    // Mounted only to count: a refused route must not silently fall back to a reviewer on the
    // parent endpoint either, so the parent endpoint must see no review at all.
    let local_review = mount_response_once_match(
        &server,
        guardian_matcher(),
        verdict_template(json!({
            "outcome": "allow"
        })),
    )
    .await;
    let followup = mount_response_once_match(
        &server,
        turn_matcher(SINGLE_PROMPT, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "route-refused",
            "turn finished after the refusal",
        ))),
    )
    .await;

    start_asking_turn(&test, SINGLE_PROMPT).await?;
    let trace = collect_terminal_assessments(&test).await;
    let statuses = trace.statuses;
    let rationales = trace.rationales;

    // The refusal is what ended the review, and it is actionable: the session reports the reason,
    // naming the mode's rule and the supported manual alternative, rather than a bare timeout.
    assert!(
        rationales.iter().any(|rationale| {
            rationale.contains("serial local mode pins Guardian approval review")
                && rationale.contains("approvals_reviewer")
        }),
        "the refused route was not reported as the reason the review failed: {rationales:?}"
    );
    assert_eq!(
        sentinel_review.requests().len(),
        0,
        "the refused Guardian endpoint was contacted anyway"
    );
    assert_eq!(
        local_review.requests().len(),
        0,
        "the review fell back to another route instead of being refused"
    );
    let exec_output = followup
        .requests()
        .iter()
        .find_map(|request| request.function_call_output_text(EXEC_CALL))
        .unwrap_or_else(|| panic!("no output for the reviewed command: {statuses:?}"));
    assert!(
        !statuses
            .iter()
            .any(|status| *status == GuardianAssessmentStatus::Approved),
        "a refused route was reported as an approval: {statuses:?}"
    );
    assert!(
        !exec_output.contains(MARKER),
        "the action ran despite the refused route: {exec_output}"
    );
    Ok(())
}

/// The control that makes the refusal above mean something. Same config, mode absent: the mode's
/// rule never fires, so the review is neither refused nor pinned - a native session keeps whatever
/// route and reviewer model the host configured.
///
/// What this harness cannot show is the endpoint half of that sentence. With `guardian_model_provider`
/// aimed at a second mock endpoint, no review request reaches that endpoint in *either* mode - the
/// counts below assert exactly that, so a harness that can dial it will fail here and say what to
/// upgrade. The wire-level coverage for a host-selected Guardian route lives in
/// `core/tests/suite/guardian_review.rs`, which is `#![cfg(not(target_os = "windows"))]` and never
/// runs on this machine. So the claim this suite makes is the mode-scoped one: the refusal and the
/// pin both come from `serial_local`, and with the mode absent neither happens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_route_control_native_raises_no_refusal() -> Result<()> {
    let sentinel = start_mock_server().await;
    // Recorded with no matcher: this is a control, so "what reached the endpoint the config names"
    // has to be counted whatever shape the request had.
    let sentinel_seen = mount_response_handler(&sentinel, |_request| {
        verdict_template(json!({
            "risk_level": "low",
            "user_authorization": "high",
            "outcome": "allow",
            "rationale": "Authorized by the user.",
        }))
    })
    .await;
    let server = start_mock_server().await;
    let mut builder = native_with_review().with_config(move |config| {
        let mut info = config.model_provider.clone();
        info.base_url = Some(format!("{}/v1", sentinel.uri()));
        config.guardian_model_provider = Some(Arc::new(GuardianInferenceProvider {
            id: "other-endpoint".to_string(),
            info,
        }));
    });
    let test = builder.build(&server).await?;
    // The host-selected route really is installed on this thread, exactly as in the refusal test, so
    // "the mode's rule did not fire" is a statement about the mode and not about a missing config.
    assert!(
        test.codex
            .thread_extension_data()
            .get::<GuardianInferenceContext>()
            .is_some(),
        "the host-selected Guardian route was never installed on this thread, so this control would \
         prove nothing"
    );
    mount_response_once_match(
        &server,
        turn_matcher(SINGLE_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-native-call"),
            escalated_exec_call(EXEC_CALL),
            ev_completed("resp-native-call"),
        ])),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(SINGLE_PROMPT, /*wants_output*/ true),
        sse_response(sse(answer_events(
            "native-review",
            "turn finished after that review",
        ))),
    )
    .await;
    // Counted rather than relied on: a native review falling back to the parent endpoint would be a
    // defect of its own, and this is where it would surface.
    let parent_review = mount_response_once_match(
        &server,
        guardian_matcher(),
        verdict_template(json!({ "outcome": "allow" })),
    )
    .await;

    start_asking_turn(&test, SINGLE_PROMPT).await?;
    let trace = collect_route_facts(&test).await;
    let rationales = trace.rationales;
    assert!(
        !rationales
            .iter()
            .any(|rationale| rationale.contains("serial local mode pins Guardian approval review")),
        "the mode's route refusal fired with the mode absent: {rationales:?}"
    );
    // Tripwire, not a claim: the separately configured endpoint is unreachable from this harness in
    // native mode too, which is why the refusal test above claims the refusal and not the route.
    assert_eq!(
        sentinel_seen.requests().len(),
        0,
        "this harness now dials a separately configured Guardian endpoint in native mode, so the \
         control has to be upgraded: the endpoint half of the route claim, and the refusal test's \
         missing control, both become available. Models seen: {:?}",
        sentinel_seen
            .requests()
            .iter()
            .map(|request| request.body_json()["model"]
                .as_str()
                .unwrap_or("?")
                .to_string())
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        parent_review.requests().len(),
        0,
        "a native review fell back to the parent endpoint while a Guardian endpoint was configured"
    );
    assert!(
        !trace
            .statuses
            .iter()
            .any(|status| *status == GuardianAssessmentStatus::Approved),
        "the unreachable Guardian endpoint was reported as an approval in native mode too: {:?}",
        trace.statuses
    );
    Ok(())
}

/// As `collect_terminal_assessments`, but bounded and tolerant: it stops at a deadline instead of
/// failing, and it treats a review that reached the user prompt as data. The control above makes a
/// claim about the route, and with a Guardian endpoint this harness cannot reach, the turn may never
/// settle at all.
async fn collect_route_facts(test: &TestCodex) -> TurnTrace {
    let mut statuses = Vec::new();
    let mut rationales = Vec::new();
    let mut notable = Vec::new();
    let deadline = tokio::time::Instant::now() + CONTROL_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let event = match tokio::time::timeout(remaining, test.codex.next_event()).await {
            Ok(Ok(event)) => event.msg,
            // The claim is about the route, so a turn that is still parked is reported, not failed.
            _ => {
                notable.push(format!("no terminal event within {CONTROL_WAIT:?}"));
                break;
            }
        };
        match event {
            EventMsg::GuardianAssessment(assessment) => {
                if assessment.status != GuardianAssessmentStatus::InProgress {
                    statuses.push(assessment.status);
                }
                if let Some(rationale) = assessment.rationale {
                    rationales.push(rationale);
                }
            }
            EventMsg::ExecApprovalRequest(request) => {
                notable.push(format!("user prompt: {request:?}"));
            }
            EventMsg::TurnComplete(_) => break,
            EventMsg::TurnAborted(aborted) => {
                notable.push(format!("aborted: {aborted:?}"));
                break;
            }
            EventMsg::Error(err) => notable.push(format!("error: {err:?}")),
            _ => {}
        }
    }
    TurnTrace {
        statuses,
        rationales,
        notable,
    }
}

/// Requirement 5: the mode grants nothing. One config, two modes - the tools advertised to the
/// model and the session's own approval and permission facts have to match.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_grants_no_extra_tools_or_permissions() -> Result<()> {
    let server = start_mock_server().await;
    let requests = mount_response_handler(&server, |_request| {
        sse_response(sse(answer_events("surface", "answered")))
    })
    .await;

    let mut native_builder = native_with_review();
    let native = native_builder.build(&server).await?;
    let mut serial_builder = serial_with_review();
    let serial = serial_builder.build(&server).await?;

    // Both sessions run one turn of the same shape the agent tests use, so the surface being
    // compared is the surface a real serial turn carries.
    start_asking_turn(&native, TOOLS_PROMPT).await?;
    let native_trace = collect_terminal_assessments(&native).await;
    start_asking_turn(&serial, TOOLS_PROMPT).await?;
    let serial_trace = collect_terminal_assessments(&serial).await;
    assert!(
        native_trace.notable.is_empty(),
        "{:?}",
        native_trace.notable
    );
    assert!(
        serial_trace.notable.is_empty(),
        "{:?}",
        serial_trace.notable
    );

    let bodies: Vec<Value> = requests
        .requests()
        .into_iter()
        .map(|request| request.body_json())
        .filter(|body| body.to_string().contains(TOOLS_PROMPT))
        .collect();
    assert_eq!(
        bodies.len(),
        2,
        "one model request per session, whatever the body count was"
    );
    // The whole advertised surface, entry by entry, in a stable order: not just the names, but the
    // schemas behind them.
    let native_tools = tool_entries(&bodies[0]);
    let serial_tools = tool_entries(&bodies[1]);
    assert_eq!(
        serial_tools, native_tools,
        "serial_local advertised a different tool surface"
    );
    assert_eq!(
        tool_names(&bodies[1]),
        tool_names(&bodies[0]),
        "serial_local advertised different tool names"
    );
    assert!(
        serial_tools.len() >= 5
            && tool_names(&bodies[1])
                .iter()
                .any(|name| name.contains("agent")),
        "the comparison is meaningless unless both sessions advertised a real surface with agent \
         tools: {serial_tools:?}"
    );

    // The session's own facts, as the client is told them.
    assert_eq!(
        (
            serial.session_configured.approval_policy,
            serial.session_configured.approvals_reviewer,
            serial.session_configured.permission_profile.clone(),
            serial.session_configured.model.clone(),
            serial.session_configured.model_provider_id.clone(),
        ),
        (
            native.session_configured.approval_policy,
            native.session_configured.approvals_reviewer,
            native.session_configured.permission_profile.clone(),
            native.session_configured.model.clone(),
            native.session_configured.model_provider_id.clone(),
        ),
        "the mode changed what the session reports about approvals, permissions or the model"
    );

    // No implicit auto-review: the reviewer is whatever the config selected, and the host-selected
    // Guardian provider is unchanged by the mode.
    assert_eq!(
        serial.config.approvals_reviewer,
        native.config.approvals_reviewer
    );
    assert_eq!(
        serial.config.guardian_model_provider,
        native.config.guardian_model_provider
    );
    Ok(())
}

/// Every entry of a request's `tools` array, serialized and sorted: the comparison then covers the
/// schemas the model was given, not only the names.
fn tool_entries(body: &Value) -> BTreeSet<String> {
    body["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|tool| serde_json::to_string(&tool).unwrap_or_else(|_| "<unserializable>".to_string()))
        .collect()
}

/// Every tool name in a request's `tools` array, including names nested under a namespace entry.
fn tool_names(body: &Value) -> Vec<String> {
    let mut names = BTreeSet::new();
    let mut stack = body["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect::<Vec<_>>();
    while let Some(tool) = stack.pop() {
        if let Some(name) = tool["name"].as_str() {
            names.insert(name.to_string());
        }
        if let Some(children) = tool["tools"].as_array() {
            stack.extend(children.iter().cloned());
        }
    }
    names.into_iter().collect()
}

/// Bounded read of the next created thread. The guardian suite had no such helper because its
/// other tests read the thread set as a whole rather than the launch order.
async fn next_created_bounded(created: &mut broadcast::Receiver<ThreadId>) -> ThreadId {
    tokio::time::timeout(DEADLINE, created.recv())
        .await
        .expect("a worker thread should be created")
        .expect("thread-created subscription should stay open")
}

/// The `function_call_output` items recorded for this session, as `(call_id, text)` in history
/// order, so an interrupted turn can be checked call by call.
async fn recorded_outputs(test: &TestCodex) -> Vec<(String, String)> {
    history_with_tool_call_metadata(&test.codex)
        .await
        .into_iter()
        .filter_map(|item| match item {
            codex_protocol::models::ResponseItem::FunctionCallOutput {
                call_id: Some(call_id),
                output,
                ..
            } => Some((call_id, output.body.to_text().unwrap_or_default())),
            _ => None,
        })
        .collect()
}

/// Fixture "cancel while queued, streaming, awaiting approval or cleaning up" (plan Milestone 5),
/// the awaiting-approval half: Stop lands while a worker is parked on an approval whose decision
/// has not come back. The review reached the wire and the mock is still holding the verdict, and
/// the batch's own `approval_wait` flag is read before the interrupt is submitted, so the Stop
/// provably lands inside the wait rather than after it.
///
/// What has to hold anyway: every `function_call` this turn recorded gets exactly one
/// `function_call_output` in source order; the queued worker is closed without ever launching; a
/// cancelled review is not an approval, so the marker never reaches the model; the worker the
/// review was holding is released; and the service's one permit comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_guardian_stop_during_pending_review_settles_the_batch() -> Result<()> {
    let server = start_mock_server().await;
    let mut builder = serial_with_review();
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();

    // Parent: three spawns. Worker A answers normally. Worker B asks for an escalated command and
    // the reviewer holds the verdict. Nothing is mounted for worker C or for the parent's follow-up:
    // neither may happen, and a session that tried would find no route to answer it.
    mount_response_once_match(
        &server,
        turn_matcher(STOP_PROMPT, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-guardian-stop-parent"),
            spawn_call(CALL_A, TASK_A),
            spawn_call(CALL_B, TASK_B),
            spawn_call(CALL_C, TASK_C),
            ev_completed("resp-guardian-stop-parent"),
        ])),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_A, /*wants_output*/ false),
        sse_response(sse(answer_events(
            "worker-a",
            "alpha settled before the review",
        ))),
    )
    .await;
    mount_response_once_match(
        &server,
        turn_matcher(TASK_B, /*wants_output*/ false),
        sse_response(sse(vec![
            ev_response_created("resp-guardian-stop-worker-b"),
            escalated_exec_call(EXEC_CALL),
            ev_completed("resp-guardian-stop-worker-b"),
        ])),
    )
    .await;
    let reviewer = mount_response_once_match(
        &server,
        guardian_matcher(),
        verdict_template(json!({ "outcome": "allow" })).set_delay(REVIEW_HELD_FOR_INTERRUPT),
    )
    .await;

    start_asking_turn(&test, STOP_PROMPT).await?;

    let worker_a = next_created_bounded(&mut created).await;
    let worker_b = next_created_bounded(&mut created).await;
    assert_ne!(worker_a, worker_b);

    // The review is on the wire and still unanswered; wait for the batch to report the open wait
    // rather than assuming the mock's delay has been noticed yet.
    reviewer.wait_for_request(/*index*/ 0).await;
    let open = tokio::time::timeout(DEADLINE, async {
        loop {
            if batch_for(root_id).approval_wait {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .unwrap_or(/*default*/ false);
    assert!(open, "the batch never reported an open approval wait");

    let batch = batch_for(root_id);
    assert_eq!(batch.approval_waits, 1, "{batch:?}");
    assert_eq!(
        batch.running.as_deref(),
        Some("spawn#1"),
        "the second worker is the entry parked on the review: {batch:?}"
    );
    assert_eq!(batch.recorded, 3, "{batch:?}");
    assert_eq!(
        batch.settled, 1,
        "only the first worker had settled: {batch:?}"
    );
    assert_eq!(
        batch.pending, 2,
        "the parked worker and the queued one are both unresolved: {batch:?}"
    );
    assert_eq!(batch.workers_joined, 1, "{batch:?}");

    // Still exactly two workers: the queued third has no thread while the review is open.
    let launched: Vec<ThreadId> = {
        let mut seen = vec![worker_a, worker_b];
        while let Ok(thread_id) = created.try_recv() {
            seen.push(thread_id);
        }
        seen
    };
    assert_eq!(launched.len(), 2, "no worker beyond A and B: {launched:?}");

    // Stop, inside the wait.
    test.codex.submit(Op::Interrupt).await?;
    let terminal = wait_for_event_with_timeout(
        &test.codex,
        |event| matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_)),
        DEADLINE,
    )
    .await;
    let EventMsg::TurnAborted(aborted) = terminal else {
        panic!("a stopped turn must end as an aborted turn: {terminal:?}");
    };
    assert_eq!(aborted.reason, TurnAbortReason::Interrupted);

    // History first: three recorded calls, three outputs, in source order, none of them duplicated.
    let outputs = recorded_outputs(&test).await;
    let ids: Vec<&str> = outputs.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec![CALL_A, CALL_B, CALL_C],
        "one output per recorded call, in source order: {outputs:?}"
    );
    for id in [CALL_A, CALL_B, CALL_C] {
        assert_eq!(
            outputs
                .iter()
                .filter(|(recorded, _)| recorded == id)
                .count(),
            1,
            "call {id} needs exactly one output: {outputs:?}"
        );
    }
    let text = |id: &str| {
        outputs
            .iter()
            .find(|(recorded, _)| recorded == id)
            .map(|(_, body)| body.clone())
            .unwrap_or_default()
    };
    assert!(
        text(CALL_A).contains("completed"),
        "the settled worker keeps its result: {}",
        text(CALL_A)
    );
    assert!(
        text(CALL_B).contains("interrupted") || text(CALL_B).contains("uncertain"),
        "the worker that was parked on the review is reported, not hidden: {}",
        text(CALL_B)
    );
    assert!(
        text(CALL_C).contains("aborted before dispatch"),
        "the queued worker is cancelled without being launched: {}",
        text(CALL_C)
    );
    // A cancelled review is not an approval: the command it was about never ran, so its marker
    // never entered this session's history.
    let all: String = outputs.iter().map(|(_, body)| body.as_str()).collect();
    assert!(
        !all.contains(MARKER),
        "a review interrupted before its verdict still must not run the action: {all}"
    );

    // Cleanup: the worker the review held is released, nothing further launched, and one review was
    // ever sent.
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "Stop must release the worker parked on the review"
    );
    while let Ok(thread_id) = created.try_recv() {
        panic!("a worker launched after the Stop: {thread_id}");
    }
    assert_eq!(reviewer.requests().len(), 1, "one review for one approval");

    // And the permit the review held comes back: the cancelled stream must not leave the service
    // occupied.
    let released = tokio::time::timeout(DEADLINE, async {
        loop {
            if gate_for(&server).active == 0 {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(/*millis*/ 20)).await;
        }
    })
    .await
    .unwrap_or(/*default*/ false);
    let gate = gate_for(&server);
    assert!(
        released,
        "the cancelled review kept its generation: {gate:?}"
    );
    assert_eq!(
        gate.peak_active, 1,
        "never two generations at once: {gate:?}"
    );
    assert_eq!(gate.admitted, gate.released, "no permit leaked: {gate:?}");

    Ok(())
}

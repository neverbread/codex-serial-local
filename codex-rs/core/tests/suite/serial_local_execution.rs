//! Serial-local execution gates: deferral, the foreground drain and the parent barrier.
//!
//! Backend-only (mock Responses) coverage for gates G5 (deferral), G6 (foreground drain) and
//! G7 (parent barrier) of `docs/SERIAL_SUBAGENT_GATES.md`, in `agents.subagent_execution_mode =
//! "serial_local"`. Every assertion is a thread count, a thread ID, a recorded-output count or a
//! request boundary; none of them read model prose, and none of them wait on elapsed time to pass
//! - timeouts are only used to prove that a second worker thread never appears.
//!
//! The runtime is pinned per test with `with_model_info_override`, because the packaged model
//! catalog decides the multi-agent version per slug regardless of the feature flag.

use anyhow::Result;
use codex_config::config_toml::SubagentExecutionMode;
use codex_core::TurnInputRequest;
use codex_core::test_support::history_with_tool_call_metadata;
use codex_features::Feature;
use codex_protocol::ThreadId;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::user_input::UserInput;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_exec_command_call_with_args;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_once_match;
use core_test_support::responses::mount_sse_once_match;
use core_test_support::responses::sse;
use core_test_support::responses::sse_completed;
use core_test_support::responses::sse_failed;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::local;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_with_timeout;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tokio::sync::broadcast;

const V1_NAMESPACE: &str = "multi_agent_v1";
const V2_NAMESPACE: &str = "collaboration";
const BATCH_PROMPT: &str = "serial batch prompt";
const STOP_PROMPT: &str = "serial stop prompt";
const ADAPTIVE_PROMPT: &str = "serial adaptive second batch prompt";
const STEER_PROMPT: &str = "serial batch steered while a worker runs";
const STEER_TEXT: &str = "steered instruction that arrives while the batch runs";
const NEXT_TURN_PROMPT: &str = "serial turn after the stopped batch";
const TASK_A: &str = "serial task alpha";
const TASK_B: &str = "serial task beta";
const TASK_C: &str = "serial task gamma";
const TASK_D: &str = "serial task delta";
const ANSWER_A: &str = "alpha worker final answer";
const ANSWER_B: &str = "beta worker final answer";
const ANSWER_C: &str = "gamma worker final answer";
const ANSWER_D: &str = "delta worker final answer";
const CAPACITY_ERROR: &str = "limit reached";
/// Upper bound on the observable event a "no further worker" proof waits on. It never makes a test
/// pass by elapsing: it only turns a missing completion into a failure instead of a hang.
const COMPLETION_BOUND: Duration = Duration::from_secs(/*secs*/ 20);
/// How long the native-mode launch test pins the head worker's inference open for.
const HEAD_STALL_SECS: u64 = 30;
/// How long that same test waits for the next worker to appear. Keep this strictly below
/// `HEAD_STALL_SECS`: the gap is the proof, because the head worker cannot have settled meanwhile.
const EAGER_LAUNCH_SECS: u64 = 8;

fn body_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    body_json(request).to_string().contains(text)
}

fn output_ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| {
            (item.get("type").and_then(Value::as_str) == Some("function_call_output"))
                .then(|| item.get("call_id").and_then(Value::as_str))
                .flatten()
                .map(str::to_string)
        })
        .collect()
}

fn call_output_ids(request: &wiremock::Request) -> Vec<String> {
    output_ids(
        &body_json(request)
            .get("input")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    )
}

fn captured_output_ids(request: &ResponsesRequest) -> Vec<String> {
    output_ids(&request.inputs_of_type("function_call_output"))
}

fn has_call_output(request: &wiremock::Request, call_id: &str) -> bool {
    call_output_ids(request).iter().any(|id| id == call_id)
}

/// Matcher for one worker's own request: it carries the task text the parent spawned it with, and
/// it is not a follow-up carrying a parent call's output.
fn worker_matcher(
    task: &str,
    parent_call_id: &str,
) -> impl Fn(&wiremock::Request) -> bool + Clone + Send + Sync + 'static {
    let task = task.to_string();
    let parent_call_id = parent_call_id.to_string();
    move |request: &wiremock::Request| {
        body_contains(request, &task) && !has_call_output(request, &parent_call_id)
    }
}

fn spawn_call(call_id: &str, task: &str) -> Value {
    ev_function_call_with_namespace(
        call_id,
        V1_NAMESPACE,
        "spawn_agent",
        &json!({ "message": task, "fork_context": false }).to_string(),
    )
}

/// The V2 spelling of the same call: the collaboration namespace takes a `task_name` the model can
/// address later, plus an explicit `fork_turns`.
fn spawn_call_v2(call_id: &str, task: &str, task_name: &str) -> Value {
    ev_function_call_with_namespace(
        call_id,
        V2_NAMESPACE,
        "spawn_agent",
        &json!({ "message": task, "task_name": task_name, "fork_turns": "none" }).to_string(),
    )
}

/// A V2 tree in the mode under test. `max_concurrent_threads_per_session` is root-inclusive, so two
/// leaves exactly one worker slot: an eagerly launched second worker would fail on capacity as well
/// as on ordering.
fn serial_v2() -> TestCodexBuilder {
    test_codex()
        .with_model("gpt-5.6-sol")
        .with_config(|config| {
            config
                .features
                .enable(Feature::Collab)
                .expect("test config should allow feature update");
            config
                .features
                .enable(Feature::MultiAgentV2)
                .expect("test config should allow feature update");
            config.multi_agent_v2.max_concurrent_threads_per_session = 2;
            config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
        })
}

/// A builder pinned to the V1 runtime with the mode under test. V1 is the hard capacity case: the
/// registry slot of a completed worker is what blocks the next spawn.
fn serial_v1(max_threads: Option<usize>) -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(move |config| {
            config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
            config.agent_max_threads = Some(max_threads.unwrap_or(1));
        })
}

/// The same tree with the mode left at its default, for the regression half of each gate.
fn native_v1(max_threads: Option<usize>) -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(move |config| {
            config.agent_max_threads = Some(max_threads.unwrap_or(1));
        })
}

/// Mounts a parent turn that emits `calls` in one response, then the follow-up request that
/// carries their outputs. Returns the follow-up mock: its captured request is the ordered batch
/// result the parent was resumed with.
async fn mount_parent_batch(
    server: &wiremock::MockServer,
    prompt: &'static str,
    calls: &[Value],
    first_call_id: &'static str,
    answer: &'static str,
) -> ResponseMock {
    let mut events = vec![ev_response_created(&format!("resp-{prompt}"))];
    events.extend(calls.iter().cloned());
    events.push(ev_completed(&format!("resp-{prompt}")));
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| {
            body_contains(request, prompt) && call_output_ids(request).is_empty()
        },
        sse(events),
    )
    .await;

    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| has_call_output(request, first_call_id),
        sse(vec![
            ev_response_created(&format!("resp-{prompt}-followup")),
            ev_assistant_message(&format!("msg-{prompt}"), answer),
            ev_completed(&format!("resp-{prompt}-followup")),
        ]),
    )
    .await
}

async fn mount_worker_answer(
    server: &wiremock::MockServer,
    task: &str,
    parent_call_id: &str,
    answer: &'static str,
) {
    mount_sse_once_match(
        server,
        worker_matcher(task, parent_call_id),
        sse(vec![
            ev_response_created(&format!("resp-worker-{parent_call_id}")),
            ev_assistant_message(&format!("msg-worker-{parent_call_id}"), answer),
            ev_completed(&format!("resp-worker-{parent_call_id}")),
        ]),
    )
    .await;
}

/// A worker whose inference request is held open for a fixed delay, so its turn stays running and
/// nothing downstream of it can settle first. Used to pin the drain inside one worker long enough to
/// observe the barrier, and to bound the launches of a test that must prove a worker did *not* have
/// to settle before anything else happened.
async fn mount_worker_stall_for(
    server: &wiremock::MockServer,
    task: &str,
    parent_call_id: &str,
    delay: Duration,
) {
    mount_response_once_match(
        server,
        worker_matcher(task, parent_call_id),
        sse_response(sse_completed(&format!(
            "resp-worker-{parent_call_id}-stalled"
        )))
        .set_delay(delay),
    )
    .await;
}

async fn mount_worker_stall(server: &wiremock::MockServer, task: &str, parent_call_id: &str) {
    mount_worker_stall_for(
        server,
        task,
        parent_call_id,
        Duration::from_secs(/*secs*/ 60),
    )
    .await;
}

async fn next_created(created: &mut broadcast::Receiver<ThreadId>) -> ThreadId {
    tokio::time::timeout(Duration::from_secs(/*secs*/ 20), created.recv())
        .await
        .expect("a worker thread should be created")
        .expect("thread-created subscription should stay open")
}

/// Waits for one worker's own turn to end. That terminal turn event is the observable completion
/// the ordering claims are ordered against, so a "no other worker ran yet" proof can be raced
/// against it instead of against a window of silence.
async fn wait_for_worker_turn(worker: &codex_core::CodexThread) {
    wait_for_event_with_timeout(
        worker,
        |event| matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)),
        COMPLETION_BOUND,
    )
    .await;
}

/// Causal no-eager-launch proof. The next child thread may only appear once `worker`'s own task
/// has ended: `biased` makes a creation that is already queued - or one that lands first - win the
/// race and fail the test, and passing means the worker's completion genuinely came first.
async fn expect_no_launch_until_worker_ends(
    created: &mut broadcast::Receiver<ThreadId>,
    worker: &codex_core::CodexThread,
) {
    tokio::select! {
        biased;
        launched = created.recv() => match launched {
            Ok(thread_id) => {
                panic!("a further worker launched while the head worker's own task still ran: {thread_id}");
            }
            Err(err) => panic!("thread-created subscription closed: {err}"),
        },
        _ = wait_for_worker_turn(worker) => {}
    }
}

/// Proves the batch launched nothing beyond the workers already accounted for, by draining the
/// events that have actually arrived. Call it only after the turn settled, which is the point where
/// any further launch would necessarily already be visible.
fn assert_no_further_launch(created: &mut broadcast::Receiver<ThreadId>) {
    let mut extra = Vec::new();
    while let Ok(thread_id) = created.try_recv() {
        extra.push(thread_id);
    }
    assert!(
        extra.is_empty(),
        "the batch launched workers it has no call for: {extra:?}"
    );
}

/// The `function_call_output` items recorded for this turn, as `(call_id, text)` in history order.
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

/// Gate G5/G6: one response, three spawns, and nothing launched ahead of the head of the queue.
/// While worker A is still running its own inference, exactly one child thread exists; B and C do
/// not exist at all until A is joined and released.
///
/// The ordering is proven by racing the next launch against the head worker's own terminal turn
/// event, and by draining the creation subscription once the turn settled - never by waiting for a
/// window of silence to pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_zero_eager_launches() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            spawn_call("call-c", TASK_C),
        ],
        "call-a",
        "parent acknowledged the batch",
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_worker_answer(&server, TASK_B, "call-b", ANSWER_B).await;
    mount_worker_answer(&server, TASK_C, "call-c", ANSWER_C).await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(BATCH_PROMPT).await?;

    let worker_a = next_created(&mut created).await;
    // `list_thread_ids` iterates a HashMap, so compare as a set: an ordered comparison here is a
    // coin flip whenever two threads are live.
    let expected_live: std::collections::HashSet<ThreadId> =
        [root_id, worker_a].into_iter().collect();
    let live: std::collections::HashSet<ThreadId> = test
        .thread_manager
        .list_thread_ids()
        .await
        .into_iter()
        .collect();
    assert_eq!(
        live, expected_live,
        "only the head worker may exist while it runs"
    );
    // No silent-window guess: the next child thread is raced against worker A finishing its own
    // task, so a launch that beat the head worker's completion fails here, and passing is proof of
    // an ordering rather than of a pause.
    let worker_a_thread = test.thread_manager.get_thread(worker_a).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_a_thread.as_ref()).await;

    let worker_b = next_created(&mut created).await;
    assert_ne!(worker_a, worker_b);
    let worker_b_thread = test.thread_manager.get_thread(worker_b).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_b_thread.as_ref()).await;
    let worker_c = next_created(&mut created).await;
    assert_ne!(worker_a, worker_c);
    assert_ne!(worker_b, worker_c);

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    // Three spawns were emitted and three workers ran; the turn settled, so a fourth launch would
    // already be sitting on the subscription.
    assert_no_further_launch(&mut created);

    // The parent was resumed once, with all three outputs in source order.
    let requests = followup.requests();
    assert_eq!(
        requests.len(),
        1,
        "the parent must be resumed exactly once for a settled batch"
    );
    assert_eq!(
        captured_output_ids(&requests[0]),
        vec!["call-a", "call-b", "call-c"]
    );
    // Each worker's answer must reach the model exactly once, as the output of its own call. A
    // joined worker that also notified the parent by mail would show up in this same request as an
    // `agent_message` input item.
    assert!(
        requests[0].inputs_of_type("agent_message").is_empty(),
        "a serial-joined worker must not also deliver completion mail: {:?}",
        requests[0].inputs_of_type("agent_message")
    );
    let outputs = recorded_outputs(&test).await;
    for (call_id, answer) in [
        ("call-a", ANSWER_A),
        ("call-b", ANSWER_B),
        ("call-c", ANSWER_C),
    ] {
        let (_, text) = outputs
            .iter()
            .find(|(id, _)| id == call_id)
            .unwrap_or_else(|| panic!("no recorded output for {call_id}: {outputs:?}"));
        assert!(
            text.contains("completed") && text.contains(answer),
            "output for {call_id} should carry the joined result: {text}"
        );
    }

    Ok(())
}

/// Gate G6 at capacity one: ten valid spawns in one response must produce ten bounded outputs in
/// source order with no capacity error and no retry loop, because the drain releases each worker
/// before the next one is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_capacity_one_no_limit_error() -> Result<()> {
    let server = start_mock_server().await;
    let ids: Vec<String> = (0..10).map(|index| format!("call-{index}")).collect();
    let calls: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            spawn_call(
                id.as_str(),
                // Distinct task text per worker so each worker's request is its own.
                match index {
                    0 => TASK_A,
                    1 => TASK_B,
                    _ => TASK_C,
                },
            )
        })
        .collect();
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &calls,
        "call-0",
        "parent acknowledged ten workers",
    )
    .await;
    // Workers 0 and 1 are unique; the remaining eight share a task, so their answers are mounted
    // as a sequence in source order.
    mount_worker_answer(&server, TASK_A, "call-0", ANSWER_A).await;
    mount_worker_answer(&server, TASK_B, "call-1", ANSWER_B).await;
    for index in 2..10 {
        mount_worker_answer(&server, TASK_C, &format!("call-{index}"), ANSWER_C).await;
    }

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(BATCH_PROMPT).await?;

    let mut workers = Vec::new();
    for _ in 0..10 {
        workers.push(next_created(&mut created).await);
    }
    let unique: std::collections::HashSet<ThreadId> = workers.iter().copied().collect();
    assert_eq!(unique.len(), 10, "each spawn must get its own worker task");

    let requests = followup.requests();
    assert_eq!(
        requests.len(),
        1,
        "a settled batch resumes the parent once, with no polling or retry loop"
    );
    assert_eq!(captured_output_ids(&requests[0]), ids);

    let outputs = recorded_outputs(&test).await;
    assert_eq!(
        outputs
            .iter()
            .filter(|(id, _)| id.starts_with("call-"))
            .count(),
        10,
        "one bounded output per original call ID"
    );
    for (call_id, text) in &outputs {
        assert!(
            !text.contains(CAPACITY_ERROR),
            "{call_id} hit the capacity limit: {text}"
        );
        assert!(
            text.contains("completed"),
            "{call_id} should have a joined result: {text}"
        );
    }
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the drain must release every worker before the turn ends"
    );

    Ok(())
}

/// Gate G6's headline requirement: a command between two spawns observes the first child's
/// completion. Worker A writes a marker into the shared workspace; the parent's shell read sits
/// between the two spawns and must see it. Today all three handler tasks are spawned eagerly, so
/// this is exactly what the ordinary path cannot promise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_command_between_spawns_sees_first_worker() -> Result<()> {
    let server = start_mock_server().await;
    // The worker writes with a portable redirection; the parent reads it with the platform's
    // reader. Both run inside the shared workspace, which the child inherits.
    let read_cmd = if cfg!(windows) {
        "type serial_probe.txt"
    } else {
        "cat serial_probe.txt"
    };
    let shell_args = |cmd: &str| json!({ "cmd": cmd, "login": false, "yield_time_ms": 10_000 });
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[
            spawn_call("call-a", TASK_A),
            ev_exec_command_call_with_args("call-read", &shell_args(read_cmd)),
            spawn_call("call-b", TASK_B),
        ],
        "call-a",
        "parent read the marker",
    )
    .await;
    // Worker A's turn: one shell call that writes the marker, then its final answer.
    mount_sse_once_match(
        &server,
        worker_matcher(TASK_A, "call-a"),
        sse(vec![
            ev_response_created("resp-worker-a"),
            ev_exec_command_call_with_args(
                "call-worker-write",
                &shell_args("echo serial-marker-value > serial_probe.txt"),
            ),
            ev_completed("resp-worker-a"),
        ]),
    )
    .await;
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| has_call_output(request, "call-worker-write"),
        sse(vec![
            ev_response_created("resp-worker-a-done"),
            ev_assistant_message("msg-worker-a", ANSWER_A),
            ev_completed("resp-worker-a-done"),
        ]),
    )
    .await;
    mount_worker_answer(&server, TASK_B, "call-b", ANSWER_B).await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    // Both the worker and the parent run a real command in the shared workspace, so the turn needs
    // the local environment and a permission profile that does not ask for approval.
    test.submit_turn_with_environments(BATCH_PROMPT, Some(vec![local(test.config.cwd.clone())]))
        .await?;

    let outputs = recorded_outputs(&test).await;
    let requests = followup.requests();
    assert_eq!(requests.len(), 1, "parent outputs: {outputs:?}");
    assert_eq!(
        captured_output_ids(&requests[0]),
        vec!["call-a", "call-read", "call-b"],
        "parent outputs: {outputs:?}"
    );
    let read = outputs
        .iter()
        .find(|(id, _)| id == "call-read")
        .expect("the read call must have one output");
    assert!(
        read.1.contains("serial-marker-value"),
        "the command between the spawns must see the first worker's effect: {}",
        read.1
    );

    Ok(())
}

/// The protocol invariant every interruption path has to hold: each recorded `function_call` has
/// exactly one `function_call_output`, no call has two, and no call is left without one. Checked by
/// count per ID rather than by a list of IDs, because a duplicate output is just as illegal as a
/// missing one and a history-order list alone cannot tell them apart.
fn assert_one_output_per_call(outputs: &[(String, String)], ids: &[&str]) {
    for id in ids {
        let hits = outputs
            .iter()
            .filter(|(recorded, _)| recorded == id)
            .count();
        assert_eq!(
            hits, 1,
            "call {id} needs exactly one output, found {hits}: {outputs:?}"
        );
    }
    let extra: Vec<&str> = outputs
        .iter()
        .map(|(id, _)| id.as_str())
        .filter(|id| !ids.contains(id))
        .collect();
    assert!(
        extra.is_empty(),
        "history carries outputs for calls this turn never recorded: {extra:?}"
    );
}

/// Gate G7: Stop during worker B. Admission stops, the worker being joined is cancelled, the
/// queued call is marked cancelled, and the turn afterwards still works.
///
/// The Stop is aimed at a known place in the drain - worker B's inference is held open for 60 s, so
/// the drain is parked inside B's join when the interrupt lands - and nothing here depends on the
/// machine being slow. That matters: the drain used to hold the worker release between two recorded
/// calls, and a release slower than the 100 ms interruption grace meant the turn task was
/// force-aborted with calls C still unanswered, which only showed up as a flake under load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_stop_during_second_worker() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        STOP_PROMPT,
        &[
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            spawn_call("call-c", TASK_C),
        ],
        "call-a",
        "parent should not be resumed after Stop",
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_worker_stall(&server, TASK_B, "call-b").await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(STOP_PROMPT).await?;

    let worker_a = next_created(&mut created).await;
    let worker_b = next_created(&mut created).await;
    assert_ne!(worker_a, worker_b);
    // The drain is now parked inside worker B. Stop the turn.
    test.codex.submit(Op::Interrupt).await?;
    let terminal = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_))
    })
    .await;
    // The turn reports what an ordinary interrupted turn reports: a TurnAborted with the Stop
    // reason, not a completion that hides the cancelled work.
    let EventMsg::TurnAborted(aborted) = terminal else {
        panic!("a stopped turn must end as an aborted turn: {terminal:?}");
    };
    assert_eq!(aborted.reason, TurnAbortReason::Interrupted);

    let outputs = recorded_outputs(&test).await;
    assert_one_output_per_call(&outputs, &["call-a", "call-b", "call-c"]);
    let batch: Vec<&str> = outputs.iter().map(|(id, _)| id.as_str()).collect();
    // Stop settles three things: the worker that had already completed, the worker that was
    // cancelled mid-join, and the queued call that was never dispatched. Every one of them already
    // has a `function_call` in history, so every one of them still gets exactly one output - the
    // queued one resolves through the native `aborted before dispatch` path without ever building a
    // tool call, which is what keeps the history legal for the turn that follows.
    assert_eq!(
        batch,
        vec!["call-a", "call-b", "call-c"],
        "one output per recorded call, in source order"
    );
    // A joined output carries the drain's own `status` field merged into the spawn handler's
    // result; a call that never reached dispatch carries the native abort stub and no status at all.
    let joined: Vec<&str> = outputs
        .iter()
        .filter(|(_, text)| text.contains("\"status\""))
        .map(|(id, _)| id.as_str())
        .collect();
    assert_eq!(
        joined,
        vec!["call-a", "call-b"],
        "only the two workers that were actually launched may report a joined result: {outputs:?}"
    );
    let worker_b_output = outputs
        .iter()
        .find(|(id, _)| id == "call-b")
        .expect("the joined call keeps one bounded output");
    assert!(
        worker_b_output.1.contains("interrupted") || worker_b_output.1.contains("uncertain"),
        "the stopped worker must be reported, not hidden: {}",
        worker_b_output.1
    );
    let worker_c_output = outputs
        .iter()
        .find(|(id, _)| id == "call-c")
        .expect("the queued call keeps one bounded output");
    assert!(
        worker_c_output.1.contains("aborted before dispatch"),
        "the queued call is cancelled without being dispatched: {}",
        worker_c_output.1
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "Stop must release the worker it cancelled"
    );
    assert!(
        followup.requests().is_empty(),
        "a stopped batch must not resume the parent"
    );
    // Every call already has its output, so the drain settled: the queued call C was closed
    // without ever launching a worker, and nothing is waiting on the subscription.
    assert_no_further_launch(&mut created);

    // A fresh turn must work after the barrier let go.
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, "second turn after stop"),
        sse(vec![
            ev_response_created("resp-after-stop"),
            ev_assistant_message("msg-after-stop", "fresh turn completed"),
            ev_completed("resp-after-stop"),
        ]),
    )
    .await;
    test.submit_text_turn("second turn after stop").await?;
    assert_eq!(test.thread_manager.list_thread_ids().await, vec![root_id]);

    Ok(())
}

/// Gate G7, the capacity half: a Stop that tears the drain down must still hand the worker's slot
/// back.
///
/// The drain defers a cancelled worker's release so the wait can never sit between two recorded
/// outputs, which means the release can be cut short by the interruption grace. This test pins what
/// that leaves behind: every recorded call answered, and the *next* turn's spawn admitted at
/// capacity one. A V1 registry slot the teardown never freed answers that spawn with the capacity
/// error instead of starting a worker, so this is the test that fails if the deferred release is
/// dropped on the floor rather than completed by the abort path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_stop_releases_capacity_for_the_next_turn() -> Result<()> {
    let server = start_mock_server().await;
    // Only the stopped turn's own response is mounted: a batch that Stop settled must never resume
    // its parent, and leaving no follow-up mock mounted means a resumed parent would have nothing
    // to answer it - instead of quietly borrowing the next turn's mock two turns later.
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            body_contains(request, STOP_PROMPT) && call_output_ids(request).is_empty()
        },
        sse(vec![
            ev_response_created("resp-serial-stop-then-next"),
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            ev_completed("resp-serial-stop-then-next"),
        ]),
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_worker_stall(&server, TASK_B, "call-b").await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(STOP_PROMPT).await?;

    let worker_a = next_created(&mut created).await;
    let worker_b = next_created(&mut created).await;
    assert_ne!(worker_a, worker_b);
    test.codex.submit(Op::Interrupt).await?;
    let terminal = wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_))
    })
    .await;
    assert!(
        matches!(terminal, EventMsg::TurnAborted(_)),
        "a stopped turn must end as an aborted turn: {terminal:?}"
    );

    // Two calls were recorded and both are answered even though the drain never reached the end of
    // its loop, and the worker the Stop cancelled is gone from the tree.
    let outputs = recorded_outputs(&test).await;
    assert_one_output_per_call(&outputs, &["call-a", "call-b"]);
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the Stop must free the worker it cancelled, not leave it holding the only slot"
    );
    assert_no_further_launch(&mut created);

    // A fresh turn spawns again at capacity one. Its task text is unique, so the worker mock cannot
    // answer the parent's request by accident.
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| body_contains(request, NEXT_TURN_PROMPT),
        sse(vec![
            ev_response_created("resp-next-turn"),
            spawn_call("call-d", TASK_D),
            ev_completed("resp-next-turn"),
        ]),
    )
    .await;
    mount_worker_answer(&server, TASK_D, "call-d", ANSWER_D).await;
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| has_call_output(request, "call-d"),
        sse(vec![
            ev_response_created("resp-next-turn-followup"),
            ev_assistant_message("msg-next-turn", "the next turn got its worker"),
            ev_completed("resp-next-turn-followup"),
        ]),
    )
    .await;
    test.submit_text_turn(NEXT_TURN_PROMPT).await?;

    let worker_d = next_created(&mut created).await;
    assert_ne!(worker_a, worker_d);
    assert_ne!(worker_b, worker_d);
    assert_no_further_launch(&mut created);

    let outputs = recorded_outputs(&test).await;
    assert_one_output_per_call(&outputs, &["call-a", "call-b", "call-d"]);
    let text = outputs
        .iter()
        .find(|(id, _)| id == "call-d")
        .map(|(_, text)| text.clone())
        .unwrap_or_default();
    assert!(
        !text.contains(CAPACITY_ERROR),
        "the stopped batch leaked its worker slot: {text}"
    );
    assert!(
        text.contains("completed") && text.contains(ANSWER_D),
        "the next turn's spawn must be admitted and joined: {text}"
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the next turn must release its worker too"
    );

    Ok(())
}

/// Gate G6 recovery: a worker that fails mid-batch gets a scoped error, its independent siblings
/// still run, and its capacity is not leaked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_failure_mid_batch_keeps_siblings_and_capacity() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            spawn_call("call-c", TASK_C),
        ],
        "call-a",
        "parent acknowledged a partial batch",
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_response_once_match(
        &server,
        worker_matcher(TASK_B, "call-b"),
        sse_response(sse_failed(
            "resp-worker-b-failed",
            "insufficient_quota",
            "worker quota exceeded",
        )),
    )
    .await;
    mount_worker_answer(&server, TASK_C, "call-c", ANSWER_C).await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(BATCH_PROMPT).await?;

    for _ in 0..3 {
        next_created(&mut created).await;
    }
    let requests = followup.requests();
    assert_eq!(requests.len(), 1, "the batch still resumes the parent once");
    assert_eq!(
        captured_output_ids(&requests[0]),
        vec!["call-a", "call-b", "call-c"]
    );
    let outputs = recorded_outputs(&test).await;
    let text = |id: &str| {
        outputs
            .iter()
            .find(|(recorded, _)| recorded == id)
            .map(|(_, text)| text.clone())
            .unwrap_or_default()
    };
    assert!(
        text("call-a").contains(ANSWER_A),
        "the first worker's result survives a later failure: {}",
        text("call-a")
    );
    assert!(
        text("call-b").contains("errored"),
        "the failed worker gets a scoped error: {}",
        text("call-b")
    );
    assert!(
        text("call-c").contains(ANSWER_C),
        "an independent sibling still runs after a failure: {}",
        text("call-c")
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "a failed worker must not leak its slot"
    );

    Ok(())
}

/// Regression half: the same batch on an ordinary session keeps today's behavior, where the
/// workers are dispatched eagerly and a later spawn does not wait for the first one to finish.
/// This is the mode gate made visible in both directions: nothing serial runs without the opt-in,
/// and native dispatch must not learn to wait either.
///
/// The discriminating assertion is causal: the second and third child threads have to appear inside
/// `EAGER_LAUNCH_SECS`, while the head worker's own inference is pinned open for
/// `HEAD_STALL_SECS`. A dispatcher that stopped to wait for the head worker could not produce those
/// creations inside the bound, because the fixture itself makes the head worker's completion
/// impossible that early - so the bound is derived from an observable the test controls, not from a
/// window of silence. The mirror half of this gate, that `serial_local` never launches ahead of the
/// head worker, is `serial_local_zero_eager_launches`, which races each further launch against the
/// head worker's own terminal turn event.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_native_mode_still_launches_eagerly() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            spawn_call("call-c", TASK_C),
        ],
        "call-a",
        "parent acknowledged the batch",
    )
    .await;
    // The head worker's inference is held open for HEAD_STALL_SECS, so it cannot have settled
    // inside EAGER_LAUNCH_SECS; that is what makes the bound below a proof rather than a guess.
    mount_worker_stall_for(
        &server,
        TASK_A,
        "call-a",
        Duration::from_secs(/*secs*/ HEAD_STALL_SECS),
    )
    .await;
    for (task, id, answer) in [(TASK_B, "call-b", ANSWER_B), (TASK_C, "call-c", ANSWER_C)] {
        mount_worker_answer(&server, task, id, answer).await;
    }

    let test = native_v1(/*max_threads*/ Some(8)).build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(BATCH_PROMPT).await?;

    let mut workers = vec![next_created(&mut created).await];
    while workers.len() < 3 {
        let launched = tokio::time::timeout(
            Duration::from_secs(/*secs*/ EAGER_LAUNCH_SECS),
            created.recv(),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "native mode stopped to wait: only {} of 3 workers existed inside {EAGER_LAUNCH_SECS}s, \
                 while the head worker's inference was held open for {HEAD_STALL_SECS}s",
                workers.len()
            )
        })
        .expect("thread-created subscription should stay open");
        workers.push(launched);
    }
    let unique: std::collections::HashSet<ThreadId> = workers.iter().copied().collect();
    assert_eq!(unique.len(), 3, "each spawn must get its own worker task");

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_further_launch(&mut created);

    // Ordinary dispatch still answers every call exactly once.
    let requests = followup.requests();
    assert_eq!(requests.len(), 1, "the parent is resumed once");
    assert_eq!(
        captured_output_ids(&requests[0]),
        vec!["call-a", "call-b", "call-c"]
    );

    Ok(())
}

/// Gate G6 at the drain level: the drain must join every worker it starts *and* release what that
/// worker held. The tests in `serial_local_lifecycle.rs` exercise the join and release primitives
/// directly but never set `subagent_execution_mode`, so none of them fails if the drain stops
/// calling them.
///
/// A drain that stopped joining leaves the spawn handler's own acknowledgment as the call's output:
/// no `status`, no `answer`. A drain that stopped releasing holds the V1 registry slot, so the
/// second spawn fails with the capacity error and the first worker is still live at the end.
/// Capacity is pinned to one so no second spawn can be admitted without a release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_drain_joins_and_releases_every_worker() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[spawn_call("call-a", TASK_A), spawn_call("call-b", TASK_B)],
        "call-a",
        "parent acknowledged both workers",
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_worker_answer(&server, TASK_B, "call-b", ANSWER_B).await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(BATCH_PROMPT).await?;

    let workers = [
        next_created(&mut created).await,
        next_created(&mut created).await,
    ];
    assert_ne!(workers[0], workers[1], "each call gets its own worker");

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_further_launch(&mut created);

    let requests = followup.requests();
    assert_eq!(requests.len(), 1, "a settled batch resumes the parent once");
    assert_eq!(captured_output_ids(&requests[0]), vec!["call-a", "call-b"]);

    let outputs = recorded_outputs(&test).await;
    assert_eq!(
        outputs
            .iter()
            .map(|(call_id, _)| call_id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-a", "call-b"],
        "every deferred call gets exactly one output"
    );
    for (call_id, answer) in [("call-a", ANSWER_A), ("call-b", ANSWER_B)] {
        let (_, text) = outputs
            .iter()
            .find(|(id, _)| id == call_id)
            .unwrap_or_else(|| panic!("no recorded output for {call_id}: {outputs:?}"));
        assert!(
            !text.contains(CAPACITY_ERROR),
            "{call_id} hit the capacity limit, so a worker was never released: {text}"
        );
        let parsed: Value = serde_json::from_str(text).unwrap_or_else(|err| {
            panic!("the output for {call_id} must stay the handler's JSON object: {text} ({err})")
        });
        assert_eq!(
            parsed.get("status").and_then(Value::as_str),
            Some("completed"),
            "the drain must join the worker it started, not only launch it: {text}"
        );
        assert_eq!(
            parsed.get("answer").and_then(Value::as_str),
            Some(answer),
            "the joined answer is the model's only copy of that worker's result: {text}"
        );
        assert!(
            parsed.get("agent_id").is_some_and(Value::is_string),
            "the spawn handler's own identity fields must survive the join: {text}"
        );
    }

    let live = test.thread_manager.list_thread_ids().await;
    let leaked: Vec<ThreadId> = live.into_iter().filter(|id| workers.contains(id)).collect();
    assert!(
        leaked.is_empty(),
        "the drain must release every worker it joined; these are still live: {leaked:?}"
    );

    Ok(())
}

/// Gate G6, V1: a serial worker's answer reaches the parent exactly once, as the drained
/// `function_call_output` under its call ID. The detached V1 completion watcher must not also
/// inject a `<subagent_notification>` fragment for the same completed worker into the resumed
/// request or the parent's history.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_v1_worker_result_is_delivered_once_without_a_notification() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[spawn_call("call-a", TASK_A)],
        "call-a",
        "parent acknowledged the V1 worker",
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(BATCH_PROMPT).await?;
    let _worker = next_created(&mut created).await;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_further_launch(&mut created);

    let requests = followup.requests();
    assert_eq!(
        requests.len(),
        1,
        "a settled V1 batch resumes the parent once"
    );
    let request_outputs: Vec<Value> = requests[0]
        .inputs_of_type("function_call_output")
        .into_iter()
        .filter(|item| item.get("call_id").and_then(Value::as_str) == Some("call-a"))
        .collect();
    assert_eq!(
        request_outputs.len(),
        1,
        "the resumed parent request carries exactly one output for call-a"
    );
    assert!(
        !requests[0].body_contains_text("<subagent_notification>"),
        "the V1 completion watcher duplicated the worker result into the parent request"
    );

    let outputs = recorded_outputs(&test).await;
    let call_a: Vec<(String, String)> = outputs
        .into_iter()
        .filter(|(call_id, _)| call_id == "call-a")
        .collect();
    assert_eq!(
        call_a.len(),
        1,
        "history must carry exactly one function_call_output for call-a"
    );
    let parsed: Value = serde_json::from_str(&call_a[0].1)
        .unwrap_or_else(|err| panic!("call-a output must stay a JSON object: {err}"));
    assert_eq!(
        parsed.get("status").and_then(Value::as_str),
        Some("completed"),
        "the drained output carries the joined status"
    );
    assert_eq!(
        parsed.get("answer").and_then(Value::as_str),
        Some(ANSWER_A),
        "the drained output carries the joined answer"
    );

    let history = history_with_tool_call_metadata(&test.codex).await;
    assert!(
        !history.iter().any(|item| match item {
            ResponseItem::Message { content, .. } => content.iter().any(|span| match span {
                ContentItem::InputText { text } | ContentItem::OutputText { text, .. } => {
                    text.contains("<subagent_notification>")
                }
                ContentItem::InputImage { .. } | ContentItem::InputAudio { .. } => false,
            }),
            _ => false,
        }),
        "parent history must not carry a completion-watcher notification for the serial worker"
    );

    Ok(())
}

/// Gate G6 on the V2 collaboration runtime. V2's completion path also writes a finished worker's
/// answer into the parent's mailbox, and the drain re-checks the mailbox between entries to decide
/// whether to keep admitting. Without suppression at the source, worker A's own completion mail
/// aborts the batch queued behind it and calls B and C are cut off mid-batch. Every other execution
/// test pins V1, which is how this stayed hidden.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_v2_batch_runs_every_spawn_once() -> Result<()> {
    let server = start_mock_server().await;
    let followup = mount_parent_batch(
        &server,
        BATCH_PROMPT,
        &[
            spawn_call_v2("call-a", TASK_A, "alpha"),
            spawn_call_v2("call-b", TASK_B, "beta"),
            spawn_call_v2("call-c", TASK_C, "gamma"),
        ],
        "call-a",
        "parent acknowledged the V2 batch",
    )
    .await;
    for (task, id, answer) in [
        (TASK_A, "call-a", ANSWER_A),
        (TASK_B, "call-b", ANSWER_B),
        (TASK_C, "call-c", ANSWER_C),
    ] {
        mount_worker_answer(&server, task, id, answer).await;
    }

    let test = serial_v2().build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(BATCH_PROMPT).await?;

    let worker_a = next_created(&mut created).await;
    let worker_a_thread = test.thread_manager.get_thread(worker_a).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_a_thread.as_ref()).await;
    let worker_b = next_created(&mut created).await;
    assert_ne!(worker_a, worker_b);
    let worker_b_thread = test.thread_manager.get_thread(worker_b).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_b_thread.as_ref()).await;
    let worker_c = next_created(&mut created).await;
    let unique: std::collections::HashSet<ThreadId> =
        [worker_a, worker_b, worker_c].into_iter().collect();
    assert_eq!(unique.len(), 3, "each V2 spawn gets its own worker");

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_further_launch(&mut created);

    let requests = followup.requests();
    assert_eq!(
        requests.len(),
        1,
        "a settled V2 batch resumes the parent exactly once"
    );
    assert_eq!(
        captured_output_ids(&requests[0]),
        vec!["call-a", "call-b", "call-c"],
        "a joined worker's completion mail must not stop admission of the rest of the batch"
    );
    assert!(
        requests[0].inputs_of_type("agent_message").is_empty(),
        "the joined answer must reach the model exactly once, as its call output: {:?}",
        requests[0].inputs_of_type("agent_message")
    );

    let outputs = recorded_outputs(&test).await;
    for (call_id, answer) in [
        ("call-a", ANSWER_A),
        ("call-b", ANSWER_B),
        ("call-c", ANSWER_C),
    ] {
        let (_, text) = outputs
            .iter()
            .find(|(id, _)| id == call_id)
            .unwrap_or_else(|| panic!("no recorded output for {call_id}: {outputs:?}"));
        let parsed: Value = serde_json::from_str(text).unwrap_or_else(|err| {
            panic!("the output for {call_id} must stay the handler's JSON object: {text} ({err})")
        });
        assert_eq!(
            parsed.get("status").and_then(Value::as_str),
            Some("completed"),
            "the V2 drain must join the worker it started: {text}"
        );
        assert_eq!(
            parsed.get("answer").and_then(Value::as_str),
            Some(answer),
            "the joined answer is the model's only copy of that worker's result: {text}"
        );
        assert!(
            parsed.get("task_name").is_some_and(Value::is_string),
            "the V2 task name the model uses for follow-up calls must survive the join: {text}"
        );
    }

    Ok(())
}

/// Fixture "failure in the middle, nested delegation, role overrides, huge results and adaptive
/// second batch" (plan Milestone 5), the adaptive-batch half: one turn whose *second* parent
/// request emits another batch. The first batch is drained and its outputs are handed back; the
/// model then asks for two more workers, which belong to a new per-attempt batch and must run in
/// the same turn, at capacity one, with every call answered exactly once.
///
/// Nothing here is a timing claim: the ordering is the race in `expect_no_launch_until_worker_ends`
/// (a launch that beat the head worker's own terminal turn event fails it), and every wait is
/// bounded by `COMPLETION_BOUND` or by `next_created`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_adaptive_second_batch_runs_in_source_order() -> Result<()> {
    let server = start_mock_server().await;
    // Parent, request 1: two spawns and nothing else.
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            body_contains(request, ADAPTIVE_PROMPT) && call_output_ids(request).is_empty()
        },
        sse(vec![
            ev_response_created("resp-adaptive-parent"),
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            ev_completed("resp-adaptive-parent"),
        ]),
    )
    .await;
    mount_worker_answer(&server, TASK_A, "call-a", ANSWER_A).await;
    mount_worker_answer(&server, TASK_B, "call-b", ANSWER_B).await;
    // Parent, request 2: the only request that carries call-a's output but not call-c's, i.e. the
    // resume after the *first* batch. It asks for two more workers.
    let second_parent = mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            has_call_output(request, "call-a") && !has_call_output(request, "call-c")
        },
        sse(vec![
            ev_response_created("resp-adaptive-second"),
            spawn_call("call-c", TASK_C),
            spawn_call("call-d", TASK_D),
            ev_completed("resp-adaptive-second"),
        ]),
    )
    .await;
    mount_worker_answer(&server, TASK_C, "call-c", ANSWER_C).await;
    mount_worker_answer(&server, TASK_D, "call-d", ANSWER_D).await;
    // Parent, request 3: resumed with all four outputs, and it answers for real.
    let third_parent = mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| has_call_output(request, "call-d"),
        sse(vec![
            ev_response_created("resp-adaptive-third"),
            ev_assistant_message("msg-adaptive-third", "both batches finished"),
            ev_completed("resp-adaptive-third"),
        ]),
    )
    .await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(ADAPTIVE_PROMPT).await?;

    // Batch one: A alone, then B alone.
    let worker_a = next_created(&mut created).await;
    let worker_a_thread = test.thread_manager.get_thread(worker_a).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_a_thread.as_ref()).await;
    let worker_b = next_created(&mut created).await;
    assert_ne!(worker_a, worker_b);
    let worker_b_thread = test.thread_manager.get_thread(worker_b).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_b_thread.as_ref()).await;

    // The first batch's two outputs are what produced the second batch: the resume reaches the wire
    // with only those two outputs, no worker of the first batch is still live at that moment, and
    // no third worker exists yet. A worker launch is downstream of this request being answered, so
    // an empty creation queue here is a causal statement, not a timed one.
    second_parent.wait_for_request(/*index*/ 0).await;
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the parent was resumed while a worker of the first batch still held a slot"
    );
    assert_no_further_launch(&mut created);
    let second_requests = second_parent.requests();
    assert_eq!(
        second_requests.len(),
        1,
        "the first batch resumes the parent exactly once"
    );
    assert_eq!(
        captured_output_ids(&second_requests[0]),
        vec!["call-a", "call-b"]
    );

    // Batch two: C alone, then D alone. A leaked slot would answer these spawns with the capacity
    // error instead of launching them, so `next_created` itself is the capacity assertion.
    let worker_c = next_created(&mut created).await;
    assert_ne!(worker_a, worker_c);
    assert_ne!(worker_b, worker_c);
    let worker_c_thread = test.thread_manager.get_thread(worker_c).await?;
    expect_no_launch_until_worker_ends(&mut created, worker_c_thread.as_ref()).await;
    let worker_d = next_created(&mut created).await;
    assert_ne!(worker_a, worker_d);
    assert_ne!(worker_b, worker_d);
    assert_ne!(worker_c, worker_d);

    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_no_further_launch(&mut created);

    // The turn ended with one follow-up after the second batch: four deferred calls, two parent
    // resumes, no retry loop.
    let third_requests = third_parent.requests();
    assert_eq!(
        third_requests.len(),
        1,
        "the second batch must resume the parent exactly once"
    );
    assert_eq!(
        captured_output_ids(&third_requests[0]),
        vec!["call-a", "call-b", "call-c", "call-d"],
        "the second resume carries every call of both batches, in source order"
    );

    let outputs = recorded_outputs(&test).await;
    assert_one_output_per_call(&outputs, &["call-a", "call-b", "call-c", "call-d"]);
    for (call_id, answer) in [
        ("call-a", ANSWER_A),
        ("call-b", ANSWER_B),
        ("call-c", ANSWER_C),
        ("call-d", ANSWER_D),
    ] {
        let text = outputs
            .iter()
            .find(|(id, _)| id == call_id)
            .map(|(_, text)| text.clone())
            .unwrap_or_default();
        assert!(
            !text.contains(CAPACITY_ERROR),
            "{call_id} hit the capacity limit: {text}"
        );
        assert!(
            text.contains("completed") && text.contains(answer),
            "{call_id} should carry its own joined result: {text}"
        );
    }
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "both batches must release every worker they joined"
    );

    Ok(())
}

/// Fixture "fast completion, delayed stream ending, steering, mixed tools, duplicate completion"
/// (plan Milestone 5), the steering half: the user steers the turn while the head worker's own
/// inference is still open, so the drain is provably parked inside that worker's join at the moment
/// the new input lands. The drain reads steering as a reason to stop admitting, so the queued calls
/// must be closed with their own outputs and never launched, and the turn must settle instead of
/// hanging or restarting the batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_steer_while_the_head_worker_runs_stops_admission() -> Result<()> {
    let server = start_mock_server().await;
    mount_sse_once_match(
        &server,
        move |request: &wiremock::Request| {
            body_contains(request, STEER_PROMPT) && call_output_ids(request).is_empty()
        },
        sse(vec![
            ev_response_created("resp-steer-parent"),
            spawn_call("call-a", TASK_A),
            spawn_call("call-b", TASK_B),
            spawn_call("call-c", TASK_C),
            ev_completed("resp-steer-parent"),
        ]),
    )
    .await;
    // Worker A's inference is held open for HEAD_STALL_SECS, so the drain cannot have reached the
    // second entry yet; nothing at all is mounted for B and C, which is what makes a launch of
    // either of them visible as a request the mock cannot answer rather than as a silent pass.
    mount_worker_stall_for(
        &server,
        TASK_A,
        "call-a",
        Duration::from_secs(/*secs*/ HEAD_STALL_SECS),
    )
    .await;

    let test = serial_v1(/*max_threads*/ Some(1)).build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.start_text_turn(STEER_PROMPT).await?;

    let worker_a = next_created(&mut created).await;
    let worker_a_thread = test.thread_manager.get_thread(worker_a).await?;
    wait_for_event_with_timeout(
        worker_a_thread.as_ref(),
        |event| matches!(event, EventMsg::TurnStarted(_)),
        COMPLETION_BOUND,
    )
    .await;

    // The steer, while the head worker is provably still running.
    test.codex
        .start_or_steer_turn(TurnInputRequest::user_input(vec![UserInput::Text {
            text: STEER_TEXT.into(),
            text_elements: Vec::new(),
        }]))
        .await?;

    let terminal = wait_for_event_with_timeout(
        &test.codex,
        |event| matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_)),
        Duration::from_secs(/*secs*/ HEAD_STALL_SECS + 15),
    )
    .await;

    let outputs = recorded_outputs(&test).await;
    let launched: Vec<ThreadId> = {
        let mut seen = vec![worker_a];
        while let Ok(thread_id) = created.try_recv() {
            seen.push(thread_id);
        }
        seen
    };
    let text = |id: &str| {
        outputs
            .iter()
            .find(|(recorded, _)| recorded == id)
            .map(|(_, body)| body.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        launched.len(),
        1,
        "the steer did not stop admission of the queued workers: {launched:?}"
    );
    assert_eq!(
        outputs
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-a", "call-b", "call-c"],
        "one output per recorded call: {outputs:?}"
    );
    assert!(
        text("call-a").contains("interrupted") || text("call-a").contains("uncertain"),
        "the worker that was running when the user steered must be reported: {}",
        text("call-a")
    );
    for id in ["call-b", "call-c"] {
        assert_eq!(
            outputs
                .iter()
                .filter(|(recorded, _)| recorded == id)
                .count(),
            1,
            "call {id} needs exactly one output: {outputs:?}"
        );
        assert!(
            text(id).contains("aborted before dispatch"),
            "{id} was queued behind the steer and must be closed without dispatch: {}",
            text(id)
        );
    }
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the head worker must be released even though the batch was cut short: {terminal:?}"
    );

    Ok(())
}

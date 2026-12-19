//! Serial-subagent lifecycle gates: join one child task, then release what it held.
//!
//! Backend-only (mock Responses) coverage for G3 (join primitive) and G4 (worker release) of
//! `docs/SERIAL_SUBAGENT_GATES.md`. Every assertion is a count, an observed thread ID or a
//! captured string; none of them wait on model prose.

use anyhow::Result;
use codex_config::config_toml::SubagentExecutionMode;
use codex_core::JoinOutcome;
use codex_core::WorkerRelease;
use codex_core::test_support::history_with_tool_call_metadata;
use codex_features::Feature;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::protocol::Op;
use core_test_support::responses::ResponseMock;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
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
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const V1_NAMESPACE: &str = "multi_agent_v1";
const V2_NAMESPACE: &str = "collaboration";
const FIRST_PROMPT: &str = "first serial batch";
const SECOND_PROMPT: &str = "second serial batch";
const FIRST_TASK: &str = "first worker task";
const SECOND_TASK: &str = "second worker task";
const FIRST_ANSWER: &str = "first worker final answer";
const SECOND_ANSWER: &str = "second worker final answer";
const CAPACITY_ERROR: &str = "limit reached";
/// A join must settle on its own. This bound only proves the join is not unbounded; the join
/// has internal bounds (park window plus terminate window) well inside it.
const JOIN_BOUND: Duration = Duration::from_secs(/*secs*/ 30);
/// Release waits for the child session loop to exit, so a stalled turn is aborted first. Bounded
/// here so a broken release fails this test instead of hanging the suite.
const RELEASE_BOUND: Duration = Duration::from_secs(/*secs*/ 20);
/// Long enough that a response that never arrives keeps the worker's turn running.
const STALLED_RESPONSE: Duration = Duration::from_secs(/*secs*/ 60);

fn body_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or(Value::Null)
}

fn body_contains(request: &wiremock::Request, text: &str) -> bool {
    body_json(request).to_string().contains(text)
}

fn has_call_output(request: &wiremock::Request, call_id: &str) -> bool {
    body_json(request)
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("function_call_output")
                    && item.get("call_id").and_then(Value::as_str) == Some(call_id)
            })
        })
}

/// Matcher for the worker's own request, kept disjoint from the parent mounts the way
/// `agent_execution.rs` does, so a test can stall or fail exactly one request.
fn worker_matcher(
    task: &'static str,
    parent_call_id: &'static str,
) -> impl Fn(&wiremock::Request) -> bool + Clone + Send + Sync + 'static {
    move |request: &wiremock::Request| {
        body_contains(request, task) && !has_call_output(request, parent_call_id)
    }
}

/// Mounts one parent turn: a single `spawn_agent` call, then the follow-up request carrying its
/// output. Returns the follow-up mock, whose recorded request holds the tool output.
async fn mount_parent_spawn_turn(
    server: &wiremock::MockServer,
    prompt: &'static str,
    call_id: &'static str,
    namespace: &'static str,
    arguments: Value,
) -> ResponseMock {
    let response_id = format!("resp-{call_id}");
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| {
            body_contains(request, prompt) && !has_call_output(request, call_id)
        },
        sse(vec![
            ev_response_created(&response_id),
            ev_function_call_with_namespace(
                call_id,
                namespace,
                "spawn_agent",
                &arguments.to_string(),
            ),
            ev_completed(&response_id),
        ]),
    )
    .await;

    let followup_id = format!("resp-{call_id}-followup");
    mount_sse_once_match(
        server,
        move |request: &wiremock::Request| has_call_output(request, call_id),
        sse(vec![
            ev_response_created(&followup_id),
            ev_assistant_message(&format!("msg-{call_id}"), "parent acknowledged the worker"),
            ev_completed(&followup_id),
        ]),
    )
    .await
}

/// Mounts the worker's own request: one final assistant message, unless a test overrides it.
async fn mount_worker_answer(
    server: &wiremock::MockServer,
    task: &'static str,
    parent_call_id: &'static str,
    answer: &'static str,
) {
    let response_id = format!("resp-worker-{parent_call_id}");
    mount_sse_once_match(
        server,
        worker_matcher(task, parent_call_id),
        sse(vec![
            ev_response_created(&response_id),
            ev_assistant_message(&format!("msg-worker-{parent_call_id}"), answer),
            ev_completed(&response_id),
        ]),
    )
    .await;
}

/// A V1 tree. `gpt-5.5` is pinned to the V1 runtime so the model catalog cannot silently select
/// V2. The capacity-one tests set `Config::agent_max_threads` (the V1 registry limit) to 1.
fn v1_builder() -> TestCodexBuilder {
    test_codex().with_model_info_override("gpt-5.5", |model| {
        model.multi_agent_version = Some(MultiAgentVersion::V1);
    })
}

/// A V2 tree with capacity for exactly one worker: `max_concurrent_threads_per_session` counts
/// the root, so two is the value that leaves one slot for a subagent.
fn v2_builder() -> TestCodexBuilder {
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
        })
}

async fn created_thread(created: &mut broadcast::Receiver<ThreadId>) -> ThreadId {
    tokio::time::timeout(Duration::from_secs(/*secs*/ 10), created.recv())
        .await
        .expect("a worker thread should be created")
        .expect("thread-created subscription should stay open")
}

/// Settles the join and fails the test, rather than hanging, if the join never returns.
async fn join_bounded(
    test: &TestCodex,
    worker: ThreadId,
    cancel: &CancellationToken,
) -> JoinOutcome {
    tokio::time::timeout(JOIN_BOUND, test.codex.join_agent_task(worker, cancel))
        .await
        .unwrap_or_else(|_| panic!("join for {worker} did not settle within {JOIN_BOUND:?}"))
}

async fn release_bounded(test: &TestCodex, worker: ThreadId) -> WorkerRelease {
    tokio::time::timeout(RELEASE_BOUND, test.codex.release_agent_worker(worker))
        .await
        .unwrap_or_else(|_| {
            panic!("release for {worker} did not complete within {RELEASE_BOUND:?}")
        })
        .expect("release should succeed")
}

/// A worker that completed before the join existed is still observed, and its answer text
/// survives the release that follows, because capture happens before teardown.
#[tokio::test]
async fn serial_local_join_captures_fast_completed_worker_before_release() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;

    let test = v1_builder().build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;
    let worker = test.thread_manager.get_thread(worker_id).await?;
    // Register the join only after the worker's terminal turn is already public: the join must
    // read the current status from its first snapshot instead of waiting for an update.
    wait_for_event(worker.as_ref(), |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;

    let outcome = join_bounded(&test, worker_id, &CancellationToken::new()).await;
    assert!(
        matches!(outcome, JoinOutcome::Completed { thread_id, .. } if thread_id == worker_id),
        "unexpected join outcome: {outcome:?}"
    );
    assert_eq!(outcome.answer(), Some(FIRST_ANSWER));
    assert_eq!(
        worker.agent_status().await,
        AgentStatus::Completed(Some(FIRST_ANSWER.to_string()))
    );
    assert!(
        test.thread_manager.get_thread(worker_id).await.is_ok(),
        "a completed worker stays live until it is released"
    );

    let release = test.codex.release_agent_worker(worker_id).await?;
    assert_eq!(
        release,
        WorkerRelease::Stopped {
            thread_id: worker_id
        }
    );
    assert_eq!(
        outcome.answer(),
        Some(FIRST_ANSWER),
        "the captured answer must survive release"
    );
    assert!(
        test.thread_manager.get_thread(worker_id).await.is_err(),
        "release must unload the worker runtime"
    );
    assert_eq!(test.thread_manager.list_thread_ids().await, vec![root_id]);

    Ok(())
}

/// A worker whose own inference request fails settles as an error with no answer text.
#[tokio::test]
async fn serial_local_join_reports_errored_worker_without_answer() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_response_once_match(
        &server,
        worker_matcher(FIRST_TASK, "call-first"),
        sse_response(sse_failed(
            "worker-failed",
            "insufficient_quota",
            "worker quota exceeded",
        )),
    )
    .await;

    let test = v1_builder().build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;

    let outcome = join_bounded(&test, worker_id, &CancellationToken::new()).await;
    assert!(
        matches!(outcome, JoinOutcome::Errored { .. }),
        "unexpected join outcome: {outcome:?}"
    );
    assert_eq!(outcome.answer(), None);
    assert_eq!(
        release_bounded(&test, worker_id).await,
        WorkerRelease::Stopped {
            thread_id: worker_id
        }
    );

    Ok(())
}

/// An ID this tree never registered is reported as missing, not as an invented result.
#[tokio::test]
async fn serial_local_join_of_unknown_worker_is_not_found() -> Result<()> {
    let server = start_mock_server().await;
    let test = v1_builder().build(&server).await?;
    let missing = ThreadId::new();

    let outcome = join_bounded(&test, missing, &CancellationToken::new()).await;
    assert_eq!(outcome, JoinOutcome::NotFound { thread_id: missing });
    assert_eq!(
        release_bounded(&test, missing).await,
        WorkerRelease::NotFound { thread_id: missing }
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![test.session_configured.thread_id]
    );

    Ok(())
}

/// Join plus release frees the V1 registry slot, so a capacity-one tree accepts the next worker
/// with no manual counter edits and no `AgentLimitReached`.
#[tokio::test]
async fn serial_local_v1_release_frees_capacity_one_for_the_next_worker() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;
    let second_followup = mount_parent_spawn_turn(
        &server,
        SECOND_PROMPT,
        "call-second",
        V1_NAMESPACE,
        json!({ "message": SECOND_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, SECOND_TASK, "call-second", SECOND_ANSWER).await;

    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.agent_max_threads = Some(1);
        })
        .build(&server)
        .await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();

    test.submit_text_turn(FIRST_PROMPT).await?;
    let first_worker = created_thread(&mut created).await;
    let first_outcome = join_bounded(&test, first_worker, &CancellationToken::new()).await;
    assert_eq!(first_outcome.answer(), Some(FIRST_ANSWER));
    assert_eq!(
        release_bounded(&test, first_worker).await,
        WorkerRelease::Stopped {
            thread_id: first_worker
        }
    );
    assert_eq!(test.thread_manager.list_thread_ids().await, vec![root_id]);

    test.submit_text_turn(SECOND_PROMPT).await?;
    let second_worker = created_thread(&mut created).await;
    assert_ne!(first_worker, second_worker);
    let spawn_output = second_followup
        .function_call_output_text("call-second")
        .expect("second spawn output");
    assert!(
        !spawn_output.contains(CAPACITY_ERROR),
        "second spawn hit the capacity limit: {spawn_output}"
    );
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);

    let second_outcome = join_bounded(&test, second_worker, &CancellationToken::new()).await;
    assert_eq!(second_outcome.answer(), Some(SECOND_ANSWER));

    Ok(())
}

/// Control for the gate above: a completed-but-unclosed V1 worker keeps its registry slot, so
/// the capacity error is what a join-and-release actually removes.
#[tokio::test]
async fn serial_local_v1_completed_worker_without_release_holds_capacity_one() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;
    let second_followup = mount_parent_spawn_turn(
        &server,
        SECOND_PROMPT,
        "call-second",
        V1_NAMESPACE,
        json!({ "message": SECOND_TASK, "fork_context": false }),
    )
    .await;

    let test = test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_config(|config| {
            config.agent_max_threads = Some(1);
        })
        .build(&server)
        .await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();

    test.submit_text_turn(FIRST_PROMPT).await?;
    let first_worker = created_thread(&mut created).await;
    let outcome = join_bounded(&test, first_worker, &CancellationToken::new()).await;
    assert_eq!(outcome.answer(), Some(FIRST_ANSWER));

    test.submit_text_turn(SECOND_PROMPT).await?;
    let spawn_output = second_followup
        .function_call_output_text("call-second")
        .expect("second spawn output");
    assert!(
        spawn_output.contains(CAPACITY_ERROR),
        "expected the capacity error without a release, got: {spawn_output}"
    );
    // Only the root and the unreleased worker remain.
    assert_eq!(test.thread_manager.list_thread_ids().await.len(), 2);
    let worker = test
        .thread_manager
        .get_thread(first_worker)
        .await
        .expect("the unreleased worker stays live");
    assert!(
        !worker.has_active_turn().await,
        "the joined worker is idle but still occupies the slot"
    );

    assert_eq!(
        release_bounded(&test, first_worker).await,
        WorkerRelease::Stopped {
            thread_id: first_worker
        }
    );
    assert_eq!(test.thread_manager.list_thread_ids().await, vec![root_id]);

    Ok(())
}

/// The same gate on the V2 runtime: after a join and a release the worker is no longer resident,
/// and the next worker takes the slot without an `AgentLimitReached`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_v2_release_frees_residency_for_the_next_worker() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V2_NAMESPACE,
        json!({ "message": FIRST_TASK, "task_name": "alpha", "fork_turns": "none" }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;
    let second_followup = mount_parent_spawn_turn(
        &server,
        SECOND_PROMPT,
        "call-second",
        V2_NAMESPACE,
        json!({ "message": SECOND_TASK, "task_name": "beta", "fork_turns": "none" }),
    )
    .await;
    mount_worker_answer(&server, SECOND_TASK, "call-second", SECOND_ANSWER).await;

    let test = v2_builder().build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();

    test.submit_text_turn(FIRST_PROMPT).await?;
    let first_worker = created_thread(&mut created).await;
    let first_outcome = join_bounded(&test, first_worker, &CancellationToken::new()).await;
    assert_eq!(first_outcome.answer(), Some(FIRST_ANSWER));
    assert!(
        test.thread_manager.get_thread(first_worker).await.is_ok(),
        "a settled V2 worker stays resident until released"
    );

    assert_eq!(
        release_bounded(&test, first_worker).await,
        WorkerRelease::Stopped {
            thread_id: first_worker
        }
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "release must free V2 residency and the execution guard"
    );

    test.submit_text_turn(SECOND_PROMPT).await?;
    let second_worker = created_thread(&mut created).await;
    assert_ne!(first_worker, second_worker);
    let spawn_output = second_followup
        .function_call_output_text("call-second")
        .expect("second spawn output");
    assert!(
        !spawn_output.contains(CAPACITY_ERROR),
        "second V2 spawn hit the capacity limit: {spawn_output}"
    );

    let second_outcome = join_bounded(&test, second_worker, &CancellationToken::new()).await;
    assert_eq!(second_outcome.answer(), Some(SECOND_ANSWER));

    Ok(())
}

/// An interrupted worker is not `final`, so the join settles it by checking that the aborted
/// turn released its slot instead of waiting for a status update that will never arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_join_interrupted_worker_does_not_hang() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    // The worker's inference request never returns, so its turn stays running until interrupted.
    mount_response_once_match(
        &server,
        worker_matcher(FIRST_TASK, "call-first"),
        sse_response(sse_completed("worker-stalled")).set_delay(STALLED_RESPONSE),
    )
    .await;

    let test = v1_builder().build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;
    let worker = test.thread_manager.get_thread(worker_id).await?;
    wait_for_event(worker.as_ref(), |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;
    assert_eq!(worker.agent_status().await, AgentStatus::Running);

    worker.submit(Op::Interrupt).await?;
    let outcome = join_bounded(&test, worker_id, &CancellationToken::new()).await;
    assert!(
        matches!(outcome, JoinOutcome::Interrupted { .. }),
        "unexpected join outcome for an interrupted worker: {outcome:?}"
    );
    assert_eq!(outcome.answer(), None);

    assert_eq!(
        release_bounded(&test, worker_id).await,
        WorkerRelease::Stopped {
            thread_id: worker_id
        }
    );
    assert!(
        test.thread_manager.get_thread(worker_id).await.is_err(),
        "release must unload the interrupted worker"
    );

    Ok(())
}

/// Cancelling the join stops waiting and stops the worker, so a serial batch cannot leave an
/// unowned worker running. A still-running child has no terminal status, so the outcome is
/// explicitly uncertain rather than a fabricated completion.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_join_cancellation_stops_waiting_on_a_running_worker() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_response_once_match(
        &server,
        worker_matcher(FIRST_TASK, "call-first"),
        sse_response(sse_completed("worker-stalled")).set_delay(STALLED_RESPONSE),
    )
    .await;

    let test = v1_builder().build(&server).await?;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;
    let worker = test.thread_manager.get_thread(worker_id).await?;
    wait_for_event(worker.as_ref(), |event| {
        matches!(event, EventMsg::TurnStarted(_))
    })
    .await;

    let cancel = CancellationToken::new();
    let joining = join_bounded(&test, worker_id, &cancel);
    tokio::pin!(joining);
    let outcome = tokio::select! {
        biased;
        outcome = &mut joining => outcome,
        _ = tokio::time::sleep(Duration::from_secs(/*secs*/ 1)) => {
            cancel.cancel();
            joining.await
        }
    };
    // Pinned: a child that was still *running* when the join was cancelled has no terminal
    // status, so the only honest report is `Uncertain` naming the status it was last seen in. A
    // regression that reports `Interrupted` here would claim the aborted turn had unwound when it
    // had not, which is exactly what the batch must not treat as a settled worker.
    assert!(
        matches!(
            &outcome,
            JoinOutcome::Uncertain { thread_id, last_status: Some(AgentStatus::Running) }
                if *thread_id == worker_id
        ),
        "a cancelled join on a running worker must report Uncertain(Running): {outcome:?}"
    );
    assert_eq!(outcome.answer(), None);
    assert!(
        test.thread_manager.get_thread(worker_id).await.is_err(),
        "a cancelled join must not leave the worker loaded"
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![test.session_configured.thread_id]
    );

    Ok(())
}

/// A V1 tree with the mode under test and capacity for exactly one worker. The other builders in
/// this file deliberately leave the mode off, because they exercise the join and release
/// primitives directly; a resume test needs the mode, because what is being replayed is a batch
/// that ran through the drain.
fn v1_serial_builder() -> TestCodexBuilder {
    v1_builder().with_config(|config| {
        config.subagent_execution_mode = SubagentExecutionMode::SerialLocal;
        config.agent_max_threads = Some(/*max_threads*/ 1);
    })
}

/// The `function_call_output` items this session has, as `(call_id, text)` in history order.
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

/// Fixture "default settings and existing limit of one" (plan Milestone 5), the resume half: a
/// session that ran a serial batch to completion, restarted from its own rollout. The restored
/// thread replays the batch as ordinary history - one output per original call - carries no live
/// worker, and still admits the next spawn at capacity one. A resume that re-registered a released
/// worker, or that replayed a call without its output, breaks here rather than in the panel: the
/// second spawn would come back with `limit reached` instead of a worker, or the replayed history
/// would be illegal for the model.
///
/// What this does **not** claim: that the batch semantics survive the restart. In THIS fixture
/// `resumed.config.subagent_execution_mode` comes back `Native` (asserted below) and the resumed
/// turn dispatches eagerly, because `TestCodexBuilder::prepare_config` swaps its `with_config`
/// mutators out (`test_codex.rs:1111`) on the first build, so reusing one builder for a restart
/// silently drops everything the test set by mutation - the mode included. That is a fixture
/// artifact, not production behaviour: the next test,
/// `serial_local_v1_resume_from_home_config_keeps_the_mode`, sources the same mode from
/// `config.toml` with a fresh builder and both the mode and the drain survive the restart. See
/// the G12 row of `docs/SERIAL_SUBAGENT_GATES.md`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_v1_resume_after_a_settled_batch_admits_the_next_worker() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;

    let mut builder = v1_serial_builder();
    let test = builder.build(&server).await?;
    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;
    assert_ne!(worker_id, root_id);
    assert_eq!(
        test.config.subagent_execution_mode,
        SubagentExecutionMode::SerialLocal,
        "the turn being replayed really ran in the mode under test"
    );
    assert_eq!(
        test.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the drain must have released the worker it joined"
    );
    let before = recorded_outputs(&test).await;
    assert_eq!(
        before.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
        vec!["call-first"],
        "one output for the settled call: {before:?}"
    );
    let first_text = before[0].1.clone();
    assert!(
        first_text.contains("completed") && first_text.contains(FIRST_ANSWER),
        "the joined result is what history carries: {first_text}"
    );

    // Restart the same session from its own rollout: a new runtime over the persisted history.
    let resumed = builder.restart(&server, &test).await?;
    assert_eq!(
        resumed.session_configured.thread_id, root_id,
        "the resume restores the same thread"
    );
    assert_eq!(
        resumed.config.subagent_execution_mode,
        SubagentExecutionMode::Native,
        "measured in THIS fixture: the builder's mutators were drained by the first build, so the \
         restart lost the mode; see this test's doc comment"
    );
    assert_eq!(
        resumed.thread_manager.list_thread_ids().await,
        vec![root_id],
        "a resumed session must not carry a live worker from the batch it replayed"
    );

    // The next spawn at capacity one. This is the assertion the resume could break: a slot the
    // restart resurrected answers the spawn with the capacity error instead of launching it.
    mount_parent_spawn_turn(
        &server,
        SECOND_PROMPT,
        "call-second",
        V1_NAMESPACE,
        json!({ "message": SECOND_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, SECOND_TASK, "call-second", SECOND_ANSWER).await;
    let mut resumed_created = resumed.thread_manager.subscribe_thread_created();
    resumed.submit_text_turn(SECOND_PROMPT).await?;
    let second_worker = created_thread(&mut resumed_created).await;
    assert_ne!(second_worker, worker_id);
    while let Ok(thread_id) = resumed_created.try_recv() {
        panic!("the resumed session launched a worker it has no call for: {thread_id}");
    }

    let outputs = recorded_outputs(&resumed).await;
    let ids: Vec<&str> = outputs.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["call-first", "call-second"],
        "the replayed call keeps exactly one output and the new call gets one: {outputs:?}"
    );
    let first_output = outputs
        .iter()
        .find(|(recorded, _)| recorded == "call-first")
        .map(|(_, body)| body.clone())
        .unwrap_or_default();
    assert!(
        first_output.contains("completed") && first_output.contains(FIRST_ANSWER),
        "the replayed call keeps the joined result the drain recorded: {first_output}"
    );
    let second_output = outputs
        .iter()
        .find(|(recorded, _)| recorded == "call-second")
        .map(|(_, body)| body.clone())
        .unwrap_or_default();
    assert!(
        !second_output.contains(CAPACITY_ERROR),
        "the next turn's spawn hit the capacity limit after the resume: {second_output}"
    );
    // Only its `agent_id` and nickname, not a joined `status`: the resumed turn ran without the
    // mode, which is what this test's doc comment records.
    assert!(
        second_output.contains("agent_id") && !second_output.contains("\"status\""),
        "the resumed turn dispatched its spawn the ordinary way: {second_output}"
    );
    let live_after = resumed.thread_manager.list_thread_ids().await;
    assert!(
        !live_after.contains(&worker_id),
        "the replayed batch's worker came back live: {live_after:?}"
    );

    Ok(())
}

/// The shipped way to turn the mode on: a key in `$CODEX_HOME/config.toml`, read by the real
/// config loader. `TestCodexBuilder::prepare_config` runs the same `ConfigBuilder` an app-server
/// process runs, pointed at the fixture's disposable home, so what lands in `Config` here is what
/// the panel's `Config` would hold - no in-memory mutation involved.
fn write_serial_local_config_toml(home: &std::path::Path) {
    std::fs::write(
        home.join("config.toml"),
        "[agents]\nsubagent_execution_mode = \"serial_local\"\nmax_concurrent_threads_per_session = 1\n",
    )
    .expect("write config.toml into the fixture CODEX_HOME");
}

/// `v1_builder()` with the mode and the capacity limit coming only from that file. The model
/// override stays a builder mutator because it pins which catalog entry the fixture may use; it
/// carries no part of the mode under test.
fn v1_serial_builder_from_home_config() -> TestCodexBuilder {
    test_codex()
        .with_model_info_override("gpt-5.5", |model| {
            model.multi_agent_version = Some(MultiAgentVersion::V1);
        })
        .with_pre_build_hook(write_serial_local_config_toml)
}

/// The same resume as `serial_local_v1_resume_after_a_settled_batch_admits_the_next_worker`, but
/// with the mode sourced the way a user sources it - `config.toml` in `CODEX_HOME` - and a
/// *fresh* builder for the resume, which is the shape of an app-server process restart.
///
/// It settles the open question behind that test's `Native` reading. A `TestCodexBuilder` drains
/// its `with_config` mutators inside `prepare_config` (`swap(&mut self.config_mutators, ..)`), so
/// reusing one builder for a restart silently drops everything that testbed set by mutation: the
/// `Native` there is an artifact of the fixture, not a statement about production. Here nothing
/// mutates the mode, so if the value survives a resume at all, it survives this.
///
/// Proven here, on the resolved `Config` and then on behaviour: the resumed thread's
/// `subagent_execution_mode` is still `SerialLocal`, and its spawn is dispatched by the drain, so
/// the recorded `function_call_output` carries the merged `status` and the worker's answer rather
/// than the spawn handler's bare acknowledgment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serial_local_v1_resume_from_home_config_keeps_the_mode() -> Result<()> {
    let server = start_mock_server().await;
    mount_parent_spawn_turn(
        &server,
        FIRST_PROMPT,
        "call-first",
        V1_NAMESPACE,
        json!({ "message": FIRST_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, FIRST_TASK, "call-first", FIRST_ANSWER).await;

    let test = v1_serial_builder_from_home_config().build(&server).await?;
    assert_eq!(
        test.config.subagent_execution_mode,
        SubagentExecutionMode::SerialLocal,
        "the real loader resolved `agents.subagent_execution_mode` out of config.toml"
    );
    assert_eq!(
        test.config.agent_max_threads,
        Some(/*max_threads*/ 1),
        "`agents.max_concurrent_threads_per_session = 1` resolved to one worker slot"
    );

    let root_id = test.session_configured.thread_id;
    let mut created = test.thread_manager.subscribe_thread_created();
    test.submit_text_turn(FIRST_PROMPT).await?;
    let worker_id = created_thread(&mut created).await;
    let first_before_resume = recorded_outputs(&test)
        .await
        .into_iter()
        .find(|(id, _)| id == "call-first")
        .map(|(_, body)| body)
        .unwrap_or_default();
    assert!(
        first_before_resume.contains("completed") && first_before_resume.contains(FIRST_ANSWER),
        "the batch ran through the drain before the restart: {first_before_resume}"
    );

    // A second builder over the same home: a new process would read the same config.toml.
    let mut resume_builder = v1_serial_builder_from_home_config();
    let resumed = resume_builder.restart(&server, &test).await?;
    assert_eq!(
        resumed.session_configured.thread_id, root_id,
        "the resume restores the same thread"
    );
    assert_eq!(
        resumed.config.subagent_execution_mode,
        SubagentExecutionMode::SerialLocal,
        "a config-sourced mode survives the resume"
    );
    assert_eq!(
        resumed.thread_manager.list_thread_ids().await,
        vec![root_id],
        "the resumed session carries no live worker from the batch it replayed"
    );

    // The behavioural half: the resumed turn's spawn must be drained, not dispatched eagerly.
    mount_parent_spawn_turn(
        &server,
        SECOND_PROMPT,
        "call-second",
        V1_NAMESPACE,
        json!({ "message": SECOND_TASK, "fork_context": false }),
    )
    .await;
    mount_worker_answer(&server, SECOND_TASK, "call-second", SECOND_ANSWER).await;
    let mut resumed_created = resumed.thread_manager.subscribe_thread_created();
    resumed.submit_text_turn(SECOND_PROMPT).await?;
    let second_worker = created_thread(&mut resumed_created).await;
    assert_ne!(second_worker, worker_id);

    let outputs = recorded_outputs(&resumed).await;
    let ids: Vec<&str> = outputs.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["call-first", "call-second"],
        "the replayed call keeps one output and the new call gets one: {outputs:?}"
    );
    let second_output = outputs
        .iter()
        .find(|(recorded, _)| recorded == "call-second")
        .map(|(_, body)| body.clone())
        .unwrap_or_default();
    assert!(
        !second_output.contains(CAPACITY_ERROR),
        "the resumed turn's spawn hit the capacity limit: {second_output}"
    );
    assert!(
        second_output.contains("agent_id")
            && second_output.contains("\"status\"")
            && second_output.contains("completed")
            && second_output.contains(SECOND_ANSWER),
        "the resumed turn's spawn went through the drain, so its output carries the joined \
         `status` and `answer`: {second_output}"
    );
    assert!(
        resumed
            .thread_manager
            .list_thread_ids()
            .await
            .contains(&root_id),
        "the drain released the worker it joined and left the root loaded"
    );

    Ok(())
}

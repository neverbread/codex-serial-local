use super::*;
use crate::StartThreadOptions;
use crate::ThreadManager;
use crate::session::step_context::StepContext;
use crate::session::tests::make_session_and_context;
use crate::tools::context::ToolPayload;
use codex_login::CodexAuth;
use codex_model_provider_info::built_in_model_providers;
use codex_protocol::AgentPath;
use codex_protocol::ToolName;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use codex_tool_call_id::ToolCallId;

fn call(name: &str, namespace: Option<&str>, call_id: &str) -> ToolCall {
    ToolCall {
        tool_name: ToolName::new(namespace.map(str::to_string), name),
        call_id: ToolCallId::from(call_id),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
        encrypted_function_args: None,
        native_call: None,
    }
}

fn entry(call: ToolCall, ordinal: usize, mail_blocked: bool) -> DeferredToolCall {
    DeferredToolCall {
        ordinal,
        kind: DeferredKind::Ordinary,
        cancel: CancellationToken::new(),
        // Never called by these tests: deferral must not construct anything. If it ever is, the
        // error keeps the compiler honest about the future's type without building an envelope.
        invoke: Box::new(|_allowed| {
            Box::pin(std::future::ready(Err(CodexErr::Fatal(
                "deferred entry must not be dispatched".to_string(),
            ))))
        }),
        child_slot: Arc::new(Mutex::new(None)),
        call,
        mail_blocked,
    }
}

fn batch() -> SerialBatch {
    batch_on(ThreadId::new())
}

fn thread_manager() -> ThreadManager {
    ThreadManager::with_models_provider_for_tests(
        CodexAuth::from_api_key("dummy"),
        built_in_model_providers(/* openai_base_url */ None)["openai"].clone(),
    )
}

/// A batch owned by a known thread, for the tests that look a batch up by the session it belongs
/// to (approval waits and model requests are attributed that way).
fn batch_on(thread: ThreadId) -> SerialBatch {
    SerialBatch::new(
        thread,
        Some("http://127.0.0.1:1".to_string()),
        CancellationToken::new(),
    )
}

/// Nothing is constructed by deferral: the closure inside an entry is only run by the drain, so a
/// sealed batch that was never drained proves zero dispatches happened.
///
/// Popping is not forgetting. The batch keeps a record of every call it handed the drain until that
/// call's output is in history, which is the ledger the abort path reads when a drain dies mid-loop;
/// a `Vec` taken out of the batch at seal time would have taken those calls down with the task.
#[test]
fn serial_local_batch_constructs_nothing_until_it_is_popped() {
    let batch = batch();
    let ran = Arc::new(AtomicBool::new(false));
    for id in ["call-a", "call-b", "call-c"] {
        assert!(batch.push(false, move |ordinal, mail_blocked| {
            let call = call("exec_command", None, id);
            entry(call, ordinal, mail_blocked)
        }));
    }

    assert!(
        !ran.load(Ordering::Acquire),
        "deferral must not run the closure"
    );
    assert_eq!(batch.len(), 3);
    assert!(!batch.sealed());

    assert_eq!(batch.seal(), 3, "sealing reports the calls the drain owes");
    let mut popped = Vec::new();
    while let Some(entry) = batch.pop_entry() {
        popped.push((entry.ordinal, entry.call.call_id.to_string()));
        // The drain's own way of saying "this one recorded nothing", which is what a fatally failed
        // dispatch does: the call stays owed and the next pop must not overwrite it.
        batch.abandon_current();
    }
    assert_eq!(
        popped,
        vec![
            (0, "call-a".to_string()),
            (1, "call-b".to_string()),
            (2, "call-c".to_string()),
        ],
        "ordinals and call IDs follow the order the response emitted the calls"
    );
    assert_eq!(batch.len(), 0);
    assert!(
        !ran.load(Ordering::Acquire),
        "the drain popping an entry must not dispatch it"
    );
    // Nothing recorded an output, so the batch still owes all three - including the two that were
    // popped past, which a plain queue hand-off would have lost.
    assert_eq!(batch.unsettled(), 3);
    let unsettled = batch.take_unsettled();
    assert_eq!(
        unsettled
            .iter()
            .map(|call| (call.ordinal, call.call_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "call-a"), (1, "call-b"), (2, "call-c")],
        "the ledger is in source order, whatever order the drain took them in"
    );
    assert_eq!(batch.unsettled(), 0, "and taking it is single-shot");
}

/// Sealing is one-shot: the batch can never be dispatched twice, and a late arrival after the
/// drain began is refused so the caller can dispatch it normally instead of dropping it.
#[test]
fn serial_local_batch_seals_once() {
    let batch = batch();
    batch.push(false, move |ordinal, mail_blocked| {
        entry(call("exec_command", None, "call-a"), ordinal, mail_blocked)
    });
    assert_eq!(batch.seal(), 1, "a seal counts what the batch owes");
    assert!(batch.sealed());
    assert!(batch.pop_entry().is_some());
    assert!(batch.pop_entry().is_none(), "a sealed batch drains once");
    assert_eq!(
        batch.seal(),
        1,
        "a second seal adds no calls, and the popped one is still owed"
    );
    assert!(
        !batch.push(false, move |ordinal, mail_blocked| {
            entry(
                call("exec_command", None, "call-late"),
                ordinal,
                mail_blocked,
            )
        }),
        "a call recorded after the seal must not be queued into a dead batch"
    );
    assert_eq!(batch.len(), 0);
    assert_eq!(
        batch.unsettled(),
        1,
        "the call it handed the drain is still unanswered"
    );
}

/// The child a spawn handler created is attributed to the entry the drain is dispatching, keyed by
/// the original call ID, written through that entry's own slot, and never moved by a later spawn.
///
/// This is the shape production takes, not a queue lookup: `pop_entry` makes one call current,
/// `register_child` publishes through the handle that entry carries, and only `settle_current`
/// releases it. An entry that has not reached the head of the queue must still hold no child.
#[test]
fn serial_local_batch_publishes_children_per_call() {
    let batch = batch();
    for id in ["call-a", "call-b"] {
        batch.push(false, move |ordinal, mail_blocked| {
            entry(
                call("spawn_agent", Some("multi_agent_v1"), id),
                ordinal,
                mail_blocked,
            )
        });
    }
    // The drain's view: the batch is sealed and hands over one entry at a time.
    assert_eq!(batch.seal(), 2);
    let first = ThreadId::new();
    let second = ThreadId::new();

    let a = batch.pop_entry().expect("the first recorded call");
    assert_eq!(batch.register_child(first).as_deref(), Some("call-a"));
    batch.end_entry(/*skipped*/ false);
    assert_eq!(
        *a.child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some(first),
        "the entry the drain dispatched carries its own child"
    );
    assert_eq!(
        batch.child_for("call-b"),
        None,
        "an entry that has not reached the head of the queue has no child"
    );

    let b = batch.pop_entry().expect("the second recorded call");
    assert_eq!(batch.register_child(second).as_deref(), Some("call-b"));
    batch.end_entry(/*skipped*/ false);
    batch.settle_current();

    assert_eq!(batch.child_for("call-a"), Some(first));
    assert_eq!(batch.child_for("call-b"), Some(second));
    assert_eq!(batch.child_for("call-missing"), None);
    assert_eq!(
        *a.child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some(first),
        "the second spawn must not move the first entry's child"
    );
    assert_eq!(
        *b.child_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        Some(second)
    );
    // A spawn that arrives while no entry is being dispatched is not attributable.
    assert_eq!(batch.register_child(ThreadId::new()), None);
    // A sealed batch takes no further entries, so a late arrival cannot be attributed either.
    assert!(batch.sealed());
    // The first call was never settled, so it is still owed an output even though its worker is
    // known; that is the record a teardown closes with the join's own interrupted wording.
    let owed = batch.take_unsettled();
    assert_eq!(owed.len(), 1, "only the unsettled call is owed: {owed:?}");
    assert_eq!(owed[0].call_id, "call-a");
    assert_eq!(owed[0].child, Some(first));
}

/// The drain died mid-loop. Every call it had recorded but not answered is still owed exactly one
/// output, and each one gets the result that actually exists for it: the settled call is closed, the
/// call whose handler had already answered keeps that result and gains the join's own status, and
/// the call that never left the queue keeps the native aborted stub. Nothing is invented and nothing
/// is answered twice.
#[test]
fn serial_local_teardown_answers_every_recorded_call_exactly_once() {
    let batch = batch();
    for id in ["call-a", "call-b", "call-c"] {
        batch.push(false, move |ordinal, mail_blocked| {
            let mut deferred = entry(
                call("spawn_agent", Some("multi_agent_v1"), id),
                ordinal,
                mail_blocked,
            );
            deferred.kind = DeferredKind::Spawn {
                version: MultiAgentVersion::V1,
            };
            deferred
        });
    }
    assert_eq!(batch.seal(), 3);

    // call-a: dispatched, joined, recorded. `settle_current` is what closes it.
    let _a = batch.pop_entry().expect("the first recorded call");
    let child_a = ThreadId::new();
    assert_eq!(batch.register_child(child_a).as_deref(), Some("call-a"));
    batch.end_entry(/*skipped*/ false);
    batch.settle_current();

    // call-b: the handler answered and the batch holds that result, but the join never ran. This is
    // the exact moment a forced teardown catches a drain.
    let _b = batch.pop_entry().expect("the second recorded call");
    let child_b = ThreadId::new();
    assert_eq!(batch.register_child(child_b).as_deref(), Some("call-b"));
    batch.note_current_output(&text_output(
        "call-b",
        r#"{"agent_id":"0198-thread"}"#,
        /*success*/ true,
    ));
    batch.end_entry(/*skipped*/ false);

    // call-c: never popped, so never dispatched.
    assert_eq!(
        batch.unsettled(),
        2,
        "the settled call is closed and the other two are still owed"
    );
    let owed = batch.take_unsettled();
    assert_eq!(
        owed.iter()
            .map(|call| (call.ordinal, call.call_id.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "call-b"), (2, "call-c")],
        "one owed record per unanswered call, in source order"
    );

    let outputs = owed
        .iter()
        .map(|call| {
            settled_output(
                call, /*file_backed_tool_audio*/ false, /*identity*/ None,
                /*hide_agent_metadata*/ false,
            )
        })
        .collect::<Vec<_>>();
    let ids = outputs
        .iter()
        .map(|envelope| match &envelope.item {
            ResponseItem::FunctionCallOutput { call_id, .. } => call_id.clone(),
            other => panic!("a settled call must carry a function call output: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec![Some("call-b".to_string()), Some("call-c".to_string())],
        "the output belongs to the call it answers"
    );

    let joined = envelope_output_text(&outputs[0]).expect("call-b keeps its handler output");
    let parsed: serde_json::Value =
        serde_json::from_str(&joined).expect("a joined worker result stays a JSON object");
    assert_eq!(
        parsed.get("agent_id").and_then(serde_json::Value::as_str),
        Some("0198-thread"),
        "the identity the model can address must survive a teardown: {joined}"
    );
    assert_eq!(
        parsed.get("status").and_then(serde_json::Value::as_str),
        Some("interrupted"),
        "the teardown names the join it never got to run: {joined}"
    );
    let queued = envelope_output_text(&outputs[1]).expect("call-c gets an output");
    assert_eq!(
        queued, "aborted before dispatch",
        "a call that never left the queue keeps the native stub"
    );
    assert_eq!(
        batch.unsettled(),
        0,
        "and taking the ledger settles it: the same call cannot be answered twice"
    );
}

/// A spawn whose handler registered its child but never returned its result still owes the model
/// the identity fields to address that child; the teardown rebuilds them from the registration and
/// keeps hidden V2 metadata hidden.
#[test]
fn serial_local_teardown_fallback_keeps_the_spawn_identity() {
    let child = ThreadId::new();
    let metadata = crate::agent::types::AgentMetadata {
        agent_id: Some(child),
        agent_path: Some(AgentPath::try_from("/root/explorer").expect("valid agent path")),
        agent_nickname: Some("explorer".to_string()),
        agent_role: Some("explorer".to_string()),
    };
    let fallback = |kind: DeferredKind,
                    metadata: Option<&crate::agent::types::AgentMetadata>,
                    hide| {
        let call = UnsettledCall {
            ordinal: 0,
            call_id: "call-a".to_string(),
            kind,
            child: Some(child),
            output: None,
            call: None,
        };
        let envelope = settled_output(&call, /*file_backed_tool_audio*/ false, metadata, hide);
        let text = envelope_output_text(&envelope).expect("fallback output has text");
        let parsed = serde_json::from_str::<serde_json::Value>(&text);
        (text, parsed)
    };

    let (text, v1) = fallback(
        DeferredKind::Spawn {
            version: MultiAgentVersion::V1,
        },
        Some(&metadata),
        /*hide*/ false,
    );
    let v1 = v1.unwrap_or_else(|_| panic!("V1 fallback must stay a JSON object: {text}"));
    assert_eq!(v1["agent_id"], child.to_string());
    assert_eq!(v1["nickname"], "explorer");
    assert_eq!(v1["status"], "interrupted");

    // Even without metadata the V1 thread id the handler would have returned is known.
    let (text, v1_without_metadata) = fallback(
        DeferredKind::Spawn {
            version: MultiAgentVersion::V1,
        },
        None,
        /*hide*/ false,
    );
    let v1_without_metadata = v1_without_metadata
        .unwrap_or_else(|_| panic!("V1 fallback must stay a JSON object: {text}"));
    assert_eq!(v1_without_metadata["agent_id"], child.to_string());
    assert!(v1_without_metadata["nickname"].is_null());
    assert_eq!(v1_without_metadata["status"], "interrupted");

    let (text, v2) = fallback(
        DeferredKind::Spawn {
            version: MultiAgentVersion::V2,
        },
        Some(&metadata),
        /*hide*/ false,
    );
    let v2 = v2.unwrap_or_else(|_| panic!("V2 fallback must stay a JSON object: {text}"));
    assert_eq!(v2["task_name"], "/root/explorer");
    assert_eq!(v2["nickname"], "explorer");
    assert_eq!(v2["status"], "interrupted");

    let (text, hidden) = fallback(
        DeferredKind::Spawn {
            version: MultiAgentVersion::V2,
        },
        Some(&metadata),
        /*hide*/ true,
    );
    let hidden = hidden.unwrap_or_else(|_| panic!("hidden V2 fallback must stay JSON: {text}"));
    assert_eq!(hidden["task_name"], "/root/explorer");
    assert!(
        hidden.get("nickname").is_none(),
        "nickname must stay hidden"
    );
    assert_eq!(hidden["status"], "interrupted");
}

/// A teardown releases the children of still-unsettled spawns even when the drain never got as far
/// as recording them in `pending_releases`, and a child already claimed there is released once.
#[tokio::test]
async fn serial_local_teardown_releases_children_of_unsettled_spawns() {
    for already_pending in [false, true] {
        let (mut session, turn_context) = make_session_and_context().await;
        let manager = thread_manager();
        let root = manager
            .start_thread(StartThreadOptions::new((*turn_context.config).clone()))
            .await
            .expect("root thread should start");
        session.services.local_agent_runtime =
            root.thread.session.services.local_agent_runtime.clone();
        let session = Arc::new(session);
        let turn_context = Arc::new(turn_context);
        let batch = Arc::new(SerialBatch::new(
            ThreadId::new(),
            None,
            CancellationToken::new(),
        ));
        assert!(batch.push(false, |ordinal, mail_blocked| {
            let mut deferred = entry(
                call("spawn_agent", Some("multi_agent_v1"), "call-a"),
                ordinal,
                mail_blocked,
            );
            deferred.kind = DeferredKind::Spawn {
                version: MultiAgentVersion::V1,
            };
            deferred
        }));
        assert_eq!(batch.seal(), 1);
        let _current = batch.pop_entry().expect("the recorded call");
        let child = ThreadId::new();
        assert_eq!(
            batch.register_child(child).as_deref(),
            Some("call-a"),
            "the child belongs to the current spawn call"
        );
        if already_pending {
            batch.note_pending_release(child, "call-a");
        }
        session.register_serial_batch(&batch);

        settle_interrupted_serial_batch(&session, &turn_context).await;
        let stats = batch.counters().snapshot(/*live*/ true);
        assert_eq!(
            stats.workers_released, 1,
            "a pending {already_pending}: the unsettled child must be released exactly once"
        );
        assert_eq!(batch.unsettled(), 0);
        assert_eq!(batch.pending_releases(), 0);
        let history = session.clone_history().await;
        let outputs = history
            .raw_items()
            .filter(|item| {
                matches!(
                    item,
                    ResponseItem::FunctionCallOutput {
                        call_id: Some(id),
                        ..
                    } if id == "call-a"
                )
            })
            .count();
        assert_eq!(
            outputs, 1,
            "the unsettled call still gets exactly one output"
        );
    }
}

/// A release attempt that finished without freeing the worker must not leave the worker pending for
/// a whole second `TERMINATE_WINDOW` in the end-of-batch loop; only a freed worker is counted.
#[test]
fn serial_local_finished_release_is_not_retried() {
    let batch = batch();
    let child = ThreadId::new();
    batch.note_pending_release(child, "call-a");
    assert_eq!(batch.pending_releases(), 1);
    batch.finish_worker_release(child, /*freed*/ false);
    assert_eq!(
        batch.pending_releases(),
        0,
        "a leaked release has already spent its bounded wait"
    );
    assert!(
        batch.release_attempted(child),
        "teardown must not start a second wait for this child"
    );
    assert_eq!(
        batch.counters().snapshot(/*live*/ true).workers_released,
        0,
        "a leak is not a released worker"
    );

    batch.note_pending_release(child, "call-a");
    batch.finish_worker_release(child, /*freed*/ true);
    assert_eq!(batch.pending_releases(), 0);
    assert_eq!(
        batch.counters().snapshot(/*live*/ true).workers_released,
        1,
        "a freed worker is counted once"
    );
}

/// Only the collaboration spawn tool of this turn's runtime is a spawn: a third-party tool with a
/// similar name, a spawn from another namespace, and a runtime with no agents at all all keep
/// ordinary sequential dispatch.
#[test]
fn serial_local_spawn_kind_is_namespace_and_runtime_scoped() {
    let registered = true;
    assert_eq!(
        deferred_kind(
            &call("spawn_agent", Some("multi_agent_v1"), "c").tool_name,
            MultiAgentVersion::V1,
            "collaboration",
            registered,
        ),
        DeferredKind::Spawn {
            version: MultiAgentVersion::V1
        }
    );
    assert_eq!(
        deferred_kind(
            &call("spawn_agent", Some("collaboration"), "c").tool_name,
            MultiAgentVersion::V2,
            "collaboration",
            registered,
        ),
        DeferredKind::Spawn {
            version: MultiAgentVersion::V2
        }
    );
    // Same name, wrong namespace: an MCP or third-party tool of that name gets no join.
    assert_eq!(
        deferred_kind(
            &call("spawn_agent", Some("mcp__vendor"), "c").tool_name,
            MultiAgentVersion::V2,
            "collaboration",
            registered,
        ),
        DeferredKind::Ordinary
    );
    assert_eq!(
        deferred_kind(
            &call("spawn_agents", Some("multi_agent_v1"), "c").tool_name,
            MultiAgentVersion::V1,
            "collaboration",
            registered,
        ),
        DeferredKind::Ordinary
    );
    assert_eq!(
        deferred_kind(
            &call("spawn_agent", Some("multi_agent_v1"), "c").tool_name,
            MultiAgentVersion::Disabled,
            "collaboration",
            registered,
        ),
        DeferredKind::Ordinary
    );
    assert_eq!(
        deferred_kind(
            &call("spawn_agent", Some("collaboration"), "c").tool_name,
            MultiAgentVersion::V2,
            "collaboration",
            /*registered*/ false,
        ),
        DeferredKind::Ordinary
    );
    assert_eq!(
        deferred_kind(
            &call("exec_command", Some("functions"), "c").tool_name,
            MultiAgentVersion::V1,
            "collaboration",
            registered,
        ),
        DeferredKind::Ordinary
    );
}

/// A worker answer is bounded and says so, because it becomes model-visible parent history.
#[test]
fn serial_local_worker_output_is_bounded_and_names_the_call() {
    let answer = "x".repeat(MAX_WORKER_ANSWER_CHARS + 500);
    let (text, success) = worker_result_text(
        "call-a",
        &JoinOutcome::Completed {
            thread_id: ThreadId::new(),
            answer: Some(answer),
        },
    );
    assert!(success);
    assert!(text.contains("call call-a completed"));
    assert!(text.contains("[answer truncated at"));
    assert!(text.chars().count() < MAX_WORKER_ANSWER_CHARS + 200);

    let (text, success) = worker_result_text(
        "call-b",
        &JoinOutcome::Errored {
            thread_id: ThreadId::new(),
            message: "worker quota exceeded".to_string(),
        },
    );
    assert!(!success);
    assert!(text.contains("call call-b errored: worker quota exceeded"));

    // Multi-byte answers must not be cut across a character boundary.
    let (text, _) = worker_result_text(
        "call-c",
        &JoinOutcome::Completed {
            thread_id: ThreadId::new(),
            answer: Some("é".repeat(MAX_WORKER_ANSWER_CHARS)),
        },
    );
    assert!(std::str::from_utf8(text.as_bytes()).is_ok());
}

/// The bound is in characters, as the constant and the truncation marker say, not UTF-8 bytes:
/// multi-byte answers keep the full budget instead of being cut into a fraction of it.
#[test]
fn serial_local_worker_answer_bound_counts_characters_not_bytes() {
    let emojis = "😀".repeat(3);
    let (kept, truncated) = truncate_chars(&emojis, 2);
    assert!(truncated);
    assert_eq!(kept, "😀😀", "two characters, not zero bytes' worth");
    assert_eq!(kept.chars().count(), 2);
    assert_eq!(kept.len(), 8);

    let (kept, truncated) = truncate_chars("é", 1);
    assert!(!truncated, "one character is at the limit, not over it");
    assert_eq!(kept, "é");

    let long = "😀".repeat(MAX_WORKER_ANSWER_CHARS + 1);
    let (kept, truncated) = truncate_chars(&long, MAX_WORKER_ANSWER_CHARS);
    assert!(truncated);
    assert_eq!(kept.chars().count(), MAX_WORKER_ANSWER_CHARS);
    assert_eq!(kept.len(), MAX_WORKER_ANSWER_CHARS * 4);
}

/// The joined result is composed onto the spawn handler's own output: the identity fields the model
/// uses later (`agent_id` in V1, `task_name` in V2) survive, hidden V2 metadata stays hidden, and
/// the join adds status, bounded answer and truncation information.
#[test]
fn serial_local_worker_output_keeps_the_handlers_identity_fields() {
    let completed = JoinOutcome::Completed {
        thread_id: ThreadId::new(),
        answer: Some("the worker answer".to_string()),
    };
    let (text, success) = worker_result_output(
        "call-a",
        &completed,
        Some(r#"{"agent_id":"0198-thread","nickname":"explorer"}"#),
    );
    assert!(success);
    let parsed: serde_json::Value =
        serde_json::from_str(&text).expect("a composed V1 result stays a JSON object");
    assert_eq!(parsed["agent_id"], "0198-thread");
    assert_eq!(parsed["nickname"], "explorer");
    assert_eq!(parsed["status"], "completed");
    assert_eq!(parsed["answer"], "the worker answer");
    assert_eq!(parsed["answer_truncated"], false);

    // V2 with hidden agent metadata: the join adds its own fields and no identity of its own.
    let (text, _) = worker_result_output("call-b", &completed, Some(r#"{"task_name":"/root/t1"}"#));
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("composed V2 result");
    assert_eq!(parsed["task_name"], "/root/t1");
    assert!(parsed.get("nickname").is_none() && parsed.get("agent_id").is_none());

    // A handler result that is not JSON keeps its text and still reports the join.
    let (text, success) = worker_result_output(
        "call-c",
        &JoinOutcome::Errored {
            thread_id: ThreadId::new(),
            message: "worker quota exceeded".to_string(),
        },
        Some("agent limit reached"),
    );
    assert!(!success);
    assert!(
        text.contains("agent limit reached") && text.contains("errored"),
        "the scoped handler error and the join status both have to be visible: {text}"
    );

    // A long answer is bounded, and the bound is reported rather than silent.
    let (text, _) = worker_result_output(
        "call-d",
        &JoinOutcome::Completed {
            thread_id: ThreadId::new(),
            answer: Some("x".repeat(MAX_WORKER_ANSWER_CHARS + 10)),
        },
        Some(r#"{"agent_id":"0198-thread"}"#),
    );
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("bounded composed result");
    assert_eq!(
        parsed["answer"].as_str().map(str::len),
        Some(MAX_WORKER_ANSWER_CHARS)
    );
    assert_eq!(parsed["answer_truncated"], true);
    assert!(
        parsed["agent_id"].is_string(),
        "identity survives truncation"
    );
}

/// Gate G11: the batch's own sanitized counters - what is queued, what is running, whether the
/// running one is waiting on an approval, and how many inference attempts it made against how many
/// generations the service actually started.
#[test]
fn serial_local_batch_counters_report_pending_running_and_approval_wait() {
    let thread = ThreadId::new();
    let batch = batch_on(thread);

    // Three calls recorded, none settled: the batch is all queue and no worker. They are spawn
    // entries, so the running label names a worker rather than a plain tool call.
    for id in ["call-a", "call-b", "call-c"] {
        batch.push(false, move |ordinal, mail_blocked| {
            let mut deferred = entry(
                call("spawn_agent", Some("multi_agent_v1"), id),
                ordinal,
                mail_blocked,
            );
            deferred.kind = DeferredKind::Spawn {
                version: MultiAgentVersion::V1,
            };
            deferred
        });
    }
    assert_eq!(batch.seal(), 3);
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(stats.recorded, 3, "{stats:?}");
    assert_eq!(stats.pending, 3, "{stats:?}");
    assert!(stats.sealed, "{stats:?}");
    assert_eq!(stats.running, None, "{stats:?}");
    assert_eq!(stats.service.as_deref(), Some("http://127.0.0.1:1"));

    // One running worker, two queued behind it. `pending` counts everything not terminal, so it
    // still holds the running entry: the pair of numbers that matters is `pending` and `running`,
    // and `settled + pending` never stops equalling `recorded`.
    let _first = batch.pop_entry().expect("the first recorded call");
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(stats.running.as_deref(), Some("spawn#0"), "{stats:?}");
    assert_eq!(stats.pending, 3, "{stats:?}");
    assert_eq!(stats.settled + stats.pending, stats.recorded, "{stats:?}");

    // The running worker enters an approval wait; a nested wait (the reviewer falling back to a
    // human prompt) must not read as a second approval wait, and must not clear the state early.
    let outer = note_approval_wait(thread).expect("the batch owns its session thread");
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(stats.approval_waits, 1, "{stats:?}");
    assert!(stats.approval_wait, "{stats:?}");
    let inner = note_approval_wait(thread).expect("still owned while the batch is live");
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(
        stats.approval_waits, 1,
        "nested waits are one wait: {stats:?}"
    );
    drop(inner);
    assert!(
        batch.counters().snapshot(true).approval_wait,
        "the outer wait is still open"
    );
    drop(outer);
    assert!(
        !batch.counters().snapshot(true).approval_wait,
        "the last wait closed"
    );

    // Two attempts, one generation the service answered: the retry-visible split gate G11 asks
    // for. Attribution comes from the gate, so these cannot drift from real admissions.
    batch.counters().note_generation_admitted();
    batch.counters().note_generation_admitted();
    batch.counters().note_generation_started();
    batch.counters().note_model_request_end();
    batch.counters().note_model_request_end();
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(stats.model_requests_started, 2, "{stats:?}");
    assert_eq!(stats.attempts, 2, "{stats:?}");
    assert_eq!(stats.generations_started, 1, "{stats:?}");
    assert_eq!(stats.model_requests_ended, 2, "{stats:?}");
    assert_eq!(stats.peak_active_generations, 2, "{stats:?}");
    assert!(
        stats.attempts > stats.generations_started,
        "an attempt the service never answered must stay visible: {stats:?}"
    );

    // The first entry settles, the second is skipped: settled counts both, skipped only one.
    batch.end_entry(/*skipped*/ false);
    batch.settle_current();
    let second = batch.pop_entry().expect("the second recorded call");
    assert_eq!(
        second.call.call_id.to_string(),
        "call-b",
        "the queue is still in source order behind the running entry"
    );
    batch.end_entry(/*skipped*/ true);
    batch.settle_current();
    let stats = batch.counters().snapshot(/*live*/ true);
    assert_eq!(stats.settled, 2, "{stats:?}");
    assert_eq!(stats.skipped, 1, "{stats:?}");
    assert_eq!(stats.pending, 1, "{stats:?}");
    assert_eq!(stats.running, None, "{stats:?}");
    assert_eq!(
        batch.unsettled(),
        1,
        "the history ledger tracks the one call still queued, not the two already recorded"
    );
}

/// Gate G11: the registry joins a batch to its session's thread, and a retired batch keeps
/// reporting from the bounded recent list instead of vanishing mid-diagnostic.
#[test]
fn serial_local_batch_counters_are_readable_by_thread_and_survive_the_batch() {
    let thread = ThreadId::new();
    let batch = batch_on(thread);
    assert!(
        counters_for_thread(thread).is_some(),
        "a live batch owns its session thread"
    );

    // A worker is claimed when the spawn handler has a thread ID, not when the drain reaches its
    // join: the worker's very first model request already belongs to the batch that launched it.
    batch.push(false, move |ordinal, mail_blocked| {
        let mut deferred = entry(
            call("spawn_agent", Some("multi_agent_v1"), "call-a"),
            ordinal,
            mail_blocked,
        );
        deferred.kind = DeferredKind::Spawn {
            version: MultiAgentVersion::V1,
        };
        deferred
    });
    assert_eq!(batch.seal(), 1);
    let _entry = batch.pop_entry().expect("the recorded call");
    let worker = ThreadId::new();
    assert_eq!(
        batch.register_child(worker).as_deref(),
        Some("call-a"),
        "the spawn is attributed to the entry at the head of the queue"
    );
    assert!(
        counters_for_thread(worker).is_some(),
        "a published worker reports through the batch that launched it"
    );

    // The worker is a full session and may run a batch of its own. That must not steal its
    // attribution: the launching batch is the queue the diagnostics are about.
    let worker_batch = batch_on(worker);
    assert_eq!(
        counters_for_thread(worker).map(|counters| counters.thread),
        Some(thread),
        "ownership of a worker outvotes the worker's own batch"
    );

    batch.end_entry(/*skipped*/ false);
    assert_eq!(
        counters_for_thread(worker).map(|counters| counters.thread),
        Some(worker),
        "when the entry that owned it ends, the worker answers for itself again"
    );
    assert_eq!(
        batch.counters().snapshot(/*live*/ true).workers_joined,
        1,
        "the worker it owned is counted once"
    );
    drop(worker_batch);
    assert!(
        counters_for_thread(worker).is_none(),
        "and once its own batch retires, nothing reports for it"
    );

    let batch_id = batch.counters().batch;
    assert!(
        serial_batch_stats()
            .iter()
            .any(|stat| stat.batch == batch_id && stat.live),
        "a live batch is in the read-only list"
    );
    drop(batch);
    assert!(
        counters_for_thread(thread).is_none(),
        "a retired batch stops attributing requests"
    );
    assert!(
        serial_batch_stats()
            .iter()
            .any(|stat| stat.batch == batch_id && !stat.live),
        "a retired batch still reports, from the bounded recent list"
    );
}

/// Gate G11: nothing the model, a tool or a header supplied can reach a counter. The payload the
/// call carries and the thread labels are the only text nearby, and none of it appears.
#[test]
fn serial_local_batch_counters_never_carry_call_content() {
    let thread = ThreadId::new();
    let batch = batch_on(thread);
    const PLANTED: &str = "PLANTED-PROMPT-MARKER-4c1f";
    let planted = ToolCall {
        tool_name: ToolName::plain("exec_command"),
        call_id: ToolCallId::from(PLANTED),
        payload: ToolPayload::Function {
            arguments: format!(r#"{{"cmd":"echo {PLANTED}"}}"#),
        },
        encrypted_function_args: None,
        native_call: None,
    };
    batch.push(false, move |ordinal, mail_blocked| DeferredToolCall {
        ordinal,
        kind: DeferredKind::Ordinary,
        cancel: CancellationToken::new(),
        invoke: Box::new(|_allowed| {
            Box::pin(std::future::ready(Err(CodexErr::Fatal(
                "deferred entry must not be dispatched".to_string(),
            ))))
        }),
        child_slot: Arc::new(Mutex::new(None)),
        call: planted,
        mail_blocked,
    });
    assert_eq!(batch.seal(), 1);
    let _entry = batch.pop_entry().expect("the recorded call");
    let wait = note_approval_wait(thread);
    let stats = batch.counters().snapshot(/*live*/ true);
    batch.end_entry(/*skipped*/ false);
    drop(wait);

    let rendered = format!("{stats:?}");
    assert!(
        !rendered.contains(PLANTED),
        "a counter must not carry prompt, argument or output text: {rendered}"
    );
    // Every trail entry is a label from the fixed vocabulary, never free text.
    const VOCABULARY: &[&str] = &[
        "record:",
        "start:",
        "end",
        "skip",
        "seal",
        "join",
        "release",
        "approval:wait",
        "approval:clear",
        "admit",
        "generation",
        "request:end",
    ];
    for event in &stats.recent {
        assert!(
            VOCABULARY.iter().any(|prefix| event.starts_with(prefix)),
            "unexpected trail entry {event:?}"
        );
        assert!(
            !event.contains(' '),
            "a trail entry is a label, never a payload: {event:?}"
        );
    }
}

/// History insertion is synchronous inside `record_step_items`, before the trailing rollout
/// persistence and observer awaits. A recording future cancelled at one of those awaits has already
/// answered the call, so the batch must no longer list it as owed and teardown must not record a
/// second copy of the same output.
#[tokio::test]
async fn serial_local_record_settles_before_the_trailing_observer_await() {
    let (mut session, turn_context) = make_session_and_context().await;
    let turn_context = Arc::new(turn_context);
    let batch = Arc::new(SerialBatch::new(
        ThreadId::new(),
        None,
        CancellationToken::new(),
    ));
    assert!(batch.push(false, |ordinal, mail_blocked| entry(
        call("exec_command", None, "call-a"),
        ordinal,
        mail_blocked,
    )));
    assert_eq!(batch.seal(), 1);
    let _current = batch.pop_entry().expect("the recorded call");
    let envelope = text_output("call-a", "recorded", true);
    batch.note_current_output(&envelope);
    session.register_serial_batch(&batch);

    let mut step = StepContext::for_test(Arc::clone(&turn_context));
    Arc::get_mut(&mut step)
        .expect("a fresh test step context is unshared")
        .serial_batch = Some(Arc::clone(&batch));

    // A full one-slot channel parks the raw-response observer send after the synchronous history
    // commit, holding the recording task at a later await.
    let (parked_tx, parked_rx) = async_channel::bounded(1);
    parked_tx
        .try_send(Event {
            id: "park".to_string(),
            msg: EventMsg::Warning(WarningEvent {
                message: "park the channel".to_string(),
            }),
        })
        .expect("the parking event occupies the only slot");
    session.tx_event = parked_tx;
    let mut session = Arc::new(session);
    let recording = tokio::spawn({
        let session = Arc::clone(&session);
        let step = Arc::clone(&step);
        let tool_cancellation = CancellationToken::new();
        async move {
            session
                .record_step_items(&step, vec![envelope], &tool_cancellation)
                .await;
        }
    });

    let mut committed = false;
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
        let history = session.clone_history().await;
        if history.raw_items().any(|item| {
            matches!(
                item,
                ResponseItem::FunctionCallOutput {
                    call_id: Some(id),
                    ..
                } if id == "call-a"
            )
        }) {
            committed = true;
            break;
        }
    }
    assert!(committed, "recording should commit the output to history");
    assert!(
        !recording.is_finished(),
        "the observer send should be parked"
    );
    recording.abort();
    let outcome = recording.await;
    assert!(
        outcome.is_err(),
        "the parked recording task should be cancelled"
    );
    assert_eq!(
        batch.unsettled(),
        0,
        "history holds the call's output, so the batch must already be settled"
    );

    // Let teardown's own recording finish immediately instead of parking on the same channel.
    let (drained_tx, drained_rx) = async_channel::unbounded();
    Arc::get_mut(&mut session)
        .expect("the recording task no longer shares the session")
        .tx_event = drained_tx;
    drop(parked_rx);
    settle_interrupted_serial_batch(&session, &turn_context).await;
    let history = session.clone_history().await;
    let outputs = history
        .raw_items()
        .filter(|item| {
            matches!(
                item,
                ResponseItem::FunctionCallOutput {
                    call_id: Some(id),
                    ..
                } if id == "call-a"
            )
        })
        .count();
    assert_eq!(
        outputs, 1,
        "teardown must not answer an already-recorded call a second time"
    );
    drop(drained_rx);
}

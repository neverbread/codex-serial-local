# Route record for serial foreground subagents

Originally traced at `654b4a3c8e` (upstream `fb14bc4c0c` plus docs-only
commits). Citations were re-anchored to the `codex-rs` tree at `9e277765a5` (2026-12-21),
which carries the serial-local implementation and the second-review fixes; HEAD
`b524200427` adds only harness-script changes under `tools/serial_local_dev/`
(no `codex-rs` file differs from `9e277765a5`). Paths are
relative to `codex-rs/` unless they name a repo-root path (`scripts/…`,
`.github/…`, `codex-cli/…`, `docs/…`). This began as the pre-edit verification
gate the plan requires; the serial-local implementation is now committed at
HEAD.

Status labels: **verified** = read directly from this checkout, cited.
**inferred** = reasoned from citations, not executed. Nothing here has been run:
no Rust toolchain is installed on the development machine.

## 1. The extension can drive this fork, but not with a bare binary

- The extension spawns exactly one process. `cliExecutable` is read, else
  `bin/windows-x86_64/codex.exe` under the extension URI; argv is
  `-c features.code_mode_host=true -c features.windows_sandbox_service=true
  app-server --analytics-default-enabled`
  (`out/extension.js` of `openai.chatgpt-26.1215.22330`, line 447 at cols 9359,
  7777, 12050). **verified**
- The fork accepts that argv: `cli/src/main.rs:636`, `:1384` (in-process
  `app-server`, no separate binary), feature keys at
  `features/src/lib.rs:1556`, `:1892`. **verified**
- The `initialize` handshake carries no `protocolVersion`; the fork's
  `app-server-protocol/src/protocol/v1.rs:27-91` matches field for field and has
  no `deny_unknown_fields`. Per-method drift degrades softly via
  `ks(err, method)` (`-32601` / "method not found" treated as unsupported);
  a spawn/exec failure is the only hard failure. **verified**
- Only 4 methods the extension calls are missing from the fork:
  `item/plan/requestImplementation`, `item/tool/requestOptionPicker`,
  `item/tool/requestSetupCodexContextPicker`, `model/stl`. **verified** by
  intersecting method strings in the extension JS with
  `app-server-protocol/src/protocol/common.rs`.
- The fork reports version `0.0.0` (`Cargo.toml:183-184`; repo-root
  `codex-cli/package.json:3` is `0.0.0-dev`), which the extension treats as a dev sentinel:
  `agents.enabled` and `features.multi_agent_v2.wait_agent_enabled` are kept,
  but 15 gated features are dropped, including the paginated thread timeline
  (`out/extension.js:1222:3622`, table at `:109:7692`, `:109:10365`).
  **verified**
- Blocker the plan does not mention: the extension forces
  `features.windows_sandbox_service=true` while the fork defaults it off. A lone
  `codex.exe` then fails the packaged-helper lookup, which is designed to fail
  rather than search PATH (`windows-sandbox-rs/src/helper_materialization.rs:34-77`,
  `windows-sandbox-service/src/provisioning.rs:104-106`). A usable override is a
  staged package layout: the `WINDOWS_BINARIES` set from
  `.github/workflows/rust-release-windows.yml:14`, a `codex-package.json`
  (`install-context/src/lib.rs:232-268` requires `layoutVersion: 1` and a
  matching `entrypoint`), and `codex-path/rg.exe`. The packaging script supports
  a prebuilt entrypoint: `scripts/codex_package/cli.py:133-137`
  (`--entrypoint-bin`), `scripts/codex_package/layout.py:41-92`. **verified**
- Spawn tools are on by default for an app-server session:
  `Feature::Collab` (`multi_agent`) `default_enabled: true`,
  `Feature::MultiAgentV2` `default_enabled: false`
  (`features/src/lib.rs:1996-2008`); selection at
  `core/src/config/mod.rs:1905-1941` with `agents_enabled` defaulting true
  (`:4543-4547`); registration at `core/src/tools/spec_plan.rs:1467` ->
  `:1828`, gate `:1008-1026`. **Default runtime is V1** (`spawn_agent`,
  `send_input`, `wait_agent`, `resume_agent`, `close_agent`, namespace
  `multi_agent_v1`). V2/V3 need the opt-in flag. **verified**
- Subagent activity already reaches the panel over existing events:
  `app-server-protocol/src/protocol/event_mapping.rs:188-204`
  (`SubAgentActivity`), `protocol/thread_history.rs:404-419` (event dispatch;
  `CollabAgentToolCall` item built at `:1019-1035`); the webview renders both
  (`out/extension.js:1222`, `webview/assets/async/381003.*.js`). No agent-specific
  RPC exists. **verified**
- Local provider config the extension inherits from the Codex home:
  `codex-rs/app-server/README.md:1307-1330`,
  `codex-rs/responses-api-proxy/README.md:16-21,52`, shape at
  `model-provider-info/src/lib.rs:154-199`. `docs/config.md` is a stub. **verified**

## 2. Where a batch can be deferred

- One funnel: every native call in a response passes through
  `core/src/stream_events_utils.rs:364` `handle_output_item_done`
  (tool arm `:375-554`); the sole call site is `core/src/session/turn.rs:4359-4370`
  and the sole push is `turn.rs:4371-4373` into `in_flight: FuturesOrdered`
  (`turn.rs:4009`). **verified**
- Deferral must stop **construction**, not polling:
  `ToolCallRuntime::handle_tool_call` is a sync fn returning a future
  (`core/src/tools/parallel.rs:138`, `:191`), so its body runs when the future is
  built at `stream_events_utils.rs:410`. Eager side effects: call-ID reservation
  `parallel.rs:199-205`, `admit_code_mode_send` `:207-212`,
  `executed_tool_calls.record_tool_call` `:213-218`, timing guards `:245-272`,
  observers `:273-282`, and `AbortOnDropHandle::new(tokio::spawn(..))` at
  `parallel.rs:325`, which starts the handler task immediately. **verified**
- `AfterCompleteResponse` buffering already exists upstream of the funnel:
  `core/src/client/response_delivery.rs:24,58-69,89-94,140-144,172-179`.
  Reusable buffers: `in_flight` `turn.rs:4009`, `completed_tools` `:4044`,
  `ResponseResampling::accepted_output` `core/src/guardian/response_resampling.rs:28`,
  `ActiveItem::Deferred` `turn.rs:4442`. **verified**
- Per-deferred-call data already exists: `ToolCall` (`core/src/tools/router.rs:56-63`)
  carries `tool_name`, `call_id`, `payload`, `native_call`; step context is
  `Arc<StepContext>` (`core/src/session/step_context.rs:42-91`); cancellation
  scope is the child token at `turn.rs:4317` / `stream_events_utils.rs:399`. **verified**
- The parent barrier already exists and is the join point: `turn.rs:4861-4890`
  (`begin_tool_blocking`, `drain_in_flight` `:3438-3462`), which runs after the
  valid/complete check at `:4065-4071` and before `let mut output = outcome?` at
  `:4905`. Next-request sites to hold back: `turn.rs:2335`, `:2383`, `:3952-3984`,
  `:4671`; turn loop `:605` -> `:731` -> `:795-797`; finalization
  `TurnCompletionHooks::finish` `:798-802`. Refcounted wait primitive already
  in use: `core/src/elicitation.rs:111-146` (`Pause` / `PauseGuard`, consumed by `wait_until_clear` at `:103-106`). **verified**
- Today a shell command between two spawns does **not** observe the first
  child's completion: all three handler tasks are spawned eagerly, and
  `spawn_agent` returns once the child thread exists
  (`core/src/thread_spawn.rs:103,125` -> `agent_control.spawn:136`); only
  recorded outputs are ordered. **verified**
- Steering / preemption / stop paths to respect: `step_context.preempt`
  (`session/mod.rs:5352`, watched at `turn.rs:2347-2353`,
  `core/src/session/input_queue.rs:464-484`), mailbox preemption
  `turn.rs:4380-4418`, `stopping_tools` `:4043,4098-4112`,
  `ResponseInterrupt::{Drain,Cancel}` `:4139,4407-4408,4825-4829`. **verified**

## 3. Joining a child task

- **No race-free whole-task-end notification exists.** The V1 detached watcher
  (`core/src/agent/control.rs:498-638`) is started only for non-V2 runtimes
  (`agent/control/spawn.rs:1045,1051`), is fire-and-forget (`:634`) and bails if
  `runtime.shutdown` is cancelled (`:526,544-548`). It subscribes after input
  admission, so a child unloaded in between is missed: `watch.rs:26` then
  `control.rs:410-419` returns `NotFound`, and `AgentInfo::Unloaded.status()` is
  `None` (`agent/api.rs:192,204-209`). `notify_parent_of_terminal_turn`
  (`agent/control/completion.rs:30-161`) is turn-scoped, V2/V3-only
  (`session/mod.rs:3132-3139`), skips completion mail for serial workers (`completion.rs:97-107`)
  and a completed V3 result (`:111`), and is best-effort (`:140-147,158-161`). "Whole task" is not a modeled state:
  `agent/status.rs:26-31` treats Completed/Errored/Shutdown/NotFound alike. **verified**
- The answer text lives in `AgentStatus::Completed(Option<String>)`
  (`protocol/src/protocol.rs:2073-2074`, sourced from
  `TurnComplete.last_agent_message` at `agent/status.rs:9-11`), reaches the
  parent via `AgentTurnOutcome.status` (`agent/api.rs:252-261`,
  built at `session/mod.rs:3196-3207`) and renders at
  `core/src/session_prefix.rs:20-42`. `Op::Shutdown` drives status to
  `Shutdown` and destroys it (`agent/status.rs:21`). Capture must precede
  shutdown. **verified**
- Reusable join piece: V1 `wait_agent` already handles an already-terminal child
  from the first snapshot (`tools/handlers/multi_agents/wait.rs:133-150`) and
  returns `(ThreadId, AgentStatus)` including answer text
  (`:311-324`), clamped by `MIN/MAX_WAIT_TIMEOUT_MS` (`:100-108`). V2 `wait`
  waits only on the parent's own activity and returns no child content
  (`tools/handlers/multi_agents_v2/wait.rs:66-93,144-171`). **verified**
- Three independent counters bound a worker, and they have different lifetimes:
  V1 `AgentRegistry.total_count` (`agent/registry.rs:31`, CAS `:342-358`,
  `reserve_spawn_slot` `:102-122`); V2 residency (`agent/control/residency.rs:166-217`,
  reclaimed automatically at the next spawn via `try_unload_one_resident`
  `:312-345`, and `Completed`/`Errored` are unloadable `:426-440`); V2 turn
  concurrency (`agent/control/execution.rs:23-31`, guard dropped with the task
  at `tasks/mod.rs:463-472,605`; V1 and root turns are never limited `:83-88`). **verified**
- **A completed-but-unclosed V1 child does not release its registry slot.** The
  only `release_spawned_thread` callers are the shutdown/close paths in
  `agent/control/legacy.rs:65,130,159,187` and `InternalAgentDied` recovery
  (`agent/control.rs:403`) — re-checked directly. So at capacity one the join
  must call shutdown or close itself. `shutdown_live_thread` flushes rollout and
  releases registration (`legacy.rs:17-68`); `close_agent` additionally writes
  `ThreadSpawnEdgeStatus::Closed` and cascades (`:92-102,108-119,124,134`);
  `close_unloaded_agent` frees a slot for an unloaded child (`:150-163`). **verified**
- Lock hazard for the join, re-checked directly: multi-agent handlers do not
  override `supports_parallel_tool_calls`, so the default `false` applies
  (`tools/src/tool_executor.rs:135-137`, resolved at
  `core/src/tools/registry.rs:792-795`, `tools/router.rs:292-296`), and
  `parallel.rs:347-359` therefore takes `lock.write()` (span
  `tool_dispatch.exclusive_lock`) and holds it across
  `dispatch_tool_call_with_state` (`:399`). **Awaiting a child inside the spawn
  handler blocks every sibling tool call in that step.** Separately,
  `pin_v2_residency` holds a read guard on `thread.residency_gate`
  (`agent/control/residency.rs:290-301`, held across delivery at
  `agent/control.rs:341-353`); eviction needs the write guard and returns
  `Busy` otherwise (`agent/control/residency.rs:54-56`), so a pin held across a join yields
  `AgentLimitReached{ResidencyCapacity}` for the next spawn. **verified**

## 4. One generation, process wide

- Every core generation funnels through
  `core/src/client.rs:3193` `open_model_response` (callers `turn.rs:3954`,
  `compact.rs:912`, `compact_remote_v2_attempt.rs`,
  `compact_remote_v2_installation.rs`), but three paths bypass it:
  `prewarm_websocket` (`client.rs:3103`, request at `:3120`, driven from
  `session/startup_prewarm.rs:567`), background compaction calling
  `ResponsesHttpExecutor::stream_responses_http` directly
  (`compact_remote_v2.rs:326-327`, executor `client.rs:2367`), and non-core
  clients: `client.rs:1235` `summarize_memories`, `memories/write/src/runtime.rs:332`
  (its own `ModelClient`, `:379`),
  `app-server-client/src/cloud_backend/thread_title.rs:159,177`,
  `ext/guardian-v2/src/async_scorer/sampler/connection_pool.rs:342`,
  `ext/guardian-v3/src/housekeeper_transport.rs:194,387`. The only functions all
  wire traffic crosses are `stream_responses_http` (`client.rs:2367`) and
  `stream_responses_websocket` (`:2637`). **verified**
- Release point: `OpenedModelResponse::deliver` (`client.rs:3449`) ->
  `map_response_events` (`:3505`) spawns the mapper task at `:3529` that owns
  `api_stream` (`:3544`, polled `:3560`), returns at `:3695`/`:3698` and drops
  the stream at EOF `:3706`, or exits via `consumer_dropped` (`:3550-3561`).
  The permit must move into that task, not into `SamplingStream` /
  `ResponseStream` (`client_common.rs:235,281-285`), whose `Drop` only cancels
  the mapper. Caller teardown: `turn.rs:4831` `drop(stream)`. **verified**
- Retries re-enter the same site: `responses_retry.rs:108` -> `turn.rs:2649-2650`
  `continue` -> `open_model_response` at `turn.rs:3954`; compaction re-entry at
  `compact.rs:311->912`, `compact_remote_v2.rs:366-367`. Acquire must sit inside
  the retried body. **verified**
- A `ModelClient` clone shares `Arc<ModelClientState>` (`client.rs:377,381`) so a
  semaphore there covers clones, but **not** child sessions: delegates
  (`core/src/codex_delegate.rs:119`) and guardian reviewers construct new
  clients at `session/session.rs:2059`; `codex_delegate_tests.rs:479,507`
  shows parent and child clients are independent. Process-wide host that
  already exists: `model-provider/src/shared_state.rs:44-47` `process_shared_state()`
  (`OnceLock`), reachable through `ModelClientState.provider`. **verified**
- Concrete deadlock pairs if the gate is blocking: parent sampling (`turn.rs:3954`
  to `:4831`) vs blocking Guardian review (`guardian/review_session.rs:933`);
  parent vs delegate turn; parent vs its reviewer's compaction
  (`review_session.rs:419`); foreground stream vs background compaction
  (`async_compaction.rs:55`, `:178`); live approval vs shadow reviewer
  (`guardian/shadow.rs:35`); prewarm held while the first turn consumes it
  (`startup_prewarm.rs:567`, `turn.rs:284`). **verified**
- Guardian route: `GuardianInferenceContext::for_config`
  (`core/src/guardian/inference.rs:51`, `configure_reviewer` `:60-70`) swaps in a
  different provider when `config.guardian_model_provider` is set. Same
  endpoint and model as the parent is achievable only with that unset; then
  review inherits the parent's provider (`guardian/review_session.rs:323-329`)
  and model choice comes from `resolve_review_model`
  (`guardian/reviewer_config.rs:200`) -> `select_review_model`
  (`ext/guardian-reviewer/src/model.rs:46,18`), with
  `build_guardian_review_session_config` forcing the parent's model
  (`reviewer_config.rs:56`). **verified**
- Cross-process: no inference gate exists, but a copyable OS advisory-lock
  pattern does — `rollout/src/writer_lock.rs:22-23,30,45,225` (`File::try_lock`
  at `:50,95`, drop-release guard at `:225`), plus `app-server-daemon/src/lib.rs:1302` and
  `app-server-transport/src/transport/unix_socket.rs:469`. **verified**

## 5. The one new setting

- `AgentsToml` is `config/src/config_toml.rs:807-844` with `enabled` `:812`,
  `max_concurrent_threads_per_session` `:817` (`#[serde(alias = "max_threads")]`,
  `#[schemars(range(min = 1))]`), and the struct carries
  `#[schemars(deny_unknown_fields)]` (`:807-808`). Field-add precedent for the
  enum: `ResponseProcessMode` `:750-759`. Alias table:
  `config/src/key_aliases.rs:21-24`. **verified**
- **Key collision is real.** `AgentsToml` ends with
  `#[serde(default, flatten)] pub roles: BTreeMap<String, AgentRoleToml>`
  (`:842-843`), role names are unvalidated (`agent-roles/src/loader.rs:147-163,251`),
  and the schema reflects it as `additionalProperties` on `AgentsToml`. A field
  named `execution_mode` makes an existing `[agents.execution_mode]` role fail
  to deserialize — hard error in the main parse, warning-only per layer
  (`loader.rs:39-45,175-187`). `schemars(deny_unknown_fields)` does not prevent
  this; `flatten` also hides keys from strict-field diagnostics
  (`config/src/strict_config.rs:101,311`). Use a non-colliding key:
  `subagent_execution_mode`, `thread_execution_mode` or `execution_policy`. **verified**
- Propagation: `ConfigToml.agents` (`config_toml.rs:511`) ->
  `Config::load_config_with_layer_stack` (`core/src/config/mod.rs:3701`), which
  reads `agents_enabled` `:4543-4547` and `agent_max_threads` `:4548-4551`, then
  `resolve_multi_agent_v2_config` `:4427` -> `:3060-3071` (feature wins, else
  `agents.*` **plus one for the root**, else default 4 at `:293`) ->
  `effective_agent_max_threads` `:1943-1957` (V2 subtracts one). Consumers:
  `agent/control/spawn.rs:1236-1240`, `agent/control/residency.rs:228,257-261`,
  `session/session.rs:1150`, `session/multi_agents.rs:56-58`; the only agent-side
  mention in `agent/host/admission.rs` is a doc comment (`:25-26`, hosting
  roles advertise the V2 key; no limit is read there). **The `+1`/`-1`
  arithmetic means "1" in TOML is not "1" internally.** `Config` field goes beside
  `agents_enabled` / `agent_max_threads` (`:1041-1049`), literal at `:5142-5144`; full-struct
  literals needing updates: `core/src/config/agent_config_tests.rs:40-55`,
  `thread-manager-sample/src/main.rs:347-353`. **verified**
- Schema: `just write-config-schema` -> `justfile:176-178`
  (`cargo run -p codex-config-schema --bin codex-write-config-schema`) writes
  `core/config.schema.json`; CI-enforced by the unit test
  `config_schema_matches_fixture` (`core/src/config/schema_tests.rs:14,35,40-54`).
  `just write-app-server-schema` (`justfile:180-182`) is not needed unless
  protocol types change — no typed `agents` keys exist in
  `app-server-protocol`. **verified**
- Validation error belongs beside the existing agent checks:
  `core/src/config/mod.rs:4552-4557` and `:4504-4511`, helper style
  `validate_multi_agent_v2_wait_timeout` `:3516-3530`. **verified**
- Surfaces that also write or list these keys:
  `core/src/config/edit.rs:244-268` (`ConfigEdit::SetSubagentLimit` writes
  `agents.*` or `features.multi_agent_v2.*`), `tui/src/debug_config.rs:61-64`
  with a snapshot, `core/src/feedback_config.rs:35`. Legacy
  `ConfigProfile` has no `agents` field (`config/src/profile_toml.rs:24-30`);
  `config/src/config_requirements.rs` has no `agents` handling at all, so
  managed/enterprise pinning of agent limits is net-new, not free. **verified**

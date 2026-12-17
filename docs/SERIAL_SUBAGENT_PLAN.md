# Serial foreground subagents for a single local model

Implementation plan for a fresh fork of [openai/codex](https://github.com/openai/codex). Source inspected at [fb14bc4c0c2b](https://github.com/openai/codex/commit/fb14bc4c0c2b1efced20db43222b42a312b6ad16). This document proposes a change. The new setting below does not exist in that revision.

## Handoff to the implementing agent

Start from the fork branch containing this file. Read the applicable repository instructions, compare HEAD to the inspected revision, and trace both native spawn handlers before editing. Keep the existing CLI and app-server as the integration points. Deliver the behavior in opt-in, independently testable commits. Keep default scheduling and permission behavior unchanged. Use a disposable Codex home, fake Responses endpoints and a scratch workspace for development.

**Target experience.** The parent emits ten ordinary spawn calls in one model response. Codex accepts the valid calls, runs one whole child task at a time in the original order, then resumes the parent with all ten outcomes. A tool call, intermediate message or permission wait does not finish a child. The user never needs to resubmit the nine waiting calls or prompt the parent to wait.

For example, A inspects the code, B changes it and C reviews the workspace. While B waits for a permission decision, the local Guardian may use the same inference slot. B resumes after that decision. C starts only after B has ended. The parent makes its next inference request after C finishes, with A, B and C's results. A child sees earlier workspace changes within its permissions. It does not automatically inherit other children's conversations. If B's instructions depend on A's answer, the parent can submit A alone, read the result, then form another batch.

### Acceptance contract

| Boundary | Required behavior |
| --- | --- |
| One parent response | FIFO admission by output order, one running child task, zero parent generation or turn finalization until the batch settles. |
| One local inference service | At most one active generation, including parent, children, local approval reviewer, retries and background work. Test across windows and processes. |
| Context | Retain the parent session and history. Allow independent child contexts, task-specific instructions and existing named roles. No dependence on a model-specific KV-cache snapshot. |
| Tool protocol | One bounded terminal result per original spawn call ID in source order. Failures are visible. Preserve cancellation and user control. |
| Inference routing | Use the explicitly selected local model and provider throughout. No silent cloud fallback. Retain sandbox, permissions, managed requirements and human review. |

A queue for tasks and a permit for individual inference requests solve different problems. A queue alone cannot protect a shared server. A permit alone still lets the parent or a sibling take the next turn while the current child is running a tool.

## Source map

Paths are relative to `codex-rs/`. These are starting points for tracing the actual checkout.

| Area | Inspect first | Why |
| --- | --- | --- |
| Configuration | `config/src/config_toml.rs`, `core/src/config/mod.rs`, `core/config.schema.json` | `AgentsToml` contains `max_concurrent_threads_per_session` with alias `max_threads`. V2 can override the limit and otherwise adds one for the root. `max_depth` applies to V1. |
| Capacity | `core/src/agent/registry.rs`, `core/src/agent/control/{spawn,execution,residency}.rs` | `reserve_spawn_slot` and `ensure_execution_capacity` can reject excess work. The V2 runtime limits subagents. Root generation, live registration, execution and residency have different lifetimes. |
| Dispatch | `core/src/stream_events_utils.rs`, `core/src/session/turn.rs`, `core/src/tools/parallel.rs` | `handle_output_item_done` records a call and constructs a tool future. `try_run_sampling_request` tracks `FuturesOrdered`, can poll when stopping tools, then drains results. Ordered delivery alone permits overlapping work. |
| Spawn tools | `core/src/tools/handlers/multi_agents/spawn.rs`, `multi_agents_v2/spawn.rs` and `multi_agents_spec.rs` in the same handlers tree | V1 acknowledges an agent ID. V2 returns a task name and optional metadata. Neither acknowledgment proves the child has finished. |
| Joining and cleanup | `core/src/agent/control/{watch,completion,legacy,interrupt}.rs` | Check `subscribe_status`, `notify_parent_of_terminal_turn`, `shutdown_live_agent` and `close_agent`. A best-effort mailbox notification is insufficient for a mandatory join. |
| Inference | `core/src/client.rs`, `core/src/session/mod.rs` | Follow streaming HTTP, WebSocket, prewarm, summarization and separate auxiliary clients to the actual request boundary. |
| Approval review | `core/src/guardian/reviewer_config.rs`, `ext/guardian-reviewer/src/model.rs` | Trace `resolve_review_model`, explicit Guardian inference, catalog preference and parent fallback. Confirm the actual transport route for each active review path. |

## Milestone 1 — Specify and enable the mode

Write a failing integration test first. Use a mocked parent response containing three native spawn calls with distinct IDs. Block A on a controllable latch and prove there is no request from B, C or the parent. Repeat at B and C. Run the same scenario against V1 and the V2 runtime. Trace any V3 paths using that runtime and test them or declare them unsupported with a clear error.

Add one proposed user setting alongside the existing agent configuration. Keep provider configuration in the existing trusted user profile. For a test with a verified local Responses-compatible endpoint, the intended agent section is

~~~toml
[agents]
enabled = true
execution_mode = "serial_local"
max_concurrent_threads_per_session = 1
~~~

- Default to native behavior when the setting is absent. Setting only the existing limit to one must retain current behavior. In serial mode make one active worker intrinsic, and reject conflicting explicit limits with an actionable error. Do not use the worker limit to cap pending requests. Preserve existing resource and validation limits.
- Add a typed field to `AgentsToml`, propagate through resolved configuration and agent sessions, and regenerate the config schema. Check collisions with the flattened map of custom agent roles, especially a pre-existing role named `execution_mode`. Pick a different key before release if needed. Verify profile resolution, managed settings and V2 overrides.
- Pin the effective local route from trusted user configuration. Reject attempts to change it from a project, role, spawn argument, resumed history or dynamic tool. Validate custom local server deployments through explicit user configuration. A provider name alone does not establish local execution. Preserve role capability reductions.
- Keep manual approval available. Choosing serial execution must never grant additional tools, relax the sandbox or turn on auto-review. Document the separate selection of `approvals_reviewer = "auto_review"` for users who opt in and have a compatible local reviewer.

## Milestone 2 — Defer dispatch and run a foreground batch

1. Introduce a response-scoped ordered collection of deferred tool calls in the parent sampling path. Store the original ID, ordinal, parsed native identity, payload, step context and cancellation scope. Record received items using existing history machinery. Defer any constructor that can start work. Preserve the current path for ordinary sessions.
2. Cover both streaming and `AfterCompleteResponse` processing. Reuse existing buffering and admission logic where possible. Seal only after a valid completed response. Respect user steering, preemption, cancellation and stopping-tools branches. Never execute a partial batch from a failed stream or dispatch it again on retry.
3. Finish or safely abort the parent transport and release its inference permit before draining calls. Preserve the order of ordinary tools mixed with spawns. For the first version, drain all direct tools sequentially in this mode. A command between two spawns must observe the first task's completion.
4. Dispatch through native parsing, hooks, policy, budget and permission checks. Detect the actual registered collaboration tools, including versioned namespaces. A third-party tool with a similar name must gain no special treatment. Allocate child threads and capacity only at the head of the queue.
5. After a successful native launch, await a terminal child outcome outside the tool dispatch lock. Never hold a registry, mailbox or global tool lock across the join. Keep progress events and cancellation live. Persist one ordered tool result and release the live capacity before starting the next worker.
6. Allow normal parent continuation only after every call settles. Do not depend on the model choosing `wait_agent`, a timeout expiring or a queue of messages becoming nonempty. Defer parent mailbox wakeups, speculative inference and finalization while the barrier is active.

~~~text
parent response completes → release model permit
for each accepted call in source order
    recheck cancellation, permissions and remaining budget
    ordinary tool → run it through native dispatch
    spawn → register completion, launch child, join, capture outcome, clean up
    record one bounded output under the original call ID
all calls settled → resume the same parent with ordered results
~~~

## Milestone 3 — Make completion and recovery reliable

- Register the join before the child can finish its first turn. Key it by parent turn, response, call ID and actual child turn. Retain the terminal outcome or use a race-free initial snapshot plus updates. Treat progress, tool completion, permission requests and idle time as nonterminal. Reconcile a closed subscription against authoritative state or fail explicitly.
- Capture the final answer or error before shutdown. Reuse native completion events for UI activity. Deliver managed results to the model exactly once, suppressing duplicate completion mail for those calls only. Update serial tool descriptions and output schemas with status, bounded text, truncation information and existing allowed metadata. Preserve V2 hidden metadata behavior. Treat results as untrusted content. Keep private reasoning and credentials out of outputs.
- Wait for the execution guard to drop. Verify that V1 registration is released even when the child completed without being explicitly closed. Reconcile V2 residency and retain history using native lifecycle operations. Check the difference between shutdown and permanent close. Avoid manual counter changes. A new worker at capacity one must start without polling or relying on the parent to close its predecessor.
- Use existing context budgeting and compaction. Reserve enough room for each status and call ID before truncating long answers. Never compact away one half of a call/output pair. The next parent request must include useful information about every child.
- Allow ad hoc specialists through task descriptions and supported role selection. Use fresh child context by default and honor supported explicit context requests within policy. Update `core/src/session/multi_agents.rs` and the native tool descriptions. Avoid writing permanent role files for one-off tasks.
- Initially limit delegation to the root in this mode. Enforce it in the runtime as well as tool exposure. A worker cannot enqueue descendants behind itself and then wait for them. Route follow-up turns through the same foreground join or return a clear unsupported-operation result. Audit indirect tool calls, messaging, agent jobs, detached execution and restore paths for escapes.

| Event | Required response |
| --- | --- |
| Invalid role, malformed call or disallowed override | Give that call a scoped error. Continue valid independent siblings. |
| Worker failure, budget exhaustion or deadline | Record the outcome, clean up and continue independent work only after safe release. Never silently repeat edits. |
| Guardian denial | Deny the action and let the same worker respond within the existing policy. Keep later workers queued. |
| User cancels the parent | Stop admission, cancel the current worker and any pending approval, mark queued work cancelled and prevent further inference for that turn. |
| Lost child state or uncertain server cancellation | Stop the batch and report affected IDs. Do not start another generation until safe. |
| Panel reconnect with live backend | Reattach to progress without reissuing tasks. |
| Backend restart | Reconcile protected history markers for admitted, started and finished calls. Mark unresolved work interrupted. Never replay an action that could already have changed the workspace. |

## Milestone 4 — Enforce one local generation

The batch owns a child task across tool calls. A separate shared permit covers only active model generation. A child waiting for a tool or Guardian holds its task position and releases the model permit.

1. Use a cancellation-aware, fair gate shared across clients and sessions in the process. Scope it to the physical inference service, including aliases and different model names served by the same device. For a one-server deployment a single shared permit is enough. Do not create a new semaphore per thread or cloned model client.
2. Acquire immediately before sending a generation request. Transfer permit ownership to the stream reader. Returning a stream handle, receiving a tool item or reading the first token is too early to release. Release on terminal completion and transport cleanup, before waiting for a tool, a child, a human or retry backoff. Prove no admission path waits on its own permit.
3. Audit HTTP streaming, WebSocket generation, retries, speculative requests, compaction, memory summaries, review, startup work and other model callers. Defer unnecessary background work. Route required work through the same gate or explicitly disable unsupported features in this mode. Avoid recursive acquisition in layered clients.
4. Cover separate app-server processes, CLI sessions and VS Code windows. Verify a one-generation server queue or use a shared local broker for cross-process exclusion. If the endpoint simply rejects a second request, queue before sending it. An OS lease can coordinate participating processes but cannot prove that an abandoned server generation has ended. Confirm abort or idle state before retries. State the guarantee for unrelated clients honestly.
5. Add sanitized counters for pending tasks, running worker, approval wait, request start/end and peak active generations. Keep raw prompts, authorization headers, file contents and command output out of diagnostics. Distinguish client attempts from generations actually started on the server.

### Local Guardian integration

Guardian judges eligible permission requests. A code-review specialist is an ordinary queued worker. These paths require different scheduling.

- Trace `build_guardian_review_session_config`, `GuardianInferenceContext::for_config`, `resolve_review_model` and `select_review_model`. Reuse existing local-compatible provider machinery. Check whether each active path uses a dedicated client or model catalog. Do not assume a config field in Rust is an exposed user setting.
- Resolve the local reviewer to the same explicit provider, endpoint, credentials and model as the selected parent. Check the actual route at request time. Reject conflicting remote preferences, fallback, cross-provider encrypted history or unsupported transports. If managed review requires an incompatible route, refuse the combination and explain the supported manual option. Do not bypass independent safety requirements.
- Preserve read-only investigation, evidence handling, policy checks, timeout, assessment parsing and restrictions on nested approvals. Treat unavailable, malformed and timed-out reviews conservatively under existing policy. Never convert review failure to approval. Local review alone guarantees neither inspection of every referenced script nor the correctness of a decision.
- While B waits, let its approval review use the freed model permit without competing for the coding-worker slot. Keep C queued. Exercise both synchronous and enabled asynchronous review paths. A suspended parent must not issue auxiliary calls that deadlock the join.
- Test with a local endpoint and an unreachable or recording cloud sentinel. Assert zero unexpected external inference attempts at startup, normal execution, review, retries and restore. Model routing alone does not restrict authorized network-capable tools, extensions or telemetry. Document those separately.

## Milestone 5 — Prove the behavior

Use deterministic fake Responses streams, latches and bounded timeouts. Capture task admission, actual thread starts, tool activity, approval, terminal events, cleanup, request boundaries and the next parent payload. Check order and counts in the test harness. Model prose and elapsed time are insufficient evidence.

| Fixture | Assertions |
| --- | --- |
| Single response containing 1, 3 and 10 calls | Exactly one output per ID, no capacity errors for valid calls, FIFO whole-task execution and no early parent request. |
| A blocks on a shell tool between generations | No B or parent inference while the model is free. User cancellation still works. |
| B needs local Guardian review | B releases inference, review completes, B continues, then C runs. Test allow, deny, malformed, timeout and outage. |
| Fast completion, delayed stream ending, steering, mixed tools, duplicate completion | No missed wakeup, early dispatch, command reordering, duplicate effect or stale result. |
| Failure in the middle, nested delegation, role overrides, huge results and adaptive second batch | Clear outcomes, no leaked permits, context preserved, route and permission limits intact. |
| Cancel while queued, streaming, awaiting approval or cleaning up | No orphan worker or surprise restart. A new turn succeeds after cleanup. |
| Two independent processes, aliases, retries and disconnects | Peak server generation count is one. Report overlapping attempts separately so a server queue cannot hide a client bug. |
| Default settings and existing limit of one | Existing behavior is preserved without the new opt-in. Exercise ordinary parallel tools, capacity errors and resume. |

From the repository root run `just write-config-schema` after type changes and inspect the diff. Use `just write-app-server-schema` only if protocol types change. Prefer existing activity events for progress. From `codex-rs/` run the applicable tests, starting with the following suggested commands. Name new unit tests with a `serial_local` prefix and verify each filter actually selects tests.

~~~sh
cargo test -p codex-core --lib serial_local
cargo test -p codex-core --lib agent::control
cargo test -p codex-core --lib guardian
cargo test -p codex-guardian-reviewer
cargo test -p codex-config
cargo build -p codex-cli --bin codex
~~~

Also run the new integration tests through their registered Cargo test target, affected app-server tests and repository formatting checks. Record exact commands, skipped tests, failures and platform limitations. Keep tests independent of local credentials. No tests are claimed by this plan.

## VS Code acceptance and rollback

1. Use a development CLI built from the same fork commit as the app-server. Start with a disposable user profile, separate `CODEX_HOME`, isolated workspace and mock endpoints. Confirm normal direct CLI and app-server startup before testing the extension.
2. Check the installed Codex extension's support for the development `chatgpt.cliExecutable` override. Point it to the absolute path of the custom executable in the isolated profile, restart the extension host and verify the actual process path and app-server handshake. If the installed extension cannot use the build, report the compatibility gap. Do not overwrite the bundled binary.
3. Confirm queue progress and stop controls through the panel. Use native activity events when possible. Show queued requests without fabricating thread IDs. Test an approval while a child is running. Verify that one panel turn and one separate CLI process sharing the endpoint cannot overlap generations.
4. For an authorized local-model smoke test, place three distinct marker files in a throwaway workspace. Ask the parent to issue three native spawn calls in one response, each reading one file, then report all three markers. Inspect the history to verify that one response really contained three calls. Three separate single-spawn responses do not exercise batch admission. If the adapter cannot express multiple calls, document it and consider a separate array-valued tool using the same scheduler.
5. Restore the previous profile and executable selection, stop the development backend and verify normal startup. Keep the stable installation and user credentials unchanged.

**Handback.** Provide reviewable commits for configuration and tests, the queue and completion barrier, shared inference and reviewer routing, then integration and documentation. Include a sanitized event timeline, the observed client and server peaks, target OS and extension version, and a clear distinction between mocked, real-model and actual VS Code coverage. Keep the feature opt-in until both the full-batch barrier and the one-generation limit have been demonstrated.

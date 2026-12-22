# Gate ledger for the serial-subagent plan

Supervisor's working breakdown of `SERIAL_SUBAGENT_PLAN.md`. The plan's five
milestones are the right scope but the wrong decomposition: two of them are
ordered against their real dependencies, the load-bearing primitive is missing
from the plan entirely, and four gates the plan assumes are true are not true
yet. This file is the plan of record for execution order and exit criteria.

Evidence for every claim below: `docs/SERIAL_SUBAGENT_TRACE.md`.

## Verdict: yes, more gates

Added (absent from the plan):

1. **G0 build capability** — the plan's development checks assume `cargo`, `just`
   and `bazel` exist. On this machine there is no Rust toolchain at all, no
   `just`, no `bazel`, no `pnpm`. VS Build Tools 2022 with MSVC 14.41 is present,
   so a native build is possible, but nothing has ever been compiled here
   (`codex-rs/target/` does not exist). Every "write a failing test first" step
   in the plan is unverifiable until this gate passes.
2. **G2 packaged-binary spike** — the plan's "first verify the extension can run
   the fork" is not sufficient as written. The extension always launches the
   override with `features.windows_sandbox_service=true`, and the fork's
   helper-materialization is designed to fail rather than search PATH when
   packaged helpers are missing. A bare `target/debug/codex.exe` will not work.
   The override needs a staged package layout (helper binaries +
   `codex-package.json` + `codex-path/rg.exe`) built around the fork binary with
   `--entrypoint-bin`. This is the single highest-risk gate: if it fails, the
   extension-only acceptance contract is unreachable and scheduler work is waste.
3. **G3 join primitive** — the plan's Milestone 2 step 5 says "await a terminal
   child outcome" as if the await exists. It does not. There is no race-free
   whole-task-end signal, "whole task" is not a modeled state, and the child's
   answer text is destroyed by shutdown. The plan puts this in Milestone 3, after
   the drain loop that needs it. It is a prerequisite, not a follow-up.
4. **G5 worker release** — at capacity one, a completed V1 child does **not**
   release its registry slot; only shutdown/close does. So the drain loop cannot
   start worker two until release is explicit. The plan asks for exactly this
   behavior ("a new worker at capacity one must start without polling or relying
   on the parent to close its predecessor") but files it under recovery, where it
   reads as later work.

Re-sequenced:

- **M3's join and release come before M2's drain loop**, not after. M1 (config)
  and M2's deferral half are independent of both, so they go first.
- **M4's inference permit is split in two**: the in-process gate can be built
  and tested here; cross-process exclusion (two VS Code windows, two app-server
  processes) needs either a server-side queue or a shared local broker and
  cannot be honestly verified without a real local model. It is its own gate with
  its own evidence class.

Hard forks the plan leaves open, which must be decided before M2 code:

- **F1 where the join lives.** `spawn_agent` takes the exclusive tool-dispatch
  write lock and holds it across dispatch. Awaiting a child inside the spawn
  handler therefore blocks every sibling tool call in the same step, which
  contradicts the plan's own "never hold a global tool lock across the join".
  Either the join moves up to the turn-level barrier, or the multi-agent
  handlers opt into `supports_parallel_tool_calls` and the barrier carries the
  serialization instead. Decide with a probe test, not in the abstract.
- **F2 which key names the mode.** `execution_mode` collides with the flattened
  role map: an existing role literally named `execution_mode` becomes a hard
  deserialization error. Pick a non-colliding key now; renaming after release is
  a compatibility problem.

## Gates

## Decisions taken

- **F1: the join lives at the turn level, not in the spawn handler.** Defer
  construction of the tool future at `core/src/stream_events_utils.rs:404-464`
  and drain sequentially around the existing barrier at
  `core/src/session/turn.rs:4845-4890`, which already sits after `drop(stream)`
  at `:4831` — the point where the parent's inference permit is free. Rationale:
  thread creation and slot admission happen *inside* the handler body that
  `parallel.rs:325` eagerly spawns, so only stopping construction stops N
  children from existing, and `agent/host/admission.rs:18` errors on a full
  house rather than waiting. Opting the handlers into
  `supports_parallel_tool_calls` instead makes call 2 hit
  `residency.rs:333-336` / `registry.rs:109` immediately; keeping the write
  guard and awaiting inside parks every later reader behind a join with no
  deadline and pins residency so the next spawn gets `Busy`
  (`residency.rs:54-56`).
  Consequences accepted: the arrival-time admission decisions in the `dispatch`
  closure must be re-evaluated at drain time, deferred entries leave
  `in_flight` so the `stopping_tools` branch (`turn.rs:4098-4112`) no longer
  sees them, and three exits need guard-ing — `turn.rs:4671` (budget resample),
  `:4369` (early break with a recorded call and no output), `:4319-4330`
  (mailbox drain pre-cancels the per-call token).
- **The setting key is `agents.subagent_execution_mode`**, values `"native"`
  (default) and `"serial_local"`. The plan's `execution_mode` is rejected: it
  collides with the flattened role map and turns an existing role of that name
  into a hard parse error.
- **Runtime coverage.** `models-manager/models.json` pins `multi_agent_version`
  per model slug: 12 entries `v2`, 2 `v1`, 1 `null`, and
  `Config::multi_agent_version_for_model` honors that per-slug pin **even when
  `Feature::MultiAgentV2` is off**, so the model choice — not only the feature
  flag — decides the runtime. A model unknown to that file (which is what a
  custom local provider is) falls back to features, where `Feature::Collab`
  defaults on, so **the real local-model panel run is expected to take the V1
  path**. Tests must force the runtime explicitly
  (`.with_model_info_override(slug, |m| m.multi_agent_version = Some(..))`, the
  recipe in `multi_agent_v1_ownership_tests.rs`) rather than trusting the flag.
- **Capacity arithmetic differs per runtime.** In V2 the configured number is
  root-inclusive: `agents.max_concurrent_threads_per_session = 1` resolves to
  `1 + 1 = 2` and then subtracts one for the root, giving effective 1, while
  `features.multi_agent_v2.max_concurrent_threads_per_session = 1` gives
  effective **0** and the first spawn fails. And for V2-resident spawns
  `reserve_spawn_slot(None)` is unbounded (`agent/control/spawn.rs:730-738`) —
  V2 binds on residency plus execution, not `total_count`, and residency
  auto-evicts an idle completed child at the next spawn, so "second spawn
  succeeds" is a weak V2 assertion. The V1 registry slot is the hard one.

## Gates

| # | Gate | Exit criterion | Mode |
| --- | --- | --- | --- |
| G0 | Toolchain and cold build | **passed**: rustup 1.99.1 (minimal profile + clippy/rust-src/rustfmt) at `%USERPROFILE%\.cargo\bin`, not on PATH; `cargo build -p codex-cli --bin codex` finished in **19m49s** cold, `target/debug/codex.exe` = 419 MB, `target/` = 22.2 GB; `just`, `bazel` and `pnpm` remain absent, so justfile recipes are run as their underlying cargo commands | done |
| G8 | Mode switch | **passed**, amendment closed (final rule, committed in `9e277765a5`): under `agents.subagent_execution_mode = "serial_local"`, `agents.max_concurrent_threads_per_session` accepts `{absent, 1}` and rejects `0` through the global check (`core/src/config/mod.rs:4552-4557`, "must be at least 1") and `>= 2` through `validate_serial_local_thread_limit` (`:3602-3617`); `features.multi_agent_v2.max_concurrent_threads_per_session` accepts **only `{absent}`** — every explicit value is rejected, including `1`, because the key is root-inclusive and `1` leaves zero worker slots (`validate_serial_local_thread_limits` `:3544-3567`, message template `:3556-3562`, whose text starts `{v2_label} = {max_threads} cannot be used when agents.subagent_execution_mode is "serial_local": this key is root-inclusive, so the root turn consumes one slot` and points to `agents.max_concurrent_threads_per_session = 1`). The rule is asserted for explicit V2 values `[0, 1, 2, 3]` character-for-character by `serial_local_mode_rejects_every_explicit_multi_agent_v2_thread_limit` (`core/src/config/agent_config_tests.rs:901-930`) and for `1` by `serial_local_mode_rejects_multi_agent_v2_thread_limit_of_one` (`:992-1038`, which also loads native mode, accepts the key there, and asserts `effective_agent_max_threads(V2) == Some(0)`). Otherwise: `agents.subagent_execution_mode` (`"native"` default / `"serial_local"`) on `AgentsToml` (`config/src/config_toml.rs:831`, enum `:846-855`), resolved to `Config` (`core/src/config/mod.rs:1048`, mode resolution `:4499-4503`), serial validation called at `:4558-4565`, `core/config.schema.json` regenerated (`:5578-5595` lists both variants). Historical measured run at the earlier revision: 10 new tests (`cargo test -p codex-core --lib serial_local` -> 7 run, `codex-config` -> 3 run), `config_schema_matches_fixture` green, whole `codex-config` crate 552 passed, `config::` 571 passed, `agent::control` 105 passed with `RUST_MIN_STACK`. The final validator string and the added `[0, 1, 2, 3]`/`1` tests are source-true in `9e277765a5` (the second review round committed them); no binary carrying that validator has been built or run (USER_GUIDE §5.2/§5.5). | done |
| G1 | Route verification | done — `SERIAL_SUBAGENT_TRACE.md`, cited at HEAD | done |
| G2 | Extension loads the fork | fork `codex.exe` in a staged package layout, `chatgpt.cliExecutable` set in a disposable profile with a disposable `CODEX_HOME`; panel conversation produces a request at a mock local endpoint; approval and Stop work; nothing launched by hand | spike |
| G3 | Join primitive | **passed**: `core/src/agent/control/join.rs` — `join_agent(thread_id, &CancellationToken) -> JoinOutcome` (`:171`) with `Completed{answer}` / `Errored` / `Interrupted` / `Shutdown` / `NotFound` / `Uncertain`, subscription-driven on `subscribe_thread_status`, no pin and no registry/mailbox guard across an await; answer captured before teardown. Amended after review: the original 2s park window force-terminated live children, now it waits causally for the child's own turn to unwind with `TURN_UNWIND_BOUND = 2 × MAX_YIELD_TIME_MS = 60s` (`join.rs:41-55`), returns `Uncertain` on breach **without** terminating, and tears a live child down only on caller cancellation (10s) | done |
| G4 | Worker release | **passed**: `release_worker_capacity` (`join.rs:286`) uses `shutdown_live_thread` (`legacy.rs:17-68`), which frees the V1 registration, V2 residency (`thread_manager/registry.rs:69`) and the execution guard **without** writing `ThreadSpawnEdgeStatus::Closed`, so workers stay resumable; `close_agent` stays the explicit close. No counter touched. Negative control test proves an unreleased completed V1 worker does hold capacity 1 | done |
| G9 | In-process generation permit | **passed**: `core/src/serial_generation.rs` — one cancellation-aware, fair `tokio` semaphore per **resolved endpoint** (`SERVICE_PERMITS = 1` `:106`; `service_key` `:454-499` folds `ws`→`http`/`wss`→`https`, keys a parsed URL by its scheme/host/port with default port folded away and userinfo/query/fragment dropped, and lowercases the whole key; only a URL with no host (`:489-492`) or one `Url` rejects (`:503-523`, scheme/host/path preserved) keeps the path), held in a process-wide `OnceLock<Mutex<HashMap<..>>>` registry (`:527`, `generation_gate` `:535`) instead of `model-provider/src/shared_state.rs:44 process_shared_state()` (credential-keyed, `Weak`-GC'd, `pub(crate)`, wrong lifetime for a mutex), so child sessions and the detached memories client that build their own `ModelClient` (`session/session.rs:2103`, `memories/write/src/runtime.rs:355`) reach the same gate. Acquired inside the retried body at both wire sites: HTTP `client.rs:2522-2529` (re-entered per attempt, `drop(generation)` `:2583` before auth recovery and backoff), websocket `client.rs:2963-2985`; unary `summarize_memories` `:1283-1293`. Permit ownership **moves** into the mapper task (`OpenedModelResponse.generation` `:3438` → `map_response_events` `:3505` → the shadowed `let generation = generation;` `:3533`), so the task's scope releases it on every exit: the `consumer_dropped` arm (`:3552-3558`), a failed or overflowed delivery (`:3695`, `:3698`), or EOF (`:3701-3706`); handle return, first token and tool item release nothing (`:3530-3532`). Deadlock policy is structural, not a run-time self-wait check (tokio task ids exist only under `tokio_unstable`, and any scope proxy false-positives on legitimate retries): `Generation` admissions queue FIFO and are cancellable, `Speculative` (websocket `generate=false` warmup) never queues and is `Deferred`, returning `WebsocketStreamOutcome::FallbackToHttp` (`client.rs:2984`); native mode consults no gate at all (`client.rs:830`). Bypass audit: prewarm speculative-deferred and off by default for a local custom provider (`supports_websockets: false`); background compaction is covered because `core/src/compact_remote_v2.rs:326-327` calls the same `stream_responses_http`; memories client gated; thread title unreachable (`app-server-client/src/cloud_backend/thread_title.rs:34-49` needs https plus an allowed ChatGPT host); the GV2 async scorer and GV3 housekeeper samplers cannot be gated without a larger refactor, so serial_local **refuses the config instead of leaving them uncounted** (`config/mod.rs:3580`, called `:4564`), while blocking Guardian review (`features.guardian_approval`) stays available. 7 unit + 6 integration tests green at the earlier revision (`--lib serial_local` 26 run, `--test all serial_local` 19 of 20, the miss is G8's HashMap-ordering flake); full `--lib` 3242 run, 3227 passed, 11 failed = the documented environmental baseline, unchanged | done |
| G5 | Deferral | **passed**: dispatch closure built, not called, at the funnel (`stream_events_utils.rs:418-512`); sealed once per sampling attempt at the barrier; `core/src/session/serial_batch.rs` carries ordinal, `ToolCall`, kind, per-call token and child slot; child ids published per call id by both spawn handlers; batch is attempt-scoped so a retry can never read a stale child | done |
| G6 | Foreground drain | **passed**: `drain_serial_batch` (`turn.rs:3495+`) runs source order, re-checks stop admission, cancellation, preempt, mail and budget per entry, runs ordinary tools natively and sequentially, launches → joins → releases, and records one bounded output per call id. Proven: `serial_local_zero_eager_launches` (exactly one child thread live), `serial_local_capacity_one_no_limit_error` (10 spawns, zero `AgentLimitReached`), `serial_local_command_between_spawns_sees_first_worker` (real file write read by a real command between two spawns), `serial_local_drain_joins_and_releases_every_worker` | done |
| G7 | Parent barrier | **passed**: the parent cannot return from `run_sampling_request` while the batch is unsettled, so no further inference, no mailbox drain and no finalization; stop during worker B is proven to cancel that worker, leave queued calls unlaunched (`assert_no_further_launch`) and let a fresh turn succeed | done |
| G16 | Adversarial review of the accumulated diff | **run, 16 findings, all fixed**: unbounded release after the join (now bounded by `TERMINATE_WINDOW`, a leak stops the batch and says so in the call's output); a V2 completion-mail race that aborted every remaining call in the batch (mail no longer stops admission, and duplicate completion mail is suppressed at `completion.rs:97-107` for serial workers only); native dispatch had been moved outside the turn-state lock (**HEAD ordering restored verbatim** at `stream_events_utils.rs:513-549`); the generation gate was keyed per URL path, not per device (now scheme-folded origin); the join killed live children; release failures logged at `debug!`; the drain skipped `mark_thread_memory_mode_polluted_if_external_context`; `replace_call_output` destroyed the handler's `task_name`/`nickname`/`agent_id` (now merged with `status`/`answer`/`answer_truncated`/`error`, and the tool schema and descriptions updated only under the mode); the `push()` fallback was unimplemented; plus 6 test-integrity defects (dead code path asserted, sleep-based absence proofs, a non-discriminating native-mode test, a stale `TOOL_RUNTIME`, an either/or cancelled-join assertion, and lifecycle tests that never set the mode). Also fixed: two ordered `list_thread_ids` comparisons — `ThreadId` has no `Ord`, so the fix is a `HashSet` compare, and `serial_local_zero_eager_launches` passed 5/5 re-runs in one binary | done |
| G10 | Local Guardian route | **passed**: `core/src/guardian/serial_route.rs` — `pin_serial_local_review_route` (`:155`) compares a sanitized `RouteIdentity` (`:55`, key names and presence booleans only, never secret values), refuses a different endpoint/provider/credential set with the manual-approval alternative named, pins the model when it came from the catalog, refuses an explicit `auto_review_model_override`, then writes the checked route back into the review config (`:221-227`) so the request cannot drift. Enforced **per request** at the single reviewer funnel `guardian/review.rs:189-201`, because `guardian_model_provider` is host-selected, not a TOML key. A refusal fails closed into `ReviewDecision::denied`. Tests: the sentinel endpoint gets 0 requests, the review is dialled with the parent's slug read off the wire, and the matrix allow/deny/malformed/timeout/outage never yields `Approved` (`core/tests/suite/serial_local_guardian.rs`); `serial_local_grants_no_extra_tools_or_permissions` compares the advertised `tools[]` and the effective permission profile between modes and finds them equal | done |
| G11 | Diagnostics | **passed**: `SerialBatchStats` (`core/src/session/serial_batch.rs:944-995`) with recorded/pending/running/settled/skipped, sealed, workers joined/released, approval-wait, model requests started/ended, **client attempts vs generations actually started**, peak active generations and a 24-event static-label trail; `generation_gate_stats()` gained `attempts` and `generations_started` (`serial_generation.rs:148,152`, invariant `attempts >= admitted >= generations_started`). Atomics only on the hot path; batch resolved once per gated admission (`client.rs:836-841`); generation-start counted at the first event off the wire (`client.rs:3565-3569`). A test plants markers in a prompt, a tool output and a header value and asserts none appears in either stats struct | done |
| G17 | Interrupt vs drain teardown (found by G10/G11) | **passed**: `Op::Interrupt` gave the turn task 100 ms (`core/src/tasks/mod.rs:89`) then hard-aborted it, while the drain's worker release is bounded by 10s — an abort landing inside that wait left recorded `function_call`s with **no** output and a slot unreleased. Fixed without touching the grace window: the batch, not the drain's locals, owns outstanding calls (`pop_entry` pops and installs `current` under one lock hold, `serial_batch.rs:352`), a worker release is *claimed* and deferred behind the queued outputs (`turn.rs:3601-3618`, `:3676-3689`), and `settle_interrupted_serial_batch` (`serial_batch.rs:826`, called from `handle_task_abort` at `tasks/mod.rs:1412`) closes every outstanding call and frees claimed workers after a forced teardown. History first, capacity second; a release that cannot finish is reported as possibly-held, never silently retried. `serial_local_stop_during_second_worker` is now aimed at a known point in the drain (worker B's mock held 60s) rather than racing load: **10/10 repeats**, and `serial_local_stop_releases_capacity_for_the_next_turn` proves the next turn's spawn at capacity 1 launches | done |
| G12 | Test matrix | **passed, with two named sub-claims left open** (measured 2026-12-18, re-run 2026-12-21). All eight Milestone-5 fixtures map to named `serial_local`-prefixed tests that pass on Windows, and the filter is proven rather than asserted: `cargo test -p codex-core --test all serial_local -- --list` -> **41 tests** after the review round (**39** on 2026-12-18); `cargo test --test all serial_local -- --list` across every package -> the same 41 in `codex-core`'s `all` target and 0 in the other six; `cargo test -p codex-core --lib serial_local -- --list` -> **39** on 2026-12-18 (not re-listed after the fixes). On 2026-12-18, with `RUST_MIN_STACK=134217728`: `--test all serial_local` **39 passed / 0 failed** on every one of four runs (27.00s, 26.51s, 26.51s in the bare `--test all` form across every package, 26.15s after `rustfmt`), `--lib serial_local` **39 passed / 0 failed**, and the plan's own suggested unit filter `--lib serial` **74 passed / 0 failed**. **Re-run by the supervisor after the second review round (`9e277765a5`, 2026-12-21; only the filtered suites were run, the full workspace was not rebuilt): `--lib serial` 85 passed / 0 failed (was 74), `--lib config` 714 passed / 0 failed / 1 ignored, `--test all serial_local` 41 passed / 0 failed (was 40).** The `--lib serial_local` count and the `-- --list` counts above were measured on 2026-12-18 and were not separately re-run after those fixes. Before this change the same commands measured 35/0 integration and 39/0 unit, reproduced exactly, so the delta is exactly the four tests added here. The fixture-by-fixture map is in "G12: the eight fixtures mapped to named tests" below; the uncovered sub-claims are **nested delegation** and **per-spawn role overrides** (both in fixture 5) and the **two-process** half of fixture 7, which is not a Cargo target by the G13 decision. One behaviour measured while writing the resume fixture was first recorded as a mode loss and has since been **measured away: the mode is preserved across a resume** (G14 follow-up, 2026-12-19, scratch `I:\Temp\Temp\g14-resume`). The wording "the testbed's resume path does not carry `subagent_execution_mode`" described a **fixture artifact**: `TestCodexBuilder::prepare_config` swaps its `with_config` mutators out (`core/tests/common/test_codex.rs:1111`) on the first build, so `builder.restart()`, which reuses one builder, loses everything the test set by mutation, the mode included; and a rollout carries model, provider, cwd and a few persisted settings on resume, never `subagent_execution_mode`. Proof at the config layer: **new** `serial_local_v1_resume_from_home_config_keeps_the_mode` (`core/tests/suite/serial_local_lifecycle.rs`) puts `[agents] subagent_execution_mode = "serial_local"` plus `max_concurrent_threads_per_session = 1` in the fixture's `CODEX_HOME/config.toml`, read by the real loader (`load_default_config_for_test` -> `ConfigBuilder`), never mutated in memory; the resumed `Config` reports `SerialLocal` and the resumed turn's `function_call_output` carries the drain's merged `status`/`answer`, so the batch semantics cross the restart too. Re-measured after that test (2026-12-18; superseded by the 41-passed post-review run above): `--test all serial_local` **40 passed / 0 failed** (was 39; the delta is that one test), `--lib serial_local` **39 passed / 0 failed**. Negative control on that test, run once with the `[agents]` table removed from `config.toml` before the resume: it fails exactly as designed (`left: Native, right: SerialLocal`), then passes again on revert, so the assertion detects the loss rather than restating a constant. Proof at the wire, against `target\debug\codex-app-server.exe` (mtime 2026-12-18 22:36, `--strict-config` reaches `initialize ok`): driver `I:\Temp\Temp\g14-resume\g14_resume.py`, `g13_two_process.py`'s stdio driver plus a patched copy of `mock_responses_server.py` that records every replayed `function_call_output` body and scripts one batch per turn; one thread, four 3-call spawn-batch turns - `thread/start`, `thread/resume` in the same process, `thread/resume` in a **new** process after the first shut down (pids 64484 -> 62000, and 63064 -> 63904), and `thread/unsubscribe` + `thread/resume` in one process. Every `serial_local` turn: output `{"agent_id":…,"nickname":…,"status":"completed","answer":"g14 worker answer (mock request #N)","answer_truncated":false}` with **peak 1** concurrent generation per turn; the matched native control (same driver, no `[agents]` table, pids 62372 -> 63296): `{"agent_id":…,"nickname":…}` with **no** `status` key and **peak 4**. Mechanism, read off the source and confirmed by rewriting `config.toml` between turns with no process restart: the client-facing resume builds its `Config` through `ConfigManager::load_for_resume` (`app-server/src/config_manager.rs:770` -> `load_with_validation`) and hands it to `ThreadManager::start_thread` with `InitialHistory::Resumed` (`app-server/src/request_processors/thread_processor.rs:4637`, `:4698`), so a **cold** resume - new process, or a thread no longer loaded - takes the mode from the file as it stands at resume time (with the `[agents]` table deleted after turn 1, the new process came back native at peak 4), while a **same-process** resume of a still-loaded thread is an attach (`resume_running_thread`, `thread_processor.rs:4284`) that builds no new `Config` and so keeps the mode the session started with. For a single-window deployment: a VS Code restart starts a fresh app-server and re-reads `config.toml`, so the mode holds; it is lost only by deleting the key, and it changes for a live session only on process restart. No production code touched. Commands: `python -I g14_resume.py --mode serial --port 55778 --run-dir I:\Temp\Temp\g14-resume\run-serial`; `python -I g14_resume.py --mode native --port 55779 --run-dir I:\Temp\Temp\g14-resume\run-native`; `python -I g14_resume.py --mode serial --flip-after g14t1 --port 55782 --run-dir I:\Temp\Temp\g14-resume\run-flip`; the four-turn runs are the same command with `--run-dir …\run-serial2` and `…\run-native2` on ports 55780 and 55781 | test |
| G13 | Cross-process exclusion | **narrowed in writing, measured 2026-12-18, accepted as shipped behaviour the same day** — see the "G13: the gate is per process" section. The guarantee is now **one active generation per endpoint per process**, and the cross-process half is explicitly not claimed. Established from the code: `generation_gate()` takes the gate from `gate_registry()` (`serial_generation.rs:535`, `:527`), a `static OnceLock<Mutex<HashMap<String, Arc<GenerationGate>>>>`, and each gate owns one `tokio::sync::Semaphore::new(SERVICE_PERMITS)` (`:249`); the module touches no file, named object, socket or registry API, so N app-server processes hold N independent permits for one endpoint. Measured with `tools/serial_local_dev/g13_two_process.py` against `mock_responses_server.py` on port `55777`, peak re-derived from the JSONL by an interval sweep: serial_local, **2 processes → peak 2** (PIDs 1072/5012, each with one ESTABLISHED socket to :55777 at the overlap), **3 processes → peak 3**, every process itself capped at 1; a 3-call spawn batch in one process ran 5 generations strictly one at a time. Native control, same topology: **peak 5**, 4 of them from one process — the gate is mode-gated and inert by default. No OS object was added: none can carry this permit's lifetime soundly (see the section), and a participant-only gate cannot bound an endpoint other clients dial | accepted |
| G14 | Panel acceptance | **staged for the operator, awaiting a human run (2026-12-19).** The gate is unchanged in substance — the plan's six panel scenarios with mock inference (launch and restart, batch and results, progress and interruption, approval, two windows, real local model reading three marker files with the parent proven to emit multiple calls in one response) — and `docs/SERIAL_SUBAGENT_PANEL_RUN.md` now restates those plus the user guide §9 items as checkable boxes A-R, each with the expected value and where to read it. **Start:** `cd tools\serial_local_dev; .\stage_package.ps1; .\set_cli_setting.ps1; .\panel_start.ps1 -PreflightOnly; .\panel_start.ps1` → one disposable window; **after the panel turn** `.\verify_backend.ps1 -RequirePanel -Probe`; **teardown** close the window, `.\cleanup.ps1 -DryRun` then `.\cleanup.ps1`. Pre-verified with a **feature-current** binary rather than the stale one that made every earlier claim conditional: `cargo build -p codex-cli --bin codex` at `443e807d53`, 5m54s warm, `target\debug\codex.exe` mtime 2026-12-19 00:53:31 / 419,479,552 bytes, staged into the canonical layout with the installed `openai.chatgpt-26.1215.40051-win32-x64\bin\windows-x86_64` helpers at staging (the installed extension is now `openai.chatgpt-26.1215.41732-win32-x64`; `state.json` records the 40051 donor) (argv re-read from that bundle: `-c features.code_mode_host=true -c features.windows_sandbox_service=true app-server --analytics-default-enabled`). (a) The staged home's `[agents] subagent_execution_mode = "serial_local"` + `max_concurrent_threads_per_session = 1` **parses**: running the staged exe with the extension's own argv produced no `Invalid configuration; using defaults.` and no `expected struct AgentRoleToml` line, only the fork's `[features].multi_agent` deprecation notice — user guide §2's caveat closed. (b) The §5.1 and pre-final §5.2 rejection texts were **emitted by a running binary** at HEAD `443e807d53`, fatally under `--strict-config` and otherwise as one `Invalid configuration; using defaults. <message>` line before continuing on native defaults; §5.1's message is unchanged in `9e277765a5`, while §5.2 is committed there by the second review round (it was uncommitted at the 2026-12-19 observation) and rejects every explicit V2 value with `cannot be used`, whose exact text is asserted by `serial_local_mode_rejects_every_explicit_multi_agent_v2_thread_limit` (`core/src/config/agent_config_tests.rs:901-930`) but has still not been emitted by a binary built with that validator (§5.3 still source-only). (c) `mock_responses_server.py --self-test` exit 0 (its own parallel probe ends at peak 2 — the instrument, not Codex). (d) `verify_backend.ps1 -Probe` against the staged package: exit 0, no FAIL rows, version 0.0.0 PASS, marker 1/1, `live CODEX_HOME saw no new session` PASS, and **peak concurrent inference streams = 1 — produced by the single probe `curl`, so it is a clean instrument reading, not a scheduling result** (the earlier peak 2 was two deliberately overlapping curls). That 2026-12-19 observation used the script before the 2026-12-21 harness hardening (`b524200427`), which tags probe requests and makes `peak concurrent inference streams <= 1` a PASS/FAIL row under `-RequirePanel` while excluding probe rows from the panel claim. No VS Code window was opened for any of it. New/changed tooling: `panel_start.ps1` (preflight: binary currency vs the last `codex-rs` commit, the `[agents]` block and validator-safe limits, the application-scope setting, model-slug-vs-namespace, the one-window rule, and a live config-load probe killed by PID — then it calls `launch.ps1`); `stage_package.ps1 -Mode serial_local|native` with `state.json` now recording `mode`/`headSha`/`lastSourceCommitUtc`; `verify_backend.ps1` gained a provenance row and a FAIL row for any config rejection in the extension host's `Codex.log`; `launch.ps1` gained `-ToolsOnRequest`/`-HoldSeconds`. Two run-voiding traps the runbook leads with: run `-Probe` **after** the panel turn (it consumes the scripted `/v1/responses #1`; or start `-ToolsOnRequest 2`), and one window per endpoint (G13's shipped contract). Still needs a human at the webview: everything in the checklist A-R — `chatgpt.cliExecutable` resolution under `--user-data-dir`, `CODEX_HOME` reaching the extension host, a turn starting with no `auth.json`, one-child-at-a-time in source order, settled outputs, panel **peak 1** for a real turn, Stop mid-child, panel approval + Guardian denial + `.sandbox-bin` helper materialization (the borrowed 0.179.0-generation helpers vs this 0.0.0 build remain unproven), the config-warning rendering, and any real local model | staged for the operator, awaiting a human run |
| G15 | Delivery, rollback, handback | **passed except for panel evidence**: eighteen reviewable commits on `codex/serial-subagent-plan` at HEAD `b524200427` (harness commit on top of `9e277765a5`) — the fifteen listed below (pushed to `origin`) plus `b522c4414e` G15 ledger refresh, `9e277765a5` second-review core fixes, `b524200427` harness measurement fixes; a pending docs commit follows and is not yet counted. `git log --oneline fb14bc4c0c..HEAD -- codex-rs` returns 9 commits (the source-touching subset of the range; the newest is `9e277765a5`). The fifteen (`ba4a0409ab` docs+harness, `e7b6be5edd` config mode, `f57a2fde18` join+release, `89282a9e40` generation gate, `ab7aae6ab5` serial batch, `a9efb5ab98` guardian route, `dbbe75dddc` ledger, `94f46c0b43` G13 narrowing + two-process harness, `84b6df520c` user guide + rollback, `324d9c980c` G13 accepted, `3ccd8e1e86` G12 fixture matrix, `197fb3725d` G15/G18 decisions, `3b4094642c` resume verified, `443e807d53` guide resume row, `ad1c0c92e3` G14 staged). Only the tip is build- and test-verified; the intermediates are gate-coherent but were not individually compiled. `docs/SERIAL_SUBAGENT_USER_GUIDE.md` and `docs/SERIAL_SUBAGENT_ROLLBACK.md` are written, and the rollback was **actually exercised** in the disposable profile: stage -> set_cli_setting -> mock -> `verify_backend -Probe` (exit 0, no FAIL rows) -> `cleanup -DryRun` -> `cleanup`, with the five stock extension app-server PIDs identical before and after and no window opened. Two findings the guide states rather than buries: `target\debug\codex.exe` predates the feature commits and logs `invalid type: string "serial_local", expected struct AgentRoleToml` before continuing on defaults, and the probe's `peak 2` came from two deliberately overlapping curls, so a panel run reporting peak 1 is still unseen. Still open: G14 panel acceptance (a human at the webview), and the scratch `.out`/`.err` files plus one `.snap.new` byproduct deliberately left uncommitted | in progress |
| G18 | Linux coverage | **measured on Windows at tip, then accepted as a documented gap rather than closed.** Ran `cargo test --test all <filter>` twice each with `RUST_MIN_STACK=134217728` (the env the merge-base baseline used — without it the core binary dies with `STATUS_STACK_OVERFLOW`, so set it). All seven suites named before are compiled **out** on Windows: only `tool_parallelism` and `guardian_review` carry a whole-file `#![cfg(not(target_os = "windows"))]`, but `abort_tasks` (`mod.rs:41`), `approvals` (`:58`), `extension_sandbox` (`:94`), `hooks`/`hooks_executor`/`hooks_mcp`/`interrupt_hooks` (`:131,133,135,140`) and `request_permissions`/`request_permissions_tool` (`:202,204`) are gated at their `mod` declaration, so **0 tests from any of them exist in the Windows binary** — confirmed by `-- --list` (5185 core tests, none under those module paths) and by the same absence in the merge-base `all_list.txt`. Filters that returned 0 tests in every `all` target on both runs: `abort_tasks`, `extension_sandbox`, `request_permissions_tool`, `hooks_executor`, `hooks_mcp`, `interrupt_hooks`. What those filters did select — tests in *other* modules whose names contain the substring, plus `codex-app-server`'s own `all` target (1858 tests, never baselined): `approvals` app-server 10/10 pass, core 6 pass/2 fail; `hooks` app-server 18/18 pass, core 0/10 fail; `request_permissions` app-server 2 pass/8 fail, core 2 pass/2 fail. Failure sets identical across both runs. All 12 core failures match merge-base names in `n:\Code\BASELINE-LOGS/all_full_failed.txt` → **pre-existing**. The 8 `suite::v2::request_permissions::*` failures have no baseline name to match, and each one logs `failed to spawn code-mode host …\codex-code-mode-host.exe: host executable was not found` — that target cannot build on this box (v8 symlink 1314), and the branch touches only `core`, `config`, `memories`, `thread-manager-sample`. Remaining Linux-only gap, corrected against source: `tool_parallelism` (5 test fns, no `#[test_case]`) and `guardian_review` (19 fns across 53 `#[test_case]` lines — the 7/20 counts recorded earlier are not reproducible from the files), plus `abort_tasks`, `approvals`, `extension_sandbox`, `hooks*`, `request_permissions*`, which are gated at their `mod` declarations and compile to zero tests in the Windows `all` binary. Neither gated module references any symbol this branch adds or changes, and every `cfg(...)` line in the diff is test-only, so no production code branches on OS. CI cannot close this on the fork either: `rust-ci.yml` has no codex-rs test job at all (only `general`, `cargo_shear` and the argument-comment-lint jobs), and `rust-ci-full`'s Linux nextest jobs request runner group `codex-serial-local-runners` label `codex-serial-local-linux-x64`, which this fork does not have — a PR would queue, not test. **Decision 2026-12-18: not pursued.** The delivery target is Windows only, and every suite that exercises this branch's surface runs here: `spawn_agent_description` (20 cases, ungated, pins the spawn description the spec edits touch), `agent::control` 108, `multi_agent` 78, `serial_local` 41 integration (2026-12-21 re-run after the fixes; 39 on 2026-12-18) + 39 unit on 2026-12-18 (not separately re-run after the fixes). Residual risk, stated plainly: the five `serial_local_*` modules have never compiled on Linux, and if this branch is ever rebased onto upstream and merged somewhere with Linux CI, those two gated modules run with no signal from this work | accepted as a documented gap |
| G19 | Second adversarial review | **run, all fixed** (commit diffs `9e277765a5` core, `b524200427` harness, read at HEAD; counts measured by the supervisor 2026-12-21 after the fixes, only filtered suites, full workspace not rebuilt): 8 code defects - (1) V1 worker result delivered twice (completion watcher had no `is_serial_worker` guard; now returns before delivery); (2) both spawn handlers discarded `register_child`'s `Option` and marked the child serial unconditionally (now mark only when registration happened, so an orphaned child keeps mail); (3) an interrupt between the synchronous history insert and `settle_current` could double-record an output (the record now settles synchronously inside the state lock); (4) turn suspension stopped and flushed without `settle_interrupted_serial_batch` (now settles before the flush); (5) teardown did not release live children of unsettled spawns (now releases via `child_slot`, bounded by `TERMINATE_WINDOW`; fallback output keeps the identity fields); (6) `truncate_chars` counted UTF-8 bytes against the 8,000-character cap (now counts characters); (7) a `Leaked` release re-entered the pending set and waited a second 10s window (now retires the entry, reports, never retries); (8) the V2 thread-limit messages contradicted each other and the rule (now every explicit V2 value is rejected with one `cannot be used` message, `agents.*` accepts `{absent, 1}`, native unchanged, explicit V2 zero reaches serial validation); 3 nits - `Uncertain` join doc corrected to match the drain; the drain's cancel arm drops the join future and answers queued outputs before bounded teardown, now documented; unparseable gate keys strip query/fragment/userinfo so credentials cannot leak into `generation_gate_stats()`; 6 harness measurement/safety defects - `g13_two_process.py` refuses vacuous PASSes (only `/responses` POSTs count, unclosed spans counted and reported, exit 2 on no traffic / too few markers / unclosed stream, self-test 11/11); `verify_backend.ps1` bounds the sweep at staging time, tags and excludes probe requests from panel claims, enforces `peak concurrent inference streams <= 1` as a PASS/FAIL row under `-RequirePanel`, and FAILs on empty/failed socket enumeration; `panel_start.ps1` compares the binary's UTC mtime with the `codex-rs` HEAD commit time read at run time and requires an `initialize` `id:1,result` reply within 20s; `cleanup.ps1`/`set_cli_setting.ps1` guard the restore to the expected settings file, restore `chatgpt.openOnStartup`, keep the backup on failed restore, and refuse the tool root or outside paths; `mock_responses_server.py` truncates the JSONL at start, counts only `/responses` generations, and the self-test insists a rejected POST leaves the counters alone; `launch.ps1` requires `/health` from its own pid (a stale listener fails), and `stage_package.ps1` refuses directory/outside-kit destinations while keeping an existing `config.toml.bak`; 4 wrong doc claims corrected (USER_GUIDE §4 limit table + §5.2 validator text, GATES G8, PANEL_RUN's start instruction, and the v1-model-slug list against `models.json`); ~55 stale citations corrected by the docs pass (this pass re-verified each anchor and fixed the residual drift; batch count, not recounted one-for-one). Re-run after the fixes: `--lib serial` **85 passed / 0 failed** (was 74), `--lib config` **714 passed / 0 failed / 1 ignored**, `--test all serial_local` **41 passed / 0 failed** (was 40). | done |

## G12: the eight fixtures mapped to named tests (measured 2026-12-18)

The fixtures are the table in `docs/SERIAL_SUBAGENT_PLAN.md`, Milestone 5, quoted literally. **unit** =
`cargo test -p codex-core --lib serial_local`; **integration** = `cargo test -p codex-core --test all
serial_local`, i.e. the registered `core/tests/suite/serial_local_*.rs` modules (not `cfg`-gated, so they
compile and run here). A sub-claim with no test says `NONE`; it is not folded into a neighbouring row.

| Fixture (plan text) | Tests that cover it | Result |
| --- | --- | --- |
| Single response containing 1, 3 and 10 calls | 3: `serial_local_zero_eager_launches` (V1), `serial_local_v2_batch_runs_every_spawn_once` (V2), `serial_local_failure_mid_batch_keeps_siblings_and_capacity`, `serial_local_stop_during_second_worker`; 10: `serial_local_capacity_one_no_limit_error` (ten spawns, zero `limit reached`); 1: `serial_local_join_captures_fast_completed_worker_before_release`, `serial_local_drain_joins_and_releases_every_worker`, the single-spawn next turn of `serial_local_stop_releases_capacity_for_the_next_turn`; one output per ID: `assert_one_output_per_call` (per-ID count, so a duplicate fails as loudly as a gap) and unit `serial_local_teardown_answers_every_recorded_call_exactly_once`; no early parent request: every one of those asserts its parent-resume mock took exactly one request | passed |
| A blocks on a shell tool between generations | `serial_local_generation_tool_wait_does_not_hold_permit` (a real command held for `TOOL_RUNTIME`; a second session's generation is admitted at the mock *inside* the tool phase, proven by two request timestamps on one clock, `peak_active == 1`); no B while A runs: `serial_local_zero_eager_launches` + `expect_no_launch_until_worker_ends`; cancellation: `serial_local_stop_during_second_worker`, `serial_local_stop_releases_capacity_for_the_next_turn` | passed |
| B needs local Guardian review | `serial_local_guardian_review_runs_while_next_worker_queued` (review on the wire, queued worker's thread does not exist, gate `active == 1`); allow / deny / malformed / timeout / outage: `serial_local_guardian_review_allow_runs_the_command`, `_deny_blocks_the_command`, `_malformed_verdict_is_not_an_approval`, `_timeout_is_not_an_approval`, `_endpoint_outage_is_not_an_approval`; route and grant: `serial_local_guardian_route_other_endpoint_is_refused_without_contacting_it`, `serial_local_guardian_route_control_native_raises_no_refusal`, `serial_local_grants_no_extra_tools_or_permissions`, unit `serial_local_guardian_route_*` (6), config `serial_local_generation_route_*` (3) | passed |
| Fast completion, delayed stream ending, steering, mixed tools, duplicate completion | fast completion: `serial_local_join_captures_fast_completed_worker_before_release`; delayed stream ending: `serial_local_generation_partner_waits_for_open_transport`, `serial_local_generation_cancelled_stream_releases_permit`; steering: **new** `serial_local_steer_while_the_head_worker_runs_stops_admission`; mixed tools / no reordering: `serial_local_command_between_spawns_sees_first_worker` (spawn, real exec read, spawn in one response); no duplicate effect: `serial_local_v2_batch_runs_every_spawn_once` and `serial_local_zero_eager_launches` assert the joined answer reaches the model once and the resume carries **no** `agent_message` input, unit `serial_local_batch_seals_once`, `serial_local_batch_publishes_children_per_call` | passed |
| Failure in the middle, nested delegation, role overrides, huge results and adaptive second batch | failure mid-batch: `serial_local_failure_mid_batch_keeps_siblings_and_capacity` (scoped `errored`, siblings still run, slot not leaked), `serial_local_join_reports_errored_worker_without_answer`; huge results: unit `serial_local_worker_output_is_bounded_and_names_the_call`, `serial_local_worker_output_keeps_the_handlers_identity_fields`; permission limits intact: `serial_local_grants_no_extra_tools_or_permissions`; adaptive second batch: **new** `serial_local_adaptive_second_batch_runs_in_source_order`; **nested delegation: NONE**; **per-spawn role overrides: NONE** (only the advertised schema is pinned, by `serial_local_spawn_agent_schema_and_description_describe_the_join` and `spawn_agent_tool_keeps_model_controls_when_spawn_metadata_is_hidden`) | partial |
| Cancel while queued, streaming, awaiting approval or cleaning up | queued: `serial_local_stop_during_second_worker` (call C closed `aborted before dispatch`, never launched); streaming: `serial_local_generation_cancelled_stream_releases_permit`, `serial_local_join_interrupted_worker_does_not_hang`, `serial_local_join_cancellation_stops_waiting_on_a_running_worker`; awaiting approval: **new** `serial_local_guardian_stop_during_pending_review_settles_the_batch` (Stop submitted while the batch reports `approval_wait` and the verdict is still held); cleaning up: `serial_local_stop_releases_capacity_for_the_next_turn` (a release deferred behind the queued outputs); new turn succeeds after cleanup: same test, and no test leaves a live worker | passed |
| Two independent processes, aliases, retries and disconnects | peak one in process: `serial_local_generation_peak_one_across_batch`, `serial_local_generation_partner_waits_for_open_transport`, `serial_local_generation_tool_wait_does_not_hold_permit`; aliases: unit `serial_local_service_key_folds_aliases_and_drops_secrets`, `serial_local_gate_is_shared_across_independent_clients`; retries: `serial_local_generation_retry_reacquires_permit`, unit `serial_local_gate_counts_each_retry_as_a_new_admission`; disconnects: `serial_local_generation_cancelled_stream_releases_permit`, unit `serial_local_gate_abandoned_wait_leaves_the_queue`; attempts reported apart from started generations: `serial_local_diagnostics_separate_attempts_from_started_generations`, unit `serial_local_gate_separates_attempts_from_started_generations`; **two independent processes: not a Cargo target** — owned by G13 and measured out of band with `tools/serial_local_dev/g13_two_process.py` (2 processes -> peak 2, 3 -> peak 3, each process itself capped at 1) and narrowed to per-process in writing | partial by decision |
| Default settings and existing limit of one | native controls: `serial_local_native_mode_still_launches_eagerly` (causal: three launches inside `EAGER_LAUNCH_SECS` while the head worker's inference is pinned open for `HEAD_STALL_SECS`), `serial_local_generation_native_mode_does_not_gate`, `serial_local_guardian_route_control_native_raises_no_refusal`; defaults: unit `serial_local_mode_defaults_to_native_when_unset`, `serial_local_mode_native_keeps_thread_limit_behavior`, `serial_local_mode_without_limits_keeps_default_thread_cap`, `serial_local_mode_accepts_thread_limit_of_one`; capacity errors are real and bounded: `serial_local_v1_completed_worker_without_release_holds_capacity_one`, `serial_local_v1_release_frees_capacity_one_for_the_next_worker`, `serial_local_v2_release_frees_residency_for_the_next_worker`; resume: `serial_local_v1_resume_after_a_settled_batch_admits_the_next_worker` — history replays with one output per call, no worker comes back live, the next spawn is admitted at capacity one (its `Native` is a fixture artifact, see the G14 follow-up in the gate row); **new** `serial_local_v1_resume_from_home_config_keeps_the_mode` — mode from `config.toml`: the resumed thread keeps `SerialLocal` and drains its next batch | passed |

### What the four gaps mean

- **Nested delegation (fixture 5)** has no test. It is also the fixture most likely to be *unusable*
  rather than merely unproven: `Config` rejects `agents.max_concurrent_threads_per_session` above 1 (and `0` through the global check) in this mode (G8), and a joined
  worker holds its registry slot until the drain releases it, so a worker that spawned its own child
  would be asking for a second slot at capacity one. Writing the test needs a decision about the mode,
  not just a mock, so it is reported rather than guessed at.
- **Role overrides (fixture 5)** has no test: the mode's schema surface is pinned, but nothing shows a
  per-spawn role/model override reaching (or not reaching) the scheduler.
- **Two independent processes (fixture 7)** is deliberately outside Cargo: the guarantee was narrowed to
  one generation per endpoint per **process** at G13, and the cross-process topology is measured by the
  Python harness named in that row. A `serial_local`-prefixed Cargo test cannot own two app-server
  processes on this box.
- **Resume across the mode boundary (fixture 8)**: the claim first written here — that `restart`/`resume`
  rebuilds the thread from the configuration recorded in its rollout, and that the mode is therefore not
  part of it — was **wrong**, and the follow-up measurement recorded in the G12 row above reverses it: the
  mode is preserved. `TestCodexBuilder::prepare_config` swaps its `with_config` mutators out
  (`core/tests/common/test_codex.rs:1111`) on the first build, so reusing one builder for `restart()`
  dropped the mode the fixture had set by mutation; the rollout is not involved in either direction. With
  the mode in `CODEX_HOME/config.toml` — the only way it is ever set in production —
  `serial_local_v1_resume_from_home_config_keeps_the_mode` keeps `SerialLocal` across the restart and
  drains the next turn's batch, and the app-server run reproduces it across a real process restart.
  `serial_local_v1_resume_after_a_settled_batch_admits_the_next_worker` still asserts `Native`, now
  labelled for what it is: that fixture artifact.

### Added for G12 (all in existing files, no production code touched, no new module)

| Test | File | Fixture it fills |
| --- | --- | --- |
| `serial_local_adaptive_second_batch_runs_in_source_order` | `core/tests/suite/serial_local_execution.rs` | 5 — a turn whose second parent request emits a second batch: two drains in one turn, four distinct workers, four outputs in source order across two parent resumes, capacity one held throughout, every worker released |
| `serial_local_steer_while_the_head_worker_runs_stops_admission` | `core/tests/suite/serial_local_execution.rs` | 4 — steering; the drain treats a steer as a reason to stop admitting, so the two queued calls close `aborted before dispatch` with one output each and the head worker is released |
| `serial_local_guardian_stop_during_pending_review_settles_the_batch` | `core/tests/suite/serial_local_guardian.rs` | 6 — Stop inside an open approval: `approval_wait` read before the interrupt, three calls / three outputs, the queued worker never launched, a cancelled review never runs its command, permit back to `active == 0` with `admitted == released` |
| `serial_local_v1_resume_after_a_settled_batch_admits_the_next_worker` | `core/tests/suite/serial_local_lifecycle.rs` | 8 — resume: history replay stays legal, no live worker after the restart, next spawn admitted at capacity one; its `Native` reading is the fixture artifact the G14 follow-up below corrects |
| **G14 follow-up, added later:** `serial_local_v1_resume_from_home_config_keeps_the_mode` | `core/tests/suite/serial_local_lifecycle.rs` | 8 — the same resume with the mode sourced from `CODEX_HOME/config.toml` instead of a builder mutator: the resumed `Config` reports `SerialLocal`, and the resumed turn's spawn output carries the drain's merged `status`/`answer`, so the mode and the batch semantics both survive |

### Selection filter, measured

| Command | Selected | Run |
| --- | --- | --- |
| `cargo test -p codex-core --test all serial_local -- --list` | 41 test names after the review round (`39` on 2026-12-18; same five modules, `suite::serial_local_{lifecycle,execution,generation,guardian,diagnostics}::*`) | — |
| `cargo test --test all serial_local -- --list` (every package) | 41 in `codex-core` after the review round (`39` on 2026-12-18), 0 in the other six `all` targets | — |
| `cargo test -p codex-core --test all serial_local` | 41 after the review round (`39` on 2026-12-18) | **41 passed, 0 failed** on the 2026-12-21 re-run after the fixes (was 40); on 2026-12-18: 39 passed / 0 failed — 27.00s, 26.51s, and 26.15s after `rustfmt`; the bare `cargo test --test all serial_local` (every package) also 39 passed / 0 failed in 26.51s, with 0 selected in each of the other six `all` targets |
| `cargo test -p codex-core --lib serial_local -- --list` | 39 unit names on 2026-12-18 (not re-listed after the fixes) | — |
| `cargo test -p codex-core --lib serial_local` | 39 on 2026-12-18 | **39 passed, 0 failed** on 2026-12-18; not separately re-run after the fixes (the new unit tests are counted by the `--lib serial` row below) |
| `cargo test -p codex-core --lib serial` (the plan's own filter) | 85 after the review round | **85 passed, 0 failed** on the 2026-12-21 re-run after the fixes (was 74) |

Before this change, the same commands measured **35 / 0** (`--test all serial_local`) and **39 / 0**
(`--lib serial_local`); both reproduce the previously recorded numbers exactly, and the integration delta
is exactly the four tests above. Nothing outside `core/tests/suite/serial_local_*.rs` and this ledger was
changed, and every wait in the new tests is bounded by a named constant and derived from an observable
request, thread event or counter — no test passes because it slept.

Scratch hygiene for these runs: `TMP`/`TEMP`/`TMPDIR` pointed at `I:\Temp\Temp\g12`; after three full
`serial_local` runs that directory holds 12 leftover `codex-core-testsXXXXXX` harness dirs (266 MB) and
`C:\Users\B\AppData\Local\Temp` gained nothing (958 entries before, 952 after). Nothing outside
`I:\Temp\Temp` was deleted, including the pre-existing `.out`/`.err`/`.pid` files under `codex-rs/`.

## Operating rules

- Anything that compiles runs **serially**. One `codex-rs/target/` means
  concurrent cargo invocations block on the target-dir lock; parallel implement
  agents would burn wall time for nothing. Read-only research and review agents
  may run in parallel.
- Measured cycle cost on this machine (use it to budget every gate): cold build
  19m49s; `cargo check -p codex-config -p codex-core --lib` 37s warm; any edit to
  core forces ~93s to rebuild the core lib-test target; `codex-config --lib` ~21s
  warm; no-op cargo invocation ~2s. So core edits are affordable at roughly two
  minutes per loop, and the integration test target must be run narrow.
- `agent::control` suites need `RUST_MIN_STACK=134217728`:
  `agent::control::residency::tests::interrupted_v2_agent_is_lost_after_residency_
  eviction` overflows the default 8 MB test stack and takes the whole suite down
  with `STATUS_STACK_OVERFLOW`. Reported as pre-existing (the gate-8 diff adds one
  `Copy` enum field and a `SerialLocal`-gated check), but **not proven** against a
  clean HEAD — proving it needs a revert-and-rebuild cycle. Treat as an
  environment quirk until baselined.
- Default scheduling and permission behavior must stay bit-identical. Existing
  suites (`agent::control`, config, guardian) run at every core gate, not only at
  G12, because the deferral touches the shared dispatch funnel.
- Evidence classes stay separate: backend test, panel test with mock inference,
  panel test with a real local model. A terminal-only demonstration is partial
  progress, per the plan.
- Panel gates need the user. Automation can prove the backend half — process
  identity, mock-endpoint request logs, app-server events — but observing the
  Codex webview, pressing Stop, and answering an approval prompt are manual
  actions. G14's exit criteria must be written as a scripted procedure for the
  user, with the automated half captured beforehand.

## Clean-HEAD baseline (measured, separate worktree, 2026-12-18)

A pristine HEAD build in a throwaway worktree with its own target dir. This is
what the working-tree results must be compared against. Logs kept at
`n:\Code\BASELINE-LOGS`.

| suite | at HEAD |
| --- | --- |
| `--lib` full | 3216 run, 3200-3202 passed, 10-12 failed (±2 noise) |
| `--lib agent::control` | 105 run, **0 failed** with `RUST_MIN_STACK` |
| `--lib websocket` / `--lib prewarm` | 24 / 13, **0 failed** |
| `--lib compact` / `--lib guardian` | 146/2 failed, 182/4 failed |
| `--test all agent_execution` | 22 run, 0-1 failed (**flaky at HEAD**) |
| `--test all multi_agent` | 78 run, **0 failed**, stable across repeats |
| `--test all subagent_notifications` | 58 run, **5 failed**, identical names both runs |
| `--test all compact` / `--test all guardian` | 295/17-19 failed, 276/38-42 failed (**±5 run-to-run**) |
| `--test all` full | 3179 run, ~2600-2609 passed, **467-476 failed** at HEAD |

Consequences:
- The 11 `--lib` failures previously attributed to the gate changes are
  **pre-existing at HEAD**, same names. The working tree is at or below baseline.
- The filtered `--test all` suites are unstable by ±2-5; a delta smaller than ~5
  is noise. Never claim a regression from one run.
- `cargo test -p codex-core --test all` unfiltered needs `cargo build --workspace
  --bins` first, or ~650 tests fail on missing helper binaries. Full-suite counts
  are therefore only comparable bin-to-bin; prefer filtered suites.
- `codex-code-mode-host` **cannot be built on this machine**: the `v8` build
  script panics with symlink error 1314 ("A required privilege is not held by the
  client"). That, plus MCP streamable-HTTP decode failures and deterministic
  hangs in `scenarios::agent_message_board::http::*`, account for the ~470
  integration failures at HEAD. A real Linux runner (CI) is the only way to get a
  clean integration signal here.
- Two ordered-`list_thread_ids` assertions in `serial_local_execution.rs` were
  comparing against HashMap iteration order and flaked; fixed to sorted-set
  comparison.

## Machine constraint discovered

The full `--test all` runs leaked 14,537 `.tmpXXXXXX` test homes into
`C:\Users\B\AppData\Local\Temp` (killed hung processes left them behind), taking
C: from 43 GB free to **0 GB**. Reclaimed by deleting today's test temp dirs
under the user's approval. **All test runs from now on set `TEMP` and `TMP` to
`I:\Temp\Temp`** (1.1 TB free) per the user's instruction; Claude Code's own temp
needs `CLAUDE_CODE_TMPDIR` on restart to move off C:.

## Known-failing baseline (do not misattribute)

`cargo test -p codex-core --lib` on this machine, with gate changes applied, is
`3211 passed; 11 failed; 4 ignored` in 116s. The 11 are environmental, not
regressions, and reproduce in isolation: 1 symlink-privilege failure
(`agents_md_paths_preserve_symlinked_cwd`, "A required privilege is not held by
the client"), 2 from the missing `codex-code-mode-host` binary, 6 MCP/Apps server
startup failures (`hook_mcp_executor`, `search_mcp_*`,
`mcp_budget_stop_at_handoff`), 2 Guardian `input_budget` 30s review timeouts.
Plus `agent::control::residency::tests::interrupted_v2_agent_is_lost_after_residency_
eviction` needs `RUST_MIN_STACK=134217728` (see operating rules). **This baseline
is still unverified against a pristine HEAD**; a clean-tree baseline run is owed.

## Join semantics that constrain later gates

- The join settles at the **first** terminal turn status. A worker that receives
  `trigger_turn` mail afterwards starts a turn the join does not follow, so the
  parent barrier must not route mail into a worker it is joining.
- `JoinOutcome::Uncertain` means the child's runtime vanished, or its interrupted
  turn was still running past `TURN_UNWIND_BOUND` with no terminal status observed
  (`agent/control/join.rs:88-93`). In the second case the join leaves the child
  running rather than terminating it; the serial drain records an `uncertain`
  failure output for the call (`serial_batch.rs:1330`) and releases the worker
  afterwards. Stop the batch, report the affected call ID, start no further
  generation; a follow-up `release_worker_capacity` may legitimately return
  `NotFound` when the runtime was already gone.
- `release_worker_capacity` is itself unbounded (`wait_until_terminated`), so the
  drain wraps it in `TERMINATE_WINDOW`; a release that times out is a **leaked
  slot**, and the batch stops and reports it in that call's output rather than
  letting the next spawn walk into a capacity error.
- A joined worker's completion is also delivered as parent mailbox mail by
  unmodified native machinery. That mail must not stop batch admission, and for
  serial workers the duplicate copy is suppressed at the source
  (`agent/control/completion.rs:97-107`), keyed by a marker set written when the
  child is created. Entries are never removed from that set: thread ids are not
  reused, and dropping at release reopens the mail window.
- The drain is exposed on the V2 runtime first — completion mail is the V2
  delivery path, V1 injects a fragment without a turn — so every runtime needs
  its own batch test, not just a V1 one.

## G13: the gate is per process — what is and is not guaranteed (measured 2026-12-18)

The plan's acceptance line is "at most one active generation … test across windows
and processes" (`SERIAL_SUBAGENT_PLAN.md:24`). That test fails today, and it fails
by construction, so the guarantee is narrowed here instead of claimed.

**Mechanism, read out of the code.** `generation_gate()` (`core/src/serial_generation.rs:535`)
takes the gate for a `service_key` from `gate_registry()` (`:527`), a
`static OnceLock<Mutex<HashMap<String, Arc<GenerationGate>>>>`. A `OnceLock`
static has one instance per **OS process**, and each `GenerationGate` holds one
`tokio::sync::Semaphore::new(SERVICE_PERMITS)` (`:249`) — an in-process object.
The module imports no file, named-object, socket or shared-memory API, and no
other crate mediates admission. Two app-server processes therefore open two
independent permits for the same endpoint. The gate is only consulted when the
client was built with `with_serial_generation_gate(true)` from
`agents.subagent_execution_mode = "serial_local"` (`client.rs:805`, callers
`session/session.rs:2103` and `memories/write/src/runtime.rs:355`); otherwise
`admit_generation` returns `Send(None)` at `client.rs:830` without touching the
registry.

**Measured.** Harness `tools/serial_local_dev/g13_two_process.py` (added with this
row) starts N `codex-app-server.exe` processes against one `mock_responses_server.py`
on `127.0.0.1:55777`, each `--strict-config`, each tagged with its own
`x-g13-proc` header so every request names the process that dialled it, and each
driven over stdio JSON-RPC (`initialize` → `thread/start` → `turn/start`). The
peak is re-derived independently by sweeping the JSONL request/stream_end
intervals, and at the first instant the mock reports two generations open the
harness records every process's PID, `tasklist` proof the PID is alive, and its
ESTABLISHED TCP peers. One open stream is one generation: the generated
`config.toml` pins `request_max_retries = 0` and `stream_max_retries = 0`, so a
row pair cannot be a transport retry. The `b524200427` harness revision (2026-12-21) counts only `/responses` POSTs, counts an unclosed stream to the last observed timestamp and reports it, and exits 2 rather than 0 on a vacuous measurement (zero generations, fewer process markers than processes, or an unclosed stream); its `--self-test` asserts 11 synthetic cases. Binary: `codex-rs/target/debug/codex-app-server.exe`
(2026-12-18 18:13, after the feature commits). Because every process runs
`--strict-config` and reaches `initialize ok`, the run also proves that binary
accepts `[agents] subagent_execution_mode = "serial_local"` — the older
`target/debug/codex.exe` (2026-12-17 23:29) does not and would silently fall back
to defaults.

| run | processes | config | generations at the endpoint | peak concurrent | per process |
| --- | --- | --- | --- | --- | --- |
| one 3-call spawn batch, hold 4s | 1 | serial_local | 5 | **1** | 1 |
| plain turns, hold 8s | 2 | serial_local | 2 | **2** | 1 each |
| plain turns, hold 8s | 3 | serial_local | 3 | **3** | 1 each |
| one 3-call spawn batch, hold 5s | 2 | serial_local | 6 (parent + 3 children + parent re-sample, + 1 from the other process) | **2** | 1 each |
| one 3-call spawn batch, hold 4s | 2 | default native (no `[agents]` table) | 8 | **5** | 4 and 1 |

Process topology for the 2-process run: PIDs 1072 and 5012, both `os_pid_alive:
true` at the sample where the mock reported `active: 2`, one ESTABLISHED socket
each to `127.0.0.1:55777` (local ports 59002 and 59010). Spawn-heavy detail: the
three child threads' rollouts were created 5s apart inside one process, and that
process's 5 generations never overlapped — so the **in-process** gate is doing
its job, and the last row is the control that proves it: with the mode left at
default the same topology reaches 5 concurrent, 4 of them from a single process.

**Guaranteed.** Inside one app-server process: at most one generation at a time
per physical endpoint (keyed by `service_key`, `core/src/serial_generation.rs:454-499`: the scheme-folded origin for a parsed endpoint, with the path preserved when there is no host or `Url` rejects the endpoint), covering
the parent, every child session, the blocking approval reviewer, background
compaction and the detached memories client; retries are separate admissions; the
wait queue is FIFO and a dropped or cancelled request leaves it.

**Not guaranteed.** Anything across processes. Two VS Code windows are two
app-server processes, and each holds its own permit, so the endpoint sees up to
one generation per live process at once — measured 2 at two processes and 3 at
three. Nothing detects it either: `generation_gate_stats()` only sees this
process's counters, so a panel rendering gate G11's counters can read "active 1"
while the server is mid-second-decode.

**What that means for a user of `serial_local`.** Use one local endpoint per
app-server process, or one app-server process per endpoint. Concretely: keep one
VS Code window per local model endpoint, or give each window its own endpoint (a
separate port or a separate server instance). The alternative the plan already
names (`SERIAL_SUBAGENT_PLAN.md:115`) is to let the endpoint itself hold the
queue — a server configured to admit one decode at a time bounds every client
including non-participating ones, and Codex's gate then means Codex never *depends*
on that queue. No such server has been run here: that measurement belongs to G14
and its acceptance number is the server's own admission count, not Codex's counter.

**Why no OS object was added in this change.** Every candidate breaks one hard
requirement, and the break is in the codebase's permit lifetime, not in the
syscall:

- *Named semaphore, max count 1.* Windows does not restore a semaphore count when
  a process exits holding it, so a killed or crashed app-server leaks the only
  slot permanently. No in-process observer can tell a leaked slot from a busy
  one, which is a panel that never generates again.
- *Named mutex.* Abandonment is keyed to the owning **thread**, but the release
  point here is `Drop` of `GenerationPermit` (`serial_generation.rs:414-442`)
  inside the transport mapper task (`client.rs:3505`, permit shadowed as `let generation = generation;` `:3533`, release exits `:3552-3558`, `:3695`, `:3698`, `:3701-3706`)
  — not the thread that would have taken a kernel wait. If that blocking thread
  goes away while the generation is live, the mutex is silently free while the
  stream is still open; the next process learns only via `WAIT_ABANDONED`, after
  the overlap already happened. Mutex waiters are also not FIFO, so the fairness
  the module documents would hold in-process and be lost between processes.
- *Byte-range lock / `flock`* (the pattern the repo already uses at
  `app-server-daemon/src/backend/windows.rs:267` and `pid.rs:677`) *is*
  crash-released, but only as a non-blocking try-lock. A waiting generation would
  have to poll, and ordering would have to be layered on as a lease protocol with
  its own crash windows and a liveness check that compares process start times
  (`pid.rs` does exactly that for a daemon reservation). With leases, fairness and
  crash recovery, that is a broker on the request path of every serial turn, not
  a permit.

Cancellability is independent of the object and equally hard: today an abandoned
request leaves the queue because `acquire_owned` is cancellation-safe and the
caller drops the future (`serial_generation.rs:326-347`, `client.rs:818-821`).
No kernel wait on any of these objects can be dropped along with the future.

**Decision, 2026-12-18: accepted as narrowed; G13 is closed, not deferred.** The
delivery target is a single VS Code window against one local endpoint, so the
per-process guarantee is the whole guarantee that deployment needs: one active
generation per endpoint. The operator rule that comes with accepting it, and the
one thing to remember if that assumption ever changes: **one window per local
endpoint, or one endpoint per window.** Nothing in the panel detects a second
participant, so two windows against one endpoint interleave generations silently
(measured peak 2 at two processes, 3 at three). No code was written to close the
gap.

**Follow-up if G13 is reopened as code.** The plan's other option (`SERIAL_SUBAGENT_PLAN.md:115`):
one machine-local broker that owns the queue — a loopback unix socket or named
pipe that answers "may I generate" in arrival order, holds nothing while a
person, a tool or a child is in the loop, releases when the transport ends, and
treats a disconnected client as an ended generation. It would have to provide
what the current module cannot express: crash-released leases, fairness across
processes, attribution of an abandoned generation, and an honest statement that
non-participating clients (a `codex exec`, a different Codex build, a `curl`) are
outside it — which is why only a server-side queue can ever make "peak server
generation 1" true. The cheap intermediate, not built here, is detection rather
than exclusion: a participant count in `generation_gate_stats()` so the panel can
show "N processes are gated on this endpoint" instead of silently showing 1.

## Blocked on the user

- G2b and G14 need a human at the panel: launching a disposable VS Code instance
  is scriptable (`tools/serial_local_dev/launch.ps1`, and since 2026-12-19
  `tools/serial_local_dev/panel_start.ps1`, which preflights the package and then
  calls it), but reading the webview, pressing Stop and answering an approval
  prompt are not. Both gates are now **staged**: `docs/SERIAL_SUBAGENT_PANEL_RUN.md`
  is the runbook, and its checklist rows A-D are the G2b half (the extension
  actually loaded the staged fork binary, the mock saw the disposable home's marker
  header, a turn started with no `auth.json`, and the reply shown is the mock's).
  Everything else in that checklist is G14.
- G14 needs a real local model endpoint, or explicit acceptance that it ships
  marked unverified. Decided 2026-12-17: mock endpoints for all scheduling tests
  now, the real-model procedure delivered as a scripted checklist and marked
  unverified until an endpoint exists. G13 is no longer waiting on this: its
  cross-process half is narrowed in writing against a two- and three-process mock
  measurement ("G13: the gate is per process"), which is the evidence class a mock
  can produce. What only a real endpoint can still answer is whether a
  server-side one-generation queue holds peak 1 across processes — that is G14.

## G2 dev harness (built, not yet run against the panel)

`tools/serial_local_dev/` holds the spike runbook: a mock Responses SSE server
that scripts N spawn calls in one response and logs request boundaries with peak
concurrency to JSONL, a packager that stages the fork exe with the helpers the
extension forces on, a disposable `CODEX_HOME` config pinned to that mock as the
only provider, a backend verifier, and a cleanup script. Corrections it produced
against this file's assumptions:

- The extension's own `bin/windows-x86_64/codex-package.json` declares
  `"entrypoint": "bin/codex.exe"` while `codex.exe` sits at that directory's
  root, so `CodexPackageLayout::from_exe` returns `None` for the shipped layout
  and helpers resolve as siblings. Do not copy the shipped manifest.
- Helpers belong in `codex-resources/`, not `codex-path/`; only `rg.exe` goes in
  `codex-path/`.
- `codex-windows-sandbox-service.exe` and `codex-exec-server.exe` are absent from
  the installed extension, so the spike borrows the four helpers that are there
  and treats the missing two as optional.
- `chatgpt.cliExecutable` is `scope: application`, so a disposable instance needs
  its own `--user-data-dir`; there is no `CODEX_HOME` setting — the variable must
  be set in the shell that starts VS Code (`utils/home-dir/src/lib.rs:14-22`).
- Main spike risk, unverified: helpers borrowed from extension 26.1215 against
  the fork's `0.0.0` binary. It only bites when a sandboxed command or the
  code-mode host runs, which is exactly what the approval check exercises.

# Serial subagent mode: running the VS Code extension against this fork

Who this is for: you are going to do this by hand in VS Code. You only need a
terminal where a script or one command is explicitly given.

What you are turning on: the official Codex VS Code extension, pointed at a
`codex.exe` built from this fork, where that binary honours a new config key
`agents.subagent_execution_mode` with two values:

- `"native"` — the default, and today's behaviour, unchanged.
- `"serial_local"` — when one parent model response emits several agent-spawn
  calls, Codex accepts all of them and runs **one whole child task at a time, in
  the order the calls appeared**, then resumes the parent with every outcome,
  while your local inference service never sees more than one active generation.

To undo any of this, in the order that keeps your real VS Code safe, see
`SERIAL_SUBAGENT_ROLLBACK.md`.

Evidence discipline: every claim below is marked **[verified]** (read from this
checkout or from the installed extension, cited), **[observed]** (I ran it, on
this machine, and the output is quoted), or **[UNVERIFIED: reason]**. The panel
half of this feature is deliberately not closed — see "Open questions" at the
end (gate G14 in `SERIAL_SUBAGENT_GATES.md`).

---

## 1. What the mode is for, and exactly what it guarantees

It exists for a local model on a single-slot inference service (one llama.cpp /
llama-server style endpoint that can only hold one generation at a time, or one
you do not want oversubscribed). A normal Codex turn that emits three
`spawn_agent` calls starts three children, and all three plus the parent put
requests on that endpoint at once.

Under `serial_local`, the following hold. The left column is what the code does;
the right column is how it was established.

| Guarantee | Evidence |
| --- | --- |
| Every spawn call in the parent's response is **accepted**; none is rejected with a capacity error. | **[verified]** a 10-spawn test asserts zero `AgentLimitReached`: `serial_local_capacity_one_no_limit_error` (`codex-rs/core/tests/suite/serial_local_execution.rs`). |
| The calls are **not launched eagerly**. Thread creation happens in the drain, one at a time. | **[verified]** the dispatch future is built but not called at the funnel (`core/src/stream_events_utils.rs:418-510`); `serial_local_zero_eager_launches` proves exactly one child thread is live. |
| Children run **in source order**, one whole task each: launch → join → release. | **[verified]** `drain_serial_batch` (`core/src/session/turn.rs:3495+`); `serial_local_drain_joins_and_releases_every_worker`. |
| A tool call that runs **between** two spawns sees the first child's finished work. | **[verified]** `serial_local_command_between_spawns_sees_first_worker` (a real file write read by a real command). Under `native` this does not happen — see `SERIAL_SUBAGENT_TRACE.md` §2. |
| The parent **cannot start another model request, drain its mailbox, or finish the turn** until the batch is settled, and it is then resumed with one bounded output per call. | **[verified]** the parent barrier (`SERIAL_SUBAGENT_GATES.md` G7); `record_step_items` per entry at `turn.rs:3666`. |
| The inference service sees **at most one active generation per resolved endpoint, process-wide**. | **[verified]** one cancellation-aware semaphore per service origin (`core/src/serial_generation.rs:106`, `service_key` `:454`), acquired inside the retried body at both wire sites (`client.rs:2526-2534` HTTP, `:2968-2984` websocket) and released only at stream end; native mode consults no gate at all (`client.rs:830`). This is per **process**. |
| Spawned agents get the **same tools and permissions** as in native mode. | **[verified]** `serial_local_grants_no_extra_tools_or_permissions` compares advertised `tools[]` and the effective permission profile. |
| Guardian approval review is pinned to the same local service, and **refuses to run somewhere else** rather than drifting. | **[verified]** `core/src/guardian/serial_route.rs:155`, enforced per request at `guardian/review.rs:189-201`; a refusal fails closed into `ReviewDecision::denied`. |
| The mode **survives resuming a session**, including after a VS Code restart. | **[verified]** the mode is re-read from `config.toml` at resume time (`app-server/src/config_manager.rs:770` → `start_thread` with `InitialHistory::Resumed` at `thread_processor.rs:4637`); `serial_local_v1_resume_from_home_config_keeps_the_mode`, plus a wire run where four spawn-batch turns stayed drained at peak generation 1 across `thread/start`, same-process `thread/resume`, and a resume in a **new** `app-server` process — the matched `native` control gave peak 4. Consequence: keep the `[agents]` block in `config.toml` as long as old sessions may be resumed; removing it flips a *cold* resume back to native silently. |

What it does **not** guarantee — do not assume these:

- **Not cross-process.** Two VS Code windows (two `app-server` processes) against
  one endpoint are *not* mutually excluded, and that is the settled design, not an
  open bug: gate G13 is **narrowed in writing** with the overlap measured
  (`SERIAL_SUBAGENT_GATES.md`, "G13: the gate is per process"). Two processes
  against one endpoint produced **2 concurrent generations**, three produced 3,
  and each process was itself capped at 1 — reproduce with
  `python -I tools/serial_local_dev/g13_two_process.py --procs 2 --mode text --hold 8`.
  So: one window per local endpoint, or point each window at its own endpoint (a
  separate port or a separate server instance). Nothing in the panel will warn
  you — `generation_gate_stats()` only counts this process — so this is a rule to
  follow, not a condition to detect.
- **Not a queue cap.** `agents.max_concurrent_threads_per_session = 1` does not
  bound how many spawn calls can be queued; the mode rejects the key at any
  value above 1 precisely so nobody reads it as a queue size (§5).
- **Not verified against a real local model.** Every scheduling test uses a mock
  endpoint (decided 2026-12-17 in `SERIAL_SUBAGENT_GATES.md`).
- **Not Linux-tested.** Gate G18 records suites that do not even compile on
  Windows. See the G18 row before trusting an integration signal from either OS.

---

## 2. Build the binary

Cargo is not on `PATH` on this machine; it lives at
`C:\Users\B\.cargo\bin\cargo.exe`. In PowerShell:

```powershell
& "$env:USERPROFILE\.cargo\bin\cargo.exe" build -p codex-cli --bin codex
```

Run it from `n:\Code\CODEX-SERIAL\codex-rs`. The result is
`codex-rs\target\debug\codex.exe` (419 MB for a debug build). **[observed]** that
file exists here and `--version` reports `codex-cli 0.0.0`.

Measured on this machine (**[verified]**, recorded in `SERIAL_SUBAGENT_GATES.md`
G0): a cold build is **19m49s**, a warm rebuild after a `core` edit is on the
order of 90s-plus-link. `just`, `bazel` and `pnpm` are absent, so justfile
recipes must be run as their underlying cargo commands.

### Make sure the binary you built actually knows the key

**[observed]** On this machine, at the time of writing,
`codex-rs\target\debug\codex.exe` is dated **2026-12-17 23:29**, while the
feature commits are dated **2026-12-18 14:17–14:21** (`e7b6be5edd` config mode …
`a9efb5ab98` guardian route). That binary predates the feature: with
`subagent_execution_mode = "serial_local"` in its config it logged

```
ERROR codex_app_server: Invalid configuration; using defaults.
<your config.toml>:8:1: invalid type: string "serial_local", expected struct AgentRoleToml
```

because that binary has no such field, so the key falls into the flattened
`[agents.<role>]` map and is parsed as a role table. **If you see that message,
you are running a binary from before the feature. Rebuild.** Check the file's
date (`Get-Item codex-rs\target\debug\codex.exe`) before you blame your TOML.

To check a binary for the key without touching your real Codex home
(**[observed]** for the failing shape only — I ran it against the stale binary
above; I did not run it against a rebuilt one):

```powershell
$probe = "I:\Temp\Temp\serial-check"          # any empty disposable dir
New-Item -ItemType Directory -Force -Path $probe | Out-Null
@'
model = "gpt-5.6-luna"
model_provider = "probe"
[model_providers.probe]
name = "loopback probe, closed port"
base_url = "http://127.0.0.1:1/v1"
wire_api = "responses"
requires_openai_auth = false

[agents]
subagent_execution_mode = "serial_local"

[analytics]
enabled = false
'@ | Set-Content -Encoding utf8 "$probe\config.toml"

$env:CODEX_HOME = $probe
& "n:\Code\CODEX-SERIAL\codex-rs\target\debug\codex.exe" app-server
# Ctrl+C after a few seconds. No "Invalid configuration" line = the key parsed.
Remove-Item Env:\CODEX_HOME
```

**[observed 2026-12-19, so the caveat above is closed]** — run against
`codex-rs\target\debug\codex.exe` rebuilt at 00:53:31 from `HEAD 443e807d53`, using
the staged package and the extension's own argv
(`-c features.code_mode_host=true -c features.windows_sandbox_service=true app-server
--analytics-default-enabled`, `CODEX_HOME` = the kit's disposable home): the only
stderr output was

```
ERROR codex_app_server: `[features].multi_agent` is deprecated. It still controls
the V1 fallback. `[agents].enabled = false` disables subagent tools even when the
model selects a subagent version, unless `[features].multi_agent_v2` is enabled.
```

— no `Invalid configuration` line and no `expected struct AgentRoleToml` line, so
the key parsed. That deprecation ERROR is the kit's `multi_agent = true` line being
acknowledged; it is not a config failure, and `verify_backend.ps1` deliberately
does not treat it as one. `tools\serial_local_dev\panel_start.ps1` now runs this
check for you on every start and FAILs if the line ever appears.

The base config field itself is **[verified]** in source:
`Config` field `Config::subagent_execution_mode`
(`codex-rs/config/src/config_toml.rs:831`, enum `:848`), resolved to
`Config` (`codex-rs/core/src/config/mod.rs:1048`, `:4553-4565`), and the
generated schema lists exactly two values (`codex-rs/core/config.schema.json` →
`SubagentExecutionMode`).

---

## 3. Install it as the extension's CLI

The extension reads one setting, `chatgpt.cliExecutable`. I read the declaration
out of the installed extension on this machine
(`%USERPROFILE%\.vscode\extensions\openai.chatgpt-26.1215.40051-win32-x64\package.json`)
— **[verified]**:

```json
"chatgpt.cliExecutable": {
  "description": "DEVELOPMENT ONLY: Path to the Codex CLI executable. You do NOT need to set this unless you are actively developing the Codex CLI. If set this manually, parts of the extension may not work as expected.",
  "type": ["string", "null"],
  "default": null,
  "scope": "application",
  "restricted": true
}
```

Two consequences:

- `scope: application` — VS Code resolves it from the **instance's user settings
  file**, not per workspace folder and not per profile. So the reliable way to
  set it is the user settings JSON of a disposable instance you start with
  `--user-data-dir <dir>`: for that instance the user settings file is
  `<dir>\settings.json`. **[verified]** the declaration, above.
  **[UNVERIFIED: the resolution rule itself — that VS Code reads it from
  `<dir>\settings.json` and ignores it elsewhere — has never been checked at a
  panel; it is assumption 1 in `tools/serial_local_dev/README.md`.]**
- `restricted: true` — VS Code will not let a workspace settings file set it, and
  the Settings editor may not offer it at all. **[verified]** that it is
  declared restricted; **[UNVERIFIED: what the Settings editor does with a
  restricted setting — edit the JSON file instead of hunting for it in the UI.]**

### The disposable instance

`tools/serial_local_dev/stage_package.ps1` builds a package directory around
your `codex.exe`, and `set_cli_setting.ps1` writes the setting into a disposable
instance's user settings file. **[observed]** I ran both; this is the file
`set_cli_setting.ps1` produced:

```text
N:\Code\CODEX-SERIAL\tools\serial_local_dev\vscode-user\settings.json
{
    "chatgpt.cliExecutable":  "N:\\Code\\CODEX-SERIAL\\tools\\serial_local_dev\\staged\\bin\\codex.exe",
    "chatgpt.openOnStartup":  true
}
```

If you would rather edit it by hand, that is the whole key set, in
`<your disposable dir>\settings.json` (`tools/serial_local_dev/settings.json`
documents the same fragment):

```json
{
  "chatgpt.cliExecutable": "N:\\Code\\CODEX-SERIAL\\codex-rs\\target\\debug\\codex.exe"
}
```

Use double backslashes in JSON.

Then start the instance so that it can see both the setting and your Codex home:

```powershell
$env:CODEX_HOME = "N:\Code\CODEX-SERIAL\tools\serial_local_dev\codex-home"
code --user-data-dir "N:\Code\CODEX-SERIAL\tools\serial_local_dev\vscode-user" `
   --new-window "N:\Code\CODEX-SERIAL\tools\serial_local_dev\scratch-workspace"
```

(**[observed]** that `tools/serial_local_dev/launch.ps1` runs exactly this with
the mock started for you — I did not run `launch.ps1`, because it opens a real
VS Code window and I had no one at the panel; `--user-data-dir` and
`--extensions-dir` are separate flags in `code --help` 1.141.0, so a disposable
user-data dir still loads the installed extension.)

**Do not use a bare `target\debug\codex.exe` as the override.** The extension
always launches the override with `-c features.code_mode_host=true -c
features.windows_sandbox_service=true app-server --analytics-default-enabled`
(**[verified]** — I read that argv out of the installed bundle
`out/extension.js` of 26.1215.40051: the strings
`features.windows_sandbox_service=true","app-server","--analytics-default-enabled"`
are there), and the fork **refuses to search `PATH`** for the sandbox helpers a
packaged build would carry (`codex-rs/windows-sandbox-rs/src/helper_materialization.rs:52` — "Missing packaged helpers must fail rather than search PATH or create a copy" — with the lookup at `:156-167`).
That is why the staging script exists: it produces

```text
staged\codex-package.json          layoutVersion 1, "entrypoint": "bin/codex.exe"
staged\bin\codex.exe               your binary
staged\bin\codex-code-mode-host.exe
staged\codex-resources\codex-command-runner.exe
staged\codex-resources\codex-windows-sandbox-setup.exe
staged\codex-path\rg.exe
```

**[observed]** that staging produced exactly that tree here, copying the four
helpers from the installed extension and skipping
`codex-windows-sandbox-service.exe` and `codex-exec-server.exe`, which the
installed extension does not ship. **[UNVERIFIED: that those borrowed helpers
(0.179.0-line) are wire-compatible with the fork's `0.0.0` binary — assumption 5
of the kit; it only bites when a sandboxed command or the code-mode host runs.]**

### CODEX_HOME has no setting

There is no VS Code setting for the Codex home. The bundle resolves it as
`process.env.CODEX_HOME ?? os.homedir()/.codex` (**[verified]** — the string
`CODEX_HOME could not be resolved")}return process.env.CODEX_HOME??…` is in
`out/extension.js`), and the Rust side honours the same variable
(`codex-rs/utils/home-dir/src/lib.rs:14-22`: if `CODEX_HOME` is set it **must
exist and be a directory**, and the value is canonicalized; a path that is not a
directory is a hard startup error). So `CODEX_HOME` has to be set in the shell
that starts Code, before `code` is launched. **[UNVERIFIED: that it reaches the
extension host end-to-end on a real panel run — assumption 2 of the kit; the
marker header in `config.toml` is what settles it the first time.]**

---

## 4. Set the config key

Put this in the `config.toml` of the Codex home the panel actually reads:
`%CODEX_HOME%\config.toml` if you set `CODEX_HOME`, otherwise
`%USERPROFILE%\.codex\config.toml`.

```toml
[agents]
subagent_execution_mode = "serial_local"
```

That is the whole change. It is per-Codex-home, so a disposable
`CODEX_HOME` is the safest place to try it. Absent key = `native`; nothing else
in your config moves.

Rules the resolver applies (**[verified]** in
`codex-rs/core/src/config/mod.rs:4553-4565` and the validators at
`:3532-3620`, and covered by the `serial_local_*` tests in
`codex-rs/core/src/config/agent_config_tests.rs`):

| You write | Result |
| --- | --- |
| nothing | `native`, default thread cap. Unchanged behaviour. |
| `subagent_execution_mode = "serial_local"` | accepted. |
| … plus `max_concurrent_threads_per_session = 1` | accepted, and it means **one worker** on both runtimes. |
| … plus `max_concurrent_threads_per_session = 2` or more | **rejected** (§5.1). The legacy alias `max_threads = 4` is rejected too, and the error names the modern key. |
| … plus `features.multi_agent_v2.max_concurrent_threads_per_session = 1` | **rejected** (§5.2). |
| … plus `features.multi_agent_v2.max_concurrent_threads_per_session = 2` | accepted (2 root-inclusive = 1 worker). |
| `subagent_execution_mode = "serial"` (or any other spelling) | rejected as a parse error (§5.4). |

Which runtime you land on is a separate question and it is not the flag alone:
`models-manager/models.json` pins `multi_agent_version` per model slug, and that
pin is honoured even when `Feature::MultiAgentV2` is off
(**[verified]**, recorded under "Runtime coverage" in `SERIAL_SUBAGENT_GATES.md`).
For a model unknown to that file — which is what any custom local provider is —
it falls back to the features, and `Feature::Collab` defaults on, so a
local-model panel run is expected to take the **V1** path: the namespace is
`multi_agent_v1` and the tool is `spawn_agent` (**[verified]**
`core/src/tools/handlers/multi_agents_spec.rs`, V1 args `{message}`; V2 uses the
`collaboration` namespace and `{message, task_name}`). The kit's disposable
`config.toml` pins `model = "gpt-5.6-luna"` for exactly this reason.

---

## 5. The validation errors, verbatim, and what they do to your session

**First, the part that surprises people: a rejected config is not fatal to the
extension.** The app-server turns a config load/validation error into a
`ConfigWarningNotification` with the summary `Invalid configuration; using
defaults.` and then **loads the default config** and carries on
(**[verified]** `codex-rs/app-server/src/lib.rs:587-606`). The default config is
`native`. So a typo in these keys silently drops you back to today's behaviour
plus a warning. Pass `--strict-config` if you want the bad config to be fatal when you run
the binary yourself — it is a real flag on several subcommands
(`codex-rs/cli/src/main.rs:315` `review`, `:403` `resume`, `:594` `app-server`) and
is merged into `exec` at `:1308`. The extension never passes it (**[verified]**
from the argv in §3).

**[observed]** the warning shape on stderr, from the stale binary in §2:

```
2026-12-18T23:35:26Z ERROR codex_app_server: Invalid configuration; using defaults.
I:\Temp\Temp\serial-doc-probe\home-a_agents_limit_2\config.toml:8:1: invalid type: string "serial_local", expected struct AgentRoleToml
```

**[UNVERIFIED: how that warning is drawn in the webview.** The notification
carries `summary`, `details`, a file path and a text range
(`app-server/src/lib.rs:325-339`), and the TUI has a test for it; I never saw
the panel render one.]**

The three mode-specific errors below are quoted from source
(`core/src/config/mod.rs`). They are covered by unit tests, which assert the
substrings marked ★ — but note the caveat at the end of this section.

### 5.1 `agents.max_concurrent_threads_per_session > 1`

```
agents.max_concurrent_threads_per_session must be 1 when
agents.subagent_execution_mode is "serial_local": serial local mode keeps one
subagent worker running at a time, and
agents.max_concurrent_threads_per_session does not cap the queue of pending
subagent requests
```

★ `must be 1`, ★ `one subagent worker`, ★ `does not cap the queue`. The check
runs at `config/mod.rs:4559`; the message is built in
`validate_serial_local_thread_limit` (`:3604-3620`).
Fix: write `= 1`, or delete the key. The same error fires for the legacy alias
`agents.max_threads = 4`, and it names `agents.max_concurrent_threads_per_session`
(**[verified]** — test `serial_local_mode_rejects_legacy_thread_limit_above_one`).

### 5.2 `features.multi_agent_v2.max_concurrent_threads_per_session <= 1` — the trap

This one is the trap. The V2 key is **root-inclusive**: the number counts the
parent turn too, so `1` leaves **zero** worker slots and the first spawn fails.
Native mode accepts the spelling and hands you a session where no agent can ever
start. `serial_local` rejects it instead:

```
features.multi_agent_v2.max_concurrent_threads_per_session must be at least 2
when agents.subagent_execution_mode is "serial_local":
features.multi_agent_v2.max_concurrent_threads_per_session is root-inclusive, so
1 leaves 0 for subagent workers once the root turn is counted and the first
spawn fails. Set agents.max_concurrent_threads_per_session = 1 instead; that key
is resolved root-inclusive too, so 1 means one worker.
```

★ `root-inclusive`, ★ `agents.max_concurrent_threads_per_session = 1`. Raised in
`validate_serial_local_thread_limits` (`config/mod.rs:3542`, message at `:3556`).
**[verified]** the arithmetic is real, not a message: the test
`serial_local_mode_rejects_multi_agent_v2_thread_limit_of_one` also loads the
same TOML in **native** mode and asserts
`effective_agent_max_threads(V2) == Some(0)`.

The asymmetry to keep straight: `agents.max_concurrent_threads_per_session = 1`
→ internally `1 + 1`, then `-1` for the root → **1 worker** (both runtimes).
`features.multi_agent_v2.max_concurrent_threads_per_session = 1` → stays 1 →
**0 workers**. Prefer the `agents.*` spelling.

### 5.3 Guardian V2 / V3 sampler features

```
features.guardianv2 cannot be enabled with agents.subagent_execution_mode =
"serial_local": that sampler sends model requests to the same inference service
through its own client, outside the one-generation-per-service gate. Turn the
sampler feature off, or use agents.subagent_execution_mode = "native"; blocking
Guardian review (features.guardian_approval) stays available in serial local
mode.
```

Raised at `config/mod.rs:3580-3602` for `Feature::GuardianV2` (key
`guardianv2`), `GuardianV3` (key `guardianv3`) and `GuardianV3Shadow` (key
`guardianv3.shadow_enabled`). Reason: those samplers talk to the provider
through their own `codex_api::ResponsesClient`
(`ext/guardian-v2/src/async_scorer/sampler/connection_pool.rs:342`,
`ext/guardian-v3/src/housekeeper_transport.rs:194,387`), which bypasses the two
sites that hold the one-generation permit, so rather than leave a second
generation uncounted on a single-slot server, the mode refuses the combination.
All three default to `false` (**[verified]** `codex-rs/features/src/lib.rs:2766-2791`),
so this error only appears if you turned one on deliberately.
**Blocking** Guardian approval review (`features.guardian_approval`) still works
in `serial_local` — it runs as a Core session and crosses the same gated wire
sites (**[verified]** test
`serial_local_generation_route_keeps_blocking_guardian_review`).

### 5.4 An unknown mode value

`subagent_execution_mode` is a snake_case enum with exactly two variants
(**[verified]** `config/src/config_toml.rs:848`; the generated schema
`core/config.schema.json` lists `native` | `serial_local`). Any other value is a
deserialization error, and — because `AgentsToml` ends with a *flattened*
`roles: BTreeMap<String, AgentRoleToml>` (`config_toml.rs:840-841`) — anything
unrecognised under `[agents]` is parsed as a role table. So the failure text you
actually get looks like the §2 one:

```
config.toml:8:1: invalid type: string "serial", expected struct AgentRoleToml
```

That same shape is why the key is named `subagent_execution_mode` and not
`execution_mode`: a role literally named `execution_mode` used to be legal, and
adding a field of that name would have turned that role into a hard parse error
(**[verified]** `SERIAL_SUBAGENT_TRACE.md` §5). Consequence for you: **if you
have a role named `subagent_execution_mode` in `[agents.<name>]`, it now collides
with the key** and the config fails. Rename the role.

### 5.5 One caveat on all three messages above

**[observed 2026-12-19, from the rebuilt binary described in §2]** §5.1 and §5.2
are now runtime-confirmed, in both shapes. Fatal form (add `--strict-config`, which
the extension never passes):

```
Error: agents.max_concurrent_threads_per_session must be 1 when
agents.subagent_execution_mode is "serial_local": serial local mode keeps one
subagent worker running at a time, and
agents.max_concurrent_threads_per_session does not cap the queue of pending
subagent requests
```

Non-fatal form, i.e. what the extension produces, one line on stderr, then the
session continues on native defaults:

```
2026-12-19T06:01:29Z ERROR codex_app_server: Invalid configuration; using
defaults. agents.max_concurrent_threads_per_session must be 1 when
agents.subagent_execution_mode is "serial_local": serial local mode keeps one
subagent worker running at a time, and
agents.max_concurrent_threads_per_session does not cap the queue of pending
subagent requests
```

The §5.2 message came out character-for-character as quoted above. **[UNVERIFIED:
§5.3, the Guardian sampler rejection, has still never been emitted by a running
binary** — it needs `features.guardianv2 = true`, which defaults off and which
nothing in this kit turns on.]** So §5.1–§5.2 are source-true *and*
runtime-confirmed; §5.3 is source-true only.

---

## 6. What you should SEE in the panel

Send a message that makes the model call several agents at once ("spawn three
agents, one per question, and don't wait between them"), then watch:

1. The spawn calls appear as tool calls in one parent message — all of them, not
   a rejected subset.
2. The child agents appear and finish **one at a time**, in the order you read
   the calls top to bottom. Only one child is in flight at any moment.
3. Each call's own output is the **settled** result, not an acknowledgment: the
   spawn handler's identity fields (`task_name`, `nickname`, `agent_id`) plus
   `status`, the bounded `answer`, `answer_truncated` when the answer was cut, or
   `error`. **[verified]** `worker_result_output` + `replace_call_output`
   (`turn.rs:3634-3652`), and the mode-specific output schema and description in
   `core/src/tools/handlers/multi_agents_spec.rs:26-32, 545+`. In `native` the
   call returns as soon as the child thread exists.
4. A subagent-completed activity item still fires per worker (**[verified]**
   `agent/control/completion.rs:77-93`; only the parent-mailbox *copy* of the
   result is suppressed for serial workers, at `:99-105`), and the parent's next
   message comes **after** the last child settles, with every outcome in
   context.
5. If you press Stop while child #2 is running: child #2 is cancelled, the calls
   still queued are answered without launching (**[verified]**
   `assert_no_further_launch` in `serial_local_stop_during_second_worker`, 10/10
   repeats), and the next turn can spawn again at capacity 1
   (**[verified]** `serial_local_stop_releases_capacity_for_the_next_turn`).

**[UNVERIFIED: everything in this list is the backend contract, not a panel
observation.** The events the webview consumes exist and are rendered per
`SERIAL_SUBAGENT_TRACE.md` §1, but no human has recorded items 1–5 in the
disposable window; that is gate G14 and it is deliberately open. Until someone
does, "what you should see" is what the code will do, not what has been seen.]**

Also expect the model to be *told* about the mode: under `serial_local` the
`spawn_agent` description gets an appended paragraph ("… the spawn calls in one
response start one at a time, in the order you emit them, and each call returns
only after its sub-agent settles … `wait_agent` is only useful for a sub-agent
spawned in an earlier response") and its output schema gains the join fields
(**[verified]** `multi_agents_spec.rs:26-32,119-121`; the `native` description is
byte-identical to before). Not visible in the panel; relevant if you are
debugging why the model does or does not call `wait_agent`.

---

## 7. Confirming the one-generation guarantee from the mock's JSONL

The mock (`tools/serial_local_dev/mock_responses_server.py`) logs one JSON line
per phase: a `{"phase":"request", …}` row when a `POST /v1/responses` arrives,
and a `{"phase":"stream_end", …}` row when that stream closes, with `ts`
(seconds), `active_requests`, `peak_concurrent_requests`, `scenario`,
`events_sent`, `duration_ms`, plus the body summary (`model`,
`input_item_count`, `tool_names`, `prior_function_calls`). It holds each stream
open for `--hold-seconds` so two overlapping generations show up as an *interval
overlap*, not just two rows.

`config.toml` in the kit sets `request_max_retries = 0` and
`stream_max_retries = 0` for the mock provider, so **one row pair really is one
generation**; without them the client retries and the log lies.

Run the mock and read the log:

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev
python mock_responses_server.py --self-test        # optional 10s self-check of the mock
python -u mock_responses_server.py --port 55599 --log logs\mock.jsonl `
       --mode auto --tools-on-request 1 --tool-calls 3 --multi-agent v1 --hold-seconds 2
```

Then in the panel send the message that spawns several agents, and check:

```powershell
.\verify_backend.ps1 -RequirePanel -Probe
```

Order matters: `-Probe` is itself one `POST /v1/responses`, and the mock scripts
the spawn batch on the *N-th* `/v1/responses` (`--tools-on-request`, default 1).
Probe before the panel turn and the parent turn gets plain text with no spawns.
Probe after, or start the mock with `--tools-on-request 2`
(`panel_start.ps1 -ToolsOnRequest 2`). A `GET /health` row also gets a log `id` but
never a `stream_end`, so any hand-computed peak must filter to `method=="POST"` —
`verify_backend.ps1` does.

The row you care about:

```
[INFO] peak concurrent inference streams
      2 computed from request/stream_end intervals; mock self-reported peak 2.
      One request per generation is guaranteed by request_max_retries=0 /
      stream_max_retries=0 in config.toml
```

**[observed]** — that row is real output from this machine. I started the mock
and fired two deliberately overlapping `curl` requests, and the computed peak
and the mock's own `peak_concurrent_requests` both reported **2**. So the
instrument detects overlap; that is not a claim about Codex.

- A `serial_local` run should report **peak 1 per app-server process**. Across
  processes it is higher, by exactly one per live process (§1).
- **[observed 2026-12-18, terminal only]** `python -I tools/serial_local_dev/g13_two_process.py`
  drives real `codex-app-server` processes (no panel) against this mock:
  **1 process → peak 1; 2 processes → peak 2; 3 processes → peak 3**, and every
  individual process stayed at 1, including a process running a 3-call spawn
  batch (5 generations, one at a time). With the mode left at default the same
  two-process topology reached peak 5, 4 of them from one process.
- **[UNVERIFIED: the panel path.** No VS Code window was opened for any of the
  above, so a webview turn's number is still not recorded (gate G14), and no real
  local model has been involved.]**
- Other rows to sanity-check: `requests carry the disposable-home marker` (the
  marker header in the kit's `config.toml` can only appear if that exact
  `config.toml` was loaded), the `model=` per request, the `multi-agent surface`
  row that prints `multi_agent_v1` vs `collaboration` (**[observed]**: with the
  kit's `config.toml`, `scripted tool batch: 1 stream(s) served N parallel
  calls: 8 events each`), and `live CODEX_HOME saw no new session`
  (**[observed]** PASS: `live newest rollout is 2026-12-18 23:01:39Z`, i.e. the
  real `%USERPROFILE%\.codex` was not written to).

There is no in-panel readout of the batch or generation counters:
`SerialBatchStats` and `generation_gate_stats()` are `pub` in `codex-rs/core/src/lib.rs:23,38`
but are consumed only by tests, never surfaced over app-server.
**[verified]** by grep — so the JSONL above is the only concurrency evidence a
human can read.

---

## 8. Troubleshooting

| Symptom | What it means, and what to do |
| --- | --- |
| Panel works, but children run concurrently. | The binary predates the feature. Check for the `invalid type: string "serial_local", expected struct AgentRoleToml` line in the extension host log and rebuild (§2). |
| `Invalid configuration; using defaults.` | Your config was rejected and the session is running **native defaults** — every other setting in that file is dropped too, including the mode. The details carry the file, line and column. Fix the key, then reload the window. To make this fatal while testing by hand, add `--strict-config`. |
| `… must be 1 when agents.subagent_execution_mode is "serial_local"` | §5.1. Set the limit to 1, or delete it. |
| `… must be at least 2 … root-inclusive, so 1 leaves 0 …` | §5.2. Drop the `features.multi_agent_v2.max_concurrent_threads_per_session` key and use `agents.max_concurrent_threads_per_session = 1`. |
| `features.guardianv2 (or guardianv3, guardianv3.shadow_enabled) cannot be enabled …` | §5.3. Turn that sampler off, or use `native`. `features.guardian_approval` is fine. |
| `invalid type: string "…", expected struct AgentRoleToml` on a key you believe is new | Your binary is older than the key, or you have a role table whose name collides with it. Rebuild, or rename the role (§5.4). |
| `CODEX_HOME points to "…", but that path does not exist` / `… is not a directory` | `CODEX_HOME` must point at an existing **directory**; it is canonicalized (`utils/home-dir/src/lib.rs:14-40`). A stale `CODEX_HOME` inherited from another shell is the usual cause. |
| Panel shows the stock CLI anyway | `chatgpt.cliExecutable` is application-scope, so it has to be in the instance's user settings file (§3). **[UNVERIFIED: the kit's claim that the extension host re-reads it only on window reload** — reload the window and re-check with `verify_backend.ps1`, whose process rows print each `codex.exe` image path.]** |
| `helper not found next to current executable or under codex-resources` | The staged package is missing a helper. Compare `staged\` against the layout in §3 / the kit README; that message is `helper_materialization.rs:157-167`. |
| Nothing appears in `logs\mock.jsonl` | The app-server is reading a different `CODEX_HOME` or a different port. Open `%CODEX_HOME%\config.toml`, confirm `base_url = "http://127.0.0.1:55599/v1"`, and confirm the `CODEX_HOME=` line the launcher printed. |
| Login prompt / 401 | The kit's provider sets `requires_openai_auth = false` so no `auth.json` is needed (**[verified]** in source: `app-server/src/request_processors/account_processor.rs:1150-1163`); if the webview still demands a sign-in, sign in once inside the disposable window. Do not automate credentials. |
| A spawn call's output says `worker capacity was not released: …; the batch stopped before the next call` | The drain could not free the worker's slot inside its bounded window, so it stopped the batch rather than hand the next spawn a mystery capacity error (**[verified]** `turn.rs:3640-3648`). Start a new turn; if it recurs, that is a leak worth reporting with the call id. |
| A call's output mentions uncertain worker state, and later calls in the same response are answered without launching | The join lost the child's state (`JoinOutcome::Uncertain`), so the batch deliberately stopped and started no further generation (**[verified]** `turn.rs:3620-3631`, semantics in `SERIAL_SUBAGENT_GATES.md` "Join semantics"). |

---

## 9. Open questions — what a human still has to confirm at the panel (G14)

None of these have been observed by anyone in this repo's logs. They are the
exit criteria for gate G14. Check them in the disposable window, one at a time,
and record each as seen / not seen.

The procedure for doing that — commands, what to type, expected values, how to
read the concurrency number, teardown — is
`docs/SERIAL_SUBAGENT_PANEL_RUN.md`, and `tools\serial_local_dev\panel_start.ps1`
is the one-command start (mock + disposable window) after it has refused to launch
if the binary predates the feature or the config would be rejected. As of
2026-12-19 the *binary and config* preconditions for items 1-5 are met and
pre-verified in the terminal (rebuilt `codex.exe`, the `[agents]` key parses with
no config-error line, both §5.1/§5.2 rejections observed, `verify_backend.ps1
-Probe` clean with peak 1 from a single probe request). What is *not* done is any
of the list below: no VS Code window has been opened against this fork.

1. Did `chatgpt.cliExecutable` in `<user-data-dir>\settings.json` actually take
   effect — does the panel's app-server process image path point at
   `staged\bin\codex.exe`?
2. Did `CODEX_HOME` exported in the launching shell reach the extension host —
   does `verify_backend.ps1` count marker-carrying requests?
3. Does the panel start a turn at all with no `auth.json` in the disposable
   home?
4. With a mock that scripts 3 `spawn_agent` calls in one response: does the panel
   show exactly one child running at a time, in source order, and a single
   parent reply carrying all three outcomes?
5. Does `verify_backend.ps1 -RequirePanel` report **peak concurrent inference
   streams = 1** for that run?
6. Does an approval prompt appear and does Allow run the command in
   `scratch-workspace` (this is what exercises the borrowed helpers — watch
   `codex-home\.sandbox-bin\codex-command-runner-*.exe` appear)?
7. Does Stop mid-child cancel that child, leave the queued calls unanswered by
   launch, and does the *next* turn still manage to spawn at capacity 1?
8. Does the config-warning notification render visibly in the webview when the
   config is rejected?
9. Same procedure against a **real** local model, with three marker files the
   children read — and proof the parent really emitted multiple calls in one
   response.

Related open items, so nobody reads this guide as "shipped": G13 (two processes,
one endpoint) is unproven, and G18 (Linux coverage) is open.
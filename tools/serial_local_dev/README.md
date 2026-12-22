# serial_local_dev — G2 spike kit

Makes gate **G2 ("the VS Code extension loads the fork binary")** a handful of
commands once `codex-rs\target\debug\codex.exe` exists. Everything here is
loopback-only and disposable: it never writes to `%USERPROFILE%\.codex`,
`%USERPROFILE%\.vscode\extensions`, or `%APPDATA%\Code\User\settings.json`
unless you pass `set_cli_setting.ps1 -LiveSettingsFile <path>` on purpose.

Read `docs/SERIAL_SUBAGENT_GATES.md` (G2 row) for why a bare `target\debug\codex.exe`
cannot work: the extension always launches the override with
`features.windows_sandbox_service=true`, and the fork refuses to fall back to PATH
when packaged helpers are missing.

## Unverified assumptions

Each of these is a place where the mechanism was inferred, not observed on a real
panel run. The scripts are written so each one either holds trivially or shows up
as a FAIL row in `verify_backend.ps1`.

1. **`chatgpt.cliExecutable` must be in the instance's user settings file.** The
   installed extension declares it `"scope": "application", "restricted": true`
   (`openai.chatgpt-26.1215.41732-win32-x64\package.json`, re-read 2026-12-21; the
   2026-12-17 read was `26.1215.22330`), and VS Code resolves
   application-scoped settings from user settings only, not per profile or per
   folder. I confirmed the declaration locally but not the resolution rule (no
   docs fetched here), which is why this kit uses `code --user-data-dir <dir>`:
   for that instance the user settings file *is* `<dir>\settings.json`. If a real
   VS Code release ignores it there, the fallback is to set the key in
   `%APPDATA%\Code\User\settings.json` via `-LiveSettingsFile` (restorable).
2. **`CODEX_HOME` set in the shell that starts `code` reaches the extension host.**
   The bundle reads `process.env.CODEX_HOME ?? os.homedir()/.codex` and the child
   inherits `{...process.env}`, so this should hold; not observed yet. The marker
   header in `config.toml` proves it end-to-end the first run.
3. **A CODEX_HOME with no `auth.json` still lets the panel start a turn**, because
   `requires_openai_auth = false` makes app-server answer "no auth step required"
   (`app-server/src/request_processors/account_processor.rs:1151-1162`). The
   webview's own gating is not audited. If it demands a sign-in, sign in once
   inside the disposable window; do not automate credentials.
4. **The model the panel requests is the model in `config.toml`.** The composer may
   override it. That matters because the multi-agent surface follows the model:
   every listed slug in `codex-rs/models-manager/models.json` is
   `"multi_agent_version": "v2"` (namespace `collaboration`) except `gpt-5.6-luna`
   and `codex-auto-review` (`v1`, namespace `multi_agent_v1`), and `gpt-5.5`
   (unset). `verify_backend.ps1` prints the tool namespaces each request actually
   advertised — re-run the mock with `--multi-agent v2` if you see `collaboration`.
5. **Helper binaries borrowed from the donor extension build (0.179.0-line) are
   wire-compatible with the fork's 0.0.0 binary.** Not proven. The `state.json`
   donor `26.1215.40051` manifest version was not re-read; the now-installed
   `26.1215.41732` manifest reads `0.179.0-alpha.5.1`. It only bites when a sandboxed
   command or the code-mode host is actually exercised, which is exactly what a
   FAIL row plus the `.sandbox-bin` listing will show.
6. **`codex-exec-server.exe` and `codex-windows-sandbox-service.exe` are not needed
   for a plain panel turn.** Neither ships inside the installed extension
   (verified against `bin\windows-x86_64`), yet both are fork build targets
   (`.github/workflows/rust-release-windows.yml:14`). Nothing in the Rust tree
   reads the manifest's `execServer` key.
7. **The staged `codex-package.json` `version` is the version the binary reports**
   (`codex-rs/build-info/src/lib.rs:108-121` prefers the manifest version), so
   `--version` shows `0.0.0` only because we write `0.0.0`. Copying a donor
   manifest's version number there would fake the evidence.
8. `Get-NetTCPConnection`, `curl.exe` and `python` are on PATH (verified here:
   Python 3.12.10, curl 8.10.1; `code` was 1.141.0 on 2026-12-17 and is 1.151.0 on
   2026-12-19, `code --help` still lists `--user-data-dir` and `--extensions-dir`
   separately, so a disposable user-data dir still loads the installed extension).

## Files

| file | what it does |
| --- | --- |
| `stage_package.ps1` | builds the package dir around the fork exe + writes `codex-package.json`, the disposable `CODEX_HOME`, the scratch workspace, and `state.json` |
| `config.toml` | template for the disposable CODEX_HOME: one provider, the loopback mock, marker header, the `[agents] subagent_execution_mode` block that this feature is about, `analytics.enabled=false` |
| `set_cli_setting.ps1` | writes `chatgpt.cliExecutable` and `chatgpt.openOnStartup = true` into the disposable instance's settings, recording both previous values and a one-time `.serial-bak` backup |
| `settings.json` | the same fragment, documented, for hand editing |
| `launch.ps1` | starts the mock (polling `/health` to a 15s deadline and requiring its own pid back), exports `CODEX_HOME`, opens the disposable Code window |
| `panel_start.ps1` | **the entry point for gate G14**: preflight (binary currency vs the `codex-rs` commit time read from git at run time, the `[agents]` block, the setting, model-vs-namespace, one-window rule, and a live config-load probe that requires an `initialize` `id:1,result` reply within 20s), then `launch.ps1`, then the operator briefing. `-PreflightOnly` prints the checks and briefing (the probe briefly spawns and stops the staged exe) without starting the mock or a window; `-SkipPreflight`, `-SkipConfigProbe` and `-SkipMockSelfTest` skip individual checks |
| `mock_responses_server.py` | loopback Responses API mock + JSONL request log + `--self-test` |
| `verify_backend.ps1` | the proof: process identity, version, mock log, CODEX_HOME writes, extension-host log, sockets |
| `g13_two_process.py` | gate G13: runs N app-server processes against one mock endpoint and reports peak concurrent generations (only `POST …/responses` rows, unclosed spans counted to the last observed timestamp), per-process peaks, and PID + socket proof of the process topology; exit 0 only when peak 1, 1 when peak > 1, 2 on a harness failure or a vacuous measurement (no traffic, too few generations/markers, or an unclosed stream) |
| `cleanup.ps1` | restores `chatgpt.cliExecutable` and `chatgpt.openOnStartup` from the recorded values (guarded to the expected settings file; backup kept until the restore succeeds), stops only what this kit started, deletes the disposable paths inside the tool root |

## Runbook

One PowerShell session, from this directory, for every step (the `CODEX_HOME`
export must survive into the `code` launch):

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev

python mock_responses_server.py --self-test     # optional ~2s check of the mock itself
.\stage_package.ps1                             # needs codex-rs\target\debug\codex.exe (G0)
.\set_cli_setting.ps1
.\launch.ps1                                    # mock window + CODEX_HOME + Code window
#  in Code: sidebar -> folder is scratch-workspace -> send one message
.\verify_backend.ps1 -RequirePanel -Probe
.\cleanup.ps1
```

`-SkipVersionCheck` keeps `verify_backend.ps1` from executing the staged binary at
all; `-DryRun` on `cleanup.ps1` prints what it would remove.

Then, for the multi-agent shape, relaunch the mock with a scripted batch:

```powershell
.\launch.ps1 -MockMode auto -ToolCalls 3 -MultiAgent v1   # or -MultiAgent v2
```

### For gate G14 (panel acceptance), use `panel_start.ps1`

`docs/SERIAL_SUBAGENT_PANEL_RUN.md` is the operator runbook; the short form is

```powershell
.\stage_package.ps1              # renders [agents] subagent_execution_mode into the home; -Mode native for the control
.\set_cli_setting.ps1
.\panel_start.ps1 -PreflightOnly # prove the package; starts no mock or window
.\panel_start.ps1                # mock (scripted 3-call batch) + the disposable window
#  in the window: send the spawn message FIRST (the batch is scripted on /v1/responses #1)
.\verify_backend.ps1 -RequirePanel -Probe
.\cleanup.ps1 -DryRun; .\cleanup.ps1
```

Two traps that void the run rather than just annoying you: run `-Probe` **after**
the panel turn (the probe is itself one `/v1/responses`, so probing first consumes
the scripted batch — or start with `-ToolsOnRequest 2`), and keep it to **one**
window per endpoint, because the generation gate is per process (G13).
`stage_package.ps1` now records `mode`, `headSha` and `lastSourceCommitUtc` in
`state.json`, and `panel_start.ps1` FAILs if the staged binary is older than the
last commit that touched `codex-rs` — the exact mistake that made the 2026-12-17
binary silently ignore the config key.

`verify_backend.ps1` prints one `PASS`/`FAIL` row per claim:

- a running `codex.exe` whose **image path is the staged fork binary** and whose
  command line is the extension's `app-server --analytics-default-enabled` form;
- that binary's `--version` contains `0.0.0`;
- mock JSONL: request count (only `POST …/responses` rows with `ts` at or after
  the staging time; an unclosed request is counted to the last observed timestamp
  and reported), how many carry the disposable-home marker header, the model each
  request named, the multi-agent namespaces each request advertised, and, under
  `-RequirePanel`, a PASS/FAIL row `peak concurrent inference streams <= 1`
  computed by sweeping request-start/stream-end intervals (probe requests carry
  `x-serial-dev-probe` and are excluded from the panel claim; without
  `-RequirePanel` the peak is only an `[INFO]` number, with no verdict) — the mock
  holds each stream open for `--hold-seconds` and `config.toml` zeroes retries, so
  one row pair = one generation;
- a `rollout-*.jsonl` under the disposable `CODEX_HOME\sessions` newer than
  staging, and **no** new rollout under `%USERPROFILE%\.codex\sessions`;
- the extension host's own `Codex.log` line `Spawning codex app-server`, and no
  config-rejection line there (`Invalid configuration; using defaults`,
  `expected struct AgentRoleToml`, or a validator rejection pattern; the
  deprecation notice is not matched);
- every established TCP peer of that process is loopback; an empty or failed
  socket enumeration is a FAIL, not a pass.

## What is spike-only

- **Helpers are copied from the installed extension** (`openai.chatgpt-*\bin\windows-x86_64`)
  because building them is gated on G0. Mixed versions are unverified
  (assumption 5). For a real build use `-HelperSource fork`, after
  `cargo build -p codex-code-mode-host -p codex-windows-sandbox --bins -p codex-exec-server -p codex-windows-sandbox-service`
  (`[[bin]]` targets: `codex-rs/code-mode-host/Cargo.toml:7-9`,
  `codex-rs/windows-sandbox-rs/Cargo.toml:13-19`,
  `codex-rs/windows-sandbox-service/Cargo.toml:12-14`).
- **`codex-package.json` is written by hand.** Field names and values come from
  `scripts/codex_package/layout.py:82-91` and the reader in
  `codex-rs/install-context/src/lib.rs:30-45, 143-149, 238-250`. A delivery build
  should run the repo builder instead — it also validates the tree
  (`scripts/codex_package/layout.py:95`) and needs a real `codex-exec-server`:

  ```powershell
  $env:CODEX_REPO_ROOT = "n:\Code\CODEX-SERIAL"   # scripts/codex_package/targets.py:9-15
  python scripts\build_codex_package.py --target x86_64-pc-windows-msvc --variant codex `
    --package-version <semver> --force `
    --entrypoint-bin codex-rs\target\debug\codex.exe `
    --code-mode-host-bin codex-rs\target\debug\codex-code-mode-host.exe `
    --exec-server-bin codex-rs\target\debug\codex-exec-server.exe `
    --codex-command-runner-bin codex-rs\target\debug\codex-command-runner.exe `
    --codex-windows-sandbox-setup-bin codex-rs\target\debug\codex-windows-sandbox-setup.exe `
    --rg-bin <rg.exe> --package-dir build\pkg
  ```
- **`-Link` makes hard links** into `target\debug`. Fast, but a rebuild replaces
  the bytes under the staged name too; the default is a real copy.
- **The mock is not a model.** It scripts text and tool calls, so it proves
  plumbing (G2) and request/concurrency accounting, not inference behaviour.
  `g13_two_process.py` settles G13's concurrency question against the mock (peak
  equals the number of app-server processes, never 1); since `b524200427` it counts
  only `/responses` POSTs, counts an unclosed stream to the last observed timestamp
  and reports it, and exits 2 (never a PASS) on zero generations, too few markers
  or an unclosed stream. What still needs a real endpoint is G14's real-model run
  and any claim that a server-side one-generation queue holds peak 1 across
  processes.

## Layouts the fork accepts

`stage_package.ps1 -Layout canonical` (default, mirrors `layout.py`):

```
staged\codex-package.json          layoutVersion 1, entrypoint "bin/codex.exe"
staged\bin\codex.exe               fork binary; exe dir named "bin" => from_package_bin_dir()
staged\bin\codex-code-mode-host.exe
staged\codex-resources\codex-command-runner.exe
staged\codex-resources\codex-windows-sandbox-setup.exe
staged\codex-path\rg.exe
```

`-Layout flat` (mirrors the shipped extension / WinGet): everything as siblings of
`codex.exe`, and `entrypoint` must then equal the exe's file name, because
`install-context` only recognises that shape when it does
(`codex-rs/install-context/src/lib.rs:238-250`). Helper lookup in either layout:
sibling next to the exe, else `..\codex-resources\`
(`codex-rs/windows-sandbox-rs/src/helper_materialization.rs:166-189`).

## Mock wire format (what the fork actually sends/expects)

- `POST {base_url}/responses`, `Accept: text/event-stream`, body is plain JSON for
  a custom provider (`codex-rs/codex-api/src/endpoint/responses.rs:100-101, 180-190`,
  `codex-rs/core/src/client.rs:2548-2558`).
- The client forwards only SSE `data:` frames and dispatches on the JSON `type`
  field (`codex-rs/codex-client/src/sse.rs:22-27`,
  `codex-rs/codex-api/src/sse/responses.rs:169-172, 422-434`); `event:` names are cosmetic.
- A stream must end in `response.completed` or the client says
  "stream closed before response.completed" (`codex-rs/core/src/client.rs:3701-3706`).
- Tool call item: `{"type":"function_call","call_id":...,"namespace":...,"name":...,"arguments":"..."}`
  (`codex-rs/core/tests/common/responses.rs:1095-1111`). V1 spawn: namespace
  `multi_agent_v1`, name `spawn_agent`, args `{message}`
  (`codex-rs/core/src/tools/handlers/multi_agents/spawn.rs:34, 262-264`,
  `codex-rs/core/src/tools/handlers/multi_agents_spec.rs:15`); V2: namespace
  `collaboration`, args `{message, task_name}`
  (`codex-rs/core/src/tools/handlers/multi_agents_v2/spawn.rs:225-229`,
  `codex-rs/core/src/tools/spec_plan.rs:1051-1075`,
  `codex-rs/core/src/config/mod.rs:297`).
- Frame format copied from the fork's own test mock
  (`codex-rs/core/tests/common/responses.rs:865-878`).

## The half only a human can do

`verify_backend.ps1` proves the backend. These four are panel observations, and G2
is not closed until someone records them in the disposable window:

1. the reply you see in the panel is the mock's text (`serial-local-dev mock reply
   (mock request #N)`), not a real model answer;
2. an approval prompt for a shell command appears and its Allow button runs the
   command in `scratch-workspace` (this is what exercises the staged helpers —
   watch `codex-home\.sandbox-bin\codex-command-runner-<size>-<mtime>.exe` appear);
3. Stop mid-turn ends the turn, and the mock log stops growing;
4. the model picker / request log agrees on one model (`verify_backend.ps1` prints
   the `model` of every request).

## Checked on 2026-12-19, with a feature-current binary (G14 staging)

Against `HEAD 443e807d53` and a rebuilt `codex-rs\target\debug\codex.exe`
(2026-12-19 00:53:31, 419,479,552 bytes, `cargo build -p codex-cli --bin codex`,
5m54s warm), staged with `-Mode serial_local`. These observations predate the
2026-12-21 commits `9e277765a5` (core fixes) and `b524200427` (harness hardening);
where the current script differs it is noted on the bullet:

- the staged binary loads the staged `codex-home\config.toml` with the extension's
  own argv and prints **no** `Invalid configuration; using defaults.` line — the
  `[agents] subagent_execution_mode` key parses. The only stderr output is the
  fork's own `` `[features].multi_agent` is deprecated`` notice, which is expected
  and must not be read as a config failure. Capture: `logs\config-probe-stderr.log`.
  This closes the user guide §2 caveat, which had only ever been run against the
  stale 2026-12-17 binary.
- both §5.1 and the then-HEAD §5.2 validation errors were emitted verbatim by
  a running binary at `443e807d53`, fatally with `--strict-config` and non-fatally
  as `Invalid configuration; using defaults. <message>` without it (user guide
  §5.5 was source-only before this). The amended §5.2 (`cannot be used`) is now
  committed in `9e277765a5`; it remains source- and exact-string-test-verified
  only (no binary built with that validator has been run).
- `mock_responses_server.py --self-test` exits 0; its own parallel probe ends at
  peak 2, which is the instrument proving it can see overlap, not Codex.
- `verify_backend.ps1 -Probe` against the staged package (pre-review script): exit
  0, no FAIL rows, `version 0.0.0` PASS, marker 1/1, **peak 1** — that 1 came from
  the single probe `curl`, so it is not a claim about Codex scheduling. The
  hardened script (`b524200427`) makes `peak concurrent inference streams <= 1` a
  PASS/FAIL row under `-RequirePanel` (probe rows excluded from the claim;
  without `-RequirePanel` it is an `[INFO]` number with no verdict) and bounds
  the sweep at the staging time. No VS Code window was opened for any of the
  above; the panel half is still gate G14.
- `cleanup.ps1 -DryRun` lists only kit-internal paths; the five stock extension
  app-servers already running on this box (the user's own windows, reading
  `%USERPROFILE%\.codex\config.toml`, which defines no custom provider) are not
  touched.

## Already checked on this machine (2026-12-17)

- `staged\bin\codex.exe --version` → `codex-cli 0.0.0` on the G0 fork binary
  (419 MB `codex-rs\target\debug\codex.exe`), with `codex-package.json` version 0.0.0.
- Six running `codex.exe` app-servers (three installed extension versions plus one
  HybridCodex release) all carry exactly
  `-c features.code_mode_host=true -c features.windows_sandbox_service=true app-server --analytics-default-enabled`.
- The shipped extension's own `bin\windows-x86_64` contains no
  `codex-exec-server.exe` and no `codex-windows-sandbox-service.exe`, and its
  `codex-package.json` claims `"entrypoint": "bin/codex.exe"` while `codex.exe`
  actually sits at the package root. Consequence: for the shipped build
  `CodexPackageLayout::from_exe` finds no package (the exe dir is named
  `windows-x86_64`, and the flat branch needs `entrypoint` to equal the exe file
  name), so its helpers resolve as siblings. Do not treat the shipped manifest as a
  template - that is why `stage_package.ps1` writes its own.
- `code --help` (1.141.0) lists `--user-data-dir` and `--extensions-dir` as
  separate flags, so a disposable user-data dir still loads the installed extension.

## Troubleshooting

| symptom | where to look |
| --- | --- |
| panel shows the stock CLI anyway | `verify_backend.ps1` process rows: the extension host only re-reads the setting on window reload; `chatgpt.cliExecutable` is application-scope (assumption 1) |
| `helper not found next to current executable or under codex-resources` | staging missed a helper: compare `staged\` against `-Layout` in this README; that message is `codex-rs/windows-sandbox-rs/src/helper_materialization.rs:156-164` |
| no requests in the mock log | the app-server is talking to a different port or a different CODEX_HOME: check `Get-Content $HOME\.codex\config.toml`-equivalent, i.e. `codex-home\config.toml`, and the `CODEX_HOME=` line `launch.ps1` printed |
| 401 / login prompt | assumption 3; sign in once inside the disposable window |
| `--version` prints something other than 0.0.0 | someone copied a donor `version` into `codex-package.json` (assumption 7) |
| mock says `parallel_tool_calls: false` | expected: the client clears it when the model has `use_responses_lite` (`codex-rs/core/src/client.rs:1594`); it does not stop the mock from emitting several `output_item.done` calls |

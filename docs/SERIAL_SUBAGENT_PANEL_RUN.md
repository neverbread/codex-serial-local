# Gate G14 at the panel: operator runbook

Who this is for: the person who is going to sit at VS Code and look at the webview.
Nothing here assumes you have read anything else in this repo. If you want the
feature's guarantees and their sources, read
`docs/SERIAL_SUBAGENT_USER_GUIDE.md`; if you want the gate history, read
`docs/SERIAL_SUBAGENT_GATES.md` (G14 row).

What you are testing: the **official Codex VS Code extension** running against a
`codex.exe` built from this fork, configured with
`agents.subagent_execution_mode = "serial_local"`, talking to a **loopback mock**
of the Responses API that scripts several `spawn_agent` calls in ONE parent
response. The claim under test: one whole child task runs at a time, in source
order, the parent is resumed with every outcome, Stop works mid-batch, and nothing
falls back to a cloud endpoint.

Evidence discipline, as elsewhere in this repo: **[observed]** = someone ran it on
this machine and the output is quoted. **[UNVERIFIED: reason]** = source-true or
inferred, never seen. Everything marked "your eyes" in §5 cannot be scripted and
is the whole point of the gate.

Pre-verified for this runbook on 2026-12-19 against `HEAD 443e807d53` with a
feature-current binary — see §13 for exactly what that covers and what it does
not.

---

## 0. The commands, in order

One PowerShell session. `code` must be on PATH (this box: 1.151.0, `--user-data-dir`
present in `code --help`). `python` must be on PATH.

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev

# 0a. record which build you are testing - put this number in your report
git -C n:\Code\CODEX-SERIAL rev-parse --short HEAD
Get-Item n:\Code\CODEX-SERIAL\codex-rs\target\debug\codex.exe | Select-Object Length,LastWriteTime

# 0b. stage (already staged on 2026-12-19; re-running is cheap and idempotent)
.\stage_package.ps1            # default -Mode serial_local
.\set_cli_setting.ps1

# 0c. prove the package without opening anything
.\panel_start.ps1 -PreflightOnly      # exit code 0 == every hard check passed

# 0d. start it: mock endpoint + disposable VS Code window, CODEX_HOME set for you
.\panel_start.ps1
```

Then work in the window (§4-§7), close the window, and in the same shell:

```powershell
.\verify_backend.ps1 -RequirePanel -Probe
.\cleanup.ps1 -DryRun
.\cleanup.ps1
```

Two ordering traps, both of which invalidate the run rather than merely
annoying you:

- **Run `verify_backend.ps1 -Probe` AFTER the panel turn, not before.** The probe
  is itself one `POST /v1/responses`, and the mock scripts the spawn batch on the
  *N-th* `/v1/responses` (default N=1). Probe first and the mock answers your
  parent turn with plain text and no spawns. If you prefer to probe first, start
  with `.\panel_start.ps1 -ToolsOnRequest 2`.
- **One window, one endpoint.** The one-generation gate is per process, so a
  second VS Code window with a Codex panel pointed at the same local endpoint
  produces peak 2 by design and the panel will not warn you. This is the shipped
  contract, decided 2026-12-18 (G13 "narrowed in writing"), not a bug to report.

## 1. Build the binary (only if the preflight tells you to)

`panel_start.ps1` compares the staged binary's UTC file time against the
timestamp of the last commit that touched `codex-rs`, read from git at run time,
and prints **FAIL** if the binary is older. That failure
is not cosmetic: a pre-feature binary has no `agents.subagent_execution_mode`
field, so the key falls into the flattened `[agents.<role>]` map, the config is
rejected, `app-server` logs `Invalid configuration; using defaults.` and runs
**native** — the panel then behaves normally and proves nothing. **[observed]**
exactly that shape on 2026-12-18 with the stale `codex.exe` of 2026-12-17 23:29
(user guide §2).

```powershell
cd n:\Code\CODEX-SERIAL\codex-rs
& "$env:USERPROFILE\.cargo\bin\cargo.exe" build -p codex-cli --bin codex
```

That is the whole command: package `codex-cli`, binary `codex`
(`codex-rs/cli/Cargo.toml`, `default-run = "codex"`, `[[bin]] name = "codex"`).
Output: `codex-rs\target\debug\codex.exe`. **[observed]** on this box: 5m54s warm
(2026-12-19 00:47→00:53), 419,479,552 bytes; a cold build is ~20 min
(gate G0). Then re-stage: `.\stage_package.ps1`.

Do **not** run `cargo build --workspace --bins`. Do **not** try to build
`codex-code-mode-host` on this machine — it fails here with a v8 symlink error
(1314). The staged package borrows its helpers from the installed extension
(`-HelperSource extension`, the default), which is why staging works without them.

## 2. Stage the package and the disposable profile

```powershell
.\stage_package.ps1          # -Mode native gives the matched control run
.\set_cli_setting.ps1
```

What this builds (all of it under `tools\serial_local_dev\`, all of it deleted by
`cleanup.ps1`, none of it touching `%USERPROFILE%\.codex` or your real VS Code
settings):

```
staged\codex-package.json    layoutVersion 1, entrypoint bin/codex.exe, version 0.0.0
staged\bin\codex.exe         the fork binary (a copy, not a link, by default)
staged\bin\codex-code-mode-host.exe          \
staged\codex-resources\codex-command-runner.exe     | from the installed extension
staged\codex-resources\codex-windows-sandbox-setup.exe  |
staged\codex-path\rg.exe                     /
codex-home\config.toml       the disposable CODEX_HOME (the [agents] block lives here)
vscode-user\settings.json    chatgpt.cliExecutable -> staged\bin\codex.exe
scratch-workspace\           the folder the panel will open
state.json                   provenance: mode, git HEAD, binary mtime/size, marker, paths
```

The config that gets rendered (**[observed]** written 2026-12-19):

```toml
model = "gpt-5.6-luna"
model_provider = "serial"
[model_providers.serial]
base_url = "http://127.0.0.1:55599/v1"
wire_api = "responses"
requires_openai_auth = false
request_max_retries = 0        # one row pair in the JSONL == one generation
stream_max_retries = 0
stream_idle_timeout_ms = 120000
[model_providers.serial.http_headers]
x-serial-dev-marker = "<random token, also in state.json>"

[agents]
subagent_execution_mode = "serial_local"
max_concurrent_threads_per_session = 1     # 1 = one worker on both runtimes

[features]
multi_agent = true             # deprecated key; prints one ERROR notice, see §3

[analytics]
enabled = false
```

`gpt-5.6-luna` is deliberate: it is one of the two slugs in
`codex-rs/models-manager/models.json` pinned to `multi_agent_version = "v1"` — the
other is `codex-auto-review` — so the spawn tool is `multi_agent_v1 / spawn_agent`
with args `{message}`, what the mock scripts. `gpt-5.5` has `multi_agent_version = null`.
The other twelve listed slugs are v2 (namespace `collaboration`, args
`{message, task_name}`); if you switch models, start the mock with
`-MultiAgent v2` for a v2 slug (or `-MultiAgent v1` for the other v1 slug).

Never add `features.multi_agent_v2.max_concurrent_threads_per_session` at any
explicit value: it is root-inclusive (so `1` leaves 0 worker slots), and under
`serial_local` the final validator rejects the whole config for every explicit
value, including `1`, `2` and `0` (§9). `panel_start.ps1`'s static preflight
flags the `= 1` spelling directly, and its config-load probe FAILs whenever the
staged binary rejects the config. A binary predating the final validator rejects
every explicit value too, only with contradictory messages (`= 2` -> the old
`must be 1` message, `= 1` -> `must be at least 2`; see §9); either way the rule is
to never write the key.

## 3. What `panel_start.ps1` proves before the window opens

`[PASS]`/`[FAIL]`/`[WARN]` rows. FAIL means do not bother opening the window.

| row | what it means if it FAILs |
| --- | --- |
| staged binary present | re-run `.\stage_package.ps1` |
| binary is newer than the last codex-rs commit | build (§1) then re-stage; otherwise the run is void |
| config asks for the recorded mode | the `[agents]` key is missing or disagrees with `state.json`: re-stage `-Mode serial_local` |
| thread limit is validator-safe | `agents.max_concurrent_threads_per_session` accepts only absent or `1`: `> 1` rejects the whole config (§9), and `0` is rejected by the global `must be at least 1` check; the current static row flags only `> 1` |
| no root-inclusive V2 trap | §5.2 of the user guide; never write the key explicitly (under `serial_local` every explicit value is rejected; `= 1` leaves 0 worker slots). The current static row flags only the `= 1` spelling; other explicit values are caught only by the config-load probe |
| chatgpt.cliExecutable set | run `.\set_cli_setting.ps1`; the setting is `scope: application`, so it is only read from the instance's user settings file |
| model slug matches the scripted surface | model/tool-namespace mismatch: the mock would script a tool the panel never advertises |
| no other Codex app-server on this endpoint | WARN only. **[observed]** this box has 5 stock extension app-servers from the user's own windows; they read `%USERPROFILE%\.codex\config.toml`, which defines no custom provider, so they do not reach the mock. They matter only if you point your live config at `127.0.0.1:55599` |
| staged binary accepts this config | spawns `staged\bin\codex.exe` with `CODEX_HOME=codex-home` and the extension's argv, feeds a JSON-RPC `initialize` request on stdin and waits up to 20s for its `"id":1,"result"` answer while polling stderr for config-error patterns, then stops the probe PID in a `finally` block (the earlier 6s/grep description is superseded by the current script) |

**[observed 2026-12-19, feature-current binary]** that last row: **no**
`Invalid configuration; using defaults.` line, and **no**
`expected struct AgentRoleToml` line. The only stderr output was the fork's own
deprecation notice, which is expected and is *not* a config failure:

```
ERROR codex_app_server: `[features].multi_agent` is deprecated. It still controls
the V1 fallback. `[agents].enabled = false` disables subagent tools even when the
model selects a subagent version, unless `[features].multi_agent_v2` is enabled.
```

That closes the user guide §2 caveat ("I never ran the check against a rebuilt
binary") for this build. Full capture:
`tools\serial_local_dev\logs\config-probe-stderr.log`.

## 4. What to type in the panel

Confirm the sidebar folder is `tools\serial_local_dev\scratch-workspace`, then send
as your **first** message (the mock scripts the batch on `/v1/responses` #1):

```
spawn three agents, one per question, and do not wait between them: what marker
file does each of a, b, c hold? read the file and answer with its contents.
```

The wording matters only in that it has to make the model call agents; the mock
decides the shape of the response, not the prompt. With the default
`--tool-calls 3` the parent response carries exactly three
`multi_agent_v1 / spawn_agent` calls in one response, each with
`arguments = {"message": "read the marker file and report its contents"}`.

For the plan's "ten calls" variant: close the window, run
`.\cleanup.ps1 -KeepArtifacts` (stops the mock and the fork app-server, restores
the setting, keeps the staged package, the home, `state.json` and `logs\` — so
follow it with `.\set_cli_setting.ps1`), then `.\panel_start.ps1 -ToolCalls 10`
and send the same message. A full `.\cleanup.ps1` also works but then you must
re-run `.\stage_package.ps1` and `.\set_cli_setting.ps1`. The mock truncates
`logs\mock.jsonl` when it starts (`b524200427`), so a second run overwrites the
first rather than adding its rows to it — move the first aside
(`Move-Item logs\mock.jsonl logs\mock-3call.jsonl`) before restarting if you want
to keep that evidence, and note `verify_backend.ps1` bounds its sweep at the
staging timestamp anyway.

## 5. The checklist: what to record, and where you see it

Record each row as seen / not seen, with the time. Rows marked **[pre-verified
2026-12-19]** were done for you against the current binary; rows marked **your
eyes** are the gate.

| # | observation | expected value | where you see it | closes |
| --- | --- | --- | --- | --- |
| A | The panel's app-server is the fork binary | image path `…\serial_local_dev\staged\bin\codex.exe`, command line ends `app-server --analytics-default-enabled` | `verify_backend.ps1` row `extension launched the staged exe` (PASS) | G14 item 1, G2b |
| B | `CODEX_HOME` reached the extension host | ≥1 request carries the `x-serial-dev-marker` value from `state.json` | `verify_backend.ps1 -RequirePanel` row `requests carry the disposable-home marker` (PASS) | G14 item 2, G2b |
| C | A turn starts with no `auth.json` in the disposable home | no sign-in prompt; the mock replies | panel; then rows `disposable CODEX_HOME received a session rollout` (PASS) | G14 item 3, G2b |
| D | The reply you see is the mock's, not a model's | text contains `serial-local-dev mock reply (mock request #N)` | panel, the parent's final answer | G2b, plan "Batch and results" |
| E | All three spawn calls appear, in one parent message, none rejected | 3 `function_call` items, no capacity/limit error | panel tool-call list; JSONL `scenario:"tools"`, `events_sent:8` | G14 item 4, plan "Batch and results" |
| F | Children run one at a time, in source order | exactly one child active at any moment, finishing in the order the calls appear top-to-bottom | panel: one child activity in flight at a time | G14 item 4, plan "Batch and results" |
| G | Each spawn call's output is a settled result, not an ack | `agent_id`, `nickname`, `status:"completed"`, bounded `answer`; `answer_truncated` only if cut | panel, expand each tool call | plan "Batch and results" |
| H | The parent's next message comes after the last child settles, and carries all three outcomes | one combined final answer, not three partial turns | panel | G14 item 4, plan "Batch and results" |
| I | Peak concurrent inference streams for that turn | **1** | `verify_backend.ps1` row `peak concurrent inference streams <= 1` (PASS/FAIL under `-RequirePanel`); see §6 | G14 item 5, plan "peak server concurrency" |
| J | Progress is readable without invented thread ids | pending/active/finished shown with nicknames | panel | plan "Progress and interruption" |
| K | Stop during child #2 | child #2 cancelled; children #3 never launched; no orphan; the *next* turn still spawns at capacity 1 | panel + a second turn + JSONL (no new request for #3) | G14 item 7, plan "Progress and interruption" |
| L | Approval prompt appears in the panel, and Allow runs the command in the scratch workspace | `codex-home\.sandbox-bin\codex-command-runner-<size>-<mtime>.exe` appears | panel + `verify_backend.ps1` row `materialized sandbox helpers` | G14 item 6, plan "Approval" |
| M | A Guardian denial is honoured, and the next child stays queued until the current one finishes | denial surfaces as the call's `error` | panel | plan "Approval" |
| N | Launch-and-restart: quit VS Code completely, re-run §0d, send again | the same fork binary and mock endpoint, nothing launched by hand | §0c/§0d rows again | plan "Launch and restart" |
| O | A rejected config is *visible* in the webview | a config-warning notification renders, not only a log line | panel, after you break the config (§9) | G14 item 8 — **[UNVERIFIED: the webview rendering has never been seen by anyone; the log line is confirmed]** |
| P | No cloud fallback | see §8 | JSONL + `verify_backend.ps1` socket row | plan "Record which provider was used" |
| Q | Two windows against one endpoint | peak is 2, one per process, and each process is itself capped at 1 | only if you deliberately test it; the shipped contract is one window per endpoint (G13) | plan "Two windows" — record it as a documented deviation, not a bug |
| R | Real local model, three marker files | three children each read a distinct marker; the parent emitted **several calls in one response** | §10 | G14 item 9, plan "Real local model" |

## 6. Reading the peak-concurrency number afterwards

The mock logs one JSON line per phase: `{"phase":"request",…}` when a
`POST /v1/responses` arrives, `{"phase":"stream_end",…}` when that stream closes.
`verify_backend.ps1` sweeps those intervals for rows with `ts` at or after the
staging time and only counts `POST …/responses` rows; a request with no
`stream_end` is counted to the last observed timestamp and reported. Under
`-RequirePanel` it prints a verdict row:

```
[PASS] peak concurrent inference streams <= 1
      peak 1 over panel /v1/responses requests only (probe rows excluded); 0 request(s)
      had no stream_end and were counted to the last observed ts <ts>; mock self-reported
      peak 1; sweep bounded to rows with ts >= staging time <staging time>. One
      /responses request = one generation (request_max_retries=0 / stream_max_retries=0
      in config.toml). Threshold enforced: <= 1, because the one-window-per-endpoint gate
      admits at most one generation at a time across the endpoint; peak > 1 is a FAIL row.
```

Without `-RequirePanel` the same computation prints an `[INFO]` row named
`peak concurrent inference streams` with no verdict, and `-Probe`'s own request
is included in the count (`-RequirePanel` tags it `x-serial-dev-probe` and
excludes it from the panel claim).

**[observed 2026-12-19, with the pre-review script]** the older `[INFO]` form of
that row was real output from this box, and the 1 came from **one** request:
`verify_backend.ps1 -Probe` fires exactly one `curl`, so it showed the
log→peak computation works against the staged endpoint. It said nothing about
Codex. The earlier 2 in the user guide §7 came from two deliberately overlapping
curls and proves the instrument detects overlap. Neither number is a panel result.
The 2026-12-21 harness revision (`b524200427`) changed this into the verdict row
above and, under `-RequirePanel`, excludes the tagged probe request from the panel
count.

Your run's number is the one computed **after** the panel turn, and for a
`serial_local` window it must be **1** (1 parent + 3 children = 4 request/stream
pairs, never overlapping). If you get 2 or more, the mode did not apply (§9) or a
second process shared the endpoint (G13). Under `-RequirePanel` that shows up as a
`[FAIL]` on `peak concurrent inference streams <= 1` and the script exits 1 (the
verdict also requires at least one panel request; an unclosed request is counted to
the last observed timestamp and reported, not silently ignored).

Ways the number can lie: the retry keys (§2) — without them the client retries and
retries look like generations; `--hold-seconds` too short — overlap stops being an
interval overlap (`panel_start.ps1` / `launch.ps1` default it to 2s; the bare mock
defaults to 0.75s); the mock's own `--self-test` always ends at peak 2, by design,
and its log is a temp file, not `logs\mock.jsonl`.

Recompute by hand if you distrust the row (**[observed]** this one-liner run on
2026-12-19 over the probe-only log: `POST 1 peak 1`):

```powershell
python -I -c "import json,itertools as it;e=[json.loads(l) for l in open(r'logs\mock.jsonl',encoding='utf-8')];r=[x for x in e if x.get('phase')=='request' and x.get('method')=='POST'];d={x['id']:x['ts'] for x in e if x.get('phase')=='stream_end'};p=[(x['ts'],1) for x in r]+[(d[x['id']],-1) for x in r if x['id'] in d];print('POST',len(r),'peak',max(it.accumulate(v for _,v in sorted(p))))"
```

Two traps in your own arithmetic, both of which I hit while writing this:

- you must filter to `method == "POST"` and a `path` ending `/responses`. A
  `GET /health` is also logged as `phase:"request"` and never closes, so
  including it inflates the peak by 1, and a rejected `POST` (for example
  `/v1/nope`) is logged but is not a generation;
- `verify_backend.ps1` and the mock use different counters: the log's `id` counts
  every request including `/health`, while the scenario that scripts the spawn
  batch is chosen by `response_seq`, which counts only `/v1/responses`. So a
  health check never shifts which turn gets the batch, but it does shift the `#N`
  the rows print.

## 7. Stop mid-batch, and the second turn

Start the three-agent turn; press Stop while child #2 is visibly running.
Expected: child #2 ends, child #3 is **answered without being launched** (no new
`/v1/responses` for it), the turn ends, and the mock log stops growing. Then send
a second, ordinary message: it must still complete, and a second spawn turn must
still run at capacity 1 — a leaked permit shows up as the next turn stalling or as
an output saying `worker capacity was not released`. Backend proof exists
(`serial_local_stop_during_second_worker`, 10/10 repeats;
`serial_local_stop_releases_capacity_for_the_next_turn`); panel proof is the gate.

## 8. No cloud fallback: how to confirm it

Four independent ways, all cheap:

1. the disposable home defines exactly one provider (`model_provider = "serial"`)
   and its `base_url` is loopback, so there is no other endpoint to fall back to;
2. every `/v1/responses` request in `logs\mock.jsonl` carries the marker header — a cloud call
   cannot;
3. `verify_backend.ps1` row `fork process talks to loopback only` must PASS with
   every `RemoteAddress` matching `127.` or `::1`;
4. `verify_backend.ps1` row `live CODEX_HOME saw no new session` must PASS: your
   real `%USERPROFILE%\.codex\sessions` gains nothing (**[observed]** PASS on
   2026-12-19, `live newest rollout is 2026-12-19 02:48:41Z`).

Also confirm in the panel's model picker that the model is `gpt-5.6-luna`, and in
the JSONL that every request says `model=gpt-5.6-luna` — the composer can override
the config's model.

## 9. If the config is rejected: the text you will see

**[observed 2026-12-19]** from the staged feature-current binary, without
`--strict-config` — i.e. the shape the extension produces (one line, stderr, and
the session continues on **native defaults**, every other key in that file
dropped too):

```
2026-12-19T06:01:29Z ERROR codex_app_server: Invalid configuration; using
defaults. agents.max_concurrent_threads_per_session must be 1 when
agents.subagent_execution_mode is "serial_local": serial local mode keeps one
subagent worker running at a time, and
agents.max_concurrent_threads_per_session does not cap the queue of pending
subagent requests
```

**[source-true in `9e277765a5` (committed by the second review round); runtime-UNVERIFIED]** the final
validator's §5.2 text for an explicit V2 value — here `= 1`; values `0`, `1`, `2`
and `3` all take the same form, asserted character-for-character by
`serial_local_mode_rejects_every_explicit_multi_agent_v2_thread_limit`
(`codex-rs/core/src/config/agent_config_tests.rs:901-930`). `9e277765a5`
carries this final validator; the 2026-12-19 `--strict-config` output of the
older `must be at least 2` validator (binary from `443e807d53`) is superseded by
this text; no binary built with the final validator has been run:

```
Error: features.multi_agent_v2.max_concurrent_threads_per_session = 1 cannot be used when agents.subagent_execution_mode is "serial_local": this key is root-inclusive, so the root turn consumes one slot, and serial local mode keeps exactly one subagent worker running at a time. Remove this setting and use agents.max_concurrent_threads_per_session = 1 instead; that key is resolved root-inclusive too, so 1 means one worker.
```

`verify_backend.ps1` FAILs on config-rejection patterns in the extension host's
`Codex.log` (`tools/serial_local_dev/verify_backend.ps1:247`: `Invalid configuration;
using defaults`, `expected struct AgentRoleToml`, `must be 1 when
agents.subagent_execution_mode`, `must be at least 2 when`, and `cannot be enabled
with agents.subagent_execution_mode`), so a silently-degraded run is caught rather
than narrated. The final `cannot be used` §5.2 text has no dedicated pattern in the
script yet, but the extension emits it on a non-fatal line beginning `Invalid
configuration; using defaults.`, which the first alternative matches. To make a
config error fatal while testing by hand, add `--strict-config` to the app-server
argv — the extension never passes it.

Item O in §5 asks something else, and it is still open: whether the webview
*renders* a config-warning notification. Break the config on purpose (set
`max_concurrent_threads_per_session = 2` in `codex-home\config.toml`, reload the
window) and look.

## 10. Real local model, three marker files (G14 item 9)

Only once the mock run above is recorded. Point a second disposable home at your
own llama.cpp-style endpoint instead of the mock: copy `codex-home\config.toml`,
change `[model_providers.serial] base_url` to it, keep the `[agents]` block and the
retry keys, and start with `.\launch.ps1 -SkipMock` (optionally run `.\panel_start.ps1 -PreflightOnly` first) after starting your own
server on the same port (or re-stage with `-MockPort <port>`). Put three distinct
marker files in `scratch-workspace` and ask three agents, one per file.

The thing that makes or breaks this half is stated in the plan: **the parent must
emit several calls in one response.** Three separate single-spawn turns do not
demonstrate batch admission. Proof is in the endpoint's own log — one response
containing N `function_call` items, or `prior_function_calls` in the mock's JSONL
showing several ids from the same turn. If your adapter cannot emit multiple calls
in one response, record that as the finding and stop; the plan already anticipates
an array-valued tool as the fallback design. **[UNVERIFIED: no real local model
has ever been run against this fork.]**

## 11. Teardown

Close the disposable window first (cleanup stops the fork app-server it spawned,
but does not close a window). Then:

```powershell
.\cleanup.ps1 -DryRun     # prints exactly what it would remove
.\cleanup.ps1             # stops the mock by command-line path match + the staged-path codex.exe,
                          # restores chatgpt.cliExecutable + chatgpt.openOnStartup, deletes the kit's dirs
```

`cleanup.ps1` refuses to delete anything outside `tools\serial_local_dev\` (or the
tool root itself, or a file-vs-directory mismatch), guards the settings restore to
the expected settings file (keeping the backup on a failed restore), and never
writes to `%USERPROFILE%\.codex` or `%USERPROFILE%\.vscode\extensions`. To keep the
evidence for a second look, use `.\cleanup.ps1 -KeepArtifacts` (stops the
processes, restores the setting, keeps `staged\`, `codex-home\`, `logs\`,
`vscode-user\` and `state.json`).

## 12. If something misbehaves

| symptom | first move |
| --- | --- |
| children run concurrently | config rejected or binary stale: check §9's text in the extension host log, and the preflight's binary-currency row |
| mock log stays empty | wrong `CODEX_HOME` or port: `Get-Content codex-home\config.toml`, and the `CODEX_HOME=` line `launch.ps1` printed |
| no spawn calls at all in the panel | you ran `-Probe` first, or the model is a v2 slug while the mock scripted v1 (§0 traps, §2) |
| login prompt | `requires_openai_auth = false` should prevent it; sign in once inside the disposable window, never automate credentials |
| `helper not found next to current executable or under codex-resources` | staging missed a helper; compare `staged\` against §2 and re-stage |
| panel keeps the stock CLI | the application-scope setting is read at window start: reload the window, re-run `verify_backend.ps1` |

## 13. What is pre-verified, and what is not

**[observed 2026-12-19]** on this box, `HEAD 443e807d53`, against
`codex-rs\target\debug\codex.exe` rebuilt 2026-12-19 00:53:31 (419,479,552 bytes)
and staged to `staged\bin\codex.exe`, donor
`openai.chatgpt-26.1215.40051-win32-x64\bin\windows-x86_64` (recorded in `state.json`; the installed extension is now `openai.chatgpt-26.1215.41732-win32-x64`), extension argv
`-c features.code_mode_host=true -c features.windows_sandbox_service=true
app-server --analytics-default-enabled`, VS Code 1.151.0. These observations
predate the 2026-12-21 commits (`9e277765a5` core fixes, `b524200427` harness
hardening); where the current script differs it is noted on the bullet:

- the feature-current binary parses `[agents] subagent_execution_mode =
  "serial_local"` from the staged `codex-home\config.toml` with the extension's
  own argv and logs **no** `Invalid configuration` line (only the
  `[features].multi_agent` deprecation notice) — user guide §2 caveat closed;
- the §5.1 validation message and the **pre-final** §5.2 message (`must be at least 2
  …`) were emitted verbatim by a running binary, in both the fatal
  (`--strict-config`) and the non-fatal
  (`Invalid configuration; using defaults.`) shape; §5.2 has since been committed in
  `9e277765a5` to reject every explicit V2 value with `cannot be used`
  (user guide §5.2), which is source- and exact-string-test-true but has **not** been
  emitted by a binary — no binary built with the final validator exists here yet;
- `panel_start.ps1 -PreflightOnly` exited 0 on the staged package on 2026-12-19;
  since the 2026-12-21 commit `9e277765a5` the staged binary predates the last
  `codex-rs` commit, so the current script's run-time currency row FAILs until the
  binary is rebuilt (§1) and re-staged;
- `mock_responses_server.py --self-test` passes (exit 0; its own parallel probe
  ends at peak 2, which is the instrument, not Codex);
- `verify_backend.ps1 -Probe` against the staged package (pre-review script,
  2026-12-19) exited 0, no FAIL rows, `staged binary reports version 0.0.0` PASS,
  marker 1/1, peak **1** from the single probe request, `live CODEX_HOME saw no new
  session` PASS. The hardened script (`b524200427`) prints the peak as an `[INFO]`
  without verdict when `-RequirePanel` is absent, and under `-RequirePanel` counts
  only panel requests (excluding the tagged probe), so this probe-only run is no
  longer evidence for the panel claim;
- `cleanup.ps1 -DryRun` lists only kit-internal paths.

**UNVERIFIED — every one of these needs a human at the webview, and that is
exactly what G14 is:**

- A-N above: that the extension actually honours `chatgpt.cliExecutable` in
  `--user-data-dir` (the declaration is confirmed, the resolution rule is not);
  that `CODEX_HOME` from the launching shell reaches the extension host; that a
  turn starts with no `auth.json`; that the children appear one-at-a-time in
  source order; that the panel shows settled outputs; that Stop mid-child behaves
  as §7; that an approval prompt appears and Allow runs in the scratch workspace;
  that `.sandbox-bin` helpers materialize; that helper binaries borrowed from
  extension 26.1215.40051 (recorded in `state.json`; the installed extension is now `26.1215.41732`) are wire-compatible with the fork's 0.0.0 build;
- item O: that a config warning renders visibly in the webview;
- item I: that a real panel turn reports **peak 1** — no panel turn has ever been
  run against this mock;
- item R: anything at all with a real local model, including whether such a model
  emits several spawn calls in one response;
- item Q: the two-window case is deliberately out of contract (G13 narrowed), so
  if you run it, record the topology and peak, and expect 2.

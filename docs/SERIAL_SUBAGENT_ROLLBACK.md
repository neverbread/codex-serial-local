# Rolling back the serial-subagent spike

This is the undo path for the `tools/serial_local_dev/` kit: the staged package,
the disposable `CODEX_HOME`, the disposable VS Code `--user-data-dir` and the
`chatgpt.cliExecutable` setting. The steps are in the order a nervous reader
wants — the setting that could affect your real VS Code first, the disk space
last — and each step says which command to run and what "it worked" looks
like.

Evidence discipline as in the user guide: **[observed]** means I ran it on this
machine and the quoted output is real; **[UNVERIFIED: reason]** means I did not.

## 0. What the kit puts where

`stage_package.ps1` records everything it creates in
`tools\serial_local_dev\state.json`, and `cleanup.ps1` reads that file. Default
locations (all git-ignored by `tools/serial_local_dev/.gitignore`):

```text
tools\serial_local_dev\staged\              package dir, incl. bin\codex.exe (~419 MB)
tools\serial_local_dev\codex-home\          disposable CODEX_HOME (config.toml, sessions\)
tools\serial_local_dev\scratch-workspace\   the folder you open in Code
tools\serial_local_dev\vscode-user\         the disposable instance's user data
                                            (settings.json, logs\, …)
tools\serial_local_dev\logs\mock.jsonl      the mock's request log  <- your evidence
tools\serial_local_dev\state.json           what cleanup.ps1 needs
```

Plus one file next to the settings file it edits: `<settings.json>.serial-bak`.

**Nothing under `%USERPROFILE%\.vscode\extensions`, `%USERPROFILE%\.codex` or
`%APPDATA%\Code\User\settings.json` is written by these scripts unless you pass
`set_cli_setting.ps1 -LiveSettingsFile <path>` on purpose.**

Before you delete anything: **copy `logs\mock.jsonl` somewhere you keep.** It is
the only concurrency evidence you produced, and `cleanup.ps1` deletes `logs\`.

## 1. Close the disposable window and stop what the kit started

Close the disposable VS Code window by hand (top-right X). It is the one started
with `--user-data-dir ...\vscode-user`; your normal windows are separate
processes.

Then stop the mock and, if the extension spawned one, the fork app-server:

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev
.\cleanup.ps1 -KeepArtifacts -DryRun      # prints, touches nothing
```

`cleanup.ps1` stops only (a) a `python`/`py` process whose command line contains
the exact path of this kit's `mock_responses_server.py` (tool directory and file
name together), and (b) a `codex.exe` whose image path equals the recorded
`state.stagedExe`, and only after verifying that the exe resolves strictly inside
the staged package directory and that package strictly inside the tool root
(otherwise it prints `! staged exe: REFUSING to trust …` and stops no `codex.exe`).
It does not kill "all codex processes".

Check for yourself that your real extension processes are untouched — this
lists every running `codex.exe` and its image path:

```powershell
Get-CimInstance Win32_Process -Filter "Name='codex.exe'" |
  Select-Object ProcessId, ExecutablePath | Format-Table -AutoSize
```

"It worked" looks like: every remaining `codex.exe` image is under
`%USERPROFILE%\.vscode\extensions\openai.chatgpt-*\bin\windows-x86_64\`, and
none is under `...\tools\serial_local_dev\staged\`. **[observed]** on this
machine: five stock app-server processes (pids 34376, 41240, 40668, 35052,
3952, all imaged from `openai.chatgpt-26.1215.40051-win32-x64`) were running
before and the **same five** after `cleanup.ps1` finished; the script printed
`no codex.exe running from the staged path`.

## 2. Restore the settings file

The setting `chatgpt.cliExecutable` is application-scope, so the only file that
matters is the **user settings file of the instance you used**.

### If you used the kit (disposable `--user-data-dir`)

`cleanup.ps1` restores `chatgpt.cliExecutable` (and `chatgpt.openOnStartup`) from
the values it recorded, then deletes its own backup — but only after the restore
succeeded, and only the expected `<settings.json>.serial-bak`. The edit is guarded
to the expected settings file (the disposable `<user-data-dir>\settings.json`, or
the recorded `-LiveSettingsFile`), and on a failed restore the backup stays on disk.
To do it by hand instead, either delete the `"chatgpt.cliExecutable"` line from
`tools\serial_local_dev\vscode-user\settings.json`, or restore the backup:

```powershell
$dir  = "n:\Code\CODEX-SERIAL\tools\serial_local_dev\vscode-user"
Copy-Item "$dir\settings.json.serial-bak" "$dir\settings.json" -Force
```

Verify — this prints the key if it is still there and nothing if it is gone:

```powershell
Select-String -Path "$dir\settings.json" -Pattern 'cliExecutable'
```

**[observed]** the scripted path: cleanup printed
`removed chatgpt.cliExecutable from ...\vscode-user\settings.json (it was unset before)`
and the key is gone. **[observed]** the file it removed the key from is exactly
the one `set_cli_setting.ps1` wrote earlier in the same session. That 2026-12-18
transcript predates the `b524200427` hardening; the current script also
restores/removes `chatgpt.openOnStartup` from the recorded previous value and
prints a line for it.

### If you ever pointed it at your real VS Code (`-LiveSettingsFile`)

Check the live file, read-only:

```powershell
Select-String -Path "$env:APPDATA\Code\User\settings.json" -Pattern 'cliExecutable'
```

No output = your live install was never touched. If it does print a line, remove
that key from the JSON, or restore `settings.json.serial-bak` sitting beside it.
`cleanup.ps1` also prints
`NOTE: a LIVE settings file was edited and has now been restored.` when the
state file says so. **[UNVERIFIED: the `-LiveSettingsFile` path end to end — I
never ran it, because editing the live settings file was out of scope here.]**

Then confirm the extension is back on its own binary (see step 6).

## 3. Remove the CODEX_HOME config

### If you used the kit's disposable home

```powershell
Remove-Item -LiteralPath "n:\Code\CODEX-SERIAL\tools\serial_local_dev\codex-home" -Recurse -Force
```

"It worked": the directory is gone, and `%USERPROFILE%\.codex\config.toml` has no
`[agents] subagent_execution_mode` line:

```powershell
Test-Path "n:\Code\CODEX-SERIAL\tools\serial_local_dev\codex-home"      # False
Select-String -Path "$env:USERPROFILE\.codex\config.toml" -Pattern 'subagent_execution_mode'
```

**[observed]** `cleanup.ps1` deleted `codex-home` and the verify row
`live CODEX_HOME saw no new session` passed throughout (`live newest rollout is
2026-12-18 23:01:39Z`, older than the staging run), i.e. the real Codex home was
never written to by the spike.

Guards to know about, in `cleanup.ps1` and `stage_package.ps1`:

- Every delete goes through `Remove-InsideToolRoot`, which refuses the tool root
  itself, any path outside it, or a file-vs-directory type mismatch; the settings
  restore is guarded to the expected settings file; and the staged exe is trusted
  only when it resolves strictly inside the package directory under the tool root.
- `cleanup.ps1` only deletes the home if **staging created it** (`homeDirCreated`);
  otherwise it prints `… existed before staging; left in place - inspect then
  delete by hand` and keeps it. **[UNVERIFIED: that branch — staging here always
  created the directory.]**
- `stage_package.ps1` backs up any pre-existing `config.toml` to
  `config.toml.bak` in that same directory before overwriting, so if you ever
  point `-HomeDir` at a home with real settings in it, the original is at
  `codex-home\config.toml.bak`; a later re-stage keeps an existing backup rather
  than overwriting it. **[UNVERIFIED: never exercised here.]**

### If you added the key to your real `%USERPROFILE%\.codex\config.toml`

Delete only the `[agents]` lines you added, i.e.

```toml
[agents]
subagent_execution_mode = "serial_local"
```

Leave any other keys that were already there. If the section becomes empty,
delete the `[agents]` header too. Reload the VS Code window afterwards — an
app-server already running keeps the config it loaded at startup.
**[UNVERIFIED: I did not edit the real home and therefore did not verify a
reload clears anything.]**

## 4. Remove the staged package

```powershell
Remove-Item -LiteralPath "n:\Code\CODEX-SERIAL\tools\serial_local_dev\staged" -Recurse -Force
Test-Path "n:\Code\CODEX-SERIAL\codex-rs\target\debug\codex.exe"   # your build, still there
```

"It worked": `staged\` is gone and your own `codex-rs\target\debug\codex.exe` is
**not** — the default staging is a real copy, so deleting the package cannot
take your build with it. (`stage_package.ps1 -Link` makes hard links into
`target\debug` instead; with that flag, deleting the staged name unlinks the
copy but leaves `target\debug` intact, though a rebuild replaces the bytes under
the staged name too.) **[observed]** a 419,069,440-byte `staged\bin\codex.exe`
was created as a copy and deleted cleanly; **[UNVERIFIED: the `-Link`
variant — I never staged with it.]**

## 5. Remove the disposable `--user-data-dir`

Do this last, because everything above may need that window open.

```powershell
Remove-Item -LiteralPath "n:\Code\CODEX-SERIAL\tools\serial_local_dev\vscode-user" -Recurse -Force
Remove-Item -LiteralPath "n:\Code\CODEX-SERIAL\tools\serial_local_dev\scratch-workspace" -Recurse -Force
```

"It worked": both gone. This directory is *only* the disposable instance's
profile (`--user-data-dir`), never `%APPDATA%\Code`; deleting it does not
uninstall anything, and the extension itself lives under
`%USERPROFILE%\.vscode\extensions`, which the kit only reads.
**[observed]** both directories existed after staging and are gone after
`cleanup.ps1`.

## 6. Confirm the stock extension is serving you again

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev
.\verify_backend.ps1 -SkipVersionCheck
```

By now that script has no `state.json` to read (cleanup removes it), so it
prints `Run .\stage_package.ps1 first.` and exits — which is itself the
confirmation that the kit is unwound. To check the running processes directly:

```powershell
Get-CimInstance Win32_Process -Filter "Name='codex.exe'" |
  Select-Object ProcessId, CommandLine, ExecutablePath | Format-List
```

"It worked": every `codex.exe` is imaged from the installed extension directory,
and nothing on the machine is listening on the mock port:

```powershell
netstat -ano | Select-String ':55599'    # no output
```

**[observed]** after cleanup: nothing listening on 55599, no
`mock_responses_server.py` python process left, and the five stock app-server
pids unchanged. Then, in a normal VS Code window, send one message and get a
normal answer — **[UNVERIFIED: I never did that panel check; no VS Code window
was opened during this exercise.]**

## 7. The one-shot version

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev
.\cleanup.ps1 -DryRun      # print-only; add -KeepArtifacts to leave the dirs for inspection
.\cleanup.ps1              # stop mock + staged fork, restore setting, delete artifacts
```

What I ran and what it printed (**[observed]**, 2026-12-18):

```
== G2 cleanup ==
  - stopping mock pid 40256
  - no codex.exe running from the staged path
  - removed chatgpt.cliExecutable from ...\vscode-user\settings.json (it was unset before)
  - staged exe: deleted ...\staged\bin\codex.exe
  - staged package: deleted ...\staged
  - disposable CODEX_HOME: deleted ...\codex-home
  - scratch workspace: deleted ...\scratch-workspace
  - disposable VS Code user data: deleted ...\vscode-user
  - mock logs: deleted ...\logs
  - removed state.json
done. Live install untouched: nothing under %USERPROFILE%\.vscode\extensions or %USERPROFILE%\.codex was modified.
```

That 2026-12-18 transcript predates the 2026-12-21 harness hardening
(`b524200427`): the current script also restores/removes `chatgpt.openOnStartup`
from the recorded previous value, guards the settings edit to the expected
settings file, keeps the backup on a failed restore, and only deletes
`<settings.json>.serial-bak` once the restore succeeded.

`cleanup.ps1` refuses any delete that resolves outside
`tools\serial_local_dev\`, or the tool root itself, or a file-vs-directory type
mismatch (`Remove-InsideToolRoot`, `cleanup.ps1:40-57`), so a stray `-HomeDir`
cannot be wiped by it.
**[UNVERIFIED: that refusal — every path in my run was inside the tool root, so
the guard never fired.]**

## 8. Exactly what I exercised, and what I did not

Ran, start to finish, on this machine (2026-12-18, all paths under
`n:\Code\CODEX-SERIAL\tools\serial_local_dev`):

1. `.\stage_package.ps1` — staged the package (fork exe 419,069,440 bytes +
   four helpers from the installed extension; skipped the two helpers the
   extension does not ship), wrote `codex-home\config.toml`,
   `scratch-workspace\`, `state.json`. Output ended `Staged OK.`
2. `.\set_cli_setting.ps1` — wrote `chatgpt.cliExecutable` into
   `vscode-user\settings.json` (previous value: unset) and updated `state.json`.
3. Started the mock myself (`python -u mock_responses_server.py --port 55599
   --log logs\mock.jsonl --mode auto --tools-on-request 1 --tool-calls 3
   --multi-agent v1 --hold-seconds 2`), then fired two deliberately overlapping
   `curl` POSTs. `/health` reported `{"ok": true, "requests": 4, "active": 0,
   "peak": 2}`.
4. `.\verify_backend.ps1 -Probe` — exit 0, `no FAIL rows`. Rows I saw: `[PASS]
   staged binary reports version 0.0.0` (`codex-cli 0.0.0`); `[PASS] requests
   reached the mock` (3 POSTs); `requests carry marker 1/3`; `scripted tool
   batch: 1 stream(s) served N parallel calls: 8 events each`; `peak concurrent
   inference streams: 2 computed … mock self-reported peak 2`; `[PASS] live
   CODEX_HOME saw no new session`; `[INFO] no Codex.log under …\vscode-user\logs`
   and `[INFO] extension launched the staged exe: no running codex.exe image
   matches …\staged\bin\codex.exe`.
5. `.\cleanup.ps1 -DryRun` — printed the plan, touched nothing (verified by a
   before/after directory listing).
6. `.\cleanup.ps1` — the output quoted in §7; afterwards no `staged/`,
   `codex-home/`, `scratch-workspace/`, `vscode-user/`, `logs/` or `state.json`
   remains, `git status --porcelain -- tools` is clean for `tools/`, nothing
   listens on 55599, and the five stock `codex.exe` pids are unchanged.

Everything I did **not** run, and why it stays unverified:

- **`launch.ps1`, and any panel interaction at all.** It opens a real VS Code
  window; there was no human at the panel, so no window was opened and none was
  left open. Consequence: the rows that need a panel turn (`extension launched
  the staged exe`, marker-carrying requests from a real app-server, a
  `rollout-*.jsonl` under the disposable home, the extension host's
  `Spawning codex app-server` log line, the loopback-socket check) were reported
  as `INFO`, not `PASS`, and remain **UNVERIFIED**.
- **A panel run against the mock, so also a `[PASS] peak concurrent inference
  streams <= 1` row under the hardened `verify_backend.ps1 -RequirePanel`.** The
  `peak 2` I observed is my own two overlapping curl probes, which
  proves only that the instrument detects overlap. The one-generation property
  is verified in code and tests, never end-to-end from the panel.
- **`set_cli_setting.ps1 -LiveSettingsFile`**, and therefore its restore path and
  the "LIVE settings file" note: out of scope, the live settings file was not
  touched.
- **`cleanup.ps1 -KeepArtifacts`, `-KeepForkProcess`**, `stage_package.ps1 -Link`
  / `-Layout flat` / `-HelperSource fork`, and the `homeDirCreated = false` and
  `config.toml.bak` branches: not exercised.
- **`cleanup.ps1`'s delete guard refusing a path outside the tool root**: the
  guard never fired in my run.
- **`mock_responses_server.py --self-test`**: not run (the mock answered
  `/health` and served probes instead).
- **A rebuilt `codex.exe` that actually contains the feature.** The binary this
  kit staged (`target\debug\codex.exe`, dated 2026-12-17 23:29) predates the
  feature commits of 2026-12-18, which is why I ran only `--version` against it.
  Anyone re-running the spike should rebuild first; see
  `SERIAL_SUBAGENT_USER_GUIDE.md` §2.

## 9. If something is left behind

The complete footprint of the kit, for a manual sweep — these six paths and one
`*.serial-bak` are the only files it creates, and all are under
`tools\serial_local_dev\`:

```powershell
cd n:\Code\CODEX-SERIAL\tools\serial_local_dev
Get-ChildItem -Force | Where-Object { $_.Name -in
  'staged','codex-home','scratch-workspace','vscode-user','logs','state.json' }
Get-ChildItem -Force -Filter '*.serial-bak'
git -C n:\Code\CODEX-SERIAL status --porcelain -- tools
```

"It worked": no output from the two `Get-ChildItem` calls and no `tools/` lines
in `git status` (the kit's artifacts are git-ignored, so an ignored leftover is
invisible to git — that is why the listing above, not `git status`, is the check).
</content>

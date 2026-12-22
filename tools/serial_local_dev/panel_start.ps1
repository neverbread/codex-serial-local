<#
.SYNOPSIS
  One command to start a G14 panel run: check the staged package, start the mock
  endpoint with a scripted multi-spawn response, and open the disposable VS Code
  window. Pair it with .\cleanup.ps1.

.DESCRIPTION
  This is launch.ps1 plus the G14 preflight: everything that can be proven without
  a human eye is proven BEFORE the window opens, so a panel observation you record
  afterwards cannot be explained away by a stale binary or a rejected config.

  It checks, in order:
    1. the staged fork binary exists, and its file time is newer than the last
       commit that touched codex-rs (a binary from before the feature parses
       `agents.subagent_execution_mode` as a role table, falls back to `native`,
       and silently invalidates the whole run - docs/SERIAL_SUBAGENT_USER_GUIDE.md
       section 2);
    2. the disposable CODEX_HOME config.toml actually carries the [agents] block,
       in the mode state.json recorded, with the validator-safe thread limit;
    3. <user-data-dir>\settings.json points chatgpt.cliExecutable at the staged exe;
    4. the model slug in that config matches the multi-agent surface the mock will
       script (v1 vs v2 namespace);
    5. no other Codex app-server is already running against this endpoint (the mode
       is per process - two windows, one endpoint, is NOT mutually excluded);
    6. the staged binary loads that exact config with the extension's own argv and
       logs no `Invalid configuration; using defaults.` line. That is the guide's
       section 2 check, run for you instead of by hand.

  Then it calls launch.ps1 (mock + CODEX_HOME + `code --user-data-dir`), so there is
  one launcher, not two. Read docs/SERIAL_SUBAGENT_PANEL_RUN.md for what to type and
  what to record.

.EXAMPLE
  .\panel_start.ps1
.EXAMPLE
  .\panel_start.ps1 -ToolCalls 10 -PreflightOnly
#>
[CmdletBinding()]
param(
    # How many spawn calls the mock scripts in ONE parent response (the plan asks for
    # 3 and then 10). The parent must emit them in one response, not one per turn.
    [int]$ToolCalls = 3,
    # Must match the model slug in codex-home\config.toml: gpt-5.6-luna -> v1.
    [ValidateSet('v1', 'v2')] [string]$MultiAgent = 'v1',
    # Which /v1/responses request carries the scripted batch. 1 = the first one, so
    # the spawn prompt has to be your FIRST message in the panel.
    [int]$ToolsOnRequest = 1,
    # How long the mock holds each generation open, so overlap shows up as an
    # interval overlap in the JSONL rather than two adjacent rows.
    [double]$HoldSeconds = 2,
    [string]$CodeCli = 'code',
    # Run the checks and print the briefing, but do not start anything.
    [switch]$PreflightOnly,
    # Skip individual checks (each skip is printed, and the runbook then needs the
    # matching UNVERIFIED note).
    [switch]$SkipConfigProbe,
    [switch]$SkipMockSelfTest,
    [switch]$SkipPreflight
)
$ErrorActionPreference = 'Stop'

$tool = $PSScriptRoot
$statePath = Join-Path $tool 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) {
    Write-Host 'No state.json - run .\stage_package.ps1 first (then .\set_cli_setting.ps1).' -ForegroundColor Red
    exit 1
}
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json

$script:failed = 0
$script:warned = 0
function Row([string]$level, [string]$name, [string]$detail) {
    $color = 'DarkGray'
    if ($level -eq 'PASS') { $color = 'Green' } elseif ($level -eq 'FAIL') { $color = 'Red' } elseif ($level -eq 'WARN') { $color = 'Yellow' }
    Write-Host ("[{0}] {1}" -f $level, $name) -ForegroundColor $color
    if ($detail) { Write-Host ("       {0}" -f ($detail -replace "`n", "`n       ")) }
    if ($level -eq 'FAIL') { $script:failed++ }
    if ($level -eq 'WARN') { $script:warned++ }
}
function Read-TextShared([string]$Path) {
    # The child holds the redirected stdout/stderr files open; read with ReadWrite
    # sharing so polling can see output while the probe process is still running.
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return '' }
    try {
        $fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        try {
            $sr = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8)
            return $sr.ReadToEnd()
        } finally { if ($sr) { $sr.Dispose() } }
    } catch { return '' }
}

Write-Host '== G14 panel preflight ==' -ForegroundColor Cyan
Write-Host ("state.json    : {0}" -f $statePath)
Write-Host ("staged exe    : {0}" -f $state.stagedExe)
Write-Host ("CODEX_HOME    : {0}" -f $state.homeDir)
Write-Host ("workspace     : {0}" -f $state.workspaceDir)
Write-Host ("mock endpoint : http://127.0.0.1:{0}/v1   log: {1}" -f $state.mockPort, $state.mockLog)
Write-Host ("recorded mode : {0}" -f $(if ($state.mode) { $state.mode } else { 'not recorded (re-stage; the kit predates the [agents] block)' }))

if (-not $SkipPreflight) {
    # ---- 1. the binary is the one that knows the key -----------------------
    if (-not (Test-Path -LiteralPath $state.stagedExe -PathType Leaf)) {
        Row 'FAIL' 'staged binary present' "missing: $($state.stagedExe) - run .\stage_package.ps1"
    } else {
        $exe = Get-Item -LiteralPath $state.stagedExe
        Row 'PASS' 'staged binary present' ("{0}`n       mtime {1:yyyy-MM-dd HH:mm:ss}  size {2:N0} bytes" -f $exe.FullName, $exe.LastWriteTime, $exe.Length)
        # Freshness is judged against the last codex-rs commit read from git at run
        # time (epoch seconds, UTC), never against the stage-time snapshot in state.json.
        $lastSrc = $null
        $headNow = $null
        $gitNote = $null
        if ($state.repoRoot -and (Test-Path -LiteralPath $state.repoRoot -PathType Container)) {
            $gitCmd = Get-Command git.exe -ErrorAction SilentlyContinue
            if (-not $gitCmd) { $gitCmd = Get-Command git -ErrorAction SilentlyContinue }
            if ($gitCmd) {
                try {
                    $ctText = (& $gitCmd.Source -C $state.repoRoot log -1 --format=%ct -- codex-rs | Out-String).Trim()
                    if ($ctText -match '^\d+$') {
                        $lastSrc = [DateTimeOffset]::FromUnixTimeSeconds([int64]$ctText).UtcDateTime
                    } else { $gitNote = "git log --format=%ct returned '$ctText'" }
                    $headNow = (& $gitCmd.Source -C $state.repoRoot rev-parse --short HEAD | Out-String).Trim()
                } catch { $gitNote = $_.Exception.Message }
            } else { $gitNote = 'git is not on PATH' }
        } else { $gitNote = "repo root missing: $($state.repoRoot)" }
        if ($lastSrc) {
            $exeUtc = $exe.LastWriteTimeUtc
            if ($exeUtc -lt $lastSrc) {
                Row 'FAIL' 'binary is newer than the last codex-rs commit' ("binary {0:u} (UTC) is OLDER than codex-rs HEAD commit {1:u} (UTC, git log -1 --format=%ct -- codex-rs at run time; HEAD {2})`n       that binary has no agents.subagent_execution_mode field: the key falls into the flattened [agents.<role>] map,\n       the config is rejected, and app-server runs native defaults. Rebuild, then re-stage:\n         cd {0}\codex-rs; & ""$env:USERPROFILE\.cargo\bin\cargo.exe"" build -p codex-cli --bin codex\n         .\stage_package.ps1" -f $exeUtc, $lastSrc, $state.repoRoot)
            } else {
                Row 'PASS' 'binary is newer than the last codex-rs commit' ("binary {0:u} (UTC) vs codex-rs HEAD commit {1:u} (UTC) read at run time via git log -1 --format=%ct -- codex-rs (HEAD {2})" -f $exeUtc, $lastSrc, $(if ($headNow) { $headNow } else { "unknown; state.json recorded $($state.headSha)" }))
            }
        } else {
            Row 'WARN' 'binary is newer than the last codex-rs commit' ("could not read the last codex-rs commit time from git at run time ({0}); the state.json snapshot ({1}) is NOT used for this verdict - compare by hand: git -C {2} log -1 --format=%ct -- codex-rs" -f $gitNote, $(if ($state.lastSourceCommitUtc) { $state.lastSourceCommitUtc } else { 'none' }), $state.repoRoot)
        }
    }

    # ---- 2. the disposable home asks for the mode --------------------------
    $cfgPath = if ($state.configPath) { $state.configPath } else { Join-Path $state.homeDir 'config.toml' }
    if (-not (Test-Path -LiteralPath $cfgPath -PathType Leaf)) {
        Row 'FAIL' 'disposable CODEX_HOME config present' "missing: $cfgPath - run .\stage_package.ps1"
        $cfgText = ''
    } else {
        # Drop comment lines first: the template documents the very keys that must NOT
        # appear, and a comment must never trip the checks below.
        $cfgText = ((Get-Content -LiteralPath $cfgPath -Raw) -split "`n" |
            Where-Object { $_ -notmatch '^\s*#' }) -join "`n"
        $wantMode = if ($state.mode) { $state.mode } else { 'serial_local' }
        if ($cfgText -match '(?m)^\s*subagent_execution_mode\s*=\s*"([^"]+)"') {
            $found = $matches[1]
            if ($found -eq $wantMode) {
                Row 'PASS' 'config asks for the recorded mode' ("subagent_execution_mode = ""{0}"" in {1}" -f $found, $cfgPath)
            } else {
                Row 'FAIL' 'config asks for the recorded mode' ("file says ""{0}"", state.json says ""{1}"" - re-stage: .\stage_package.ps1 -Mode {1}" -f $found, $wantMode)
            }
            if ($cfgText -match '(?m)^\s*max_concurrent_threads_per_session\s*=\s*(\d+)') {
                $limit = [int]$matches[1]
                if ($wantMode -eq 'serial_local' -and $limit -gt 1) {
                    Row 'FAIL' 'thread limit is validator-safe' "agents.max_concurrent_threads_per_session = $limit is REJECTED under serial_local (config/mod.rs:3604-3620): the whole config falls back to native defaults"
                } else {
                    Row 'PASS' 'thread limit is validator-safe' ("agents.max_concurrent_threads_per_session = $limit" + $(if ($wantMode -eq 'serial_local') { ' (1 = one worker on both runtimes)' } else { '' }))
                }
            } else {
                Row 'WARN' 'thread limit is validator-safe' "no agents.max_concurrent_threads_per_session key; the mode default is accepted, but the kit template normally pins it to 1"
            }
        } else {
            Row 'FAIL' 'config asks for the recorded mode' ("no subagent_execution_mode line in {0}`n       without it the session runs native, so the panel run would prove nothing" -f $cfgPath)
        }
        # The root-inclusive V2 key at 1 leaves zero worker slots; under serial_local it
        # is a hard rejection that drops the whole config back to defaults.
        if ($cfgText -match 'multi_agent_v2\.max_concurrent_threads_per_session\s*=\s*1\b' -or
            $cfgText -match '(?ms)^\s*\[features\.multi_agent_v2\].{0,300}?^\s*max_concurrent_threads_per_session\s*=\s*1\s*$') {
            Row 'FAIL' 'no root-inclusive V2 trap' ("features.multi_agent_v2.max_concurrent_threads_per_session = 1 is rejected under serial_local (config/mod.rs:3542-3570): it is root-inclusive, so 1 leaves 0 worker slots.`n       Set agents.max_concurrent_threads_per_session = 1 instead.")
        } else {
            Row 'PASS' 'no root-inclusive V2 trap' 'features.multi_agent_v2.max_concurrent_threads_per_session is not set to 1'
        }
        # Guardian sampler features would also be a hard rejection; they default false.
        if ($cfgText -match '(?m)^\s*(guardianv2|guardianv3)\s*=\s*true' -or $cfgText -match '(?ms)^\s*\[features\.guardianv3\].{0,200}?^\s*shadow_enabled\s*=\s*true') {
            Row 'FAIL' 'no Guardian sampler conflict' 'a guardianv2/guardianv3 sampler is on, which serial_local rejects (config/mod.rs:3580-3602); features.guardian_approval is fine'
        }
    }

    # ---- 3. the extension is pointed at it --------------------------------
    $settingsFile = Join-Path $state.userDataDir 'settings.json'
    if (-not (Test-Path -LiteralPath $settingsFile -PathType Leaf)) {
        Row 'FAIL' 'chatgpt.cliExecutable set in the disposable instance' "missing $settingsFile - run .\set_cli_setting.ps1"
    } else {
        try {
            $settings = (Get-Content -LiteralPath $settingsFile -Raw) | ConvertFrom-Json
            if ($settings.'chatgpt.cliExecutable' -and ($settings.'chatgpt.cliExecutable' -ieq $state.stagedExe)) {
                Row 'PASS' 'chatgpt.cliExecutable set in the disposable instance' ("{0} = {1}" -f 'chatgpt.cliExecutable', $settings.'chatgpt.cliExecutable')
            } else {
                Row 'FAIL' 'chatgpt.cliExecutable set in the disposable instance' ("file says '{0}', staged exe is {1} - run .\set_cli_setting.ps1" -f $settings.'chatgpt.cliExecutable', $state.stagedExe)
            }
        } catch {
            Row 'FAIL' 'chatgpt.cliExecutable set in the disposable instance' "cannot parse $settingsFile : $($_.Exception.Message)"
        }
    }

    # ---- 4. model slug vs the multi-agent surface -------------------------
    $model = ''
    if ($cfgText -match '(?m)^\s*model\s*=\s*"([^"]+)"') { $model = $matches[1] }
    if ($model -eq 'gpt-5.6-luna' -and $MultiAgent -eq 'v1') {
        Row 'PASS' 'model slug matches the scripted surface' ("model = ""gpt-5.6-luna"" is the listed model pinned to multi_agent_version v1, so the tool namespace is multi_agent_v1 - which is what the mock scripts" )
    } elseif ($model) {
        Row 'WARN' 'model slug matches the scripted surface' ("model = ""$model"". Every other listed slug in models-manager/models.json is v2 (namespace collaboration); gpt-5.5 is unset. If the panel advertises 'collaboration', restart the mock with -MultiAgent v2. verify_backend.ps1 prints the namespace each request actually carried." -f $model)
    }

    # ---- 5. one window per endpoint (gate G13) ----------------------------
    $others = @(Get-CimInstance Win32_Process -Filter "Name='codex.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -match 'app-server' -and -not ($_.ExecutablePath -ieq $state.stagedExe) })
    if ($others.Count -gt 0) {
        Row 'WARN' 'no other Codex app-server on this endpoint' ("{0} other app-server process(es) are running. Stock extension installs read %USERPROFILE%\.codex\config.toml, so they only matter if THAT file points at http://127.0.0.1:{1} too. The one-generation gate is PER PROCESS: two windows on one endpoint make peak concurrency 2 by design, and nothing in the panel warns you (G13). Images:`n       {2}" -f $others.Count, $state.mockPort, (($others | ForEach-Object { $_.ExecutablePath }) -join "`n       "))
    } else {
        Row 'PASS' 'no other Codex app-server on this endpoint' 'the one-window-per-endpoint rule (G13) starts clean'
    }
    $stale = @(Get-CimInstance Win32_Process -Filter "Name='codex.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -ieq $state.stagedExe })
    if ($stale.Count -gt 0) {
        Row 'WARN' 'no leftover run from this package' ("{0} codex.exe already running from the staged path - a previous disposable window is still open. Close it, or .\cleanup.ps1 first, or your request count will mix two runs." -f $stale.Count)
    }

    # ---- 6. the binary accepts this exact config --------------------------
    if ($SkipConfigProbe) {
        Row 'WARN' 'staged binary accepts this config' 'skipped (-SkipConfigProbe): the "no Invalid configuration line" claim stays UNVERIFIED for this run'
    } elseif (-not (Test-Path -LiteralPath $state.stagedExe -PathType Leaf)) {
        Row 'FAIL' 'staged binary accepts this config' 'no binary to probe'
    } else {
        New-Item -ItemType Directory -Force -Path (Join-Path $tool 'logs') | Out-Null
        $probeErr = Join-Path $tool 'logs\config-probe-stderr.log'
        $probeOut = Join-Path $tool 'logs\config-probe-stdout.log'
        $probeIn = Join-Path $tool 'logs\config-probe-stdin.jsonl'
        $prevHome = $env:CODEX_HOME
        $env:CODEX_HOME = $state.homeDir
        $probePid = $null
        $probeTimeoutSeconds = 20
        $badPattern = 'Invalid configuration|expected struct AgentRoleToml|must be 1 when|must be at least 2|cannot be enabled with'
        try {
            # The extension's own argv, so the probe tests the same thing the panel starts.
            # stdin carries one JSON-RPC initialize request: the positive signal is the
            # app-server answering it (id 1, result), NOT mere silence on stderr.
            Remove-Item -LiteralPath $probeErr, $probeOut, $probeIn -Force -ErrorAction SilentlyContinue
            $initLine = '{"id":1,"method":"initialize","params":{"clientInfo":{"name":"g14-probe","title":"g14-probe","version":"0.0.0"},"capabilities":{}}}'
            [System.IO.File]::WriteAllText($probeIn, $initLine + "`n", (New-Object System.Text.UTF8Encoding($false)))
            $probe = Start-Process -FilePath $state.stagedExe -ArgumentList `
                @('-c', 'features.code_mode_host=true', '-c', 'features.windows_sandbox_service=true', 'app-server', '--analytics-default-enabled') `
                -NoNewWindow -RedirectStandardError $probeErr -RedirectStandardOutput $probeOut -RedirectStandardInput $probeIn -PassThru
            $probePid = $probe.Id
            $deadline = [DateTime]::UtcNow.AddSeconds($probeTimeoutSeconds)
            $timedOut = $false
            $sawRejection = $false
            while ($true) {
                $errNow = Read-TextShared $probeErr
                if ($errNow -match $badPattern) { $sawRejection = $true; break }
                $outNow = Read-TextShared $probeOut
                if ($outNow -match '"id"\s*:\s*1\s*,\s*"result"\s*:') { break }
                if ($probe.HasExited) { break }
                if ([DateTime]::UtcNow -ge $deadline) { $timedOut = $true; break }
                Start-Sleep -Milliseconds 200
            }
            $probeText = Read-TextShared $probeErr
            $probeOutText = Read-TextShared $probeOut
            $bad = @($probeText -split "`n" | Where-Object { $_ -match $badPattern })
            $positive = $probeOutText -match '"id"\s*:\s*1\s*,\s*"result"\s*:'
            if ($bad.Count -gt 0 -or $sawRejection) {
                Row 'FAIL' 'staged binary accepts this config' ("config rejected:`n" + ($bad -join "`n") + "`n       fix the config and re-stage; a rejected config runs native defaults and the run proves nothing")
            } elseif (-not $positive) {
                $why = if ($timedOut) { "timed out after $probeTimeoutSeconds s" } elseif ($probe.HasExited) { "process exited rc=$($probe.ExitCode)" } else { 'neither signal nor exit observed' }
                Row 'FAIL' 'staged binary accepts this config' ("no positive signal from the app-server ($why): no initialize result on stdout; stderr had {0} chars. Silence is not proof the config parsed - inspect {1}" -f $probeText.Length, $probeErr)
            } else {
                $homeReported = ''
                try {
                    $pj = ($probeOutText -split "`n" | Where-Object { $_.Trim() } | Select-Object -First 1) | ConvertFrom-Json
                    if ($pj.result -and $pj.result.codexHome) { $homeReported = [string]$pj.result.codexHome }
                } catch { }
                Row 'PASS' 'staged binary accepts this config' ("app-server answered initialize (id 1, result) with no 'Invalid configuration' / 'expected struct AgentRoleToml' line in stderr ({0} chars captured); reported codexHome: {1}`n       (full capture: {2}; stdout: {3})" -f $probeText.Length, $(if ($homeReported) { $homeReported } else { '(absent)' }), $probeErr, $probeOut)
            }
        } catch {
            Row 'FAIL' 'staged binary accepts this config' "probe failed: $($_.Exception.Message)"
        } finally {
            if ($probePid -and (Get-Process -Id $probePid -ErrorAction SilentlyContinue)) {
                Stop-Process -Id $probePid -Force -ErrorAction SilentlyContinue
                Start-Sleep -Milliseconds 200
            }
            if ($prevHome) { $env:CODEX_HOME = $prevHome } else { Remove-Item Env:\CODEX_HOME -ErrorAction SilentlyContinue }
        }
    }
}

Write-Host ''
Write-Host ("== what to do in the window (full checklist: docs/SERIAL_SUBAGENT_PANEL_RUN.md) ==") -ForegroundColor Cyan
Write-Host ("  0. Close every OTHER VS Code window that has a Codex panel: the gate is per process, so a second window on this endpoint gives peak 2 by design." )
Write-Host ("  1. Confirm the sidebar folder is {0}" -f $state.workspaceDir)
Write-Host ("  2. Send, as your FIRST message (the mock scripts the batch on mock request #{0}):" -f $ToolsOnRequest)
Write-Host ("     spawn {0} agents, one per question, and do not wait between them: what marker file does" -f $ToolCalls)
Write-Host ('     each of them hold? read the file and answer with its contents.')
Write-Host ("  3. The mock is scripted, so the parent WILL emit $ToolCalls spawn calls in one response. If you")
Write-Host ("     instead run this against a REAL model, the multi-call batch is the thing you have to prove:")
Write-Host ("     one parent response must carry several function_call items. Check the mock JSONL:")
Write-Host ("     verify_backend.ps1 prints a 'scripted tool batch: N stream(s) served N parallel calls' row,")
Write-Host ("     and 'prior_function_calls' per request. Separate single-spawn turns do NOT prove admission.")
Write-Host ("  4. Requirement that cannot be automated here: keep it to ONE disposable window, on model")
Write-Host ("     'gpt-5.6-luna' (V1 spawn surface, namespace multi_agent_v1) unless you scripted -MultiAgent v2.")
Write-Host ("  5. Afterwards: .\verify_backend.ps1 -RequirePanel -Probe    then close the window, then .\cleanup.ps1")
Write-Host ''

if ($PreflightOnly) {
    Write-Host ("preflight only: nothing started. FAIL rows: {0}, WARN rows: {1}" -f $script:failed, $script:warned) -ForegroundColor Cyan
    if ($script:failed -gt 0) { exit 1 }
    exit 0
}

if ($script:failed -gt 0) {
    Write-Host ("{0} FAIL row(s): fix them before opening the window, or the panel observations prove nothing." -f $script:failed) -ForegroundColor Red
    Write-Host '(-SkipPreflight starts it anyway if you really want to look at the webview.)'
    exit 1
}

# ---- mock self-test: cheap, and it is the instrument the peak number comes from ----
if (-not $SkipMockSelfTest) {
    $python = (Get-Command python -ErrorAction SilentlyContinue)
    if (-not $python) { $python = Get-Command py -ErrorAction SilentlyContinue }
    if (-not $python) {
        Row 'FAIL' 'mock self-test' 'python is not on PATH; launch.ps1 will also fail'
        exit 1
    }
    Write-Host '-- mock --self-test (its own parallel probe ends at peak 2; that is the instrument, not Codex) --'
    & $python.Source -I (Join-Path $tool 'mock_responses_server.py') --self-test
    if ($LASTEXITCODE -ne 0) {
        Write-Host "mock --self-test failed (exit $LASTEXITCODE) - do not trust any concurrency number from this run" -ForegroundColor Red
        exit 1
    }
}

# ---- start: mock + CODEX_HOME + the disposable window, all in launch.ps1 ----
try {
    & (Join-Path $tool 'launch.ps1') -MockMode auto -ToolCalls $ToolCalls -MultiAgent $MultiAgent `
        -ToolsOnRequest $ToolsOnRequest -HoldSeconds $HoldSeconds -CodeCli $CodeCli
} catch {
    # The mock is already up at this point; do not strand it silently.
    $half = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
    Write-Host ("launch failed after the mock started: {0}" -f $_.Exception.Message) -ForegroundColor Red
    Write-Host ("the mock is running as pid {0}; stop it with .\cleanup.ps1 (or Stop-Process -Id {0} -Force)" -f $half.mockPid) -ForegroundColor Yellow
    Write-Host 'the `code` CLI must be on PATH, or pass -CodeCli <path to code.cmd or Code.exe>.'
    exit 1
}

# launch.ps1 records the mock pid in state.json; print the three things the operator needs.
$after = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
Write-Host ''
Write-Host '== started ==' -ForegroundColor Green
Write-Host ("  mock pid      : {0}   (stop it with .\cleanup.ps1, or Ctrl+C in its window)" -f $after.mockPid)
Write-Host ("  mock log/JSONL: {0}" -f $state.mockLog)
Write-Host ("  CODEX_HOME    : {0}" -f $state.homeDir)
Write-Host ("  teardown      : close the Code window, then .\cleanup.ps1   (-DryRun shows what it would remove)")
Write-Host ("  record: which commit you tested -> git -C {0} rev-parse --short HEAD" -f $state.repoRoot)

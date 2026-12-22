<#
.SYNOPSIS
  Prove which backend served the panel: the fork binary ran, it used the disposable
  CODEX_HOME, and its inference requests landed on the loopback mock.

.DESCRIPTION
  Reads state.json written by stage_package.ps1. Each check prints PASS/FAIL/INFO.
  Exit code 0 only when every PASS/FAIL check passed.

  Checks:
   1. a running codex.exe whose image path is the staged fork binary and whose
      command line is the extension's app-server invocation
   2. that binary reports version 0.0.0 (the source-build sentinel used by
      codex-rs/windows-sandbox-rs/src/helper_materialization.rs:24 and
      codex-rs/Cargo.toml:184)
   3. the mock JSONL: request count, marker matches (only a config.toml from the
      disposable CODEX_HOME can carry the marker), models, scripted tool calls,
      peak concurrent streams
   4. session rollouts written into the disposable CODEX_HOME and NOT into the live one
   5. the extension host's own log line for the spawn
   6. the fork process' established TCP peers are loopback only
#>
[CmdletBinding()]
param(
    [switch]$Probe,          # send our own request to the mock before checking
    [switch]$SkipVersionCheck,  # do not execute the staged binary at all
    [switch]$RequirePanel,   # treat "no fork process / no mock traffic yet" as FAIL
    [string]$MockLog
)
$ErrorActionPreference = 'Stop'
$results = New-Object System.Collections.ArrayList
function Check([string]$name, [bool]$ok, [string]$detail) {
    if ($ok) { $null = $results.Add(@{ level = 'PASS'; name = $name; detail = $detail }) }
    else { $null = $results.Add(@{ level = 'FAIL'; name = $name; detail = $detail }) }
}
function Info([string]$name, [string]$detail) { $null = $results.Add(@{ level = 'INFO'; name = $name; detail = $detail }) }

$statePath = Join-Path $PSScriptRoot 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) { Write-Host 'Run .\stage_package.ps1 first.' -ForegroundColor Red; exit 1 }
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
$stagedExe = $state.stagedExe
$marker = $state.marker
$created = [DateTime]::Parse($state.createdAtUtc).ToUniversalTime()
$epochUtc = [DateTime]::Parse('1970-01-01T00:00:00Z', [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::AdjustToUniversal)
$runCutoffTs = ($created - $epochUtc).TotalSeconds
if (-not $MockLog) { $MockLog = $state.mockLog }
# Provenance of the run, straight from state.json (stage_package.ps1 writes it).
$stagedItem = if (Test-Path -LiteralPath $state.stagedExe -PathType Leaf) { Get-Item -LiteralPath $state.stagedExe } else { $null }
Info 'package provenance' ("mode {0} | git HEAD {1} | last codex-rs commit {2} | binary mtime {3} ({4:N0} bytes)`n      staged exe: {5}" -f `
    $(if ($state.mode) { $state.mode } else { 'unrecorded - re-stage' }), `
    $(if ($state.headSha) { $state.headSha } else { 'unrecorded' }), `
    $(if ($state.lastSourceCommitUtc) { $state.lastSourceCommitUtc } else { 'unrecorded' }), `
    $(if ($stagedItem) { $stagedItem.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss') } else { 'missing' }), `
    $(if ($stagedItem) { $stagedItem.Length } else { 0 }), $state.stagedExe)

# ---------------------------------------------------------------- 1. process
$procs = @(Get-CimInstance Win32_Process -Filter "Name='codex.exe'" -ErrorAction SilentlyContinue)
$forkPids = @()
foreach ($p in $procs) {
    $samePath = $false
    if ($p.ExecutablePath) { $samePath = ($p.ExecutablePath -ieq $stagedExe) }
    $isAppServer = ($p.CommandLine -match 'app-server' -and $p.CommandLine -match '--analytics-default-enabled')
    $parent = (Get-CimInstance Win32_Process -Filter "ProcessId=$($p.ParentProcessId)" -ErrorAction SilentlyContinue)
    $kind = 'other install'
    if ($samePath) { $kind = 'STAGED FORK' }
    Info 'codex.exe process' ("[{0}] pid {1} parent {2} ({3}) app_server={4}`n        image: {5}" -f `
        $kind, $p.ProcessId, $p.ParentProcessId, $parent.Name, $isAppServer, $p.ExecutablePath)
    if ($samePath) { Info '  its command line' $p.CommandLine }
    if ($samePath) { $forkPids += $p.ProcessId }
    if ($samePath -and $isAppServer) { Check 'extension launched the staged exe' $true ("pid {0} run as app-server with the extension's flags" -f $p.ProcessId) }
}
if ($forkPids.Count -eq 0) {
    $msg = "no running codex.exe image matches $stagedExe (the extension host restarts it on window reload; open the panel and send a message)"
    if ($RequirePanel) { Check 'extension launched the staged exe' $false $msg } else { Info 'extension launched the staged exe' $msg }
}
Info 'spawn args expected' '-c features.code_mode_host=true -c features.windows_sandbox_service=true app-server --analytics-default-enabled (read from out/extension.js of the installed extension)'

# ---------------------------------------------------------------- 2. version
if ($SkipVersionCheck) {
    Info 'staged binary reports version 0.0.0' 'skipped (-SkipVersionCheck); run without it to execute the binary'
} elseif (Test-Path -LiteralPath $stagedExe -PathType Leaf) {
    # Run detached with a bounded wait so a half-linked binary from an in-flight
    # cargo build cannot wedge this script.
    $outFile = Join-Path $env:TEMP ('serial-version-' + [guid]::NewGuid().ToString('N') + '.txt')
    try {
        $versionProc = Start-Process -FilePath $stagedExe -ArgumentList '--version' -NoNewWindow `
            -RedirectStandardOutput $outFile -PassThru
        $exited = Wait-Process -Id $versionProc.Id -Timeout 30 -ErrorAction SilentlyContinue
        if (-not (Get-Process -Id $versionProc.Id -ErrorAction SilentlyContinue)) { $exited = $true }
        else { Stop-Process -Id $versionProc.Id -Force -ErrorAction SilentlyContinue }
        $versionOutput = ''
        if (Test-Path -LiteralPath $outFile) { $versionOutput = (Get-Content -LiteralPath $outFile -Raw).Trim() }
        if (-not $exited) { $versionOutput = "$versionOutput (timed out after 30s)" }
    } catch {
        $versionOutput = "error: $($_.Exception.Message)"
    } finally {
        Remove-Item -LiteralPath $outFile -Force -ErrorAction SilentlyContinue
    }
    $ok = $versionOutput -match '0\.0\.0'
    Check 'staged binary reports version 0.0.0' $ok ("'{0}'  (file version: {1})" -f $versionOutput, (Get-Item -LiteralPath $stagedExe).VersionInfo.FileVersion)
} else {
    Check 'staged binary reports version 0.0.0' $false "missing: $stagedExe"
}

# ------------------------------------------------------- probe (optional)
if ($Probe) {
    $bodyPath = Join-Path $PSScriptRoot 'logs\probe-body.json'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $bodyPath) | Out-Null
    [System.IO.File]::WriteAllText($bodyPath, '{"model":"gpt-serial-probe","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"probe from verify_backend.ps1"}]}],"stream":true}')
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        $out = & curl.exe -sS -N -X POST ("http://127.0.0.1:{0}/v1/responses" -f $state.mockPort) `
            -H 'content-type: application/json' -H ("x-serial-dev-marker: {0}" -f $marker) `
            -H 'x-serial-dev-probe: 1' `
            --data-binary ("@{0}" -f $bodyPath) 2>&1 | Out-String
    } else {
        $out = (Invoke-WebRequest -UseBasicParsing -Method Post -TimeoutSec 20 `
            -Uri ("http://127.0.0.1:{0}/v1/responses" -f $state.mockPort) `
            -Headers @{ 'content-type' = 'application/json'; 'x-serial-dev-marker' = $marker; 'x-serial-dev-probe' = '1' } `
            -InFile $bodyPath).Content
    }
    Info 'probe' ("curl/Invoke-WebRequest stream: " + ($out -split "`n" | Select-Object -First 2 | Out-String).Trim())
}

# ---------------------------------------------------------------- 3. mock log
if (Test-Path -LiteralPath $MockLog -PathType Leaf) {
    $events = @()
    foreach ($line in (Get-Content -LiteralPath $MockLog -Encoding UTF8)) {
        if ($line.Trim().Length -eq 0) { continue }
        try { $events += ($line | ConvertFrom-Json) } catch { Info 'mock log' ("unparsable line skipped: " + $line.Substring(0, [Math]::Min(80, $line.Length))) }
    }
    # Bound the sweep at the run cutoff (staging time, UTC): the log is truncated
    # per mock run now, but an old appended or surviving file still cannot leak rows
    # from a previous run into this run's count. Only POST .../responses rows are
    # generations; GET /health, /shutdown and rejected POSTs are logged but excluded.
    $runEvents = @($events | Where-Object { $_.phase -and $null -ne $_.ts -and [double]$_.ts -ge $runCutoffTs })
    $requests = @($runEvents | Where-Object { $_.phase -eq 'request' -and $_.method -eq 'POST' -and ([string]$_.path) -match '/responses/?$' })
    $probeRequests = @($requests | Where-Object { ([string]$_.headers.'x-serial-dev-probe') -eq '1' })
    $panelRequests = @($requests | Where-Object { ([string]$_.headers.'x-serial-dev-probe') -ne '1' })
    $claimRequests = @(if ($RequirePanel) { $panelRequests } else { $requests })
    $claimIds = @{}
    foreach ($r in $claimRequests) { $claimIds[[int]$r.id] = $true }
    $withMarker = @($claimRequests | Where-Object { $_.headers.'x-serial-dev-marker' -eq $marker })
    $trafficNote = if ($RequirePanel) { " panel /v1/responses requests ($($probeRequests.Count) probe request(s) excluded - a probe cannot self-satisfy this check)" } else { " POST /v1/responses requests" }
    Check 'requests reached the mock' ($claimRequests.Count -gt 0) ("{0}{1} in {2} (rows with ts >= staging time {3:u})" -f $claimRequests.Count, $trafficNote, $MockLog, $created)
    if ($RequirePanel) {
        Check "requests carry the disposable-home marker $marker" ($withMarker.Count -gt 0) `
            ("{0}/{1} panel requests carry the marker that only the disposable CODEX_HOME config.toml sets" -f $withMarker.Count, $claimRequests.Count)
    } else {
        Info "requests carry marker" ("{0}/{1} (a marker hit proves the app-server loaded $((Join-Path $state.homeDir 'config.toml')))" -f $withMarker.Count, $claimRequests.Count)
    }
    foreach ($r in $claimRequests) {
        Info 'request' ("#{0} {1} model={2} input_items={3} prior_calls={4}" -f $r.id, $r.t, $r.model, $r.input_item_count, $(if ($r.prior_function_calls) { $r.prior_function_calls -join ',' } else { '-' }))
        if ($r.tool_names) {
            $ma = @($r.tool_names | Where-Object { $_ -match 'multi_agent_v1|collaboration' })
            Info '  tools' ("multi-agent surface: {0}" -f $(if ($ma.Count) { $ma -join ' ' } else { 'none advertised -> script the mock with --tool-name exec_command instead' }))
        }
    }
    if ($RequirePanel -and $probeRequests.Count -gt 0) {
        Info 'probe requests excluded' ("{0} /responses request(s) carried x-serial-dev-probe (model {1}) and are not part of the panel claim" -f $probeRequests.Count, $probeRequests[0].model)
    }
    $toolStreams = @($runEvents | Where-Object { $_.phase -eq 'stream_end' -and $_.scenario -eq 'tools' -and $claimIds.ContainsKey([int]$_.id) })
    if ($toolStreams.Count -gt 0) {
        Info 'scripted tool batch' ("{0} stream(s) served N parallel calls: {1} events each" -f $toolStreams.Count, ($toolStreams[0].events_sent))
    }
    # peak concurrency: sweep request-start / stream-end intervals for this run only
    $endById = @{}
    foreach ($e in $runEvents) { if ($e.phase -eq 'stream_end' -and $null -ne $e.ts) { $endById[[int]$e.id] = [double]$e.ts } }
    $lastObservedTs = $runCutoffTs
    foreach ($e in $runEvents) { if ($null -ne $e.ts -and [double]$e.ts -gt $lastObservedTs) { $lastObservedTs = [double]$e.ts } }
    $points = @()
    $unclosed = 0
    foreach ($r in $claimRequests) {
        $points += ,@([double]$r.ts, 1)
        if ($endById.ContainsKey([int]$r.id)) { $points += ,@($endById[[int]$r.id], -1) }
        else {
            $unclosed++
            $points += ,@($lastObservedTs, -1)   # open-ended: counted to the last observed ts, not forever
        }
    }
    $current = 0; $peak = 0
    foreach ($point in ($points | Sort-Object { $_[0] }, { $_[1] })) {
        $current += $point[1]
        if ($current -gt $peak) { $peak = $current }
    }
    $selfReportedPeak = 0
    foreach ($e in $runEvents) { if ($null -ne $e.peak_concurrent_requests -and [int]$e.peak_concurrent_requests -gt $selfReportedPeak) { $selfReportedPeak = [int]$e.peak_concurrent_requests } }
    $sweepScope = if ($RequirePanel) { 'panel /v1/responses requests only (probe rows excluded)' } else { 'all /v1/responses requests in this run (the probe included when -Probe runs)' }
    $peakDetail = ("peak {0} over {1}; {2} request(s) had no stream_end and were counted to the last observed ts {3}; mock self-reported peak {4}; sweep bounded to rows with ts >= staging time {5:u}. One /responses request = one generation (request_max_retries=0 / stream_max_retries=0 in config.toml)" -f $peak, $sweepScope, $unclosed, $lastObservedTs, $selfReportedPeak, $created)
    if ($RequirePanel) {
        Check 'peak concurrent inference streams <= 1' ($peak -le 1 -and $claimRequests.Count -gt 0) `
            ($peakDetail + ". Threshold enforced: <= 1, because the one-window-per-endpoint gate admits at most one generation at a time across the endpoint; peak > 1 is a FAIL row.")
    } else {
        Info 'peak concurrent inference streams' ($peakDetail + ". No verdict in this mode: with -Probe the script's single sequential curl makes peak 1 by construction, which is not a claim about Codex scheduling; the <= 1 threshold is enforced only under -RequirePanel.")
    }
    if ($state.mockLog) { Info 'mock log path' $MockLog }
} else {
    $msg = "no mock log at $MockLog - start it with .\launch.ps1 (or python mock_responses_server.py --port $($state.mockPort) --log `"$MockLog`")"
    if ($RequirePanel) { Check 'requests reached the mock' $false $msg } else { Info 'mock log' $msg }
}

# ---------------------------------------------------------------- 4. CODEX_HOME
function NewestRollout([string]$root) {
    if (-not (Test-Path -LiteralPath $root -PathType Container)) { return $null }
    Get-ChildItem -Path $root -Recurse -File -Filter 'rollout-*.jsonl' -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
}
$disposableSessions = Join-Path $state.homeDir 'sessions'
$liveSessions = Join-Path $env:USERPROFILE '.codex\sessions'
$newest = NewestRollout $disposableSessions
if ($newest) {
    Check 'disposable CODEX_HOME received a session rollout' ($newest.LastWriteTimeUtc -ge $created) `
        ("{0} written {1:u} (staging ran {2:u})" -f $newest.FullName, $newest.LastWriteTimeUtc, $created)
} else {
    $msg = "no rollout-*.jsonl under $disposableSessions (sessions are created when the first turn starts)"
    if ($RequirePanel) { Check 'disposable CODEX_HOME received a session rollout' $false $msg } else { Info 'disposable CODEX_HOME' $msg }
}
$liveNewest = NewestRollout $liveSessions
if ($liveNewest) {
    Check 'live CODEX_HOME saw no new session' ($liveNewest.LastWriteTimeUtc -lt $created) `
        ("live newest rollout is {0:u}: {1}" -f $liveNewest.LastWriteTimeUtc, $liveNewest.Name)
} else {
    Info 'live CODEX_HOME' "no rollouts under $liveSessions to compare against"
}
$sandboxBin = Join-Path $state.homeDir '.sandbox-bin'
if (Test-Path -LiteralPath $sandboxBin -PathType Container) {
    Info 'materialized sandbox helpers' ((Get-ChildItem -Path $sandboxBin -File | ForEach-Object { $_.Name }) -join ', ')
} else {
    Info 'materialized sandbox helpers' "$sandboxBin does not exist yet (created the first time a sandboxed command runs)"
}

# ------------------------------------------------------------- 5. ext host log
$logRoot = Join-Path $state.userDataDir 'logs'
$extLogs = @()
if (Test-Path -LiteralPath $logRoot -PathType Container) {
    $extLogs = @(Get-ChildItem -Path $logRoot -Recurse -File -Filter 'Codex.log' -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match 'openai\.chatgpt' })
}
if ($extLogs.Count -gt 0) {
    $newestLog = $extLogs | Sort-Object LastWriteTime -Descending | Select-Object -First 1
    $lines = @(Select-String -Path $newestLog.FullName -Pattern 'Spawning codex app-server|codex home|CODEX_HOME' -ErrorAction SilentlyContinue | Select-Object -Last 5)
    Check 'extension host logged the spawn' ($lines.Count -gt 0) ("{0}: {1}" -f $newestLog.FullName, (($lines | ForEach-Object { $_.Line }) -join ' | '))
    # A rejected config is not fatal: app-server logs this and continues on native
    # defaults (app-server/src/lib.rs:587-606), which would silently void the run.
    # `[features].multi_agent` deprecation noise is deliberately NOT matched here.
    $badCfg = @(Select-String -Path $newestLog.FullName -ErrorAction SilentlyContinue -Pattern `
        'Invalid configuration; using defaults|expected struct AgentRoleToml|must be 1 when agents\.subagent_execution_mode|must be at least 2 when|cannot be enabled with agents\.subagent_execution_mode')
    Check 'no config rejection in the extension host log' ($badCfg.Count -eq 0) `
        $(if ($badCfg.Count -eq 0) { "clean in {0}; the only expected ERROR line is the [features].multi_agent deprecation notice" -f $newestLog.Name } else { (($badCfg | ForEach-Object { $_.Line }) | Select-Object -First 3) -join ' | ' })
} else {
    Info 'extension host log' "no Codex.log under $logRoot (launch.ps1 sets --user-data-dir to that directory)"
}

# ------------------------------------------------------------- 6. loopback only
foreach ($pid2 in $forkPids) {
    try {
        $conns = @(Get-NetTCPConnection -OwningProcess $pid2 -State Established -ErrorAction Stop)
        if ($conns.Count -eq 0) {
            # An empty set proves nothing: it vacuous-passes the loopback-only claim.
            Check 'fork process talks to loopback only' $false ("pid {0}: no ESTABLISHED TCP sockets at this instant - an empty set is not evidence of loopback-only (re-run while a generation is in flight, or check by hand)" -f $pid2)
        } else {
            $remote = @($conns | ForEach-Object { "{0}:{1}" -f $_.RemoteAddress, $_.RemotePort })
            $nonLoopback = @($conns | Where-Object { $_.RemoteAddress -notmatch '^(127\.|::1$)' })
            Check 'fork process talks to loopback only' ($nonLoopback.Count -eq 0) ("{0}" -f $(if ($remote.Count) { $remote -join ', ' } else { 'no established sockets at this instant' }))
        }
    } catch {
        Check 'fork process talks to loopback only' $false ("Get-NetTCPConnection failed for pid {0}: {1}" -f $pid2, $_.Exception.Message)
    }
}

# ------------------------------------------------------------------ summary
Write-Host ''
Write-Host '==== G2 verification ====' -ForegroundColor Cyan
$failed = 0
foreach ($r in $results) {
    $color = 'DarkGray'
    if ($r.level -eq 'PASS') { $color = 'Green' } elseif ($r.level -eq 'FAIL') { $color = 'Red' }
    Write-Host ("[{0}] {1}`n      {2}" -f $r.level, $r.name, $r.detail) -ForegroundColor $color
    if ($r.level -eq 'FAIL') { $failed++ }
}
$exitCode = 0
if ($failed -eq 0) { Write-Host 'no FAIL rows' -ForegroundColor Green } else { $exitCode = 1 }
exit $exitCode

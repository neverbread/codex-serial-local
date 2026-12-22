<#
.SYNOPSIS
  Start the loopback mock, export CODEX_HOME, and open a disposable VS Code window
  that loads the staged fork binary.

.DESCRIPTION
  The extension resolves CODEX_HOME from the extension host's environment
  (`process.env.CODEX_HOME ?? os.homedir()/.codex`, and the Rust side honours the
  same variable at codex-rs/utils/home-dir/src/lib.rs:14-22). There is no VS Code
  setting for it, so it has to be set for the process that starts Code - which is
  why starting Code through this script (or from the same shell) is required.
#>
[CmdletBinding()]
param(
    [switch]$SkipMock,
    [string]$MockMode,
    [int]$ToolCalls,
    [string]$MultiAgent,
    # Which /v1/responses request emits the scripted spawn batch. 1 = the first one,
    # which is the parent turn only if the spawn prompt is your FIRST panel message.
    [int]$ToolsOnRequest = 1,
    # How long the mock holds each stream open; keeps generation overlap measurable.
    [double]$HoldSeconds = 2,
    [string]$CodeCli = 'code'
)
$ErrorActionPreference = 'Stop'

$statePath = Join-Path $PSScriptRoot 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) {
    Write-Host 'Run .\stage_package.ps1 first - it writes state.json.' -ForegroundColor Red
    exit 1
}
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
if (-not (Test-Path -LiteralPath $state.stagedExe -PathType Leaf)) {
    Write-Host "staged exe missing: $($state.stagedExe) - re-run .\stage_package.ps1" -ForegroundColor Red
    exit 1
}
if (-not (Test-Path -LiteralPath (Join-Path $state.userDataDir 'settings.json') -PathType Leaf)) {
    Write-Host 'chatgpt.cliExecutable not set yet - run .\set_cli_setting.ps1 first.' -ForegroundColor Red
    exit 1
}

# 1. mock server in its own console window so you can watch it and Ctrl+C it.
if (-not $SkipMock) {
    $mode = if ($MockMode) { $MockMode } else { 'auto' }
    $calls = if ($ToolCalls) { $ToolCalls } else { 3 }
    $agents = if ($MultiAgent) { $MultiAgent } else { 'v1' }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $state.mockLog) | Out-Null
    $mockArgs = '-u "{0}" --port {1} --log "{2}" --mode {3} --tools-on-request {4} --tool-calls {5} --multi-agent {6} --hold-seconds {7}' -f `
        (Join-Path $PSScriptRoot 'mock_responses_server.py'), $state.mockPort, $state.mockLog, $mode, $ToolsOnRequest, $calls, $agents, $HoldSeconds
    $python = (Get-Command python -ErrorAction SilentlyContinue)
    if (-not $python) { $python = Get-Command py -ErrorAction SilentlyContinue }
    if (-not $python) { Write-Host 'python not on PATH - start mock_responses_server.py yourself, then re-run with -SkipMock.' -ForegroundColor Red; exit 1 }
    $mock = Start-Process -FilePath $python.Source -ArgumentList $mockArgs -PassThru
    Write-Host ("mock started pid={0} on http://127.0.0.1:{1}/v1 (log: {2})" -f $mock.Id, $state.mockPort, $state.mockLog)
    # Poll /health to a bounded deadline and require the mock's OWN pid back: a stale
    # mock already holding the port (or one that failed to bind) must be a hard FAIL,
    # not a warning after a fixed sleep.
    $readyDeadline = (Get-Date).AddSeconds(15)
    $ready = $false
    $healthLine = ''
    $lastHealthErr = ''
    $mockScriptPath = Join-Path $PSScriptRoot 'mock_responses_server.py'
    while (-not $ready -and (Get-Date) -lt $readyDeadline) {
        if ($mock.HasExited) { break }
        try {
            $resp = Invoke-WebRequest -UseBasicParsing -TimeoutSec 2 ("http://127.0.0.1:{0}/health" -f $state.mockPort)
            $h = $resp.Content | ConvertFrom-Json
            $healthLine = ("pid={0} ok={1} requests={2} active={3} peak={4}" -f $h.pid, $h.ok, $h.requests, $h.active, $h.peak)
            $ownPid = $false
            if ($h.ok -eq $true -and $null -ne $h.pid) {
                $reportedPid = [int]$h.pid
                if ($reportedPid -eq $mock.Id) { $ownPid = $true }
                else {
                    # `py` launcher spawns a python child: accept only a direct child of
                    # THIS launch's pid running our script, never an unrelated stale server.
                    $hp = Get-CimInstance Win32_Process -Filter "ProcessId=$reportedPid" -ErrorAction SilentlyContinue
                    if ($hp -and ([int]$hp.ParentProcessId -eq $mock.Id) -and $hp.CommandLine -and
                        $hp.CommandLine.ToLowerInvariant().Contains($mockScriptPath.ToLowerInvariant())) { $ownPid = $true }
                }
            }
            if ($ownPid) { $ready = $true; break }
            $lastHealthErr = ("/health answered by pid {0} (ok={1}), not our mock pid {2}" -f $h.pid, $h.ok, $mock.Id)
        } catch {
            $lastHealthErr = $_.Exception.Message
        }
        Start-Sleep -Milliseconds 200
    }
    if (-not $ready) {
        $why = if ($mock.HasExited) { "mock process pid $($mock.Id) exited (port $($state.mockPort) may be held by another server)" } elseif ($lastHealthErr) { $lastHealthErr } else { "no answer within 15 s" }
        Write-Host ("mock readiness FAILED: {0}; last health: {1}" -f $why, $(if ($healthLine) { $healthLine } else { $lastHealthErr })) -ForegroundColor Red
        if (-not $mock.HasExited) { Stop-Process -Id $mock.Id -Force -ErrorAction SilentlyContinue }
        exit 1
    }
    Write-Host ("mock ready: {0}" -f $healthLine)
    # The window belongs to the engineer; cleanup.ps1 only stops what it can match
    # to this script path.
    $state | Add-Member -Force -NotePropertyName 'mockPid' -NotePropertyValue $mock.Id
    [System.IO.File]::WriteAllText($statePath, (($state | ConvertTo-Json -Depth 6) + "`n"), (New-Object System.Text.UTF8Encoding($false)))
}

# No --extensions-dir: the disposable instance keeps using the installed extension
# under %USERPROFILE%\.vscode\extensions (read from, never written to).
#
# 2. CODEX_HOME for this session, then Code inherits it.
$env:CODEX_HOME = $state.homeDir
Write-Host ("CODEX_HOME={0}" -f $env:CODEX_HOME) -ForegroundColor Green

# Resolve the CLI: `code` is a .cmd shim on PATH; Start-Process needs the real path.
$codePath = $CodeCli
if ($CodeCli -eq 'code') {
    $cmd = Get-Command 'code.cmd' -ErrorAction SilentlyContinue
    if (-not $cmd) { $cmd = Get-Command 'code' -ErrorAction SilentlyContinue }
    if (-not $cmd) {
        Write-Host 'The `code` CLI is not on PATH. Pass -CodeCli <path to code.cmd or Code.exe>.' -ForegroundColor Red
        exit 1
    }
    $codePath = $cmd.Source
}
$codeArgs = @('--user-data-dir', ('"{0}"' -f $state.userDataDir), '--new-window', ('"{0}"' -f $state.workspaceDir))
Write-Host ("{0} {1}" -f $codePath, ($codeArgs -join ' '))
Start-Process -FilePath $codePath -ArgumentList $codeArgs | Out-Null

Write-Host ""
Write-Host "In the window that opens: pick the Codex sidebar, make sure the folder is" -ForegroundColor Cyan
Write-Host ("  {0}" -f $state.workspaceDir)
Write-Host "then send one message. Then run .\verify_backend.ps1 in THIS shell."

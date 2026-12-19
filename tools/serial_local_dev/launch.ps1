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
    # The window belongs to the engineer; cleanup.ps1 only stops what it can match
    # to this script path.
    Start-Sleep -Milliseconds 500
    try {
        $health = Invoke-WebRequest -UseBasicParsing -TimeoutSec 5 ("http://127.0.0.1:{0}/health" -f $state.mockPort)
        Write-Host ("mock health: {0}" -f $health.Content)
    } catch {
        Write-Host "mock did not answer /health - check its window." -ForegroundColor Yellow
    }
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

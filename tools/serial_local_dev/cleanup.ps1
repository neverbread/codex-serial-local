<#
.SYNOPSIS
  Undo the spike: restore chatgpt.cliExecutable, stop only the processes this spike
  started, and delete the disposable home / staged package / scratch workspace.

.DESCRIPTION
  Only the setting is reverted by default with -KeepArtifacts; without it, the
  disposable directories are deleted too. Every delete target must resolve inside
  this tool directory (or be the file set_cli_setting.ps1 recorded), otherwise the
  script refuses - so an accidental -HomeDir from outside never gets removed.

  Process cleanup is deliberately narrow: it stops (a) a python process whose
  command line mentions mock_responses_server.py AND this tool directory, and
  (b) a codex.exe whose image path is exactly the staged fork binary. Nothing else
  is touched, and %USERPROFILE%\.codex is never written to or deleted.
#>
[CmdletBinding()]
param(
    [switch]$KeepArtifacts,
    [switch]$KeepForkProcess,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'

$statePath = Join-Path $PSScriptRoot 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) {
    Write-Host 'No state.json - nothing this spike recorded. Nothing to do.' -ForegroundColor Yellow
    exit 0
}
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
$toolRoot = (Resolve-Path $PSScriptRoot).Path
function Write-Utf8NoBom([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}
function Remove-InsideToolRoot([string]$Path, [string]$Label) {
    if (-not $Path) { return }
    if (-not (Test-Path -LiteralPath $Path)) { Write-Host ("  - {0}: already gone" -f $Label); return }
    $resolved = (Resolve-Path -LiteralPath $Path).Path.TrimEnd('\')
    if (-not $resolved.StartsWith($toolRoot + '\', [System.StringComparison]::OrdinalIgnoreCase) -and
        $resolved -ne $toolRoot) {
        Write-Host ("  ! {0}: REFUSING to delete outside {1}: {2}" -f $Label, $toolRoot, $resolved) -ForegroundColor Red
        return
    }
    if ($DryRun) { Write-Host ("  - {0}: would delete {1}" -f $Label, $resolved); return }
    Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction SilentlyContinue
    Write-Host ("  - {0}: deleted {1}" -f $Label, $resolved)
}

Write-Host '== G2 cleanup ==' -ForegroundColor Cyan

# 1. stop the mock this spike started.
$targets = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -match '^(python|python3|py)(\.exe)?$' -and $_.CommandLine -match 'mock_responses_server\.py' -and $_.CommandLine.Contains($toolRoot) })
foreach ($p in $targets) {
    if ($DryRun) { Write-Host ("  - mock pid {0}: would stop" -f $p.ProcessId); continue }
    Write-Host ("  - stopping mock pid {0}" -f $p.ProcessId)
    Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
}
if ($targets.Count -eq 0) { Write-Host '  - no mock process started from this directory' }

# 2. stop the fork app-server the extension spawned from the staged binary.
if (-not $KeepForkProcess) {
    $forks = @(Get-CimInstance Win32_Process -Filter "Name='codex.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -ieq $state.stagedExe })
    foreach ($p in $forks) {
        if ($DryRun) { Write-Host ("  - fork app-server pid {0}: would stop" -f $p.ProcessId); continue }
        Write-Host ("  - stopping fork app-server pid {0} ({1})" -f $p.ProcessId, $p.ExecutablePath)
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
    if ($forks.Count -eq 0) { Write-Host '  - no codex.exe running from the staged path' }
}

# 3. restore the setting.
if ($DryRun -and $state.settingsFile) {
    $action = 'remove'
    if ($state.cliExecutableHadKey) { $action = 'restore' }
    Write-Host ("  - settings: would {0} chatgpt.cliExecutable in {1}" -f $action, $state.settingsFile)
} elseif ($state.settingsFile -and (Test-Path -LiteralPath $state.settingsFile -PathType Leaf)) {
    $settingsFile = $state.settingsFile
    try {
        $obj = (Get-Content -LiteralPath $settingsFile -Raw) | ConvertFrom-Json
        if ($state.cliExecutableHadKey) {
            $obj | Add-Member -Force -NotePropertyName 'chatgpt.cliExecutable' -NotePropertyValue $state.cliExecutablePrevious
            Write-Host ("  - restored chatgpt.cliExecutable = {0} in {1}" -f $state.cliExecutablePrevious, $settingsFile)
        } elseif (@($obj.PSObject.Properties | Where-Object { $_.Name -eq 'chatgpt.cliExecutable' }).Count -gt 0) {
            $obj.PSObject.Properties.Remove('chatgpt.cliExecutable')
            Write-Host ("  - removed chatgpt.cliExecutable from {0} (it was unset before)" -f $settingsFile)
        } else {
            Write-Host ("  - chatgpt.cliExecutable already absent in {0}" -f $settingsFile)
        }
        Write-Utf8NoBom $settingsFile (($obj | ConvertTo-Json -Depth 20) + "`n")
    } catch {
        Write-Host ("  ! could not edit {0}: {1}" -f $settingsFile, $_.Exception.Message) -ForegroundColor Red
        if ($state.settingsBackup -and (Test-Path -LiteralPath $state.settingsBackup)) {
            Write-Host ("    untouched backup: {0}" -f $state.settingsBackup)
        }
    }
    if (-not $DryRun -and $state.settingsBackup -and (Test-Path -LiteralPath $state.settingsBackup)) {
        Remove-Item -LiteralPath $state.settingsBackup -Force
        Write-Host ("  - removed backup {0}" -f $state.settingsBackup)
    }
    if ($state.liveSettingsTouched) {
        Write-Host '  NOTE: a LIVE settings file was edited and has now been restored.' -ForegroundColor Yellow
    }
} else {
    Write-Host '  - no recorded settings file'
}

# 4. disposable artifacts.
if ($KeepArtifacts) {
    Write-Host '  - keeping staged package, CODEX_HOME, workspace and vscode-user (-KeepArtifacts)'
} else {
    Remove-InsideToolRoot $state.stagedExe 'staged exe'          # removes only the file; dir cleanup below
    Remove-InsideToolRoot $state.packageRoot 'staged package'
    if ($state.homeDirCreated) { Remove-InsideToolRoot $state.homeDir 'disposable CODEX_HOME' }
    else { Write-Host ("  ! {0} existed before staging; left in place - inspect then delete by hand" -f $state.homeDir) -ForegroundColor Yellow }
    Remove-InsideToolRoot $state.workspaceDir 'scratch workspace'
    Remove-InsideToolRoot $state.userDataDir 'disposable VS Code user data'
    Remove-InsideToolRoot (Join-Path $PSScriptRoot 'logs') 'mock logs'
}

if (-not $DryRun -and -not $KeepArtifacts) {
    Remove-Item -LiteralPath $statePath -Force -ErrorAction SilentlyContinue
    Write-Host "  - removed state.json"
}
Write-Host 'done. Live install untouched: nothing under %USERPROFILE%\.vscode\extensions or %USERPROFILE%\.codex was modified.'

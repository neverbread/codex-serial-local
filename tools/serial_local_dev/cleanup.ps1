<#
.SYNOPSIS
  Undo the spike: restore chatgpt.cliExecutable, stop only the processes this spike
  started, and delete the disposable home / staged package / scratch workspace.

.DESCRIPTION
  Only the setting is reverted by default with -KeepArtifacts; without it, the
  disposable directories are deleted too. Every delete target must resolve strictly
  inside this tool directory (never the tool root itself) and match the kind recorded
  (file vs directory), otherwise the script refuses - so an accidental -HomeDir from
  outside never gets removed. The settings edit is guarded to the expected file
  (disposable <user-data-dir>\settings.json, or the -LiveSettingsFile recorded at run
  time), restores chatgpt.openOnStartup from the recorded previous value, and keeps
  the backup on disk until the restore succeeds.

  Process cleanup is deliberately narrow: it stops (a) a python process whose
  command line contains this kit's mock_responses_server.py path, and (b) a
  codex.exe whose image path is under the staged package directory (which must itself
  be strictly inside the tool root). Nothing else is touched, and
  %USERPROFILE%\.codex is never written to or deleted.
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
function Remove-InsideToolRoot([string]$Path, [string]$Label, [switch]$Leaf) {
    if (-not $Path) { return }
    if (-not (Test-Path -LiteralPath $Path)) { Write-Host ("  - {0}: already gone" -f $Label); return }
    $resolved = (Resolve-Path -LiteralPath $Path).Path.TrimEnd('\')
    if ($resolved -ieq $toolRoot -or
        -not $resolved.StartsWith($toolRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        Write-Host ("  ! {0}: REFUSING (only generated paths strictly inside {1} may be deleted): {2}" -f $Label, $toolRoot, $resolved) -ForegroundColor Red
        return
    }
    $item = Get-Item -LiteralPath $resolved -ErrorAction Stop
    if ($Leaf -and $item.PSIsContainer) {
        Write-Host ("  ! {0}: REFUSING to delete a directory as a file: {1}" -f $Label, $resolved) -ForegroundColor Red
        return
    }
    if (-not $Leaf -and -not $item.PSIsContainer) {
        Write-Host ("  ! {0}: REFUSING to delete a non-directory as a directory: {1}" -f $Label, $resolved) -ForegroundColor Red
        return
    }
    if ($DryRun) { Write-Host ("  - {0}: would delete {1}" -f $Label, $resolved); return }
    Remove-Item -LiteralPath $resolved -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $resolved) {
        Write-Host ("  ! {0}: delete FAILED, still present: {1}" -f $Label, $resolved) -ForegroundColor Red
    } else {
        Write-Host ("  - {0}: deleted {1}" -f $Label, $resolved)
    }
}

# The staged exe is only trusted (for stopping and deleting) when it resolves
# strictly inside the staged package directory and that package is strictly
# inside the tool root - never a custom-located stock binary.
$packageResolved = $null
$stagedExePath = $null
if ($state.packageRoot -and (Test-Path -LiteralPath $state.packageRoot -PathType Container)) {
    $packageResolved = (Resolve-Path -LiteralPath $state.packageRoot).Path.TrimEnd('\')
    if ($packageResolved -ieq $toolRoot -or
        -not $packageResolved.StartsWith($toolRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        Write-Host ("  ! staged package root: REFUSING to trust {0} (must be strictly inside {1})" -f $state.packageRoot, $toolRoot) -ForegroundColor Red
        $packageResolved = $null
    }
}
if ($packageResolved -and $state.stagedExe) {
    $fullExe = [System.IO.Path]::GetFullPath($state.stagedExe)
    if ($fullExe.StartsWith($packageResolved + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $stagedExePath = $fullExe
    } else {
        Write-Host ("  ! staged exe: REFUSING to trust {0} (not under staged package {1})" -f $state.stagedExe, $packageResolved) -ForegroundColor Red
    }
}

Write-Host '== G2 cleanup ==' -ForegroundColor Cyan

# 1. stop the mock this spike started (exact script path, not just the directory).
$mockScript = Join-Path $toolRoot 'mock_responses_server.py'
$targets = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -match '^(python|python3|py)(\.exe)?$' -and $_.CommandLine -and
        $_.CommandLine.ToLowerInvariant().Contains($mockScript.ToLowerInvariant()) })
foreach ($p in $targets) {
    if ($DryRun) { Write-Host ("  - mock pid {0}: would stop" -f $p.ProcessId); continue }
    Write-Host ("  - stopping mock pid {0}" -f $p.ProcessId)
    Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
}
if ($targets.Count -eq 0) { Write-Host '  - no mock process started from this directory' }

# 2. stop the fork app-server the extension spawned from the staged binary.
if (-not $KeepForkProcess) {
    if (-not $stagedExePath) {
        Write-Host '  ! staged exe path does not resolve inside the staged package under the tool root; not stopping any codex.exe' -ForegroundColor Red
    } else {
        $forks = @(Get-CimInstance Win32_Process -Filter "Name='codex.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.ExecutablePath -and ($_.ExecutablePath -ieq $stagedExePath) })
        foreach ($p in $forks) {
            if ($DryRun) { Write-Host ("  - fork app-server pid {0}: would stop" -f $p.ProcessId); continue }
            Write-Host ("  - stopping fork app-server pid {0} ({1})" -f $p.ProcessId, $p.ExecutablePath)
            Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
        }
        if ($forks.Count -eq 0) { Write-Host '  - no codex.exe running from the staged path' }
    }
}

# 3. restore the setting. The edit is guarded to the expected file: the disposable
# instance's <user-data-dir>\settings.json, or the -LiveSettingsFile recorded when
# liveSettingsTouched is true. Both chatgpt.cliExecutable and chatgpt.openOnStartup
# are restored from the previous values recorded by set_cli_setting.ps1.
$settingsFile = $state.settingsFile
$expectedSettings = $null
if ($settingsFile) {
    if ([bool]$state.liveSettingsTouched) { $expectedSettings = $settingsFile }
    elseif ($state.userDataDir) { $expectedSettings = Join-Path $state.userDataDir 'settings.json' }
}
$resolvedSettings = $null
$settingsPathOk = $false
if ($settingsFile -and $expectedSettings -and
    (Test-Path -LiteralPath $settingsFile -PathType Leaf) -and
    (Test-Path -LiteralPath $expectedSettings -PathType Leaf)) {
    $resolvedSettings = (Resolve-Path -LiteralPath $settingsFile).Path
    $settingsPathOk = $resolvedSettings -ieq (Resolve-Path -LiteralPath $expectedSettings).Path
}
$hasOpenRecord = @($state.PSObject.Properties | Where-Object { $_.Name -eq 'openOnStartupHadKey' }).Count -gt 0
if ($DryRun -and $settingsFile) {
    if (-not $settingsPathOk) {
        Write-Host ("  ! settings: REFUSING an edit to {0}; expected {1}" -f $settingsFile, $expectedSettings) -ForegroundColor Red
    } else {
        $action = if ($state.cliExecutableHadKey) { 'restore' } else { 'remove' }
        $openAction = if (-not $hasOpenRecord) { 'leave (not recorded)' } elseif ($state.openOnStartupHadKey) { 'restore' } else { 'remove' }
        Write-Host ("  - settings: would {0} chatgpt.cliExecutable and {1} chatgpt.openOnStartup in {2}" -f $action, $openAction, $settingsFile)
    }
} elseif ($settingsFile -and (Test-Path -LiteralPath $settingsFile -PathType Leaf)) {
    if (-not $settingsPathOk) {
        Write-Host ("  ! settings: REFUSING to edit {0}; cleanup.ps1 only restores the expected file {1} (disposable settings.json or the -LiveSettingsFile it was given)" -f $settingsFile, $expectedSettings) -ForegroundColor Red
        if ($state.settingsBackup -and (Test-Path -LiteralPath $state.settingsBackup)) {
            Write-Host ("    backup left untouched: {0}" -f $state.settingsBackup) -ForegroundColor Yellow
        }
    } else {
        $restoreOk = $false
        try {
            $obj = (Get-Content -LiteralPath $resolvedSettings -Raw) | ConvertFrom-Json
            if ($state.cliExecutableHadKey) {
                $obj | Add-Member -Force -NotePropertyName 'chatgpt.cliExecutable' -NotePropertyValue $state.cliExecutablePrevious
                Write-Host ("  - restored chatgpt.cliExecutable = {0} in {1}" -f $state.cliExecutablePrevious, $resolvedSettings)
            } elseif (@($obj.PSObject.Properties | Where-Object { $_.Name -eq 'chatgpt.cliExecutable' }).Count -gt 0) {
                $obj.PSObject.Properties.Remove('chatgpt.cliExecutable')
                Write-Host ("  - removed chatgpt.cliExecutable from {0} (it was unset before)" -f $resolvedSettings)
            } else {
                Write-Host ("  - chatgpt.cliExecutable already absent in {0}" -f $resolvedSettings)
            }
            if (-not $hasOpenRecord) {
                Write-Host '  ! state.json predates openOnStartup recording; chatgpt.openOnStartup left as-is - inspect by hand' -ForegroundColor Yellow
            } elseif ($state.openOnStartupHadKey) {
                $obj | Add-Member -Force -NotePropertyName 'chatgpt.openOnStartup' -NotePropertyValue $state.openOnStartupPrevious
                Write-Host ("  - restored chatgpt.openOnStartup = {0} in {1}" -f $state.openOnStartupPrevious, $resolvedSettings)
            } elseif (@($obj.PSObject.Properties | Where-Object { $_.Name -eq 'chatgpt.openOnStartup' }).Count -gt 0) {
                $obj.PSObject.Properties.Remove('chatgpt.openOnStartup')
                Write-Host ("  - removed chatgpt.openOnStartup from {0} (it was unset before)" -f $resolvedSettings)
            } else {
                Write-Host ("  - chatgpt.openOnStartup already absent in {0}" -f $resolvedSettings)
            }
            Write-Utf8NoBom $resolvedSettings (($obj | ConvertTo-Json -Depth 20) + "`n")
            $restoreOk = $true
        } catch {
            Write-Host ("  ! could not edit {0}: {1}" -f $resolvedSettings, $_.Exception.Message) -ForegroundColor Red
        }
        # The backup is only deleted once the restore above succeeded; on failure it
        # stays on disk so the original can be put back by hand.
        if ($restoreOk -and -not $DryRun -and $state.settingsBackup) {
            $expectedBackup = $resolvedSettings + '.serial-bak'
            if ((Test-Path -LiteralPath $state.settingsBackup -PathType Leaf) -and
                ((Resolve-Path -LiteralPath $state.settingsBackup).Path -ieq $expectedBackup)) {
                Remove-Item -LiteralPath $state.settingsBackup -Force
                Write-Host ("  - removed backup {0}" -f $state.settingsBackup)
            } else {
                Write-Host ("  ! backup {0} is not {1}; REFUSING to delete it" -f $state.settingsBackup, $expectedBackup) -ForegroundColor Yellow
            }
        } elseif (-not $restoreOk -and $state.settingsBackup -and (Test-Path -LiteralPath $state.settingsBackup)) {
            Write-Host ("  ! restore did not complete; keeping backup {0} - restore from it by hand" -f $state.settingsBackup) -ForegroundColor Yellow
        }
        if ($state.liveSettingsTouched) {
            Write-Host '  NOTE: a LIVE settings file was edited and has now been restored.' -ForegroundColor Yellow
        }
    }
} else {
    Write-Host '  - no recorded settings file'
}

# 4. disposable artifacts.
if ($KeepArtifacts) {
    Write-Host '  - keeping staged package, CODEX_HOME, workspace and vscode-user (-KeepArtifacts)'
} else {
    if ($stagedExePath) { Remove-InsideToolRoot $stagedExePath 'staged exe' -Leaf }   # file only; dir cleanup below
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

<#
.SYNOPSIS
  Point a disposable VS Code instance at the staged fork binary, with a recorded
  previous value so cleanup.ps1 can restore it.

.DESCRIPTION
  `chatgpt.cliExecutable` is declared scope "application" + restricted by the
  installed extension, so it is only honoured from the instance's user settings
  file - not from a profile or folder settings file. Launching Code with
  `--user-data-dir <dir>` makes <dir>\settings.json that file, which is what this
  spike uses to stay disposable.

  This script never writes to %APPDATA%\Code\User\settings.json unless you pass
  -LiveSettingsFile explicitly. JSONC comments are not preserved by the merge, so
  only point it at files this spike owns.
#>
[CmdletBinding()]
param(
    [string]$UserDataDir,
    [string]$StagedExe,
    [string]$LiveSettingsFile
)
$ErrorActionPreference = 'Stop'

function Write-Utf8NoBom([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

$statePath = Join-Path $PSScriptRoot 'state.json'
if (-not (Test-Path -LiteralPath $statePath)) {
    Write-Host 'Run .\stage_package.ps1 first - it writes state.json.' -ForegroundColor Red
    exit 1
}
$state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json

if ($LiveSettingsFile) {
    $settingsFile = $LiveSettingsFile
    Write-Host 'WARNING: writing an application-scope setting into a live settings file.' -ForegroundColor Yellow
} else {
    if (-not $UserDataDir) { $UserDataDir = $state.userDataDir }
    New-Item -ItemType Directory -Force -Path $UserDataDir | Out-Null
    $settingsFile = Join-Path $UserDataDir 'settings.json'
}
if (-not $StagedExe) { $StagedExe = $state.stagedExe }
if (-not (Test-Path -LiteralPath $StagedExe -PathType Leaf)) {
    Write-Host "staged exe not found: $StagedExe" -ForegroundColor Red
    exit 1
}

# Load, or start an empty object. Comments (JSONC) are rejected rather than
# silently dropped, so a hand-maintained file is never mangled.
$obj = $null
if (Test-Path -LiteralPath $settingsFile -PathType Leaf) {
    $text = Get-Content -LiteralPath $settingsFile -Raw
    if ($text -match '(^|[^:]):\s*//' -or $text.TrimStart().StartsWith('//')) {
        Write-Host "$settingsFile contains comments; this spike's merge would delete them." -ForegroundColor Red
        Write-Host 'Edit that file by hand instead (one key: "chatgpt.cliExecutable").'
        exit 1
    }
    if ($text.Trim().Length -gt 0) {
        try { $obj = $text | ConvertFrom-Json } catch {
            Write-Host "$settingsFile is not valid JSON: $($_.Exception.Message)" -ForegroundColor Red
            exit 1
        }
    }
}
if ($null -eq $obj) { $obj = New-Object PSObject }

$previous = $null
$hadKey = $false
$openPrevious = $null
$openHadKey = $false
foreach ($property in $obj.PSObject.Properties) {
    if ($property.Name -eq 'chatgpt.cliExecutable') {
        $hadKey = $true
        $previous = $property.Value
    }
    if ($property.Name -eq 'chatgpt.openOnStartup') {
        $openHadKey = $true
        $openPrevious = $property.Value
    }
}

# Backup once, then merge.
$backup = "$settingsFile.serial-bak"
if ((Test-Path -LiteralPath $settingsFile -PathType Leaf) -and -not (Test-Path -LiteralPath $backup)) {
    Copy-Item -LiteralPath $settingsFile -Destination $backup
    Write-Host "backup: $backup"
}
$obj | Add-Member -Force -NotePropertyName 'chatgpt.cliExecutable' -NotePropertyValue $StagedExe
$obj | Add-Member -Force -NotePropertyName 'chatgpt.openOnStartup' -NotePropertyValue $true
Write-Utf8NoBom $settingsFile (($obj | ConvertTo-Json -Depth 20) + "`n")
Write-Host "wrote chatgpt.cliExecutable = $StagedExe" -ForegroundColor Green
Write-Host ("into {0}   (previous value: {1})" -f $settingsFile, $(if ($hadKey) { "'$previous'" } else { 'unset' }))

# Record for cleanup.ps1.
$state | Add-Member -Force -NotePropertyName 'settingsFile' -NotePropertyValue $settingsFile
$state | Add-Member -Force -NotePropertyName 'settingsBackup' -NotePropertyValue $backup
$state | Add-Member -Force -NotePropertyName 'cliExecutablePrevious' -NotePropertyValue $previous
$state | Add-Member -Force -NotePropertyName 'cliExecutableHadKey' -NotePropertyValue $hadKey
$state | Add-Member -Force -NotePropertyName 'openOnStartupPrevious' -NotePropertyValue $openPrevious
$state | Add-Member -Force -NotePropertyName 'openOnStartupHadKey' -NotePropertyValue $openHadKey
$state | Add-Member -Force -NotePropertyName 'liveSettingsTouched' -NotePropertyValue ([bool]$LiveSettingsFile)
Write-Utf8NoBom $statePath (($state | ConvertTo-Json -Depth 6) + "`n")
Write-Host 'state.json updated; cleanup.ps1 will restore chatgpt.cliExecutable and chatgpt.openOnStartup.'

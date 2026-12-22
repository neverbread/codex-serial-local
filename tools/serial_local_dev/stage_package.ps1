<#
.SYNOPSIS
  Stage a self-contained package directory around the fork's codex.exe so the VS
  Code extension can load it via chatgpt.cliExecutable.

.DESCRIPTION
  The extension always spawns the override as
      <exe> -c features.code_mode_host=true -c features.windows_sandbox_service=true `
            app-server --analytics-default-enabled
  and the fork refuses to search PATH for sandbox helpers when the packaged
  helpers are missing (codex-rs/windows-sandbox-rs/src/helper_materialization.rs:40-51
  "Missing packaged helpers must fail rather than search PATH or create a copy",
  and sibling_source_path() at :157-167 which only looks next to the executable
  and under codex-resources). A bare target\debug\codex.exe therefore needs a
  package layout next to it.

  Two layouts are supported; both are recognized by
  codex-rs/install-context/src/lib.rs:224-274:
    canonical (default) - <root>\bin\codex.exe + <root>\codex-package.json with
        "entrypoint": "bin/codex.exe". This is what scripts/codex_package/layout.py
        produces (layout.py:36-84) and what from_package_bin_dir() accepts.
    flat               - everything as siblings of codex.exe, manifest
        "entrypoint": "codex.exe". This is the shipped-extension / WinGet shape;
        install-context only recognizes it when entrypoint equals the exe file
        name (lib.rs:229-240). Helper lookup via sibling + codex-resources
        (helper_materialization.rs:169-186).

  Writes state.json next to this script; set_cli_setting.ps1, verify_backend.ps1
  and cleanup.ps1 all read it, so run this first.

.EXAMPLE
  .\stage_package.ps1
.EXAMPLE
  .\stage_package.ps1 -HelperSource fork -Layout flat -Link
#>
[CmdletBinding()]
param(
    [string]$RepoRoot,
    [string]$ForkExe,
    [ValidateSet('extension', 'fork')] [string]$HelperSource = 'extension',
    [ValidateSet('canonical', 'flat')] [string]$Layout = 'canonical',
    [string]$ExtensionDir,
    [string]$PackageRoot,
    [string]$HomeDir,
    [string]$WorkspaceDir,
    [int]$MockPort = 55599,
    [string]$PackageVersion = '0.0.0',
    # The mode rendered into the disposable home's [agents] block. serial_local is
    # what gate G14 tests; native gives the matched control run in a separate home.
    [ValidateSet('serial_local', 'native')] [string]$Mode = 'serial_local',
    [switch]$Link
)
$ErrorActionPreference = 'Stop'

function Write-Utf8NoBom([string]$Path, [string]$Text) {
    [System.IO.File]::WriteAllText($Path, $Text, (New-Object System.Text.UTF8Encoding($false)))
}

$linkedAnything = $false
function Place-File([string]$Source, [string]$Destination, [bool]$TryLink) {
    # Hard links only exist within one volume, so -Link silently degrades to a copy
    # when the donor lives on another drive (e.g. the extension on C:, tools on N:).
    if (Test-Path -LiteralPath $Destination) {
        if (Test-Path -LiteralPath $Destination -PathType Container) {
            Write-Host ("  ! destination is a directory; REFUSING to replace it: {0}" -f $Destination) -ForegroundColor Red
            exit 1
        }
        Remove-Item -LiteralPath $Destination -Force
    }
    if ($TryLink) {
        try {
            New-Item -ItemType HardLink -Path $Destination -Target $Source -ErrorAction Stop | Out-Null
            $script:linkedAnything = $true
            return
        } catch {
            Write-Host ("  note: hard link refused ({0}); copying instead" -f $_.Exception.Message) -ForegroundColor Yellow
        }
    }
    Copy-Item -LiteralPath $Source -Destination $Destination -Force
}

# name, canonical subdir, flat subdir, required, also copy next to the exe when flat
$helpers = @(
    @{ name = 'codex-code-mode-host.exe';          canonical = 'bin';             flat = '';              required = $true;  sibling = $false },
    @{ name = 'codex-command-runner.exe';          canonical = 'codex-resources'; flat = '';              required = $true;  sibling = $false },
    @{ name = 'codex-windows-sandbox-setup.exe';   canonical = 'codex-resources'; flat = '';              required = $true;  sibling = $false },
    @{ name = 'rg.exe';                            canonical = 'codex-path';      flat = 'codex-path';    required = $true;  sibling = $true  },
    # Not shipped by the installed extension (verified 2026-12-17 against
    # openai.chatgpt-26.1215.22330-win32-x64\bin\windows-x86_64), but it IS a fork
    # build target: .github/workflows/rust-release-windows.yml:14 and
    # codex-rs/windows-sandbox-service/Cargo.toml:12-14. Optional for G2 because
    # codex.exe only talks to an already-registered service
    # (app-server/src/request_processors/windows_sandbox_processor.rs:221).
    @{ name = 'codex-windows-sandbox-service.exe'; canonical = 'codex-resources'; flat = '';              required = $false; sibling = $false },
    # Also absent from the shipped extension; only scripts/codex_package/layout.py's
    # validate_package_dir() insists on it, which this spike does not call.
    @{ name = 'codex-exec-server.exe';             canonical = 'bin';             flat = '';              required = $false; sibling = $false }
)

if (-not $RepoRoot) { $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path }
if (-not $ForkExe) { $ForkExe = Join-Path $RepoRoot 'codex-rs\target\debug\codex.exe' }
if (-not $PackageRoot) { $PackageRoot = Join-Path $PSScriptRoot 'staged' }
if (-not $HomeDir) { $HomeDir = Join-Path $PSScriptRoot 'codex-home' }
if (-not $WorkspaceDir) { $WorkspaceDir = Join-Path $PSScriptRoot 'scratch-workspace' }

# Guard every caller-provided path this script creates, overwrites or deletes in:
# it must resolve strictly inside this kit's tool root, otherwise refuse before
# touching anything (cleanup.ps1 will only delete targets strictly inside it).
$toolRoot = (Resolve-Path $PSScriptRoot).Path
function Assert-KitOwnedPath([string]$Path, [string]$Label) {
    $full = [System.IO.Path]::GetFullPath($Path).TrimEnd('\')
    if ($full -ieq $toolRoot -or
        -not $full.StartsWith($toolRoot + '\', [System.StringComparison]::OrdinalIgnoreCase)) {
        Write-Host ("REFUSING: {0} resolves outside the tool root {1}: {2} (the kit only writes/deletes strictly inside {1}, so cleanup.ps1 can remove everything it created)" -f $Label, $toolRoot, $full) -ForegroundColor Red
        exit 1
    }
}
Assert-KitOwnedPath $PackageRoot '-PackageRoot'
Assert-KitOwnedPath $HomeDir '-HomeDir (CODEX_HOME)'
Assert-KitOwnedPath $WorkspaceDir '-WorkspaceDir'

Write-Host "== G2 staging ==" -ForegroundColor Cyan
Write-Host ("repo root     : {0}" -f $RepoRoot)
Write-Host ("fork exe      : {0}" -f $ForkExe)
Write-Host ("agents mode   : {0}  (rendered into codex-home\config.toml [agents])" -f $Mode)
if (-not (Test-Path -LiteralPath $ForkExe -PathType Leaf)) {
    Write-Host "Fork codex.exe not built yet (gate G0). Build it first, then re-run:" -ForegroundColor Red
    Write-Host "  cd $RepoRoot\codex-rs"
    Write-Host "  cargo build -p codex-cli --bin codex"
    exit 1
}
$forkItem = Get-Item -LiteralPath $ForkExe
Write-Host ("fork exe mtime: {0:yyyy-MM-dd HH:mm:ss}  ({1:N0} bytes)" -f $forkItem.LastWriteTime, $forkItem.Length)

# Locate the helper donor.
if ($HelperSource -eq 'extension') {
    if (-not $ExtensionDir) {
        $extRoot = Join-Path $env:USERPROFILE '.vscode\extensions'
        $candidates = @()
        if (Test-Path -LiteralPath $extRoot -PathType Container) {
            $candidates = @(Get-ChildItem -Path $extRoot -Directory -Filter 'openai.chatgpt-*' |
                Where-Object { Test-Path (Join-Path $_.FullName 'bin\windows-x86_64\codex.exe') } |
                Sort-Object Name)
        }
        if ($candidates.Count -eq 0) {
            Write-Host "No installed openai.chatgpt-* extension with bin\windows-x86_64 was found under $extRoot." -ForegroundColor Red
            Write-Host "Pass -ExtensionDir <path>, or use -HelperSource fork."
            exit 1
        }
        $ExtensionDir = Join-Path $candidates[-1].FullName 'bin\windows-x86_64'
    }
    $donorDir = $ExtensionDir
} else {
    $donorDir = Join-Path $RepoRoot 'codex-rs\target\debug'
    Write-Host "helper donor    : $donorDir (built from the fork; build the helper crates first:"
    Write-Host "  cargo build -p codex-code-mode-host -p codex-windows-sandbox --bins -p codex-exec-server -p codex-windows-sandbox-service)"
}
if (-not (Test-Path -LiteralPath $donorDir -PathType Container)) {
    Write-Host "helper donor directory does not exist: $donorDir" -ForegroundColor Red
    exit 1
}
Write-Host ("helper donor  : {0}" -f $donorDir)

# --- assemble the package --------------------------------------------------
$binDir = $PackageRoot
if ($Layout -eq 'canonical') { $binDir = Join-Path $PackageRoot 'bin' }
New-Item -ItemType Directory -Force -Path $binDir | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $PackageRoot 'codex-path') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $PackageRoot 'codex-resources') | Out-Null

$staged = @{}
$missing = @()
foreach ($helper in $helpers) {
    $source = Join-Path $donorDir $helper.name
    $subdir = $helper.canonical
    if ($Layout -eq 'flat') { $subdir = $helper.flat }
    $destDir = $binDir
    if ($subdir) { $destDir = Join-Path $PackageRoot $subdir }
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
        if ($helper.required) { $missing += $helper.name }
        Write-Host ("  skip  {0} (not present in donor)" -f $helper.name) -ForegroundColor Yellow
        continue
    }
    New-Item -ItemType Directory -Force -Path $destDir | Out-Null
    $dest = Join-Path $destDir $helper.name
    Place-File $source $dest $Link
    Write-Host ("  stage {0} -> {1}" -f $helper.name, $dest.Substring($PackageRoot.Length + 1))
    $staged[$helper.name] = @{ source = $source; path = $dest; size = (Get-Item -LiteralPath $dest).Length }
    if ($Layout -eq 'flat' -and $helper.sibling) {
        $sibling = Join-Path $binDir $helper.name
        if (-not (Test-Path -LiteralPath $sibling)) { Place-File $source $sibling $Link }
    }
}
if ($missing.Count -gt 0) {
    Write-Host ("Missing required helpers: {0}" -f ($missing -join ', ')) -ForegroundColor Red
    Write-Host "With -HelperSource extension this means the installed extension is older than expected."
    exit 1
}

# The fork exe itself goes last.
$stagedExe = Join-Path $binDir 'codex.exe'
Place-File $ForkExe $stagedExe $Link
Write-Host ("  stage codex.exe ({0:N0} MB) -> {1}" -f (($forkItem.Length / 1MB)), $stagedExe.Substring($PackageRoot.Length + 1))
$staged['codex.exe'] = @{ source = $ForkExe; path = $stagedExe; size = $forkItem.Length }

# codex-package.json. Field names taken from scripts/codex_package/layout.py:75-84
# and the reader in codex-rs/install-context/src/lib.rs:145-152 (CodexPackageManifest
# { version }) and :229-240 (layoutVersion + entrypoint must equal the exe name for
# the flat layout). Nothing in the Rust code reads "execServer"; layout.py's
# validate_package_dir() does, and this spike does not call it.
# Version must be the fork's own (0.0.0 for a source build, codex-rs/Cargo.toml:184).
# Copying the donor's version number here would make build-info report the donor's
# version instead (codex-rs/build-info/src/lib.rs:107-119), which would invalidate
# the "the panel ran the fork" claim.
$entrypoint = 'codex.exe'
$execServer = 'codex-exec-server.exe'
if ($Layout -eq 'canonical') { $entrypoint = 'bin/codex.exe'; $execServer = 'bin/codex-exec-server.exe' }
$manifest = [ordered]@{
    layoutVersion = 1
    version       = $PackageVersion
    target        = 'x86_64-pc-windows-msvc'
    variant       = 'codex'
    entrypoint    = $entrypoint
    execServer    = $execServer
    resourcesDir  = 'codex-resources'
    pathDir       = 'codex-path'
}
Write-Utf8NoBom (Join-Path $PackageRoot 'codex-package.json') (($manifest | ConvertTo-Json -Depth 5) + "`n")
Write-Host ("  wrote codex-package.json (layoutVersion 1, entrypoint {0}, version {1})" -f $entrypoint, $PackageVersion)

# --- disposable CODEX_HOME + workspace ------------------------------------
$marker = 'serial-{0:x8}{1:x4}' -f ((Get-Random -Maximum 2147483647), (Get-Random -Maximum 65535))
$homeDirCreated = -not (Test-Path -LiteralPath $HomeDir)
New-Item -ItemType Directory -Force -Path $HomeDir | Out-Null
$configTemplate = Join-Path $PSScriptRoot 'config.toml'
if (-not (Test-Path -LiteralPath $configTemplate)) {
    Write-Host "config.toml template missing next to this script; cannot render CODEX_HOME config." -ForegroundColor Red
    exit 1
}
$configText = (Get-Content -LiteralPath $configTemplate -Raw).Replace('__MOCK_PORT__', "$MockPort").Replace('__MARKER__', $marker).Replace('__MODE__', $Mode)
$configPath = Join-Path $HomeDir 'config.toml'
$configBackup = $configPath + '.bak'
if (Test-Path -LiteralPath $configPath) {
    # Back up once: an existing config.toml.bak (the original before the first
    # staging overwrite) is never overwritten by a re-stage.
    if (Test-Path -LiteralPath $configBackup) {
        Write-Host ("  existing {0} present; prior backup {1} kept (not overwritten)" -f $configPath, $configBackup)
    } else {
        Copy-Item -LiteralPath $configPath -Destination $configBackup
        Write-Host ("  existing {0} backed up to config.toml.bak" -f $configPath)
    }
}
Write-Utf8NoBom $configPath $configText
Write-Host ("  wrote {0}" -f $configPath)

New-Item -ItemType Directory -Force -Path $WorkspaceDir | Out-Null
$markerFile = Join-Path $WorkspaceDir 'MARKER.txt'
if (-not (Test-Path -LiteralPath $markerFile)) {
    Write-Utf8NoBom $markerFile ("serial-local-dev scratch workspace`nmarker=$marker`n")
}
Write-Host ("  scratch workspace: {0}" -f $WorkspaceDir)

# --- state ----------------------------------------------------------------
# Record which commit this package was built against, and when codex-rs last
# changed, so "is my staged binary feature-current?" is a comparison you can make
# from state.json instead of a guess (panel_start.ps1 re-checks it on every start).
$headSha = $null
$lastSourceCommitUtc = $null
try {
    $git = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($git) {
        $headSha = (& $git.Source -C $RepoRoot rev-parse --short HEAD | Out-String).Trim()
        $srcIso = (& $git.Source -C $RepoRoot log -1 --format=%cI -- codex-rs | Out-String).Trim()
        if ($srcIso) { $lastSourceCommitUtc = ([DateTime]::Parse($srcIso)).ToUniversalTime().ToString('o') }
    }
} catch {
    Write-Host ("  note: could not record git provenance ({0})" -f $_.Exception.Message) -ForegroundColor Yellow
}
Write-Host ("git HEAD      : {0}   last codex-rs commit (UTC): {1}" -f $headSha, $lastSourceCommitUtc)
$state = [ordered]@{
    createdAtUtc   = (Get-Date).ToUniversalTime().ToString('o')
    repoRoot       = $RepoRoot
    forkExe        = $ForkExe
    forkExeSize    = $forkItem.Length
    forkExeModified= $forkItem.LastWriteTimeUtc.ToString('o')
    layout         = $Layout
    helperSource   = $HelperSource
    helperDonor    = $donorDir
    packageRoot    = $PackageRoot
    stagedExe      = $stagedExe
    hardLinks      = [bool]$Link
    helpers        = $staged
    homeDir        = $HomeDir
    homeDirCreated = $homeDirCreated
    workspaceDir   = $WorkspaceDir
    userDataDir    = (Join-Path $PSScriptRoot 'vscode-user')
    mockPort       = $MockPort
    mockLog        = (Join-Path $PSScriptRoot 'logs\mock.jsonl')
    marker         = $marker
    packageVersion = $PackageVersion
    mode           = $Mode
    configPath     = $configPath
    headSha        = $headSha
    lastSourceCommitUtc = $lastSourceCommitUtc
}
New-Item -ItemType Directory -Force -Path (Join-Path $PSScriptRoot 'logs') | Out-Null
Write-Utf8NoBom (Join-Path $PSScriptRoot 'state.json') (($state | ConvertTo-Json -Depth 6) + "`n")

Write-Host ""
Write-Host "Staged OK. For the G14 panel run use the two-command form:" -ForegroundColor Green
Write-Host "  1. .\set_cli_setting.ps1"
Write-Host "  2. .\panel_start.ps1            # preflight + mock + Code, and it sets CODEX_HOME itself"
Write-Host "  3. type the spawn message in the Codex panel inside $WorkspaceDir"
Write-Host "  4. .\verify_backend.ps1 -RequirePanel -Probe"
Write-Host "  5. close the Code window, then .\cleanup.ps1"
Write-Host "  (.\launch.ps1 is the same launcher without the G14 preflight/briefing.)"
Write-Host "  Teardown is .\cleanup.ps1; -DryRun first if you want to see what it would remove."

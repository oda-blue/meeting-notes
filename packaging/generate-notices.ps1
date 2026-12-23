# Regenerates THIRD-PARTY-NOTICES.txt at the repository root with cargo-about.
# The main scan covers the union of the app's cargo features and both Windows
# and Linux targets. A second scan covers mn-recorder, the Linux-only Rust
# recorder helper. The two scans overlap a little, but together they cover every
# Rust crate compiled into the distributed binaries.
#
# Prerequisite: cargo-about 0.9.x. Either set CARGO_ABOUT to the binary's path
# or have cargo-about.exe on PATH.
# Release binaries: https://github.com/EmbarkStudios/cargo-about/releases

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$AppDir = Join-Path $Root 'app'
$RecorderRsDir = Join-Path $Root 'recorder-rs'
$OutFile = Join-Path $Root 'THIRD-PARTY-NOTICES.txt'

$CargoAbout = ''
if ($env:CARGO_ABOUT -and (Test-Path $env:CARGO_ABOUT)) {
    $CargoAbout = $env:CARGO_ABOUT
} else {
    $CargoAbout = (Get-Command cargo-about.exe -ErrorAction SilentlyContinue).Source
}
if (-not $CargoAbout) {
    throw 'cargo-about was not found. Set CARGO_ABOUT or put cargo-about.exe on PATH. Download: https://github.com/EmbarkStudios/cargo-about/releases'
}

# cargo-about shells out to cargo. Make sure a cargo that actually runs is on PATH:
# an existing one wins; otherwise try the rustup shim dir, then the newest toolchain.
function Test-CargoRuns {
    param([string]$Exe)
    if (-not $Exe) { return $false }
    try {
        & $Exe --version *> $null
        return $LASTEXITCODE -eq 0
    } catch {
        return $false
    }
}
if (-not (Test-CargoRuns (Get-Command cargo.exe -ErrorAction SilentlyContinue).Source)) {
    $candidates = @()
    if ($env:CARGO_HOME) { $candidates += Join-Path $env:CARGO_HOME 'bin' }
    if ($env:RUSTUP_HOME) {
        $tc = Get-ChildItem (Join-Path $env:RUSTUP_HOME 'toolchains') -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | Select-Object -First 1
        if ($tc) { $candidates += Join-Path $tc.FullName 'bin' }
    }
    foreach ($dir in $candidates) {
        if (Test-CargoRuns (Join-Path $dir 'cargo.exe')) {
            $env:PATH = "$dir;$env:PATH"
            break
        }
    }
}

$workDir = Join-Path $AppDir 'target\notices-generate'
New-Item -ItemType Directory -Path $workDir -Force | Out-Null
$appFragment = Join-Path $workDir 'app-notices.txt'
$recorderFragment = Join-Path $workDir 'recorder-notices.txt'

& $CargoAbout generate (Join-Path $AppDir 'about.hbs') `
    --config (Join-Path $AppDir 'about.toml') `
    --manifest-path (Join-Path $AppDir 'Cargo.toml') `
    --all-features --locked -o $appFragment
if ($LASTEXITCODE -ne 0) { throw "cargo-about failed for app (exit $LASTEXITCODE)" }

& $CargoAbout generate (Join-Path $AppDir 'about.hbs') `
    --config (Join-Path $RecorderRsDir 'about.toml') `
    --manifest-path (Join-Path $RecorderRsDir 'Cargo.toml') `
    --locked -o $recorderFragment
if ($LASTEXITCODE -ne 0) { throw "cargo-about failed for recorder-rs (exit $LASTEXITCODE)" }

$header = @'
THIRD-PARTY NOTICES
================================================================================

meeting-notes is distributed under the MIT License (see LICENSE).

This file lists the third-party Rust crates bundled in the meeting-notes
distribution, grouped by license. Each section gives the license name, the
crates that use it, and the license text. Other components and their licenses
are listed in the licenses/ folder of the distribution package.

The first list covers the main meeting-notes application on Windows and Linux.
The second list covers additional crates in mn-recorder, the Linux recording
helper. Some crates appear in both lists because the two programs are built as
separate binaries.

--------------------------------------------------------------------------------
LICENSES AND CRATES: meeting-notes application
--------------------------------------------------------------------------------

'@

$separator = @'

--------------------------------------------------------------------------------
LICENSES AND CRATES: mn-recorder helper for Linux
--------------------------------------------------------------------------------

'@

$appText = [System.IO.File]::ReadAllText($appFragment)
$recorderText = [System.IO.File]::ReadAllText($recorderFragment)
[System.IO.File]::WriteAllText($OutFile, $header + $appText + $separator + $recorderText, [System.Text.UTF8Encoding]::new($false))

Write-Host "wrote $OutFile"

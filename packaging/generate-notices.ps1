# Regenerates THIRD-PARTY-NOTICES.txt at the repository root with cargo-about.
# The notices cover the union of all cargo features (--all-features), so one
# file serves the main package and the CUDA pack alike.
#
# Prerequisite: cargo-about 0.9.x. Either set CARGO_ABOUT to the binary's path
# or have cargo-about.exe on PATH.
# Release binaries: https://github.com/EmbarkStudios/cargo-about/releases

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$AppDir = Join-Path $Root 'app'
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

Push-Location $AppDir
try {
    & $CargoAbout generate about.hbs --all-features -o $OutFile
    if ($LASTEXITCODE -ne 0) { throw "cargo-about failed (exit $LASTEXITCODE)" }
} finally {
    Pop-Location
}

Write-Host "wrote $OutFile"

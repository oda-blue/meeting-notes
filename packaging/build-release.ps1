param(
    [ValidateSet('cuda', 'vulkan', 'cpu')]
    [string]$Backend = 'vulkan',
    [string]$OutDir = ''
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$Root = Split-Path -Parent $PSScriptRoot
if ($OutDir -eq '') {
    $OutDir = Join-Path $Root "dist\meeting-notes-windows-x64-$Backend"
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)

# Cargo.toml is the one place the version is written; the exe takes it from there too.
$CargoToml = [System.IO.File]::ReadAllText((Join-Path $Root 'app\Cargo.toml'))
if ($CargoToml -notmatch '(?ms)^\[package\][^\[]*?^version\s*=\s*"([^"]+)"') { throw 'version was not found in app\Cargo.toml' }
$Version = $Matches[1]
$ZipPath = Join-Path (Split-Path -Parent $OutDir) "meeting-notes-v$Version-windows-x64-$Backend.zip"

if (Test-Path $OutDir) { Remove-Item $OutDir -Recurse -Force }
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function Import-VisualStudioBuildEnvironment {
    $installPath = ''
    $programFilesX86 = ${env:ProgramFiles(x86)}
    if (-not $programFilesX86) { $programFilesX86 = 'C:\Program Files (x86)' }
    $vswhere = Join-Path $programFilesX86 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $installPath = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Select-Object -First 1)
    }
    if (-not $installPath) {
        foreach ($edition in 'BuildTools', 'Community', 'Professional', 'Enterprise') {
            $candidate = Join-Path $programFilesX86 "Microsoft Visual Studio\2022\$edition"
            if (Test-Path $candidate) {
                $installPath = $candidate
                break
            }
        }
    }
    if (-not $installPath) { throw 'Visual Studio 2022 C++ build tools were not found' }
    $devShell = Join-Path $installPath 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll'
    if (-not (Test-Path $devShell)) { throw "Visual Studio developer shell was not found: $devShell" }
    if (Test-Path $vswhere) {
        $env:PATH = "$(Split-Path -Parent $vswhere);$env:PATH"
    }
    Import-Module $devShell
    Enter-VsDevShell -VsInstallPath $installPath -DevCmdArguments '-arch=x64 -host_arch=x64' | Out-Null
}

function Resolve-CudaToolkit {
    $cudaHome = $env:CUDA_PATH
    if (-not $cudaHome) {
        $cudaRoot = 'C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA'
        $candidate = Get-ChildItem $cudaRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object { [version]($_.Name -replace '^v', '') } -Descending |
            Select-Object -First 1
        if ($candidate) { $cudaHome = $candidate.FullName }
    }
    if (-not $cudaHome -or -not (Test-Path (Join-Path $cudaHome 'bin\nvcc.exe'))) {
        throw 'CUDA Toolkit was not found. Install CUDA Toolkit 12.x or set CUDA_PATH'
    }
    return [System.IO.Path]::GetFullPath($cudaHome)
}

function Resolve-VulkanSdk {
    $candidates = @()
    if ($env:VULKAN_SDK) { $candidates += $env:VULKAN_SDK }
    foreach ($sdkRoot in 'C:\VulkanSDK') {
        $candidate = Get-ChildItem $sdkRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object { [version]($_.Name -replace '^v', '') } -Descending |
            Select-Object -First 1
        if ($candidate) { $candidates += $candidate.FullName }
    }
    foreach ($candidate in $candidates) {
        if ((Test-Path (Join-Path $candidate 'Include\vulkan\vulkan.h')) -and
            (Test-Path (Join-Path $candidate 'Lib\vulkan-1.lib'))) {
            return [System.IO.Path]::GetFullPath($candidate)
        }
    }
    throw 'Vulkan SDK was not found. Install Vulkan SDK or set VULKAN_SDK'
}

function Copy-OneVersionedCudaDll {
    param(
        [string]$CudaHome,
        [string]$Pattern,
        [string]$Destination
    )
    $matches = @(Get-ChildItem (Join-Path $CudaHome 'bin') -Filter $Pattern -File -ErrorAction SilentlyContinue)
    if ($matches.Count -ne 1) {
        throw "expected exactly one $Pattern in the CUDA bin folder, found $($matches.Count)"
    }
    Copy-Item $matches[0].FullName (Join-Path $Destination $matches[0].Name)
    return $matches[0].Name
}

$env:NUGET_PACKAGES = Join-Path $Root '.nuget'
$env:WHISPER_DONT_GENERATE_BINDINGS = '1'
$env:GGML_NATIVE = 'OFF'
foreach ($name in 'GGML_SSE42', 'GGML_AVX', 'GGML_AVX_VNNI', 'GGML_BMI2', 'GGML_AVX512', 'GGML_AVX512_VBMI', 'GGML_AVX512_VNNI', 'GGML_AVX512_BF16') {
    [Environment]::SetEnvironmentVariable($name, 'OFF', 'Process')
}
$env:GGML_AVX2 = 'ON'
Remove-Item Env:CMAKE_GENERATOR, Env:CMAKE_GENERATOR_PLATFORM, Env:CFLAGS, Env:CXXFLAGS -ErrorAction SilentlyContinue
Remove-Item Env:CMAKE_C_FLAGS_RELEASE, Env:CMAKE_CXX_FLAGS_RELEASE, Env:CMAKE_ASM_FLAGS_RELEASE -ErrorAction SilentlyContinue
Remove-Item Env:CMAKE_C_FLAGS_RELWITHDEBINFO, Env:CMAKE_CXX_FLAGS_RELWITHDEBINFO, Env:CMAKE_ASM_FLAGS_RELWITHDEBINFO -ErrorAction SilentlyContinue
$CudaHome = ''
$CudaVersion = ''
if ($Backend -eq 'cuda' -or $Backend -eq 'vulkan') {
    Import-VisualStudioBuildEnvironment
}
if ($Backend -eq 'cuda') {
    $CudaHome = Resolve-CudaToolkit
    $env:CUDA_PATH = $CudaHome
    $env:PATH = "$(Join-Path $CudaHome 'bin');$env:PATH"
    $nvccText = (& (Join-Path $CudaHome 'bin\nvcc.exe') --version | Out-String)
    if ($nvccText -match 'release\s+([0-9.]+)') { $CudaVersion = $Matches[1] }
}
if ($Backend -eq 'vulkan') {
    $env:VULKAN_SDK = Resolve-VulkanSdk
    $env:CMAKE_GENERATOR = 'Ninja'
    if (-not (Get-Command ninja.exe -ErrorAction SilentlyContinue)) { throw 'ninja.exe was not found in the Visual Studio build environment' }
}

function Test-ExeUsable {
    param([string]$Path)
    if (-not $Path -or -not (Test-Path $Path)) { return $false }
    $item = Get-Item $Path -Force -ErrorAction SilentlyContinue
    if ($item -and $item.LinkType -and $item.Target) {
        foreach ($target in $item.Target) {
            if (-not (Test-Path $target)) { return $false }
        }
    }
    return $true
}

function Resolve-CargoExe {
    $cargo = (Get-Command cargo.exe -ErrorAction SilentlyContinue).Source
    if (Test-ExeUsable $cargo) { return $cargo }
    $rustup = ''
    if ($cargo) {
        $candidate = Join-Path (Split-Path -Parent $cargo) 'rustup.exe'
        if (Test-ExeUsable $candidate) { $rustup = $candidate }
    }
    if (-not $rustup) { $rustup = (Get-Command rustup.exe -ErrorAction SilentlyContinue).Source }
    if (Test-ExeUsable $rustup) {
        $resolved = (& $rustup which cargo 2>$null | Select-Object -First 1).Trim()
        if (Test-ExeUsable $resolved) { return $resolved }
    }
    throw 'cargo.exe was not found. Install Rust with rustup or put cargo on PATH'
}

# Panic messages carry source paths, which would put this machine's folders into the
# exe. Map the crate sources, the toolchain and this repository to neutral names.
function Get-PathRemapFlags {
    param([string]$RustcExe)
    $cargoHome = $env:CARGO_HOME
    if (-not $cargoHome) { $cargoHome = Join-Path $env:USERPROFILE '.cargo' }
    $sysroot = (& $RustcExe --print sysroot | Out-String)
    if ($LASTEXITCODE -ne 0 -or -not $sysroot) { throw 'rustc --print sysroot failed' }
    $map = [ordered]@{}
    foreach ($entry in @(@($cargoHome, 'deps'), @($sysroot.Trim(), 'rust'), @($Root, 'meeting-notes'))) {
        $full = [System.IO.Path]::GetFullPath($entry[0]).TrimEnd('\', '/')
        $map[$full] = $entry[1]
        # The folder may be reached through a junction, and rustc may report either path.
        $real = (& $RealPathOf $full)
        if ($real) { $map[$real] = $entry[1] }
    }
    foreach ($from in $map.Keys) { "--remap-path-prefix=$from=$($map[$from])" }
}

# Resolves junctions and symbolic links in any part of a path.
$RealPathOf = {
    param([string]$Path)
    $current = [System.IO.Path]::GetPathRoot($Path)
    foreach ($part in $Path.Substring($current.Length).Split('\', [System.StringSplitOptions]::RemoveEmptyEntries)) {
        $current = Join-Path $current $part
        $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
        if ($item -and $item.LinkType -in 'Junction', 'SymbolicLink' -and $item.Target) {
            $target = @($item.Target)[0]
            if (-not [System.IO.Path]::IsPathRooted($target)) { $target = Join-Path (Split-Path -Parent $current) $target }
            $current = [System.IO.Path]::GetFullPath($target).TrimEnd('\')
        }
    }
    return $current
}

$RecorderOut = Join-Path $OutDir 'recorder\bin'
& dotnet publish (Join-Path $Root 'recorder\mn-recorder.csproj') `
    -c Release `
    -r win-x64 `
    --self-contained true `
    -p:PublishSingleFile=true `
    -p:IncludeNativeLibrariesForSelfExtract=true `
    -p:EnableCompressionInSingleFile=true `
    -o $RecorderOut `
    --nologo
if ($LASTEXITCODE -ne 0) { throw 'dotnet publish failed' }
Remove-Item (Join-Path $RecorderOut 'mn-recorder.pdb') -Force -ErrorAction SilentlyContinue

$TargetDir = Join-Path $Root "app\target-dist-$Backend"
$CargoArgs = @('build', '--release', '--target-dir', $TargetDir, '--no-default-features')
if ($Backend -eq 'cuda') {
    $CargoArgs += @('--features', 'cuda')
} elseif ($Backend -eq 'vulkan') {
    $CargoArgs += @('--features', 'vulkan')
}

$CargoExe = Resolve-CargoExe
$RustBin = Split-Path -Parent $CargoExe
$env:PATH = "$RustBin;$env:PATH"
# The encoded form is separated by 0x1f, so paths with spaces survive. Cargo uses it over RUSTFLAGS.
$RustFlags = @('-C', 'target-feature=+crt-static') + @(Get-PathRemapFlags (Join-Path $RustBin 'rustc.exe'))
$env:CARGO_ENCODED_RUSTFLAGS = $RustFlags -join [char]0x1f
Push-Location (Join-Path $Root 'app')
try {
    & $CargoExe @CargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed for backend $Backend" }
} finally {
    Pop-Location
}

$AppExe = Join-Path $TargetDir 'release\meeting-notes.exe'
if (-not (Test-Path $AppExe)) { throw "missing build output: $AppExe" }
$ExeVersion = (Get-Item $AppExe).VersionInfo.ProductVersion
if ($ExeVersion -ne $Version) { throw "exe version '$ExeVersion' does not match Cargo.toml version '$Version'" }
Copy-Item $AppExe (Join-Path $OutDir 'meeting-notes.exe')
Copy-Item (Join-Path $Root 'app\prompts') (Join-Path $OutDir 'prompts') -Recurse
Copy-Item (Join-Path $PSScriptRoot 'download-models.ps1') (Join-Path $OutDir 'download-models.ps1')
Copy-Item (Join-Path $PSScriptRoot 'README.dist.txt') (Join-Path $OutDir 'README.txt')

$LicenseDir = Join-Path $OutDir 'licenses'
New-Item -ItemType Directory -Force -Path $LicenseDir | Out-Null
Copy-Item (Join-Path $Root 'recorder\LICENSE') (Join-Path $LicenseDir 'mn-recorder-LICENSE.txt')

$RuntimePackVersion = ''
$AssetsJson = Join-Path $Root 'recorder\obj\project.assets.json'
if (Test-Path $AssetsJson) {
    $AssetsText = [System.IO.File]::ReadAllText($AssetsJson)
    $RuntimePackMatch = [regex]::Match($AssetsText, '(?is)"name"\s*:\s*"Microsoft\.NETCore\.App\.Runtime\.win-x64"\s*,\s*"version"\s*:\s*"\[\s*([^,\]]+)')
    if ($RuntimePackMatch.Success) { $RuntimePackVersion = $RuntimePackMatch.Groups[1].Value.Trim() }
}
$DotNetNoticeSource = ''
if ($RuntimePackVersion -ne '') {
    $candidate = Join-Path $env:NUGET_PACKAGES "microsoft.netcore.app.runtime.win-x64\$RuntimePackVersion\THIRD-PARTY-NOTICES.TXT"
    if (Test-Path $candidate) { $DotNetNoticeSource = $candidate }
}
if ($DotNetNoticeSource -ne '') {
    Copy-Item $DotNetNoticeSource (Join-Path $LicenseDir 'dotnet-THIRD-PARTY-NOTICES.txt')
} else {
    Write-Host "WARNING: .NET runtime third-party notices were not found for Microsoft.NETCore.App.Runtime.win-x64 $RuntimePackVersion"
}

foreach ($required in @('LICENSE', 'THIRD-PARTY-NOTICES.txt')) {
    if (-not (Test-Path (Join-Path $Root $required))) {
        throw "missing $required in the repository root. THIRD-PARTY-NOTICES.txt is generated by packaging/generate-notices.ps1"
    }
}
$NoticesItem = Get-Item (Join-Path $Root 'THIRD-PARTY-NOTICES.txt')
$LockItem = Get-Item (Join-Path $Root 'app\Cargo.lock')
if ((Test-Path $LockItem.FullName) -and $LockItem.LastWriteTime -gt $NoticesItem.LastWriteTime) {
    Write-Host 'WARNING: app/Cargo.lock is newer than THIRD-PARTY-NOTICES.txt. Run packaging/generate-notices.ps1 to regenerate it.'
}
Copy-Item (Join-Path $Root 'LICENSE') (Join-Path $OutDir 'LICENSE.txt')
Copy-Item $NoticesItem.FullName (Join-Path $OutDir 'THIRD-PARTY-NOTICES.txt')
$BundledLicenseDir = Join-Path $PSScriptRoot 'licenses'
if (-not (Test-Path $BundledLicenseDir)) { throw "missing $BundledLicenseDir" }
Copy-Item (Join-Path $BundledLicenseDir '*') $LicenseDir

$CudaDllNames = @()
if ($Backend -eq 'cuda') {
    foreach ($pattern in 'cudart64_*.dll', 'cublas64_*.dll', 'cublasLt64_*.dll') {
        $CudaDllNames += Copy-OneVersionedCudaDll -CudaHome $CudaHome -Pattern $pattern -Destination $OutDir
    }
    Copy-Item (Join-Path $CudaHome 'EULA.txt') (Join-Path $LicenseDir 'NVIDIA-CUDA-EULA.txt')
    [System.IO.File]::WriteAllText(
        (Join-Path $LicenseDir 'NVIDIA-CUDA-NOTICE.txt'),
        "This package includes redistributable NVIDIA CUDA Toolkit components.`r`nThe CUDA components are proprietary NVIDIA software and are not covered by the meeting-notes license.`r`nSee NVIDIA-CUDA-EULA.txt.`r`n",
        [System.Text.UTF8Encoding]::new($false)
    )
}

$Commit = ''
try {
    $Commit = (& git -C $Root rev-parse --short HEAD 2>$null | Select-Object -First 1)
    $Dirty = (& git -C $Root status --porcelain 2>$null)
    if ($Commit -and $Dirty) { $Commit = "$Commit-dirty" }
} catch {}
$BuiltAt = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
$BuildInfo = "version=$Version`r`nbackend=$Backend`r`ncommit=$Commit`r`nbuilt_at=$BuiltAt`r`n"
if ($Backend -eq 'cuda') {
    $BuildInfo += "cuda_toolkit=$CudaVersion`r`ncuda_dlls=$($CudaDllNames -join ',')`r`n"
}
[System.IO.File]::WriteAllText(
    (Join-Path $OutDir 'BUILD-INFO.txt'),
    $BuildInfo,
    [System.Text.UTF8Encoding]::new($false)
)

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::Open($ZipPath, [System.IO.Compression.ZipArchiveMode]::Create)
try {
    $baseLen = $OutDir.TrimEnd('\', '/').Length + 1
    foreach ($file in Get-ChildItem $OutDir -Recurse -File) {
        $entryName = $file.FullName.Substring($baseLen).Replace('\', '/')
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.FullName, $entryName) | Out-Null
    }
} finally {
    $zip.Dispose()
}

Write-Host "package folder: $OutDir"
Write-Host "package zip: $ZipPath"
Write-Host 'next: run download-models.ps1 in the package folder'

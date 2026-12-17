param(
    [ValidateSet('large-v3', 'large-v3-turbo', 'large-v3-turbo-q8_0')]
    [string]$WhisperModel = 'large-v3'
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[System.Net.ServicePointManager]::SecurityProtocol = [System.Net.SecurityProtocolType]::Tls12

$BaseDir = $PSScriptRoot
if (-not (Test-Path (Join-Path $BaseDir 'meeting-notes.exe'))) {
    $BaseDir = Split-Path -Parent $PSScriptRoot
}
$ModelsDir = Join-Path $BaseDir 'models'
$WorkDir = Join-Path $ModelsDir '.download'
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

function Get-Sha256 {
    param([string]$Path)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        $bytes = $sha.ComputeHash($stream)
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
    return ([System.BitConverter]::ToString($bytes)).Replace('-', '').ToLowerInvariant()
}

function Test-DownloadedFile {
    param(
        [string]$Path,
        [string]$Sha256,
        [long]$Size
    )
    if (-not (Test-Path $Path)) { return $false }
    $item = Get-Item $Path
    if ($item.Length -ne $Size) { return $false }
    return ((Get-Sha256 $Path) -eq $Sha256.ToLowerInvariant())
}

function Save-File {
    param(
        [string]$Url,
        [string]$OutFile,
        [string]$Sha256,
        [long]$Size
    )
    if (Test-DownloadedFile -Path $OutFile -Sha256 $Sha256 -Size $Size) {
        Write-Host "already ok: $(Split-Path -Leaf $OutFile)"
        return
    }
    $tmp = "$OutFile.download"
    if (Test-Path $tmp) { Remove-Item $tmp -Force }
    Write-Host "downloading: $(Split-Path -Leaf $OutFile)"
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        & curl.exe -L --fail --retry 3 --output $tmp $Url
        if ($LASTEXITCODE -ne 0) { throw "download failed: $Url" }
    } else {
        Invoke-WebRequest -Uri $Url -OutFile $tmp
    }
    if (-not (Test-DownloadedFile -Path $tmp -Sha256 $Sha256 -Size $Size)) {
        throw "hash or size mismatch: $Url"
    }
    Move-Item -Force $tmp $OutFile
}

$whisperFile = 'ggml-large-v3.bin'
$whisperSha = '64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2'
$whisperSize = 3095033483
if ($WhisperModel -eq 'large-v3-turbo') {
    $whisperFile = 'ggml-large-v3-turbo.bin'
    $whisperSha = '1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69'
    $whisperSize = 1624555275
} elseif ($WhisperModel -eq 'large-v3-turbo-q8_0') {
    $whisperFile = 'ggml-large-v3-turbo-q8_0.bin'
    $whisperSha = '317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1'
    $whisperSize = 874188075
}

Save-File `
    -Url "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/$whisperFile" `
    -OutFile (Join-Path $ModelsDir $whisperFile) `
    -Sha256 $whisperSha `
    -Size $whisperSize

Save-File `
    -Url 'https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v5.1.2.bin' `
    -OutFile (Join-Path $ModelsDir 'ggml-silero-v5.1.2.bin') `
    -Sha256 '29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf' `
    -Size 885098

$DiarizeDir = Join-Path $ModelsDir 'diarize'
New-Item -ItemType Directory -Force -Path $DiarizeDir | Out-Null

$NemotronRev = '9096d41cb78bba7ac882b96d453e25239eac692b'
Save-File `
    -Url "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NemotronRev/Nemotron-3-Diarization-99M-Q8_0.gguf" `
    -OutFile (Join-Path $DiarizeDir 'Nemotron-3-Diarization-99M-Q8_0.gguf') `
    -Sha256 '336df6350dce2ea5ff06aa6e2b249d331a859ced13305fbb45c44bdb3c0abe20' `
    -Size 106179488

Save-File `
    -Url "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NemotronRev/LICENSE.OpenMDW-1.1" `
    -OutFile (Join-Path $DiarizeDir 'LICENSE.OpenMDW-1.1') `
    -Sha256 '2ab44b68365473c112f5092211a38f231cb23e50de68b75a13369adbd76a74df' `
    -Size 2619

Save-File `
    -Url "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NemotronRev/README.md" `
    -OutFile (Join-Path $DiarizeDir 'README-Nemotron-3-Diarization.md') `
    -Sha256 'fc810f12483d2b25ab8a93bd240dda3886dab8e0fb5adea28209ff6aa0d3c841' `
    -Size 5677

$SpeechDllOut = Join-Path $DiarizeDir 'speech.dll'
if (Test-DownloadedFile -Path $SpeechDllOut -Sha256 '52b34ef8d04dca97798d0a7f1a8e4ebe7a723fec65f50ca4cb173894fe596048' -Size 45493760) {
    Write-Host 'already ok: speech.dll'
} else {
    $SpeechZip = Join-Path $WorkDir 'speech-0.11.0-windows-x64-vulkan.zip'
    Save-File `
        -Url 'https://github.com/nyosegawa/speech.cpp/releases/download/v0.11.0/speech-0.11.0-windows-x64-vulkan.zip' `
        -OutFile $SpeechZip `
        -Sha256 'b64f498179fc46d08149317eaea9fe6f24e6fa0cd194557b374c97e76ccc9c67' `
        -Size 29718214

    $ExtractDir = Join-Path $WorkDir 'speech-extract'
    if (Test-Path $ExtractDir) { Remove-Item $ExtractDir -Recurse -Force }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($SpeechZip, $ExtractDir)
    $SpeechDll = Get-ChildItem $ExtractDir -Recurse -Filter speech.dll | Select-Object -First 1
    if (-not $SpeechDll) { throw 'speech.dll was not found in the speech.cpp archive' }
    Copy-Item -Force $SpeechDll.FullName $SpeechDllOut
    Remove-Item $ExtractDir -Recurse -Force
}

Write-Host "models are ready: $ModelsDir"

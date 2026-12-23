# GitHub Releases に Windows 本体 zip・CUDA パック zip・Linux tar.gz を登録する。
#   確認だけ: powershell -NoProfile -ExecutionPolicy Bypass -File packaging\publish-release.ps1 -Version 0.1.0 -DryRun
#   本番    : 上から -DryRun を外す（その場で公開される）
# このスクリプトは git push をしない。公開するコミットは先に GitHub へ送っておく。
# PowerShell 5.1 でも読めるよう、このファイルは BOM 付き UTF-8 で保存する。
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$')]
    [string]$Version,
    [string]$NotesFile = '',
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $Root 'dist'
$SumsPath = Join-Path $DistDir 'SHA256SUMS.txt'
$Tag = "v$Version"
$script:Problems = 0

# 本番では止まる。DryRun では問題を全部見せるために先へ進む。
function Stop-OrWarn {
    param([string]$Message)
    if (-not $DryRun) { throw $Message }
    $script:Problems++
    Write-Host "[要対応] $Message" -ForegroundColor Yellow
}

# 外部コマンドの標準エラーを PowerShell 5.1 が例外に変えないようにして実行する。
function Invoke-Quiet {
    param([string]$Exe, [string[]]$Arguments)
    $ErrorActionPreference = 'Continue'
    $out = & $Exe @Arguments 2>$null
    return [pscustomobject]@{ Code = $LASTEXITCODE; Out = (@($out) -join "`n").Trim() }
}

# Get-FileHash は PowerShell 7 から 5.1 を呼んだ時に見つからないことがあるので、.NET で計算する。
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

function Format-Argument {
    param([string]$Value)
    if ($Value -match '^[\w.:/\\-]+$') { return $Value }
    return "'" + $Value.Replace("'", "''") + "'"
}

if (-not (Get-Command git -ErrorAction SilentlyContinue)) { throw 'git が見つかりません。' }

# 1. zip（名前の細かい違いに左右されないよう、種類だけで拾う）
$Zips = @()
$ZipKinds = @(
    @{ Kind = '本体'; Pattern = 'meeting-notes-*windows-x64.zip' },
    @{ Kind = 'CUDA パック'; Pattern = 'meeting-notes-*windows-x64-cuda-pack.zip' },
    @{ Kind = 'Linux 本体'; Pattern = 'meeting-notes-*linux-x64.tar.gz' }
)
foreach ($zipKind in $ZipKinds) {
    $kind = $zipKind.Kind
    $found = @(Get-ChildItem -Path $DistDir -Filter $zipKind.Pattern -File -ErrorAction SilentlyContinue)
    if ($found.Count -eq 0) {
        Stop-OrWarn "dist に $kind の zip がありません。packaging\build-release.ps1 で作ってください。"
    } elseif ($found.Count -gt 1) {
        Stop-OrWarn "dist に $kind の zip が複数あります。公開する 1 つだけを残してください: $($found.Name -join ', ')"
    } else {
        $assetVersion = $null
        if ($found[0].Name -match '^meeting-notes-v(.+?)-windows-x64(?:-cuda-pack)?\.zip$') {
            $assetVersion = $Matches[1]
        } elseif ($found[0].Name -match '^meeting-notes-v(.+?)-linux-x64\.tar\.gz$') {
            $assetVersion = $Matches[1]
        }
        if ($assetVersion -and $assetVersion -ne $Version) {
            Stop-OrWarn "配布物の版が -Version $Version と違います: $($found[0].Name)"
        }
        $Zips += $found[0]
    }
}

# 2. SHA256
$SumLines = @(foreach ($zip in $Zips) {
    '{0}  {1}' -f (Get-Sha256 $zip.FullName), $zip.Name
})

# 3. 作業木
$status = Invoke-Quiet git @('-C', $Root, 'status', '--porcelain')
if ($status.Code -ne 0) { throw 'git status に失敗しました。' }
if ($status.Out) { Stop-OrWarn "コミットしていない変更があります:`n$($status.Out)" }
$Commit = (Invoke-Quiet git @('-C', $Root, 'rev-parse', 'HEAD')).Out

# 4. タグの重なり
if ((Invoke-Quiet git @('-C', $Root, 'rev-parse', '-q', '--verify', "refs/tags/$Tag")).Code -eq 0) {
    Stop-OrWarn "タグ $Tag は既にあります。"
}

$origin = (Invoke-Quiet git @('-C', $Root, 'remote', 'get-url', 'origin')).Out
if ($origin -notmatch 'github\.com[:/]([^/]+/[^/]+?)(\.git)?/?$') { throw 'origin が GitHub のリポジトリではありません。' }
$Repo = $Matches[1]

# 5. gh
if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    Stop-OrWarn 'gh CLI が見つかりません。https://cli.github.com/ から入れてください。'
} elseif ($DryRun) {
    Write-Host 'DryRun のため gh は動かしません。ログイン・書き込み権限・GitHub 側のコミットとタグは、本番の実行時に確かめます。'
} else {
    if ((Invoke-Quiet gh @('auth', 'status', '--active', '--hostname', 'github.com')).Code -ne 0) {
        throw 'gh が GitHub にログインしていません。gh auth login を実行してください。'
    }
    $permission = Invoke-Quiet gh @('repo', 'view', $Repo, '--json', 'viewerPermission', '--jq', '.viewerPermission')
    if ($permission.Code -ne 0 -or $permission.Out -notin 'ADMIN', 'MAINTAIN', 'WRITE') {
        throw "今の gh のアカウントでは $Repo に書き込めません。"
    }
    if ((Invoke-Quiet gh @('api', "repos/$Repo/commits/$Commit", '--silent')).Code -ne 0) {
        throw "コミット $Commit が GitHub にありません。先に push してください。"
    }
    # 該当なしでも成功する呼び方にして、通信の失敗と「タグが無い」を取り違えないようにする。
    $remoteTags = Invoke-Quiet gh @('api', "repos/$Repo/git/matching-refs/tags/$Tag", '--jq', '.[].ref')
    if ($remoteTags.Code -ne 0) { throw 'GitHub のタグを確かめられませんでした。' }
    if (($remoteTags.Out -split "`n") -contains "refs/tags/$Tag") { throw "タグ $Tag は GitHub に既にあります。" }
}

# PowerShell 5.1 は引数の中の二重引用符を壊すので、説明文に二重引用符を使わない。
$Notes = @'
オンライン会議の音声を PC の中だけで文字起こしし、AI で議事録を作る Windows / Linux 用のアプリです。音声は外に送りません。議事録を作る時だけ、文字起こしの文章を選んだ AI に送ります。

## 配布物の種類

- meeting-notes-v<版>-windows-x64.zip: Windows 本体。CPU と Vulkan の文字起こしエンジンが入っています
- meeting-notes-v<版>-windows-x64-cuda-pack.zip: Windows で NVIDIA の GPU がある人向けの追加パック。本体と同じフォルダに入れて使います
- meeting-notes-v<版>-linux-x64.tar.gz: Linux 本体。CPU の文字起こしエンジンが入っています

CUDA パックが無くても、Vulkan が使える Windows PC では GPU を使えます。CUDA パックを使うには NVIDIA の GPU ドライバーが必要です。CUDA Toolkit は要りません。Linux 版は CPU だけで動くため、文字起こしには会議の時間の数倍かかります。

## 動作要件

- Windows 10 / 11（64bit）、または Ubuntu 24.04 以降に近い Linux（x86-64）
- Linux では PipeWire か PulseAudio、X11 か Wayland が必要です
- モデル用の空き容量（Windows は約 3.3GB、Linux は約 1GB）

配布物を展開した後、Windows では download-models.ps1、Linux では download-models.sh でモデルを取得してからアプリを開いてください。Windows ではコード署名が無いため SmartScreen の警告が出ることがあります。配布物が正しいかは SHA256SUMS.txt で確かめられます。
'@
if ($NotesFile) {
    if (-not (Test-Path $NotesFile -PathType Leaf)) { throw "リリース文のファイルがありません: $NotesFile" }
    $notesPath = (Get-Item $NotesFile).FullName
    $Notes = [System.IO.File]::ReadAllText($notesPath, [System.Text.UTF8Encoding]::new($false))
} else {
    $Notes = $Notes.Replace('<版>', $Version)
}

$TagArgs = @('-C', $Root, 'tag', $Tag, $Commit)
# --repo と --target で、登録先とコミットを固定する。GitHub 側のタグは gh がこのコミットに作る。
$ReleaseArgs = @('release', 'create', $Tag) + @($Zips | ForEach-Object { $_.FullName }) + @(
    $SumsPath, '--repo', $Repo, '--target', $Commit, '--title', "meeting-notes $Tag", '--notes', $Notes)

if ($DryRun) {
    Write-Host "`n--- SHA256SUMS.txt の中身（まだ書いていません） ---"
    $SumLines | ForEach-Object { Write-Host $_ }
    Write-Host "`n--- 本番で実行するコマンド ---"
    Write-Host ('git ' + (($TagArgs | ForEach-Object { Format-Argument $_ }) -join ' '))
    Write-Host ('gh ' + (($ReleaseArgs | ForEach-Object { Format-Argument $_ }) -join ' '))
    Write-Host "`nDryRun: タグもリリースも作っていません。本番の前に直す点は $script:Problems 件です。"
    exit 0
}

[System.IO.File]::WriteAllText($SumsPath, (($SumLines -join "`n") + "`n"), [System.Text.UTF8Encoding]::new($false))
& git @TagArgs
if ($LASTEXITCODE -ne 0) { throw "タグ $Tag を作れませんでした。" }
& gh @ReleaseArgs
if ($LASTEXITCODE -ne 0) {
    throw "リリースを作れませんでした。GitHub に下書きが残っていないか確かめ、やり直す前に git tag -d $Tag で手元のタグを消してください。"
}
Write-Host "公開しました: https://github.com/$Repo/releases/tag/$Tag"

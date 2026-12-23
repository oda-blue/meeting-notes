# meeting-notes 開発者向けの説明

アプリの紹介・ダウンロード・基本の使い方は [README](../README.md) にある。この文書のパスは、断りが無ければリポジトリの根から見たもの。

オンライン会議（Zoom / Meet / Teams / LINE 通話など）の音声を PC の中で文字起こしし、Claude で議事録を作る Windows / Linux 用の小さなアプリ。

- 自分の声（マイク）と相手の声（PC から出る音）を別々に録り、「自分」「相手」として文字にする。会議の後に相手側を声で人ごとに分け、「相手1」「相手2」…に直す。
- 文字起こしは PC の中だけで動く（Whisper large-v3 + beam search。CPU / Vulkan / CUDA のビルドがある。話者分けは speech.cpp の Nemotron 3 Diarization）。外へ送らない。
- 議事録（要約・話題ごとの要点・決定事項・宿題・未決の点）は Claude Code の `claude -p`（サブスクのログイン）で作る。
  「会議中に少しずつ作る」か「終わってから作る」かを選べる。既定は「終わってから作る」で、その場合は押すまで何も送らない。
  作り方を API に切り替えることもできる。Anthropic の Messages API（環境変数 `ANTHROPIC_API_KEY`）と、OpenAI 互換の API（OpenAI・Gemini・OpenRouter・ローカルサーバーなど。環境変数 `OPENAI_COMPAT_API_KEY`）の 2 つがある。どちらも使った分だけ課金される。既定は Claude Code のまま。作り方とモデルは窓の右上の「設定」から変える。
- 長時間でもメモリが増えないことを目的に作った（旧アプリ Amical-CallCapture がメモリを使いすぎたための作り直し）。
- 翻訳はしない。相手の名前は付けない（「相手1」が誰かは推測しない）。

## ふつうの使い方

1. 配布物では、展開したフォルダでモデル取得スクリプト（Windows は `download-models.ps1`、Linux は `download-models.sh`）を動かしてモデルを入れる（開発用の checkout でも同じ）。
2. `meeting-notes` を起動する（引数なしで窓が開く。Windows の開発用ビルドでは `app\target\release\meeting-notes.exe`、Linux では `app/target/release/meeting-notes`）。
3. 上の帯で、マイクと相手の音の機器名と音量の棒を確かめる（マイクに「無音」と出ていたらミュートを疑う）。
4. 会議が始まったら「開始」。左に文字起こしが流れる。
5. 終わったら「停止」。相手側の話者分け（下の「会議の後の話者分け」）が終わると、左の表示が「相手1」「相手2」…に置き換わる。右の「議事録を作る」を押すと議事録ができる（「会議中」を選んでいれば、会議中から右に途中版が出て、停止後に自動で清書される）。
6. 会議を分けたい時は、停止してからもう一度「開始」（会議ごとに別のフォルダになる）。

保存先は既定で `Documents/meeting-notes/<開始した日時>/`:

| ファイル | 中身 |
| --- | --- |
| `mic.wav` / `system.wav` | 自分の声／相手の音の録音 |
| `transcript.md` | 文字起こし（読む用） |
| `transcript.jsonl` | 文字起こし（時刻・話者つきのデータ） |
| `transcript.live.md` / `.jsonl` | 会議中の文字起こし（話者分けの前の版。話者分けをした時だけ） |
| `minutes.md` | 議事録（清書） |
| `minutes.<日時>.md` | 作り直す前の議事録（作り直すたびに前の版をこの名前で残す。日時は前の版を作った時） |
| `minutes.live.md` / `minutes.log` | 議事録の途中版と、Claude に送った記録（「会議中」の時） |
| `diarize.log` | 話者分けの進行と、失敗した理由（文字起こしの本文は書かない） |

## 実測（RTX 3080 / i7-10700 / RAM 32GB）

| 項目 | 値 |
| --- | --- |
| 本体のメモリ | 待機 約 0.24GB、録音中 約 0.46〜0.55GB で一定（2 時間分の音声で確認） |
| GPU のメモリ | 約 1.9GB（録音中だけ） |
| CPU（1 コアに対する %） | 待機 約 1%、録音中は平均 10% 前後（文字起こしの瞬間に 30〜40%） |
| 速さ | 2 時間分の音声を約 5 分で処理 |
| 表示の遅れ | 話し終わりから約 3〜4 秒（無音 3 秒で区切るため） |

2026-12-15 に Vulkan 版で確かめた値: 実際の会議録音の先頭 60 秒（発話 45.9 秒）の文字起こしは、初回が 22.4 秒、2 回目が 6.6 秒だった。モデルの読み込みは 3.0〜3.5 秒で、全体では初回 26.0 秒、2 回目 9.7 秒だった。別の実際の会議録音（約 29 分）では、相手側を 1 人と判定し、96 の発言に分けて文字起こしし直すまでが 164 秒だった。

同日に CPU 版（AVX2、4 スレッド）で同じ 60 秒の録音を確かめた。`large-v3` では文字起こしに 142.8 秒、全体で 145.5 秒かかった。`large-v3-turbo-q8_0` では 86.6 秒、全体で 87.6 秒だった。

物理コアが 8 つのこの PC では、`--threads 8` にすると速くなった。`large-v3` は文字起こしに 101.8 秒、全体で 104.5 秒だった。`large-v3-turbo-q8_0` は 58.9 秒、全体で 60.1 秒だった。`large-v3` の文字起こし結果は 4 スレッドと同じだった。窓を開く時は `meeting-notes.exe gui --threads 8` のように指定できる。それでも CPU 版は速さの余裕が小さいので、GPU を使えない環境では止まってから残りを処理する形になる。

2026-12-16 に CUDA 版の配布 zip を展開した実物で、同じ 60 秒の録音を確かめた。`large-v3` では初回も 2 回目も文字起こしに 3.6 秒で、全体では初回 10.0 秒、2 回目 6.7 秒だった。文字起こし結果は CPU 版と完全に同じだった。Vulkan 版とは 1 か所だけ語句が違った。

確認できていないこと: 文字起こしの精度を人が採点した値、本物の 2 時間会議、8 時間開いたままの動作。

## 構成

```
recorder/   C# (.NET 8) の Windows 用録音 exe（mn-recorder.exe）
            マイク -> mic.wav、スピーカー音のループバック -> system.wav（16kHz・モノ・16bit、同じ時計）
recorder-rs/ Rust の Linux 用録音コマンド（mn-recorder。PipeWire / PulseAudio）
app/        Rust のバイナリ meeting-notes
            gui（表示窓）/ record / transcribe / minutes。WAV を追記分だけ読み、VAD で発話を切り、whisper.cpp（CPU / Vulkan / CUDA）で文字起こし
models/     ggml モデル置き場（.gitignore）
```

録音部品は旧アプリ Amical-CallCapture（Amical のフォーク、MIT）の
`windows-helper/src/Services/MeetingRecording/` をコピーして流用している。
著作権表示は `recorder/LICENSE`（Naomi Chopra, Haritabh Singh）。

出力（会議フォルダ）:

- `mic.wav`, `system.wav`, `metadata.json`（recorder）
- `transcript.jsonl` — 1発話1行 `{"start":秒,"end":秒,"speaker":"自分"|"相手"|"相手1"…,"text":"..."}`
- `transcript.md` — `[HH:MM:SS] 自分: 本文`

## ビルド

前提（Windows）: Windows 11、.NET SDK 8、Rust（cargo）、VS2022 Build Tools（C++ と cmake）。.NET SDK はビルドにだけ使う。配布する Windows の録音 exe は自己完結なので、使う側に .NET ランタイムは要らない。

文字起こしのバックエンドは 3 通り。既定は CPU で、追加の SDK は要らないが遅い。`vulkan` は Vulkan SDK がビルドに必要で、実行には Vulkan に対応した GPU ドライバーが要る。`cuda` はビルドに CUDA Toolkit 12.x が必要で、NVIDIA 環境では一番速い。配布する CUDA 版には CUDA の DLL を入れるので、使う側に CUDA Toolkit は要らず、NVIDIA の GPU ドライバーだけが要る。

```powershell
# NuGet のキャッシュをプロジェクト内に置く（任意。git に載せない）
$env:NUGET_PACKAGES = "$PWD\.nuget"

# 録音 exe
cd recorder
dotnet build -c Release -o bin          # -> recorder/bin/mn-recorder.exe

# 文字起こし（CPU）
cd ..\app
$env:WHISPER_DONT_GENERATE_BINDINGS = "1"   # libclang 無しで通すため（下の注意を参照）
cargo build --release                    # -> app/target/release/meeting-notes.exe

# GPU を使う時は機能を明示する
cargo build --release --no-default-features --features vulkan
cargo build --release --no-default-features --features cuda
```

Vulkan ビルドは、Visual Studio の C++ 環境と Ninja を読み込んだ上で `CMAKE_GENERATOR=Ninja` にする必要がある。配布用スクリプト（下）はこの準備を自動で行う。

検証は `app/` で `$env:WHISPER_DONT_GENERATE_BINDINGS = "1"` を設定した PowerShell から `cargo test --no-default-features` を行う。recorder はリポジトリの根で `dotnet build recorder/mn-recorder.csproj -c Release` を行う。

Linux のビルドと検証は Ubuntu 24.04 以降で行う。Rust（cargo）と C/C++ のビルド道具、cmake、pkg-config が必要で、画面の実行には X11 か Wayland、録音には PipeWire か PulseAudio が要る。`app/` で `cargo test --no-default-features`、`recorder-rs/` で `cargo test` を行う。配布物は `sh packaging/build-release-linux.sh` で作る。Linux 版の文字起こしエンジンは CPU だけで、backend-dl 方式により x64 の baseline と SSE/AVX などの variant から起動時に使える一番速いものを選ぶ。

モデルは `packaging/download-models.ps1` で `models/` に入る（git に載せない。サイズと SHA-256 を確かめ、正しいファイルが既にあれば飛ばす）:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\download-models.ps1
```

入るもの:

- `models/ggml-large-v3.bin`（約3.1GB。<https://huggingface.co/ggerganov/whisper.cpp>）
- `models/ggml-silero-v5.1.2.bin`（約0.9MB。<https://huggingface.co/ggml-org/whisper-vad>）
- `models/diarize/speech.dll`（<https://github.com/nyosegawa/speech.cpp/releases> の `speech-0.11.0-windows-x64-vulkan.zip` の中）
- `models/diarize/Nemotron-3-Diarization-99M-Q8_0.gguf`（約106MB。<https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF>）
- `models/diarize/LICENSE.OpenMDW-1.1` と `models/diarize/README-Nemotron-3-Diarization.md`（Nemotron 3 Diarization の再配布に必要なライセンスと由来の説明）

`models/ggml-large-v3-turbo-q8_0.bin`（約0.9GB）を速さ優先で選べる。`download-models.ps1 -WhisperModel large-v3-turbo-q8_0` で入る。`large-v3-turbo`（約1.6GB）も選べる。turbo 系は速いが精度は下がる。複数の whisper モデルが並ぶ時は `large-v3` を優先するので、turbo 系を使う時は `--model` か `MN_MODEL` で指定する。

注意（whisper-rs-sys の差し替え）: `whisper-rs-sys` の通常ビルドは libclang（bindgen）を要求する。この PC には無く、
入れない方針なので、同梱の `bindings.rs`（Linux 用に生成されたもの）を使う。そのままでは Windows で通らないため、
`app/vendor/whisper-rs-sys/` に写しを置き、(1) glibc 型のサイズ検査 3 か所を削除、(2) enum の型 `c_uint` を `c_int` に変更、
(3) Windows の Vulkan ビルドで入れ子の shader ビルドが壊れる点を修正、(4) Vulkan の FFI 宣言を足し、(5) 配布ビルドでは MSVC ランタイムを静的に結び付け、(6) Visual Studio 向けの Release ビルドで最適化が外れる点を修正、(7) backend を DLL として起動時に読む GGML_BACKEND_DL に対応、
した上で `[patch.crates-io]` で使っている。CPU だけを libclang がある環境でビルドするなら、vendor と patch を消して普通に `cargo build` でもよい。

## 配布用の包みを作る

`packaging/build-release.ps1` が、録音 exe の自己完結単一ファイル、本体 exe、CPU と Vulkan の文字起こしエンジン DLL、利用者向けの短い README、プロンプト、モデル取得スクリプト、アプリと部品のライセンス文（`LICENSE.txt`、`THIRD-PARTY-NOTICES.txt`、`licenses/` フォルダ）を本体 zip にまとめる。CUDA のエンジン DLL と NVIDIA の DLL・ライセンス文は、別の CUDA パック zip にまとめる。モデル自体は入れない。利用者は本体 zip を展開した後で `download-models.ps1` を実行する。`THIRD-PARTY-NOTICES.txt` は `packaging/generate-notices.ps1`（cargo-about）で `app` の依存から再生成する。無いと配布スクリプトは止まり、`app/Cargo.lock` より古いと警告を出す。

```powershell
# 本体 zip と CUDA パック zip の両方。Vulkan SDK が `C:\VulkanSDK` に無い時だけ、先に VULKAN_SDK を指す
# $env:VULKAN_SDK = "C:\VulkanSDK\1.4.363.0"
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build-release.ps1

# 片方だけ作る時
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build-release.ps1 -Part core
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\build-release.ps1 -Part cuda-pack
```

Linux の配布物は `packaging/build-release-linux.sh` が作る。出力は `dist/meeting-notes-linux-x64/` と `dist/meeting-notes-v<版>-linux-x64.tar.gz`。CPU のエンジンの shared library、録音コマンド、プロンプト、モデル取得スクリプト、利用者向け README、ライセンス文を入れる。Linux 版のモデル取得は `download-models.sh` で、既定では速さ優先の `large-v3-turbo-q8_0`（約 0.9GB）を入れる。CPU だけでは文字起こしに実時間の数倍かかることを利用者向け README に明記する。

出力は `dist/meeting-notes-windows-x64/`、`dist/meeting-notes-cuda-pack-windows-x64/` と、それぞれに対応する zip。CPU のエンジンは x64 の baseline と SSE/AVX などの variant 別 DLL に分かれ、起動時に使える一番速いものを選ぶ。本体は MSVC ランタイムを静的に結び付けるので、Visual C++ Redistributable は要らない。本体 zip には CUDA の DLL を入れない。CUDA パックには `ggml-cuda.dll`、`cudart`、`cublas`、`cublasLt` の DLL と NVIDIA のライセンス文を入れる。`cublas64_12.dll` は `cublasLt64_12.dll` を参照するので、CUDA 12 では `cublasLt` を省けない。`nvcuda.dll` は NVIDIA ドライバーの一部なので zip に入れない。CUDA パックを使う PC には NVIDIA の GPU ドライバーが必要で、CUDA Toolkit は要らない。ドライバーは CUDA 12.x に対応する 528.33 以降を対象にし、最新版を推奨する。CUDA を含む初回ビルドは 30 分以上かかることがある。2 回目以降は、変更がなければ数秒で済む。

自分用と配布用は分ける。自分用は `app/target/` にビルドし、exe の隣の `meeting-notes.json` に自分の保存先や Claude 作業フォルダを書いてよい（このファイルがユーザーごとの設定より先に読まれる）。配布用は `packaging/build-release.ps1` が `app/target-dist-unified/` にビルドし、`dist/` に本体・recorder・プロンプト・モデル取得スクリプト・必要なライセンス文を入れる。CUDA の部品は CUDA パックに入る。自分用の設定ファイルとモデルは入らない。自分用に CUDA を使う時は、配布用スクリプトではなく `cargo build --release --no-default-features --features cuda` を `app/` で実行する。

## リリースを登録する

`packaging/publish-release.ps1` が、`dist/` の Windows 本体 zip・CUDA パック zip・Linux tar.gz の確認、`SHA256SUMS.txt` の作成、タグ付け、GitHub Releases への登録をまとめて行う。`-NotesFile <ファイル>` を付けるとリリース文をそのファイルから読む。`-DryRun` を付けると、実行するコマンドを表示するだけで、タグもリリースも作らない。`-DryRun` を外すと、その場で公開される。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\publish-release.ps1 -Version 0.1.0 -DryRun
```

公開するコミットは先に push しておく（スクリプトは push しない）。コミットしていない変更がある時、同じタグがある時、`gh` にログインしていない時、書き込み権限が無い時は止まる。

## コマンドラインと録音部品（詳細）

```powershell
# 会議を録りながら文字起こし。Ctrl+C で録音を止め、残りを処理して終わる（もう一度 Ctrl+C で即中断）
app\target\release\meeting-notes.exe record --out D:\meetings\2026-11-14-xxx

# 録音済みフォルダ（mic.wav + system.wav）を文字起こし（検証用）
app\target\release\meeting-notes.exe transcribe --dir D:\meetings\2026-11-14-xxx

# 会議の後の話者分けだけをやり直す（古い会議にも使える）。何度やっても会議中の版から作る
app\target\release\meeting-notes.exe diarize --dir D:\meetings\2026-11-14-xxx
```

モデル・recorder は exe の近く（親フォルダをさかのぼる）から自動で探す。`--model` / `--vad-model` / `--recorder`
（環境変数 `MN_MODEL` / `MN_VAD_MODEL` / `MN_RECORDER`）で指定もできる。

recorder 単体: `mn-recorder.exe --out <フォルダ>`。標準入力に `stop`（または EOF、Ctrl+C）で終了。
標準出力は 1行1JSON（`started` / 1秒ごとの `status`（`receivingAudio`・書いたバイト数）/ `stopped` / `error`）。

再接続（recorder）: マイク・system のどちらでも、機器の無効化・切断・既定機器の変更（`0x88890004` 等）で止まったら、
そのストリームだけを自動で開き直して同じ WAV に書き続ける。開き直すまでの空白は時計に合わせて無音で埋まるので、
2本の長さはずれない。機器は最初と同じ選び方（実際に鳴っている出力 → 既定）で選び直し、ループバックの無音再生も新しい機器に付け直す。
機器が無い間は 0.5→1→2→4→5 秒おき（以後 5 秒おき）に再試行し、録音全体は止めない。
既定の出力/入力機器が変わった時は（IMMNotificationClient）、止まる前に新しい機器へ付け替える。
古いキャプチャ・機器・購読は再接続のたびに解放する。標準出力には `{"type":"reconnecting","stream":"system","reason":"..."}` と
`{"type":"reconnected","stream":"system","device":"..."}` が出る（`event` キーも同じ値）。`status` の各ストリームに `reconnects`（回数）と
`reconnecting`（再接続中か）が付く。試験用: 環境変数 `MN_INJECT_FAIL=system:20,mic:30`（開いた N 秒後に同じ失敗を起こす）、
`MN_INJECT_NODEVICE=12:30`（その秒数の間は system の機器が無いことにする）。

機器の指定（recorder）: `--mic <指定>` / `--system <指定>` は、`@auto`（既定。省略と同じ）、`@communications` / `@multimedia` / `@console`、
機器の ID（`--list-devices` の `id`。`{0.0.1.00000000}.{guid}` の形）、機器の名前（完全一致 → 部分一致）のどれでもよい。
指定した機器が無い・有効でない（未接続・無効・名前違い・ID 違い）時は、エラーにせず**警告を出して自動の選び方に落とす**
（stderr に `WARNING ...`、`started` の `issues` に `{"stream":"mic","code":"device-fallback","message":"..."}`）。録音は止まらない。
自動の選び方: マイクは通話用の既定 → 既定 → console。スピーカー音は実際に鳴っている出力機器 → 通話用の既定 → 既定。

機器の一覧（recorder）: `mn-recorder.exe --list-devices [--levels <ミリ秒>]`。録音せず、標準出力に JSON を 1 行出して終わる
（`type` の行は出さない。失敗時は `{"type":"error","message":"..."}` と終了コード 1）。全部の機器（有効・無効・未接続・未使用の過去の機器）を
出すので、画面側は `state == "active"` で絞る。`state`: `active` / `disabled` / `unplugged` / `notpresent`。`muted`（機器のミュート）・
`volume`（0.0〜1.0）・`channels`・`sampleRate` は有効な機器だけ入り、読めなければ `null`。`auto` は指定なしで今選ぶ機器
（`reason`: `playing` = 鳴っている出力 / `communications-default` / `multimedia-default` / `console-default` / `first-active`）。
`--levels` を付けると有効な全機器を同時に指定時間だけ測り（最大 30000）、`peak`（0.0〜1.0）を足す。マイク（入力）は実際に短く開いて
届いたサンプルの最大値（`peakSource:"capture"`、`peakBytes` = 届いたバイト数。0 なら何も届いていない）、スピーカー（出力）は
機器のメーター（`peakSource:"meter"`。何も再生しない）。`--levels 800` で約 2.2 秒、無しで約 1.5 秒。

```json
{"capture":[{"id":"{0.0.1.00000000}.{…}","name":"マイク (USB ヘッドセット)","state":"active","isDefault":true,"isDefaultCommunications":true,"muted":false,"volume":0.9412,"channels":1,"sampleRate":48000,"peak":0,"peakSource":"capture","peakBytes":153600,"peakError":null}],
 "render":[{"id":"{0.0.0.00000000}.{…}","name":"スピーカー (USB ヘッドセット)","state":"active","isDefault":false,"isDefaultCommunications":true,"muted":false,"volume":0.8,"channels":8,"sampleRate":48000,"peak":0,"peakSource":"meter","peakBytes":null,"peakError":null}],
 "auto":{"mic":{"id":"{0.0.1.00000000}.{…}","name":"マイク (USB ヘッドセット)","reason":"communications-default"},
         "system":{"id":"{0.0.0.00000000}.{…}","name":"スピーカー (USB ヘッドセット)","reason":"communications-default"}},
 "levelsMs":800}
```
（`--levels` なしでは `peak` 系の項目は出ない。日本語は `\uXXXX` で出る。上は読みやすく省略・整形した例。）

音量の棒用（recorder）: `mn-recorder.exe --watch-levels [--mic <id|名前|@auto>] [--system <id|名前|@auto>] [--interval <ms>]`。
`--list-devices --levels` のくり返し呼び出しの代わり。起動時に 1 回だけ機器を決めて開き（指定が無ければ自動の選び方）、開いたまま
`--interval`（既定 150、最小 50）ごとに 1 行 1 JSON を出し続ける。機器の列挙は起動時と再試行時だけ。
最初の 1 行 `watching`（選ばれた機器。指定が無い・無効だった時は警告つきで自動に落とし `issues` に入る）、以後 `levels`:

```json
{"type":"watching","mic":{"id":"{0.0.1.00000000}.{...}","name":"マイク (...)","reason":"communications-default"},"system":{"id":"{0.0.0.00000000}.{...}","name":"スピーカー (...)","reason":"requested"},"intervalMs":150,"issues":[{"stream":"mic","code":"device-fallback","message":"..."}]}
{"type":"levels","mic":{"id":"...","name":"...","peak":0.0123,"muted":false,"receiving":true},"system":{"id":"...","name":"...","peak":0,"muted":false}}
```

- `peak` は直前の区間の最大値（0.0〜1.0）。マイクは実際に取り込んで測り（`receiving` = 直近 0.5 秒にデータが届いた）、スピーカーは機器のメーターを 25ms ごとに読んだ最大値（ループバックは開かず、何も再生しない）。`muted` は機器のミュート（読めなければ `null`）。機器が無い間・開き直し中は `peak`/`muted` が `null`。機器が見つからない側のオブジェクトは `null`。
- 終了: 標準入力に `stop`、標準入力が閉じた時（親が落ちた時もこれで終わる）、Ctrl+C。終了時に機器を閉じる。`watching` の機器が無効になった・既定の機器が変わった（自動の時）時は、3 秒おきの確認で閉じて開き直す。
- 負荷（実測）: 1 コアの約 0.3〜0.8%、WS 約 36〜39MB・private 約 8〜9MB で、30 分動かしても増え続けない（行は使い回しのバッファに組んで出力し、1 分おきに GC を 1 回走らせて頭打ちにしている）。診断: 環境変数 `MN_WATCH_DIAG=1`（`2` も同じ）で 1 分おきに stderr へ `[diag] priv=… managed=… gc0=…` を出す（既定では出さない）。`--out` の録音と同時に動かしても互いに壊れない（画面は録音中には呼ばない方針）。

## 表示窓と議事録づくり（app）

```powershell
app\target\release\meeting-notes.exe            # 引数なし = 窓を開く（`gui` と同じ）
app\target\release\meeting-notes.exe minutes --dir <会議フォルダ>   # 議事録だけ作る
```

窓（案 B「議事メモ」: 明るい配色、発話ごとに話者色の細い縦線）:

- 上の帯（全幅）: 左に 開始／停止（1 つのボタン）・経過時間（録音中は赤い点と赤字）・処理中／完了の小さな札、右端に小さな「手前」（常に手前に表示。押すと色が付く）と「フォルダ」（ツールチップに開く先のフルパス）。幅 800px 以上ではこの 2 つの間に、**機器の 2 行**（下）を置く。狭い時は機器の 2 行が、開始・時間・手前・フォルダの行の下に全幅で出る（手前・フォルダが入らない幅では、その 2 つだけ右寄せで別の行になる）。
- **機器の 2 行**（常時表示。箱・影なし）: 「● 自分　機器名　[棒]」「● 相手　機器名　[棒]」。機器名は「自動 · 今選ばれる機器名」の形（薄い色で続く）。長い名前は「…」で切り、全文はツールチップ。棒は 9 マス（音量に応じて左から緑、高い所 2 つは黄。−60〜0 dB。ほぼ無音（−55 dB 未満）は全部灰色）で、マイクが 3 秒以上ほぼ無音なら棒の左に小さく「無音」。
  - **機器を選ぶ**（録音していない時）: 機器名（右に薄い小さな三角。マウスを乗せると薄い地）を押すと、その場に白い一覧が開く（「自動」＋ active な機器。既定・ミュートは名前の右に薄く）。選ぶと一覧が閉じて表示が変わる。Esc か外側のクリック（背景の上で押して離した時）でも閉じる。録音中は三角を出さず、押しても開かない（ツールチップ「次の開始から変えられます」）。選んだ機器は **ID** で設定ファイルの `mic_device` / `system_device`（`"@auto"` か ID。表示用の名前は `mic_device_name` / `system_device_name`）に保存され、次の「開始」から recorder の `--mic` / `--system` に渡る。保存した ID が一覧に無い時は、警告の箱に「前に選んだマイクが見つかりません。自動で選びます」と出る（録音は recorder が自動に落ち、開始時の `device-fallback` も警告に出る）。
  - **棒の元**（待機中・完了後）: アプリを開いている間ずっと、**`mn-recorder --watch-levels --mic <選択> --system <選択> --interval 150`** を 1 つだけ動かし、流れてくる `peak` で更新する（選んでいる機器だけ。約 1% の CPU）。機器を選び直すとその 1 つを止めて、新しい選択で起動し直す。`watching` の `issues` に `device-fallback` があれば「見つかりません。自動で選びます」を出す。機器の一覧（ミュート・既定の印）は `--list-devices`（`--levels` なし、1 回で約 1 CPU 秒）を起動時に 1 回、一覧を開いた時に前回から 10 秒以上たっていれば 1 回呼ぶだけで、定期の呼び直しはしない。窓を最小化している間は watch を止め、戻すと起動し直す（最小化が本体に伝わった時だけ）。
  - 棒は、上がる時はすぐ、下がる時は 1 回につき 4 dB ずつ。本体側で滑らかにし、表示が約 1 dB 動いた時か「ほぼ無音」の状態が変わった時だけ再描画する（無音が続けば描かない。「無音」の表示は 3 秒後に 1 回だけ起こして出す）。
  - 「開始」を押した時・窓を閉じた時は、`--watch-levels` を止める（標準入力に `stop`、2.5 秒待っても終わらなければ kill）。「開始」では止まったのを確かめてから録音用の recorder を起動する（機器の取り合いにならない）。録音が終わると watch をまた起動する。本体が強制終了しても、標準入力が閉じるので `--watch-levels` は自分で終わる。**録音中は `--list-devices` も `--watch-levels` も呼ばない**。代わりに、recorder が書いている `mic.wav` / `system.wav` の最後の約 0.4 秒を読んで（機器は開かない）約 1 秒ごとに棒を更新する。録音中の機器名は recorder の `status` の値。
  - 機器名のツールチップ・ラベルのツールチップ（「自分のマイク」「相手の音（PC から出る音）」）がある。
- 警告は帯の下に全幅の黄色い箱で出す。音が来ない時は、どちら側の話かともう片方は無事なことが分かる文にしている（例:「自分のマイクが無音です（ミュートになっていませんか）。相手の声は録れています」「相手の音（PC から出る音）が来ていません。自分の声は録れています」「自分のマイクも相手の音も来ていません」）。ほかに録音の失敗・再接続中・文字起こしの遅れ・議事録の更新の失敗。
- **広い窓（幅 700px 以上。既定 920×680）は左右 2 列**: 左が「文字起こし」、右が「議事録」で、同時に見られる。間の細い線をドラッグすると幅を変えられ、各列は独立に縦スクロールし、それぞれの右端で折り返す。**狭い窓（幅 670px 未満）は「文字起こし｜議事録」のタブ 1 列**（会議の画面の横に細く置く用）。境目はヒステリシス（670〜700px）でちらつかない。
- 各列の一番上に見出し行が 1 行だけあり、操作はそこに集めてある。
  - 文字起こし: 右端に「コピー」。
  - 議事録: 見出しの右に切り替え「会議中｜終了後」（`minutes_mode` の `live`／`after`。ツールチップで補足）、右端に「コピー」「開く」「作り直す」（中身がある時だけ。「開く」「作り直す」は清書ができた後）。見出しの下に今の作り方（`minutes_engine`）の短い表示と、更新状態（更新中・最終更新・次の更新まで n 秒）が薄く 1 つずつ出る。作り方の切り替えは、窓の右上の「設定」で行う。
  - 「議事録を作る」は、停止して処理が終わった後（まだ清書が無い時）だけ、議事録の列の中央に出る。作成中は同じ位置が「作成中…」。清書ができるとタブ表示の時は「議事録」のタブに小さな点が付く。
- 文字起こしは直近 500 行まで（全文は `transcript.md`）。新しい行へ自動で追いかけるが、上へ戻して読んでいる間は止まり、一番下に戻ると再開する。議事録は途中版（会議中）または清書（完了後）の Markdown（見出し・箇条書き（2 段まで）・太字。表は 1 行ごとのカードに直して縦に並べる）。
- 折り返しは自前（`break_lines`）: 表示幅と文字幅を測って行を切り、行頭に来てはいけない文字（。、）」…ー・小さい仮名など）は直前の文字と一緒に次の行へ送り、行末に来てはいけない開き括弧も次の行へ送る。長い英数字・URL は端で途中から折る。結果は（本文・幅・文字サイズ）ごとに覚え、幅が変わった行だけ切り直す（覚える量は最大 1600 件）。
- **コピー**: (1) 文字起こし・議事録の本文はマウスでなぞって選択でき、Ctrl+C でコピーできる（折り返しで入れた改行はコピーした文字列から取り除く＝元の 1 文に戻る）。(2) 発話の上で右クリック →「この発言をコピー」（本文だけ）「時刻と話者つきでコピー」（`[00:14:22] 自分: 本文`）。議事録の上で右クリック →「議事録をすべてコピー」（Markdown の原文）。(3) 各見出し行の「コピー」: 文字起こしは会議フォルダの `transcript.md` の全文（画面の 500 行ではなくファイル。押した時だけ読む）、議事録は表示中の Markdown の原文。押すと 1.5 秒だけ「コピーしました」に変わる。
- 「フォルダ」は、会議があればその会議のフォルダ、まだ開始していなければ保存先（meetings フォルダ）を Explorer で開く。パスは絶対パス・区切り `\`・`\\?\` の接頭辞なしに整えて渡す（`/` 区切りの保存先でも開く）。無い場合は作り、作れなければ存在する一番近い親を開く。開けない時だけ警告に出る。「開く」（`minutes.md`）は既定のアプリで開く。
- 「設定」（「フォルダ」「手前」の隣）は、議事録を作る AI とモデルの設定画面を窓の中に開く。変えられるのは、作り方（`minutes_engine`）、Claude Code / Anthropic で使うモデル（最終議事録は `minutes_model`、会議中の途中版は `live_model`）、OpenAI 互換の接続先（`openai_base_url`）とモデル（`openai_model`）。OpenAI 互換のモデル名は、API キーと接続先がそろった時に `<base URL>/models` から取った一覧から選べる。手入力もでき、一覧に無い名前も使える。読み込めない時は preset に合う既定名が入る。API キーは選んだエンジンに応じた入力欄に入れる（目隠し表示が既定で、「見る」で一時的に見える。空にして保存すると設定ファイルから消える）。「保存」で 7 つのキーをまとめて 1 回書き込む（他のキーは変えない）。「やめる」・Esc・外側のクリックは保存しない。モデル名の空欄や `http(s)://` で始まらない base URL は保存せず理由を出す。`http://` の外部サーバーには、API キーが暗号化されず見える危険の注意を出す（ローカルサーバーは対象外）。保存した内容は動いている議事録スレッドにも渡るので、会議の途中でも次の更新・清書から使われる。
- 窓を閉じる／停止すると recorder を止め、残りを文字起こししてから自動で閉じる（閉じる操作では議事録の清書は作らない）。その途中でもう一度閉じると「残りの文字起こしを待たずに終了しますか？」と聞き、「すぐ終了」でその場で終わる（WAV は残る。recorder は標準入力が閉じて自分で終わる）。文字起こしが止まった時（モデルを読めない・10 回続けて失敗）は録音を続け、警告に出す。1 発話だけの失敗は飛ばして続ける。片方の WAV が 30 秒たってもできない時は警告を出し、できしだい文字起こしする。「開始」で `<保存先>/<YYYY-MM-DD_HHMMSS>/` を作り、そこへ録る。完了後にもう一度「開始」すると新しい会議になる。
- 待機中は再描画しない。録音中はイベントと 1 秒ごと（議事録の更新中・「コピーしました」の表示中も同じ）だけ。

保存先の既定は `Documents/meeting-notes`（ユーザーのホームが分からない時は exe の隣の `meetings`）。変える方法は `--meetings-dir` か設定ファイル。
設定ファイルは `MN_CONFIG`、exe の隣の `meeting-notes.json`、ユーザーごとの `%LOCALAPPDATA%\meeting-notes\meeting-notes.json`、今のフォルダの `meeting-notes.json` の順に探す。全項目が省略可:

```json
{ "meetings_dir": "D:/meetings", "minutes_model": "claude-sonnet-5-5", "minutes_timeout_secs": 900,
  "mic_device": "@auto", "mic_device_name": "", "system_device": "@auto", "system_device_name": "",
  "minutes_mode": "after", "minutes_engine": "cli", "openai_base_url": "https://api.openai.com/v1", "openai_model": "gpt-4o-mini",
  "live_model": "claude-haiku-5-5", "live_interval_secs": 180, "live_timeout_secs": 240,
  "claude_cwd": "C:/Users/me/AppData/Local/meeting-notes/claude-cwd", "claude_path": "claude", "always_on_top": false, "max_screen_lines": 500 }
```

recorder は `--recorder` / `MN_RECORDER` で差し替えられる（検証用に別の録音 exe へ差し替えられる）。recorder の標準出力のうち
`reconnecting` / `reconnected` は「再接続中」の表示に使い、知らない event やキーは無視する。

### 議事録の作り方（2 通り。窓の切り替えで選ぶ）

| 設定 `minutes_mode` | 画面の名前 | Claude に送る時機・内容 |
| --- | --- | --- |
| `"after"`（既定） | 終わってから作る | 会議中は何も送らない。停止後に「議事録を作る」を押した時だけ、全文から `minutes.md` を作る。 |
| `"live"` | 会議中に作る | `live_interval_secs`（既定 180、最小 5）ごとに、新しい発話があれば、「今までの議事録（途中版）」と「前回以降に増えた文字起こし」だけを送り、返ってきた全文で `minutes.live.md` を上書きする（全文の文字起こしは送り直さない）。停止して残りの文字起こしが終わったら、全文から清書を 1 回自動で作り `minutes.md` に保存する。 |

- 既定が「終わってから作る」なのは、知らないうちに会議の中身が外へ送られないようにするため。切り替えは録音中でもでき、選んだほうは設定ファイルの `minutes_mode` に保存されて次回も使われる（書く先は読み込んだ設定ファイル、無ければ `MN_CONFIG`、それも無ければユーザーごとの `%LOCALAPPDATA%\meeting-notes\meeting-notes.json`。他のキーは変えない）。
- 途中で「会議中に作る」へ切り替えると、そこまでの未送信分をまとめて 1 回送ってから、間隔ごとの更新に入る。「終わってから作る」に戻すと更新は止まる（未送信分は残り、また切り替えると送る）。
- 途中更新の失敗・時間切れ（`live_timeout_secs`、既定 240）は画面の警告に短く出るだけで、録音と文字起こしは止まらない。送れなかった分は失われず、次の回にまとめて送る。清書が失敗した時は途中版が残り、議事録タブの「議事録を作る」で作り直せる。
- モデル: 途中更新は `live_model`（既定 `claude-haiku-5-5`）、清書と手動の「議事録を作る」は `minutes_model`（既定 `claude-sonnet-5-5`）。
- 途中版の議事録が 2 万文字を超えると警告だけ出す。清書で文字起こしが 10 万文字を超えても警告だけ（分割はしない）。
- 議事録の呼び出しは `app/src/live.rs` の 1 本のスレッドだけ（同時に 1 つまで）。録音・文字起こしとは別スレッドで、受け渡しは有界チャンネル（命令 4・結果 64）。このスレッドは `transcript.jsonl` を自分で読み、前回送った位置（バイト）から後ろの完結した行だけを取る。各回の送信文字数は会議フォルダの `minutes.log` に残る。
- 窓を閉じる時は、動いている呼び出し（`claude` または API の通信）を止めてから終わる。

### 議事録のエンジン（Claude Code / Anthropic API / OpenAI 互換 API。別の切り替え）

`minutes_mode` が「いつ送るか」なのに対し、`minutes_engine` は「何で作るか」。窓の右上の「設定」か、設定ファイル・`minutes --engine` で選ぶ。選んだほうは `minutes_engine` に保存される。

| 設定 `minutes_engine` | 画面の名前 | 動かし方・課金 |
| --- | --- | --- |
| `"cli"`（既定） | Claude Code | `claude -p`（Claude Code CLI）を呼ぶ。ログイン済みのサブスクリプションを使い、従量課金は発生しない。 |
| `"api"` | Anthropic | Anthropic の Messages API を直接呼ぶ。使った分だけ課金される（「会議中」モードでは更新のたびに課金対象の呼び出しになる）。 |
| `"openai"` | OpenAI互換 | OpenAI 互換の Chat Completions API を呼ぶ。OpenAI・Gemini・OpenRouter・ローカルの互換サーバーなど、`openai_base_url` で差し替えられる。使った分だけ課金される（ローカルサーバーは課金なし）。 |

- API のキーは実行のたびに読む。環境変数（Anthropic は `ANTHROPIC_API_KEY`、OpenAI 互換は `OPENAI_COMPAT_API_KEY`）が入っていればそれを使い、無ければ設定ファイル（`anthropic_api_key` / `openai_compat_api_key`。設定画面の入力欄に入れたもの）を使う。コマンドライン引数・`minutes.log`・zip・git のどこにもキーは出さない（エラーの文言にもキーは出ない）。Linux では設定ファイルの権限を持ち主だけ（600）に保つ（書き込みのたび、および読み込み時に直す）。
- キーを入れても API の作り方を選ぶまでは使わない（`cli` では今までどおり子プロセスから外す）。API を選んだのにキーが無いと「API キーがありません」と出て、設定画面と環境変数の両方の入れ方を書く。
- 時間切れは `minutes_timeout_secs` / `live_timeout_secs` を使い回す。応答の上限は 16384 トークン。
- エラーはキー未設定・通信の失敗・API のエラー（HTTP の番号つき。401 はキー違い、429 は利用上限、5xx は相手側の不調の目安）を分けて、次に何をすればよいか日本語で出す。
- CLI: `meeting-notes minutes --dir <会議フォルダ> --engine openai`（`cli`・`api` も選べる。省略時は設定ファイル、それも無ければ `cli`）。
- 実装は `app/src/minutes.rs`。HTTP は `ureq` + Windows 付属の Schannel（native-tls。OpenSSL も rustls も使わず、新しい DLL は増えない）。Anthropic と OpenAI 互換は通信まわりを共有する。

`api`（Anthropic）なら、これだけで動く:

- 環境変数 `ANTHROPIC_API_KEY` に Anthropic のキーを入れ、作り方を Anthropic にする。
- モデルは `minutes_model` / `live_model` の値をそのまま API の `model` に渡す。

`openai` は接続先とモデルを設定画面か設定ファイルで変える（途中更新と清書で同じモデルを使う。`openai_base_url` の末尾に `/chat/completions` を付けて POST する）:

| サービス | `openai_base_url` | `openai_model` の例 | 環境変数 `OPENAI_COMPAT_API_KEY` |
| --- | --- | --- | --- |
| OpenAI | `https://api.openai.com/v1`（既定） | `gpt-4o-mini` | OpenAI の API キー |
| Gemini | `https://generativelanguage.googleapis.com/v1beta/openai` | `gemini-3.5-flash` | Gemini の API キー |
| OpenRouter | `https://openrouter.ai/api/v1` | `anthropic/claude-sonnet-4.5` など | OpenRouter の API キー |
| ローカルの互換サーバー | 例: `http://127.0.0.1:8080/v1` | サーバーのモデル名 | 認証が要らなければ任意の値 |

- 応答の本文は `choices[0].message.content` を読む。ストリーミングや reasoning など provider 固有の機能は使っていない（どこでも動く最小の形）。設定画面のモデル一覧は `<base URL>/models` を GET して `data[].id` を読む。Gemini の接続先では、返ってくる `models/` の接頭辞を外して表示する（chat completions に渡す名前に合わせる）。キーは `Authorization: Bearer` でその接続先にだけ送る。一覧は文章を作れるモデルに絞る。Gemini ではまずネイティブの `/v1beta/models` を `x-goog-api-key` ヘッダで取り（同じ接続先のホストにだけ送る）、`supportedGenerationMethods` に `generateContent` を含むものだけにする。埋め込み・画像生成・音声の専用モデル（TTS などは generateContent 対応でも専用）は、名前に `embed`・`tts`・`image`・`imagen`・`nano-banana`・`lyria`・`veo`・`audio`・`transcribe`・`whisper`・`dall-e`・`moderation`・`speech` を含むものとして外す。ネイティブの API が取れない時は OpenAI 互換の一覧に名前の絞り込みだけをかける。Gemini 以外の接続先でも同じ名前の絞り込みをかける（OpenAI 互換の一覧には能力の情報が無いため）。

`claude` の呼び方（engine が `cli` の時。途中更新・清書・CLI 共通。`app/src/minutes.rs`）:

```
claude -p --model <モデル> --tools "" --setting-sources "" --max-turns 1 --output-format text
       --no-session-persistence --disable-slash-commands --strict-mcp-config --system-prompt <プロンプト>
```

- 入力は標準入力。ツールなし・1 回の応答で終わる・設定ファイルや CLAUDE.md を読まない。作業フォルダは中立の `claude_cwd`。既定は `%LOCALAPPDATA%\meeting-notes\claude-cwd` で、会議フォルダやリポジトリの CLAUDE.md が混ざらない場所にする。
- ログイン済みのサブスクを使う（Anthropic の API は直接呼ばない）。`ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` は子プロセスの環境から外す。コンソール窓は出さない。
- プロンプト: 清書は `app/prompts/minutes.md`、途中更新は `app/prompts/minutes_live.md`（読めなければ exe に組み込んだ同じ文面）。直せば次回から効く。
- 時間切れ（清書は `minutes_timeout_secs`、既定 900 秒）・起動失敗・claude の失敗は画面（CLI では標準エラー）にメッセージを出す。
- 文字起こしの whisper モデルは、停止後の処理が終わって解放されてから清書を呼ぶ。
- 出力の見出し: 要約 / 話題ごとの要点 / 決定事項 / 宿題（誰が・何を・いつまで）/ 未決の点・次回に持ち越すこと。
- CLI: `meeting-notes minutes --dir <会議フォルダ>` は今までどおり（全文から `minutes.md` を作る。`--engine api` / `--engine openai` で API 呼び出しに切り替えられる）。

検証用の隠しオプション（`gui`）: `--demo`（作り話の行を流し、`transcript.jsonl` にも書く。速さは環境変数 `MN_DEMO_LPS`＝1 秒あたりの行数）、`--auto-start`、`--auto-stop-secs`、`--auto-mode live|after --auto-mode-secs N`（切り替えを再現）、`--shot <png> --shot-after <秒> --shot-size 440x680`、`--selftest-copy drag|line|meta|text|min|folder|folder-done`、`--auto-start-delay-secs N` / `--open-devices` / `--pick-system <名前の一部>` / `--pick-mic <名前の一部>` / `--auto-close-secs N`（機器の表示の確認用）（選択ドラッグ・右クリック項目・各ボタンと同じ処理を呼ぶ検証用）、`--scene <名前> --scene-dir <作り話のフォルダ>`（固定の画面状態を撮る）、`--open-settings`（設定画面を開いた状態で始める。`--scene` や `--shot` と一緒に使える）、`--openai-list-open`（OpenAI 互換のモデル一覧を開いたままにする。画面撮影用）。

## メモリの方針

- 録音側: 旧アプリの設計のまま。WASAPI のコールバックは有界キューに入れるだけで、書き出しは別スレッド。5秒ごとにヘッダ更新。
- 文字起こし側は WAV を丸ごと読まない。64KiB ずつ「追記分だけ」読む（tail）。
- 音声は 1 本あたり「処理待ちバッファ」1つだけ（発話の途中を含め最大約35秒 = 約2MB）。切り出した発話は処理したら捨てる。
- 発話の受け渡しは有界チャンネル（`QUEUE_CAP` = 4 発話、1発話は最大30秒 = 約2MB）。
  さらに2本の時間順を揃えるための保留が最大120秒分（約7.7MB）。
- 文字起こしが録音に追いつかない時: チャンネルが満杯になり、読み取りスレッドが止まる。未処理の音声は
  **ディスク上の WAV に残るだけ**（メモリには溜めない・捨てない）。遅れはログの `queue=` で分かる。
  Ctrl+C の後は残りを全部処理してから終わる（遅れが大きいと時間がかかる。もう一度 Ctrl+C で中断、WAV は残る）。
- 全文字起こしはメモリに持たず、1発話ごとにファイルへ追記して flush する。
- whisper のモデル（large-v3 は約3.1GB、GPU に載る）は `record` / `transcribe` / 話者分けの実行中だけ読み込む。
- 読み方は beam search（候補5つ）。`MN_BEAM=1` で旧来の貪欲法（速い）。11/17 の会議の5分で turbo・turbo+beam・kotoba-whisper-v2.0・
  large-v3+beam を比べ、large-v3+beam が固有語・言い回しとも一番正しかった。17分全体で繰り返しの崩れは無く、処理時間は音声の約0.13倍。

## 会議の後の話者分け

`app/src/diarize.rs`。停止して残りの文字起こしが終わったら、`system.wav` を Nemotron 3 Diarization（speech.cpp、GPU は Vulkan、
無ければ CPU）で話者ごとに区切る。相手の人数は自分で見つける（最大8人）。途中から加わった人は新しい番号になる。同じ人で 2.5 秒以内の間はつなぎ（最長28秒）、その単位で large-v3 にかけ直して、
`transcript.jsonl/.md` の相手の行を「相手1」「相手2」…（最初に話した順）で書き直す。会議中の版は `transcript.live.*` に残す。

- 会議中は分けない（全員「相手」）。会議中の行は1行に複数人が混ざる（75分の会議で相手214行中90行）ので、分け直しが要る。
- 話した量がごく少ない声（10 秒未満かつ全体の3%未満）は人として数えず、近くの人に寄せるか、番号なしの「相手」にする。1人しかいなければ番号を付けない。
- 議事録の清書（「会議中」モード）は話者分けの後に作る。失敗しても警告を出すだけで、会議中の文字起こしをそのまま使う。失敗の理由と進行は会議フォルダの `diarize.log` に残る。設定 `diarize: false` で止められる。
- 時間（RTX 3080）: 停止後に 17分の会議で約2分、75分の会議で約8分（話者分け約2分＋相手側の文字起こし直し）。その間は上の「処理中」の所に進み具合を出す。
- メモリ: この間だけ `system.wav` 全体を読み込む（75分で約0.3GB、speech.cpp の写しと合わせて約0.6GB）。録音中の「メモリが増えない」作りとは別。
- 話者は声だけで分けるので、声の似た人が同じ番号に、同じ人が別の番号になることがある。名前は付けない（議事録でも推測しない）。
- 最初は sherpa-onnx（pyannote + CAM++、CPU）で作ったが、75分の会議で約6分かかり、1人を小さな塊に細かく分けすぎた。
  Nemotron は同じ会議を107秒で、細かな塊を出さずに分けたので乗り換えた（2026-11-20）。人数の指定はできない。
- 同じ時期に speech.cpp の日本語の認識（Haas-ja・Parakeet JA・ReazonSpeech v2）も large-v3 と比べた。約5倍速いが精度はほぼ同じで、
  Parakeet は長い発言の前半を落としたので、文字起こしは large-v3 のまま。

## 区間切り（VAD）

whisper.cpp 内蔵の Silero VAD（v5.1.2）を使う。mic と system は別々に処理し、開始時刻順に並べて書く。
閾値 0.2、無音 3 秒で区切る、発話が 30 秒続いたら（その手前 10 秒で一番静かな所で）区切る、前後 0.3 秒の余白。
0.22 秒未満の音は捨てる。

## 幻覚の除去（最小限）

`app/src/asr.rs`。空文・無音確率 0.8 超・「チャンネル登録お願いします」等の定型句・
無音確率 0.4 超の「ご視聴ありがとうございました」等・1.2 秒未満の短い音が「ありがとうございました」等になったもの・
同じ文字列の繰り返しを捨てる。旧アプリの 7000 語の辞書は持ち込んでいない。

## 未実装・既知の点

- 翻訳。相手の名前の推定。
- 話者分けは声だけで行うので、同じ人が別の番号になる・別の人が同じ番号になることがある。
- 直前の発話を次のプロンプトに渡さない（`no_context`）。
- `system.wav` は PC が鳴らす音すべて（相手の声以外の通知音なども入る）。
- 2つのデバイスの時計のずれは補正しない（旧アプリと同じ。`metadata.json` の `driftMs`）。
- インストーラーとコード署名はまだ無い。zip を展開して使う。開発用に `dotnet build` で作る recorder は .NET 8 ランタイムを使うが、配布用スクリプトが作る recorder は自己完結の単一ファイル。

## ライセンス

このアプリは MIT License で公開する（`LICENSE`、oda-blue）。配布 zip にはアプリの `LICENSE.txt`、Rust の依存クレートの一覧と本文を収めた `THIRD-PARTY-NOTICES.txt`、部品ごとのライセンス文を集めた `licenses/` フォルダを入れる。

主な部品:

- whisper.cpp（MIT。文字起こし。`licenses/whisper.cpp-LICENSE.txt`）
- NAudio（MIT。録音 exe が使う。`licenses/NAudio-LICENSE.txt`）
- .NET 8 ランタイム（MIT。録音 exe に同梱。`licenses/dotnet-LICENSE.txt`）
- 録音 exe の一部は Amical-CallCapture（MIT）から流用したコード（`recorder/LICENSE`。zip では `licenses/mn-recorder-LICENSE.txt`）
- Rust の依存クレートは `THIRD-PARTY-NOTICES.txt` に一覧とライセンス本文がある（`packaging/generate-notices.ps1` で cargo-about を使って再生成できる）
- CUDA 版の NVIDIA の DLL は NVIDIA の EULA に従う（zip の `licenses/NVIDIA-CUDA-EULA.txt`）

whisper のモデルと話者分けの `speech.dll` は zip に入れず、利用者が `download-models.ps1` で自分でダウンロードする。再配布していないのでこれらのライセンスは同梱しない。モデルと speech.dll の出自とライセンスは、上のモデルの節のリンク先（ggerganov/whisper.cpp・ggml-org/whisper-vad・nyosegawa/speech.cpp と Nemotron 3 Diarization の OpenMDW）に従う。

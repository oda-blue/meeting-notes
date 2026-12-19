meeting-notes Windows 版

これは Windows 用の会議文字起こし・議事録アプリです。文字起こしは PC の中で動きます。議事録を作る時だけ、文字起こしの文章を、選んだ AI に送ります。音声は送りません。

使い方

1. zip を好きな場所に展開します。
2. PowerShell を開き、このフォルダで次を実行します。

   powershell -NoProfile -ExecutionPolicy Bypass -File .\download-models.ps1

   最初は合計で約 3.3GB のファイルを取得します。既に正しいファイルがあれば、もう一度は取得しません。

3. meeting-notes.exe を開きます。
4. マイクと相手の音の機器を確かめ、会議が始まったら「開始」を押します。
5. 終わったら「停止」を押します。相手側の話者分けが終わってから「議事録を作る」を押せます。

文字起こしのエンジン

この zip には CPU のエンジンと Vulkan のエンジンが入っています。アプリは起動時に使えるものを自動で選びます。Vulkan が使える PC では Vulkan を使い、使えない PC では CPU を使います。

NVIDIA の GPU がある人は、別の CUDA パックを足すと CUDA のエンジンを使えます。CUDA パックが無くても、Vulkan が使えるなら十分に速いです。

CUDA パックの入れ方

かんたんな入れ方は、アプリの設定画面からです。meeting-notes.exe を開き、画面右上の「設定」の
下の方にある「CUDA パック」を見てください。NVIDIA の GPU がある PC では、そこからダウンロードして
そのまま入ります。入り終わったら、アプリをいったん閉じて開き直してください。

手で入れる時は、次のようにします。

1. 本体と同じ版の CUDA パック zip を開きます。
2. zip の中身を全部、meeting-notes.exe と同じフォルダにコピーします。
   ggml-cuda.dll などのファイルはフォルダの直下に入ります。
   licenses フォルダの中身は、本体の licenses フォルダに入ります。
3. meeting-notes.exe を開きます。

CUDA パックを使うには NVIDIA の GPU ドライバーが必要です。CUDA Toolkit は要りません。ドライバーは最新版を推奨します。

設定

画面右上の「設定」で、議事録を作る AI（Claude Code / Anthropic / OpenAI互換）と、
モデル名・OpenAI 互換の接続先（base URL）を変えられます。モデル名は文字で入力します。
それぞれの作り方が今使えるかどうかも、この画面に出ます。
API キーはこの画面には入れません。下の環境変数に入れてください。

必要なもの

- Windows 10 / 11（64bit）。動作を確かめたのは Windows 11 です。
- モデル用に約 3.3GB の空き容量
- 議事録を作る場合は、インストール済みでログイン済みの Claude Code
  （既定の作り方。Pro / Max などのサブスクリプションのログインで動き、
  従量課金はありません）。または API のキーを環境変数に入れて、画面右上の
  「設定」で API を選ぶ方法もあります（使った分だけ課金されます）。キーの名前は、
  Anthropic の API なら ANTHROPIC_API_KEY、OpenAI 互換の API
  （OpenAI・Gemini・OpenRouter など）なら OPENAI_COMPAT_API_KEY です。
  文字起こしだけなら Claude も API キーも要りません。
- Vulkan のエンジンを使う場合は Vulkan に対応した GPU ドライバー
- 会議後の話者分けには Vulkan ランタイムが必要です。ふつうは GPU ドライバーと一緒に入ります。
  CPU のエンジンと CUDA のエンジンの文字起こしには要りません。

警告が出る場合

このアプリにはコード署名がありません。初めて開く時に「Windows によって PC が保護されました」と
出ることがあります。配布元（https://github.com/oda-blue/meeting-notes/releases）から取ったことを
確かめてから、「詳細情報」、「実行」の順に押してください。

注意

- 録音する前に、法律や会社の決まりに従って相手の同意を得てください。
- 文字起こしと録音は PC の中に残ります。会議の音声と文字起こしには個人情報が入ります。
- この zip の種類と作った時の情報は BUILD-INFO.txt に書かれています。
- 版は、BUILD-INFO.txt の version の行で確かめられます。meeting-notes.exe を右クリックして
  「プロパティ」の「詳細」を開いても分かります。
- 付属のライセンス文は licenses フォルダにあります。

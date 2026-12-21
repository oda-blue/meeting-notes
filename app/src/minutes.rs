//! Minutes (議事録) from transcript.jsonl. Three engines (`minutes_engine` in the settings,
//! `Settings::minutes_engine`):
//!
//! - `cli` (default): `claude -p` is fed the transcript on stdin and the prompt via
//!   --system-prompt. It runs with no tools, no MCP, no user/project settings, no session
//!   file, in a neutral cwd. ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN are removed from the
//!   child's environment so that the logged-in subscription is used and never an API key
//!   (no pay-per-use billing).
//! - `api`: Anthropic Messages API (pay-per-use). The key comes from the
//!   ANTHROPIC_API_KEY environment variable, or — when that is empty — from the settings
//!   file (typed into the settings window). It never goes into args or logs.
//! - `openai`: an OpenAI-compatible Chat Completions endpoint (pay-per-use; covers OpenAI,
//!   Gemini, OpenRouter, local servers). Same key precedence (OPENAI_COMPAT_API_KEY, then
//!   the settings file); endpoint and model are `openai_base_url` / `openai_model`.

use crate::settings::{Engine, Settings};
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Above this many characters of transcript we only warn (no splitting yet).
pub const WARN_CHARS: usize = 100_000;

const DEFAULT_PROMPT: &str = include_str!("../prompts/minutes.md");
pub const DEFAULT_LIVE_PROMPT: &str = include_str!("../prompts/minutes_live.md");

fn hms(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// transcript.jsonl -> "[HH:MM:SS] 自分: text" lines
pub fn transcript_text(dir: &Path) -> Result<String> {
    let p = dir.join("transcript.jsonl");
    let raw = std::fs::read_to_string(&p).with_context(|| format!("読めません: {}", p.display()))?;
    Ok(format_transcript(&raw))
}

/// jsonl text (any number of complete lines) -> "[HH:MM:SS] 自分: text" lines
pub fn format_transcript(raw: &str) -> String {
    let mut out = String::new();
    for line in raw.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        let (Some(text), Some(spk)) = (v["text"].as_str(), v["speaker"].as_str()) else { continue };
        out.push_str(&format!("[{}] {}: {}\n", hms(v["start"].as_f64().unwrap_or(0.0)), spk, text.trim()));
    }
    out
}

pub fn load_prompt(name: &str, builtin: &str) -> (String, String) {
    for rel in [format!("app/prompts/{name}"), format!("prompts/{name}")] {
        if let Some(p) = crate::find_up(&rel) {
            if let Ok(t) = std::fs::read_to_string(&p) {
                if !t.trim().is_empty() {
                    return (t, p.display().to_string());
                }
            }
        }
    }
    (builtin.to_string(), "(組み込みの既定)".to_string())
}

/// One `claude -p` call (no tools, no settings, no API key in the child's environment).
/// Returns the trimmed text answer. Kills the child on `cancel` or after `timeout_secs`.
pub fn call_claude(s: &Settings, model: &str, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    std::fs::create_dir_all(&s.claude_cwd).ok();
    let mut cmd = Command::new(&s.claude_path);
    // No console window of its own (matters when the GUI has detached from the console).
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    cmd.args(["-p", "--model", model])
        .args(["--tools", ""])
        .args(["--setting-sources", ""])
        .args(["--max-turns", "1"])
        .args(["--output-format", "text"])
        .args(["--no-session-persistence", "--disable-slash-commands", "--strict-mcp-config"])
        .arg("--system-prompt")
        .arg(prompt)
        .current_dir(&s.claude_cwd)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let t0 = Instant::now();
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "claude を起動できません（{}）。Claude Code がインストールされ、ログイン済みか確認してください",
            s.claude_path.display()
        )
    })?;

    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_string();
    let w = thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let r_out = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let r_err = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });

    let timeout = Duration::from_secs(timeout_secs);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("中止しました");
        }
        if t0.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "claude が {} 秒で時間切れになりました（途中で止めました）。もう一度試すか、設定で待ち時間を長くしてください",
                timeout_secs
            );
        }
        thread::sleep(Duration::from_millis(200));
    };
    let _ = w.join();
    let out = String::from_utf8_lossy(&r_out.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&r_err.join().unwrap_or_default()).into_owned();
    if !status.success() {
        let msg: String = if err.trim().is_empty() { out.trim() } else { err.trim() }.chars().take(600).collect();
        bail!("claude が失敗しました（{status}）: {msg}");
    }
    let out = out.trim();
    if out.is_empty() {
        bail!("claude の出力が空でした。stderr: {}", err.trim().chars().take(300).collect::<String>());
    }
    Ok(out.to_string())
}

/// One minutes call on the engine chosen in the settings.
/// `model` is only used by the cli/Anthropic engines; engine `openai` takes its
/// endpoint and model from the settings instead.
pub fn call(s: &Settings, model: &str, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    match s.minutes_engine {
        Engine::Cli => call_claude(s, model, prompt, input, timeout_secs, cancel),
        Engine::Anthropic => call_anthropic(s, model, prompt, input, timeout_secs, cancel),
        Engine::OpenAi => call_openai(s, prompt, input, timeout_secs, cancel),
    }
}

// ---- HTTP API engines (opt-in; pay-per-use) ----
// Anthropic Messages API and OpenAI-compatible Chat Completions share the
// transport: one ureq agent per call on a helper thread, so `cancel` can abort
// an in-flight request via agent.shutdown(), like killing `claude`.

const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Upper bound of the reply (a bound, not the size; big enough for a full meeting's minutes).
const MAX_TOKENS: u64 = 16384;

/// One agent per call: Windows Schannel, response bodies read as text even on errors.
fn http_agent(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// Run `f` on a helper thread with a clone of `agent`. `cancel` or exceeding
/// `timeout_secs` (+60s backstop for DNS/connect) shuts the agent down, which
/// interrupts the in-flight request inside `f`.
fn http_call(
    agent: &ureq::Agent,
    timeout_secs: u64,
    cancel: &AtomicBool,
    f: impl FnOnce(&ureq::Agent) -> Result<String> + Send + 'static,
) -> Result<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    {
        let agent = agent.clone();
        thread::spawn(move || {
            let _ = tx.send(f(&agent));
        });
    }
    let limit = Duration::from_secs(timeout_secs) + Duration::from_secs(60);
    let t0 = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(r) => return r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if cancel.load(Ordering::SeqCst) {
                    agent.clone().shutdown();
                    bail!("中止しました");
                }
                if t0.elapsed() > limit {
                    agent.clone().shutdown();
                    bail!("API サーバーが {timeout_secs} 秒を超えても返りません（途中で止めました）。もう一度試すか、設定で待ち時間を長くしてください");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => bail!("API サーバーとの応答待ちが途切れました"),
        }
    }
}

/// Replace every occurrence of `secret` in a user-facing string with `<redacted>`,
/// so a hostile error reply cannot make us display or log the key it echoes back.
fn redact(s: &str, secret: &str) -> String {
    if secret.is_empty() || !s.contains(secret) {
        return s.to_string();
    }
    s.replace(secret, "<redacted>")
}

/// POST a JSON body and return the reply text. `svc` names the engine in errors.
/// `secret` (the API key) is scrubbed from any error text before it is shown:
/// a reply that echoes the key still ends up as `<redacted>` on screen and in logs.
fn post_json(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    body: &serde_json::Value,
    timeout_secs: u64,
    svc: &str,
    secret: &str,
) -> Result<String> {
    let mut req = agent.post(url);
    for &(name, value) in headers {
        req = req.header(name, value);
    }
    let mut res = req.send_json(body).map_err(|e| transport_error(e, timeout_secs, svc, secret))?;
    let status = res.status().as_u16();
    let text = res
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow::anyhow!("{svc} の応答を読めませんでした（ネットワークを確かめてください）: {}", redact(&e.to_string(), secret)))?;
    if !(200..300).contains(&status) {
        bail!("{}", http_error_message(status, &text, svc, secret));
    }
    Ok(text)
}

/// Transport-level failure: distinguish timeout from other connection trouble.
fn transport_error(e: ureq::Error, timeout_secs: u64, svc: &str, secret: &str) -> anyhow::Error {
    match e {
        ureq::Error::Timeout(_) => {
            anyhow::anyhow!("{svc} が {timeout_secs} 秒で時間切れになりました。もう一度試すか、設定で待ち時間を長くしてください")
        }
        _ => anyhow::anyhow!("{svc} と通信できませんでした（ネットワークやプロキシを確かめてください）: {}", redact(&e.to_string(), secret)),
    }
}

/// An HTTP error reply: the API's `error.message` plus a what-to-do hint.
/// Both Anthropic and OpenAI-compatible APIs use the same `{"error":{"message":…}}` shape.
/// `secret` is scrubbed from the detail before it is shown.
fn http_error_message(status: u16, body: &str, svc: &str, secret: &str) -> String {
    let detail = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| body.trim().chars().take(200).collect());
    let detail = redact(&detail, secret);
    let hint = match status {
        401 => "API キーが正しくないか、期限切れです。環境変数の設定を確かめてください",
        403 => "この API キーには権限がありません",
        429 => "利用上限に達しました。少し待ってからもう一度試してください",
        500 | 502 | 503 | 529 => "サーバー側の不調かもしれません。少し待ってからもう一度試してください",
        _ => "もう一度試すか、モデル名や base URL を確かめてください",
    };
    if detail.is_empty() {
        format!("{svc} がエラーを返しました（HTTP {status}）。{hint}")
    } else {
        format!("{svc} がエラーを返しました（HTTP {status}）: {detail}。{hint}")
    }
}

// ---- Anthropic Messages API (`api`) ----

/// The key is read at call time only: the environment variable wins, then the value
/// stored in the settings file. It is never written into args or logs.
fn anthropic_key(s: &Settings) -> Result<String> {
    crate::settings::engine_key(&Engine::Anthropic, s).ok_or_else(|| {
        anyhow::anyhow!(
            "Anthropic の API キーがありません。設定画面にキーを入れるか、環境変数 ANTHROPIC_API_KEY に入れてからもう一度試してください\
            （環境変数が入っている時はそちらが優先されます）。課金を使わない場合は、議事録の作り方を Claude Code に戻してください"
        )
    })
}

fn call_anthropic(s: &Settings, model: &str, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    let key = anthropic_key(s)?;
    call_anthropic_url(ANTHROPIC_URL, &key, model, prompt, input, timeout_secs, cancel)
}

/// Split from `call_anthropic` so tests can point at a local mock server.
fn call_anthropic_url(url: &str, key: &str, model: &str, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    const SVC: &str = "Anthropic API";
    let agent = http_agent(timeout_secs);
    let (url, key, model, prompt, input) =
        (url.to_string(), key.to_string(), model.to_string(), prompt.to_string(), input.to_string());
    http_call(&agent, timeout_secs, cancel, move |a| {
        let body = anthropic_request_body(&model, &prompt, &input);
        let text = post_json(a, &url, &[("x-api-key", key.as_str()), ("anthropic-version", ANTHROPIC_VERSION)], &body, timeout_secs, SVC, &key)?;
        let v: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("{SVC} の応答が JSON として読めませんでした"))?;
        anthropic_extract_text(&v)
    })
}

/// Request body for POST /v1/messages (pure, so tests can check the JSON directly).
fn anthropic_request_body(model: &str, prompt: &str, input: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "system": prompt,
        "messages": [{ "role": "user", "content": input }],
    })
}

/// Join the text blocks of a Messages API reply.
fn anthropic_extract_text(v: &serde_json::Value) -> Result<String> {
    let mut out = String::new();
    if let Some(blocks) = v["content"].as_array() {
        for b in blocks {
            if b["type"].as_str() == Some("text") {
                if let Some(t) = b["text"].as_str() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t.trim_end());
                }
            }
        }
    }
    let out = out.trim();
    if out.is_empty() {
        bail!("Anthropic API の応答に本文がありませんでした");
    }
    Ok(out.to_string())
}

// ---- OpenAI-compatible Chat Completions (`openai`) ----

/// The key is read at call time only: the environment variable wins, then the value
/// stored in the settings file. It is never written into args or logs.
fn openai_key(s: &Settings) -> Result<String> {
    crate::settings::engine_key(&Engine::OpenAi, s).ok_or_else(|| {
        anyhow::anyhow!(
            "OpenAI 互換 API のキーがありません。設定画面にキーを入れるか、環境変数 OPENAI_COMPAT_API_KEY に入れてからもう一度試してください\
            （認証の要らないローカルサーバーなら、任意の値で構いません）"
        )
    })
}

fn call_openai(s: &Settings, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    let key = openai_key(s)?;
    let model = s.openai_model.trim();
    if model.is_empty() {
        bail!(
            "OpenAI 互換 API のモデル名がありません。設定ファイルの openai_model にモデル名を書いてください\
            （例: gpt-4o-mini、gemini-2.5-flash、anthropic/claude-sonnet-4.5）"
        );
    }
    let base = s.openai_base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        bail!("設定ファイルの openai_base_url が空です（例: https://api.openai.com/v1）");
    }
    call_openai_url(&format!("{base}/chat/completions"), &key, model, prompt, input, timeout_secs, cancel)
}

/// Split from `call_openai` so tests can point at a local mock server.
fn call_openai_url(url: &str, key: &str, model: &str, prompt: &str, input: &str, timeout_secs: u64, cancel: &AtomicBool) -> Result<String> {
    const SVC: &str = "OpenAI 互換 API";
    let agent = http_agent(timeout_secs);
    let (url, key, model, prompt, input) =
        (url.to_string(), key.to_string(), model.to_string(), prompt.to_string(), input.to_string());
    http_call(&agent, timeout_secs, cancel, move |a| {
        let body = openai_request_body(&model, &prompt, &input);
        let auth = format!("Bearer {key}");
        let text = post_json(a, &url, &[("authorization", auth.as_str())], &body, timeout_secs, SVC, &key)?;
        let v: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("{SVC} の応答が JSON として読めませんでした"))?;
        openai_extract_text(&v)
    })
}

/// Request body for POST /chat/completions. `max_completion_tokens` is the current
/// OpenAI spelling; providers that do not know it simply ignore it.
fn openai_request_body(model: &str, prompt: &str, input: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "max_completion_tokens": MAX_TOKENS,
        "messages": [
            { "role": "system", "content": prompt },
            { "role": "user", "content": input },
        ],
    })
}

/// `choices[0].message.content` — a plain string, or a parts array in newer formats.
fn openai_extract_text(v: &serde_json::Value) -> Result<String> {
    let content = &v["choices"][0]["message"]["content"];
    let out = match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter(|p| p["type"].as_str().map(|t| t == "text").unwrap_or(true))
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let out = out.trim();
    if out.is_empty() {
        bail!("OpenAI 互換 API の応答に本文がありませんでした");
    }
    Ok(out.to_string())
}

/// Runs claude and writes `<dir>/minutes.md`. `log` gets progress/warning lines.
pub fn run(dir: &Path, s: &Settings, cancel: &AtomicBool, log: &dyn Fn(String)) -> Result<PathBuf> {
    let text = transcript_text(dir)?;
    let chars = text.chars().count();
    if chars == 0 {
        bail!("文字起こしが空です（{}）", dir.join("transcript.jsonl").display());
    }
    if chars > WARN_CHARS {
        log(format!(
            "警告: 文字起こしが {chars} 文字あり長すぎます。分割はしないので、失敗したり内容が薄くなる可能性があります"
        ));
    }
    let (prompt, prompt_from) = load_prompt("minutes.md", DEFAULT_PROMPT);
    if s.minutes_engine == Engine::Cli {
        std::fs::create_dir_all(&s.claude_cwd).ok();
    }
    // engine `openai` uses settings.openai_model, not minutes_model
    let model = s.final_model();
    let model = if model.is_empty() { "（未設定）" } else { model };
    log(format!(
        "議事録を作っています（{} 文字、{}、モデル {}、最長 {} 秒待ちます）。プロンプト: {prompt_from}",
        chars,
        s.engine_name(),
        model,
        s.minutes_timeout_secs
    ));

    let t0 = Instant::now();
    let out = call(s, &s.minutes_model, &prompt, &text, s.minutes_timeout_secs, cancel)?;
    let path = dir.join("minutes.md");
    let tmp = dir.join("minutes.md.tmp");
    std::fs::write(&tmp, format!("{out}\n"))?;
    // keep the previous minutes (e.g. "作り直す") as minutes.<when it was made>.md
    if path.exists() {
        let made = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .map(chrono::DateTime::<chrono::Local>::from)
            .unwrap_or_else(|_| chrono::Local::now());
        let bak = dir.join(format!("minutes.{}.md", made.format("%Y%m%d-%H%M%S")));
        match std::fs::rename(&path, &bak) {
            Ok(()) => log(format!("前の議事録を残しました: {}", bak.display())),
            Err(e) => bail!("前の議事録を残せないため上書きしません（新しい議事録は {} にあります）: {e}", tmp.display()),
        }
    }
    std::fs::rename(&tmp, &path)?;
    log(format!("議事録を保存しました（{:.0} 秒）: {}", t0.elapsed().as_secs_f64(), path.display()));
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};

    /// One-shot HTTP/1.1 mock: accepts one POST, replies `status` + `body`,
    /// and hands the received request head and body back through the join handle.
    fn serve_once(status: u16, body: &str) -> (String, thread::JoinHandle<(String, String)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = body.to_string();
        let t = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut r = BufReader::new(stream);
            let mut head = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let low = line.to_lowercase();
                if let Some(v) = low.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut req_body = vec![0u8; len];
            r.read_exact(&mut req_body).unwrap();
            let res = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            r.get_mut().write_all(res.as_bytes()).unwrap();
            (head, String::from_utf8_lossy(&req_body).into_owned())
        });
        (format!("http://127.0.0.1:{port}/v1/endpoint"), t)
    }

    #[test]
    fn anthropic_request_body_has_messages_api_shape() {
        let b = anthropic_request_body("claude-x", "SYS", "入力です");
        assert_eq!(b["model"], "claude-x");
        assert_eq!(b["max_tokens"], MAX_TOKENS);
        assert_eq!(b["system"], "SYS");
        assert_eq!(b["messages"][0]["role"], "user");
        assert_eq!(b["messages"][0]["content"], "入力です");
    }

    #[test]
    fn anthropic_extract_text_joins_blocks_and_rejects_empty() {
        let v = serde_json::json!({"content":[
            {"type":"text","text":"一つ目\n"},
            {"type":"thinking","text":"??"},
            {"type":"text","text":"二つ目"}
        ]});
        assert_eq!(anthropic_extract_text(&v).unwrap(), "一つ目\n二つ目");
        assert!(anthropic_extract_text(&serde_json::json!({"content":[]})).is_err());
        assert!(anthropic_extract_text(&serde_json::json!({})).is_err());
    }

    #[test]
    fn openai_request_body_has_chat_completions_shape() {
        let b = openai_request_body("gpt-x", "SYS", "入力です");
        assert_eq!(b["model"], "gpt-x");
        assert_eq!(b["max_completion_tokens"], MAX_TOKENS);
        assert_eq!(b["messages"][0]["role"], "system");
        assert_eq!(b["messages"][0]["content"], "SYS");
        assert_eq!(b["messages"][1]["role"], "user");
        assert_eq!(b["messages"][1]["content"], "入力です");
    }

    #[test]
    fn openai_extract_text_reads_message_content() {
        let v = serde_json::json!({"choices":[{"message":{"role":"assistant","content":"議事録です"}}]});
        assert_eq!(openai_extract_text(&v).unwrap(), "議事録です");
        // content-parts format (newer providers)
        let v = serde_json::json!({"choices":[{"message":{"content":[
            {"type":"text","text":"一つ目"},
            {"type":"image_url","image_url":{}},
            {"type":"text","text":"二つ目"}
        ]}}]});
        assert_eq!(openai_extract_text(&v).unwrap(), "一つ目\n二つ目");
        assert!(openai_extract_text(&serde_json::json!({"choices":[]})).is_err());
        assert!(openai_extract_text(&serde_json::json!({"choices":[{"message":{"content":""}}]})).is_err());
    }

    #[test]
    fn http_error_message_maps_status_and_keeps_api_message() {
        let m = http_error_message(401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#, "Anthropic API", "sk-x");
        assert!(m.contains("401"), "{m}");
        assert!(m.contains("invalid x-api-key"), "{m}");
        assert!(m.contains("API キー"), "{m}");
        let m = http_error_message(429, "not json", "OpenAI 互換 API", "sk-x");
        assert!(m.contains("429"), "{m}");
        assert!(m.contains("利用上限"), "{m}");
        assert!(m.contains("not json"), "{m}");
        assert!(m.contains("OpenAI 互換 API"), "{m}");
        let m = http_error_message(500, "", "Anthropic API", "sk-x");
        assert!(m.contains("HTTP 500"), "{m}");
        // a hostile detail that echoes the key back is scrubbed, even inside a longer string
        let m = http_error_message(400, r#"{"error":{"message":"bad request near sk-test-SECRET again sk-test-SECRET"}}"#, "OpenAI 互換 API", "sk-test-SECRET");
        assert!(!m.contains("sk-test-SECRET"), "{m}");
        assert!(m.contains("<redacted>"), "{m}");
    }

    #[test]
    fn redact_scrubs_every_occurrence() {
        assert_eq!(redact("key=sk-x ... sk-x end", "sk-x"), "key=<redacted> ... <redacted> end");
        assert_eq!(redact("nothing here", "sk-x"), "nothing here");
        assert_eq!(redact("sk-x", ""), "sk-x");
    }

    #[test]
    fn anthropic_roundtrip_sends_headers_and_parses_reply() {
        let (url, srv) = serve_once(200, r#"{"content":[{"type":"text","text":"議事録です"}]}"#);
        let cancel = AtomicBool::new(false);
        let out = call_anthropic_url(&url, "sk-test-SECRET", "claude-x", "SYS", "入力です", 30, &cancel).unwrap();
        assert_eq!(out, "議事録です");
        let (head, body) = srv.join().unwrap();
        let head = head.to_lowercase();
        assert!(head.contains("post /v1/endpoint"), "{head}");
        assert!(head.contains("x-api-key: sk-test-secret"), "{head}");
        assert!(head.contains("anthropic-version: 2023-06-01"), "{head}");
        let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent["model"], "claude-x");
        assert_eq!(sent["system"], "SYS");
        assert_eq!(sent["messages"][0]["role"], "user");
        assert_eq!(sent["messages"][0]["content"], "入力です");
    }

    /// The whole chain a stored key travels: settings file value -> engine_key ->
    /// openai_key -> the authorization header of the actual HTTP request.
    /// The environment variable must be empty for the settings value to win, so a
    /// machine that really has it set is carefully restored afterwards.
    #[test]
    fn openai_call_sends_the_settings_file_key_when_the_env_is_empty() {
        let saved = std::env::var("OPENAI_COMPAT_API_KEY").ok();
        unsafe {
            std::env::remove_var("OPENAI_COMPAT_API_KEY");
        }
        let (url, srv) = serve_once(200, r#"{"choices":[{"message":{"role":"assistant","content":"議事録です"}}]}"#);
        let base = url.trim_end_matches("/v1/endpoint").to_string();
        let mut s = Settings {
            meetings_dir: std::path::PathBuf::from("meetings"),
            minutes_model: String::new(),
            minutes_timeout_secs: 900,
            minutes_live: false,
            minutes_engine: Engine::OpenAi,
            openai_base_url: format!("{base}/v1"),
            openai_model: "gpt-x".to_string(),
            live_model: String::new(),
            live_interval_secs: 180,
            live_timeout_secs: 240,
            mic_device: String::new(),
            mic_device_name: String::new(),
            system_device: String::new(),
            system_device_name: String::new(),
            claude_cwd: std::path::PathBuf::from("claude-cwd"),
            claude_path: std::path::PathBuf::from("claude"),
            always_on_top: false,
            max_screen_lines: 500,
            diarize: true,
            anthropic_api_key: String::new(),
            openai_compat_api_key: "sk-from-settings-file".to_string(),
            source: None,
        };
        let cancel = AtomicBool::new(false);
        let out = call(&s, "", "SYS", "入力です", 30, &cancel).unwrap();
        assert_eq!(out, "議事録です");
        let (head, _body) = srv.join().unwrap();
        assert!(head.to_lowercase().contains("authorization: bearer sk-from-settings-file"), "{head}");
        // the env wins again once set: point the same settings at the mock but
        // put a different key into the environment
        unsafe {
            std::env::set_var("OPENAI_COMPAT_API_KEY", "sk-from-env");
        }
        let (url2, srv2) = serve_once(200, r#"{"choices":[{"message":{"content":"ok"}}]}"#);
        s.openai_base_url = format!("{}/v1", url2.trim_end_matches("/v1/endpoint"));
        call(&s, "", "SYS", "入力です", 30, &cancel).unwrap();
        let (head2, _b2) = srv2.join().unwrap();
        assert!(head2.to_lowercase().contains("authorization: bearer sk-from-env"), "{head2}");
        unsafe {
            match saved {
                Some(v) => std::env::set_var("OPENAI_COMPAT_API_KEY", v),
                None => std::env::remove_var("OPENAI_COMPAT_API_KEY"),
            }
        }
    }

    #[test]
    fn openai_roundtrip_sends_bearer_and_parses_reply() {
        let (url, srv) = serve_once(200, r#"{"choices":[{"message":{"role":"assistant","content":"議事録です"}}]}"#);
        let cancel = AtomicBool::new(false);
        let out = call_openai_url(&url, "sk-test-SECRET", "gpt-x", "SYS", "入力です", 30, &cancel).unwrap();
        assert_eq!(out, "議事録です");
        let (head, body) = srv.join().unwrap();
        let head = head.to_lowercase();
        assert!(head.contains("post /v1/endpoint"), "{head}");
        assert!(head.contains("authorization: bearer sk-test-secret"), "{head}");
        let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent["model"], "gpt-x");
        assert_eq!(sent["messages"][0]["role"], "system");
        assert_eq!(sent["messages"][0]["content"], "SYS");
        assert_eq!(sent["messages"][1]["role"], "user");
        assert_eq!(sent["messages"][1]["content"], "入力です");
    }

    #[test]
    fn api_error_is_readable_and_never_contains_the_key() {
        // the mock echoes the key back inside error.message on purpose: the
        // returned error string must still not contain it (it becomes <redacted>)
        for call in [call_anthropic_url, call_openai_url] {
            let (url, srv) = serve_once(401, r#"{"type":"error","error":{"message":"your key sk-test-SECRET is invalid"}}"#);
            let cancel = AtomicBool::new(false);
            let err = call(&url, "sk-test-SECRET", "m", "p", "i", 30, &cancel).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("401"), "{msg}");
            assert!(msg.contains("invalid"), "{msg}");
            assert!(msg.contains("<redacted>"), "{msg}");
            assert!(!msg.contains("sk-test-SECRET"), "{msg}");
            srv.join().unwrap();
        }
        // a non-JSON error body that echoes the key is scrubbed the same way
        for call in [call_anthropic_url, call_openai_url] {
            let (url, srv) = serve_once(500, "oops sk-test-SECRET");
            let cancel = AtomicBool::new(false);
            let err = call(&url, "sk-test-SECRET", "m", "p", "i", 30, &cancel).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("<redacted>"), "{msg}");
            assert!(!msg.contains("sk-test-SECRET"), "{msg}");
            srv.join().unwrap();
        }
    }

    #[test]
    fn api_transport_failure_is_not_an_api_error() {
        // a closed port (bound, then dropped) -> a connection failure, not an HTTP error
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let cancel = AtomicBool::new(false);
        for call in [call_anthropic_url, call_openai_url] {
            let err = call(&format!("http://127.0.0.1:{port}/v1/endpoint"), "sk-x", "m", "p", "i", 30, &cancel).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("通信できませんでした"), "{msg}");
        }
    }
}

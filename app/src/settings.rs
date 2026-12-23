//! Optional settings file `meeting-notes.json` (`MN_CONFIG`, next to the exe for a portable
//! install, the per-user config folder, or the cwd). Every key is optional; unknown keys are ignored.
//! {
//!   "meetings_dir": "C:/Users/me/Documents/meeting-notes",
//!   "minutes_model": "claude-sonnet-5-5",      (final minutes)
//!   "minutes_mode": "after",                   ("after" = make minutes after the meeting, "live" = also during it)
//!   "minutes_engine": "cli",                   ("cli" = claude -p / Claude Code, "api" = Anthropic Messages API,
//!                                             "openai" = OpenAI-compatible Chat Completions endpoint)
//!   "openai_base_url": "https://api.openai.com/v1",  (engine "openai" only; Gemini / OpenRouter / local servers work too)
//!   "openai_model": "gpt-4o-mini",             (engine "openai" only)
//!   "live_model": "claude-haiku-5-5",
//!   "live_interval_secs": 180,
//!   "live_timeout_secs": 240,
//!   "minutes_timeout_secs": 900,
//!   "claude_cwd": "C:/Users/me/AppData/Local/meeting-notes/claude-cwd",
//!   "claude_path": "claude",
//!   "always_on_top": false,
//!   "max_screen_lines": 500,
//!   "diarize": true,                          (split the remote side by speaker after the meeting)
//!   "anthropic_api_key": "sk-ant-...",            (engine "api" only; the environment variable wins when set)
//!   "openai_compat_api_key": "sk-..."             (engine "openai" only; same precedence)
//! }
//!
//! On Linux the file's permissions are kept at 0600 (owner only) because it can hold keys.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_MINUTES_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_LIVE_MODEL: &str = "claude-haiku-5-5";

/// Minutes engine: `cli` = Claude Code (`claude -p`, default), `api` = Anthropic Messages API,
/// `openai` = an OpenAI-compatible Chat Completions endpoint (OpenAI / Gemini / OpenRouter / local).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Cli,
    Anthropic,
    OpenAi,
}

impl Engine {
    /// Persisted value. "api" stays the Anthropic spelling from when it was the only API engine.
    pub fn name(&self) -> &'static str {
        match self {
            Engine::Cli => "cli",
            Engine::Anthropic => "api",
            Engine::OpenAi => "openai",
        }
    }
    pub fn from_str(s: &str) -> Engine {
        match s {
            "api" | "anthropic" => Engine::Anthropic,
            "openai" => Engine::OpenAi,
            _ => Engine::Cli,
        }
    }

    /// The environment variable the engine's API key is read from (`None` = no key;
    /// Claude Code logs in by itself).
    pub fn key_env(&self) -> Option<&'static str> {
        match self {
            Engine::Cli => None,
            Engine::Anthropic => Some("ANTHROPIC_API_KEY"),
            Engine::OpenAi => Some("OPENAI_COMPAT_API_KEY"),
        }
    }
}

/// Picks the effective API key: a non-empty environment variable wins over the
/// settings-file value (existing env-var setups keep working unchanged). Blank
/// values count as missing everywhere, so an empty field in the settings window
/// erases the stored key.
pub fn pick_key(env_val: Option<&str>, stored: &str) -> Option<String> {
    if let Some(v) = env_val {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    let s = stored.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// The key `engine` would use right now, from wherever it comes (env first, then
/// the settings file); `None` when there is none anywhere. `Cli` has no key.
pub fn engine_key(engine: &Engine, s: &Settings) -> Option<String> {
    let stored = match engine {
        Engine::Cli => return None,
        Engine::Anthropic => &s.anthropic_api_key,
        Engine::OpenAi => &s.openai_compat_api_key,
    };
    let env = engine.key_env().and_then(|v| std::env::var(v).ok());
    pick_key(env.as_deref(), stored)
}

/// The minutes-related settings the settings window edits. The UI thread and the minutes
/// worker share one `RwLock<MinutesConf>`, so a mid-meeting change applies from the next call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinutesConf {
    pub engine: Engine,
    /// Claude Code / Anthropic: model for the clean minutes and for "議事録を作る"
    pub minutes_model: String,
    /// Claude Code / Anthropic: model for the rolling minutes during the meeting
    pub live_model: String,
    /// engine `openai` only: endpoint base (POSTed as `<base>/chat/completions`) and model name
    pub openai_base_url: String,
    pub openai_model: String,
    /// API keys as typed in the settings window (empty = not stored here; a set
    /// environment variable still wins over these at call time)
    pub anthropic_api_key: String,
    pub openai_compat_api_key: String,
}

impl MinutesConf {
    pub fn from_settings(s: &Settings) -> MinutesConf {
        MinutesConf {
            engine: s.minutes_engine,
            minutes_model: s.minutes_model.clone(),
            live_model: s.live_model.clone(),
            openai_base_url: s.openai_base_url.clone(),
            openai_model: s.openai_model.clone(),
            anthropic_api_key: s.anthropic_api_key.clone(),
            openai_compat_api_key: s.openai_compat_api_key.clone(),
        }
    }

    /// Trims the four text fields in place. Called once before saving and sharing, so the
    /// JSON file, the app state, and the minutes worker all hold the same normalized values.
    pub fn normalize(&mut self) {
        self.minutes_model = self.minutes_model.trim().to_string();
        self.live_model = self.live_model.trim().to_string();
        self.openai_base_url = self.openai_base_url.trim().to_string();
        self.openai_model = self.openai_model.trim().to_string();
        self.anthropic_api_key = self.anthropic_api_key.trim().to_string();
        self.openai_compat_api_key = self.openai_compat_api_key.trim().to_string();
    }

    /// Copies the five keys onto `s` (the worker refreshes its snapshot this way before a call).
    pub fn apply(&self, s: &mut Settings) {
        s.minutes_engine = self.engine;
        s.minutes_model = self.minutes_model.clone();
        s.live_model = self.live_model.clone();
        s.openai_base_url = self.openai_base_url.clone();
        s.openai_model = self.openai_model.clone();
        s.anthropic_api_key = self.anthropic_api_key.clone();
        s.openai_compat_api_key = self.openai_compat_api_key.clone();
    }

    /// Err(reason) blocks saving. Only the fields of the selected engine are checked;
    /// fields of an engine that is not selected may stay empty.
    pub fn validate(&self) -> Result<(), String> {
        match self.engine {
            Engine::Cli | Engine::Anthropic => {
                if self.minutes_model.trim().is_empty() {
                    return Err("最終議事録に使うモデル名が空です".to_string());
                }
                if self.live_model.trim().is_empty() {
                    return Err("会議中の途中版に使うモデル名が空です".to_string());
                }
            }
            Engine::OpenAi => {
                if self.openai_model.trim().is_empty() {
                    return Err("OpenAI 互換で使うモデル名が空です".to_string());
                }
                let base = self.openai_base_url.trim();
                if base.is_empty() {
                    return Err("OpenAI 互換の base URL が空です".to_string());
                }
                if !(base.starts_with("https://") || base.starts_with("http://")) {
                    return Err("base URL は https:// か http:// で始めてください（例: https://api.openai.com/v1）".to_string());
                }
            }
        }
        Ok(())
    }
}

/// true when `base` is a plain `http://` URL pointing outside this machine: the API key
/// would travel unencrypted. A caution shown next to the field; local servers are fine.
pub fn http_url_is_insecure_external(base: &str) -> bool {
    let Some(rest) = base.trim().strip_prefix("http://") else { return false };
    let authority = rest.split('/').next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    let host = if let Some(h) = host_port.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let h = host.to_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h == "::1"
        || h == "0.0.0.0"
        || h.starts_with("127.")
        || h.starts_with("192.168.")
        || h.starts_with("10.")
        || h.starts_with("169.254.")
    {
        return false;
    }
    if let Some(rest) = h.strip_prefix("172.") {
        if let Some(n) = rest.split('.').next().and_then(|s| s.parse::<u8>().ok()) {
            if (16..=31).contains(&n) {
                return false;
            }
        }
    }
    true
}

/// The model a call actually uses: engine `openai` ignores the Claude-side model names
/// and always uses `openai_model`.
pub fn effective_model<'a>(engine: &Engine, claude_model: &'a str, openai_model: &'a str) -> &'a str {
    if *engine == Engine::OpenAi {
        openai_model.trim()
    } else {
        claude_model.trim()
    }
}

// ---- "can this engine be used now" checks for the settings page ----
// Local checks only: the API engines look at whether their environment variable holds a
// value (the value itself is never read anywhere, so it can never be shown), and Claude
// Code is probed with `claude --version` — no network, no billing, no session file.

/// `claude --version` may take a moment on a cold start; give up after this so the
/// check can never stall the settings page.
pub const CLAUDE_PROBE_TIMEOUT_SECS: u64 = 4;

/// The engine's key is "there" when its environment variable holds a non-empty value.
/// What the value is never matters and is never shown.
pub fn api_key_set(env_name: &str) -> bool {
    std::env::var(env_name).map(|v| !v.trim().is_empty()).unwrap_or(false)
}

/// Whether the `claude` command answers `claude --version` quickly (exit code 0):
/// the settings page's idea of "Claude Code is installed". A local check only —
/// it never reaches the network and never costs anything.
pub fn claude_code_found(claude_path: &Path) -> bool {
    probe_exit0(claude_path, &["--version"], CLAUDE_PROBE_TIMEOUT_SECS)
}

/// `prog args` finishing with exit code 0 within `timeout_secs` counts as "works";
/// a spawn failure, a nonzero exit and a timeout (the child is killed) all count
/// as missing.
fn probe_exit0(prog: &Path, args: &[&str], timeout_secs: u64) -> bool {
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // No console window of its own (matters when the GUI has detached from the console).
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let t0 = Instant::now();
    let limit = Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if t0.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => return false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub meetings_dir: PathBuf,
    pub minutes_model: String,
    pub minutes_timeout_secs: u64,
    /// true = "会議中に作る" (rolling minutes during the meeting); false = "終わってから作る" (default)
    pub minutes_live: bool,
    /// which engine makes the minutes (default Cli)
    pub minutes_engine: Engine,
    /// engine `openai` only: endpoint base (POSTed as `<base>/chat/completions`) and model name
    pub openai_base_url: String,
    pub openai_model: String,
    pub live_model: String,
    pub live_interval_secs: u64,
    pub live_timeout_secs: u64,
    /// recorder device choice: "@auto" or a device ID (+ its name, only for display)
    pub mic_device: String,
    pub mic_device_name: String,
    pub system_device: String,
    pub system_device_name: String,
    pub claude_cwd: PathBuf,
    pub claude_path: PathBuf,
    pub always_on_top: bool,
    pub max_screen_lines: usize,
    /// false = skip the after-meeting speaker split.
    pub diarize: bool,
    /// API keys typed in the settings window (empty = not set here). The environment
    /// variable of the same engine wins over these when both are present.
    pub anthropic_api_key: String,
    pub openai_compat_api_key: String,
    /// where the settings were read from (None = defaults only)
    pub source: Option<PathBuf>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn user_app_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("APPDATA"))
        .map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".local").join("share")));
    base.map(|p| p.join("meeting-notes"))
}

fn user_config_path() -> Option<PathBuf> {
    user_app_dir().map(|p| p.join("meeting-notes.json"))
}

fn default_claude_cwd() -> PathBuf {
    user_app_dir()
        .map(|p| p.join("claude-cwd"))
        .unwrap_or_else(|| std::env::temp_dir().join("meeting-notes-claude-cwd"))
}

fn default_meetings_dir() -> PathBuf {
    if let Some(h) = home_dir() {
        return h.join("Documents").join("meeting-notes");
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.join("meetings")))
        .unwrap_or_else(|| PathBuf::from("meetings"))
}

impl Settings {
    pub fn load() -> Settings {
        let mut s = Settings {
            meetings_dir: default_meetings_dir(),
            minutes_model: DEFAULT_MINUTES_MODEL.to_string(),
            minutes_timeout_secs: 900,
            minutes_live: false,
            minutes_engine: Engine::Cli,
            openai_base_url: "https://api.openai.com/v1".to_string(),
            openai_model: String::new(),
            live_model: DEFAULT_LIVE_MODEL.to_string(),
            live_interval_secs: 180,
            live_timeout_secs: 240,
            mic_device: "@auto".to_string(),
            mic_device_name: String::new(),
            system_device: "@auto".to_string(),
            system_device_name: String::new(),
            claude_cwd: default_claude_cwd(),
            claude_path: PathBuf::from("claude"),
            always_on_top: false,
            max_screen_lines: 500,
            diarize: true,
            anthropic_api_key: String::new(),
            openai_compat_api_key: String::new(),
            source: None,
        };
        let mut cands: Vec<PathBuf> = Vec::new();
        if let Ok(p) = std::env::var("MN_CONFIG") {
            cands.push(PathBuf::from(p));
        }
        if let Ok(e) = std::env::current_exe() {
            if let Some(d) = e.parent() {
                cands.push(d.join("meeting-notes.json"));
            }
        }
        if let Some(p) = user_config_path() {
            cands.push(p);
        }
        cands.push(PathBuf::from("meeting-notes.json"));
        for c in cands {
            let Ok(text) = std::fs::read_to_string(&c) else { continue };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                eprintln!("settings: {} is not valid JSON; ignored", c.display());
                continue;
            };
            if let Some(x) = v["meetings_dir"].as_str() {
                s.meetings_dir = PathBuf::from(x);
            }
            if let Some(x) = v["minutes_model"].as_str() {
                s.minutes_model = x.to_string();
            }
            if let Some(x) = v["minutes_timeout_secs"].as_u64() {
                s.minutes_timeout_secs = x.max(10);
            }
            if let Some(x) = v["minutes_mode"].as_str() {
                s.minutes_live = x == "live";
            }
            if let Some(x) = v["minutes_engine"].as_str() {
                s.minutes_engine = Engine::from_str(x);
            }
            if let Some(x) = v["openai_base_url"].as_str() {
                s.openai_base_url = x.to_string();
            }
            if let Some(x) = v["openai_model"].as_str() {
                s.openai_model = x.to_string();
            }
            if let Some(x) = v["live_model"].as_str() {
                s.live_model = x.to_string();
            }
            if let Some(x) = v["live_interval_secs"].as_u64() {
                s.live_interval_secs = x.max(5);
            }
            if let Some(x) = v["live_timeout_secs"].as_u64() {
                s.live_timeout_secs = x.max(10);
            }
            for (key, dst) in [
                ("mic_device", &mut s.mic_device),
                ("mic_device_name", &mut s.mic_device_name),
                ("system_device", &mut s.system_device),
                ("system_device_name", &mut s.system_device_name),
            ] {
                if let Some(x) = v[key].as_str() {
                    *dst = x.to_string();
                }
            }
            if let Some(x) = v["claude_cwd"].as_str() {
                s.claude_cwd = PathBuf::from(x);
            }
            if let Some(x) = v["claude_path"].as_str() {
                s.claude_path = PathBuf::from(x);
            }
            if let Some(x) = v["always_on_top"].as_bool() {
                s.always_on_top = x;
            }
            if let Some(x) = v["max_screen_lines"].as_u64() {
                s.max_screen_lines = (x as usize).clamp(50, 5000);
            }
            if let Some(x) = v["diarize"].as_bool() {
                s.diarize = x;
            }
            if let Some(x) = v["anthropic_api_key"].as_str() {
                s.anthropic_api_key = x.to_string();
            }
            if let Some(x) = v["openai_compat_api_key"].as_str() {
                s.openai_compat_api_key = x.to_string();
            }
            owner_only_permissions(&c);
            s.source = Some(c);
            break;
        }
        s
    }
}

/// One read-modify-write of the settings file for any number of keys: the file is read
/// once, every pair is set, and the result is written atomically (tmp + rename). Keys that
/// are not in `pairs` — including keys this version does not know — are kept as they are.
fn write_keys(path: &Path, pairs: &[(&str, serde_json::Value)]) -> std::io::Result<()> {
    let mut v = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));
    for (key, value) in pairs {
        if value.is_null() {
            if let Some(m) = v.as_object_mut() {
                m.remove(*key);
            }
        } else {
            v[key] = value.clone();
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap_or_default())?;
    std::fs::rename(&tmp, path)?;
    owner_only_permissions(path);
    Ok(())
}

/// Linux: the settings file can hold API keys, so it must be readable by the owner
/// only. Applied after every write and on load too, so files written before keys
/// existed (or copied in) are tightened as well. Does nothing on Windows, where the
/// per-user config folder is already private to the account.
#[cfg(unix)]
fn owner_only_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(path).map(|m| m.permissions().mode() & 0o777 != 0o600).unwrap_or(false) {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[cfg(not(unix))]
fn owner_only_permissions(_path: &Path) {}

impl Settings {
    /// Minutes engine name for logs and the GUI.
    pub fn engine_name(&self) -> &'static str {
        match self.minutes_engine {
            Engine::Cli => "Claude Code",
            Engine::Anthropic => "Anthropic API",
            Engine::OpenAi => "OpenAI 互換 API",
        }
    }

    /// The model a clean-minutes call actually uses (`openai` uses `openai_model`).
    pub fn final_model(&self) -> &str {
        effective_model(&self.minutes_engine, &self.minutes_model, &self.openai_model)
    }

    /// The model a rolling/live update actually uses (`openai` uses `openai_model`, not `live_model`).
    pub fn live_update_model(&self) -> &str {
        effective_model(&self.minutes_engine, &self.live_model, &self.openai_model)
    }

    /// The file that was read, else MN_CONFIG, else the per-user config file.
    fn save_path(&self) -> PathBuf {
        self.source
            .clone()
            .or_else(|| std::env::var("MN_CONFIG").ok().map(PathBuf::from))
            .or_else(user_config_path)
            .unwrap_or_else(|| PathBuf::from("meeting-notes.json"))
    }

    /// Writes one key into the settings file, keeping every other key as it is.
    pub fn save_key(&self, key: &str, value: serde_json::Value) -> std::io::Result<PathBuf> {
        self.save_keys(&[(key, value)])
    }

    /// Writes several keys in one file write (the settings window saves this way),
    /// keeping every other key as it is.
    pub fn save_keys(&self, pairs: &[(&str, serde_json::Value)]) -> std::io::Result<PathBuf> {
        let path = self.save_path();
        write_keys(&path, pairs)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::{api_key_set, claude_code_found, effective_model, engine_key, http_url_is_insecure_external, pick_key, probe_exit0, write_keys, Engine, MinutesConf, Settings};

    fn test_dir(name: &str) -> std::path::PathBuf {
        std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-tmp")
            .join(format!("settings-{name}-{}", std::process::id()))
    }

    #[test]
    fn effective_model_picks_openai_model_only_for_the_openai_engine() {
        assert_eq!(effective_model(&Engine::Cli, "claude-a", "gpt-x"), "claude-a");
        assert_eq!(effective_model(&Engine::Anthropic, " claude-a ", "gpt-x"), "claude-a");
        assert_eq!(effective_model(&Engine::OpenAi, "claude-a", " gpt-x "), "gpt-x");
        assert_eq!(effective_model(&Engine::OpenAi, "claude-a", ""), "");
    }

    #[test]
    fn write_keys_creates_the_user_config_folder_and_keeps_other_keys() {
        let root = test_dir("keep");
        let path = root.join("nested").join("meeting-notes.json");
        write_keys(&path, &[("minutes_mode", serde_json::json!("live"))]).unwrap();
        write_keys(&path, &[("diarize", serde_json::json!(false))]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["minutes_mode"], "live");
        assert_eq!(v["diarize"], false);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn write_keys_saves_many_keys_at_once_and_keeps_unknown_keys() {
        let root = test_dir("multi");
        let path = root.join("meeting-notes.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, r#"{"unknown_keep": 42, "minutes_model": "old", "minutes_engine": "cli"}"#).unwrap();
        write_keys(
            &path,
            &[
                ("minutes_engine", serde_json::json!("api")),
                ("minutes_model", serde_json::json!("claude-a")),
                ("live_model", serde_json::json!("claude-b")),
                ("openai_base_url", serde_json::json!("https://api.example.com/v1")),
                ("openai_model", serde_json::json!("gpt-x")),
            ],
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["unknown_keep"], 42);
        assert_eq!(v["minutes_engine"], "api");
        assert_eq!(v["minutes_model"], "claude-a");
        assert_eq!(v["live_model"], "claude-b");
        assert_eq!(v["openai_base_url"], "https://api.example.com/v1");
        assert_eq!(v["openai_model"], "gpt-x");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn minutes_conf_validate_checks_only_the_chosen_engines_fields() {
        let base = MinutesConf {
            engine: Engine::Cli,
            minutes_model: "claude-a".into(),
            live_model: "claude-b".into(),
            openai_base_url: String::new(),
            openai_model: String::new(),
            anthropic_api_key: String::new(),
            openai_compat_api_key: String::new(),
        };
        assert!(base.validate().is_ok());
        let mut c = base.clone();
        c.minutes_model = "  ".into();
        assert!(c.validate().is_err());
        let mut c = base.clone();
        c.live_model = String::new();
        assert!(c.validate().is_err());
        // empty openai fields do not block a Claude engine
        let mut c = base.clone();
        c.engine = Engine::OpenAi;
        assert!(c.validate().is_err()); // openai_model is empty
        c.openai_model = "gpt-x".into();
        assert!(c.validate().is_err()); // base URL is empty
        c.openai_base_url = "ftp://x".into();
        assert!(c.validate().is_err()); // bad scheme
        c.openai_base_url = "https://api.openai.com/v1".into();
        assert!(c.validate().is_ok());
        // empty claude models do not block the openai engine
        c.minutes_model.clear();
        c.live_model.clear();
        assert!(c.validate().is_ok());
        // http:// for a local server is fine to save
        let mut c = base.clone();
        c.engine = Engine::OpenAi;
        c.openai_model = "local-model".into();
        c.openai_base_url = "http://127.0.0.1:8080/v1".into();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn minutes_conf_normalize_trims_the_text_fields() {
        let mut c = MinutesConf {
            engine: Engine::OpenAi,
            minutes_model: "  claude-a ".into(),
            live_model: "\tclaude-b\n".into(),
            openai_base_url: " https://api.example.com/v1 ".into(),
            openai_model: " gpt-x  ".into(),
            anthropic_api_key: "  sk-ant-x ".into(),
            openai_compat_api_key: " sk-oai-y\t".into(),
        };
        c.normalize();
        assert_eq!(c.minutes_model, "claude-a");
        assert_eq!(c.live_model, "claude-b");
        assert_eq!(c.openai_base_url, "https://api.example.com/v1");
        assert_eq!(c.openai_model, "gpt-x");
        assert_eq!(c.anthropic_api_key, "sk-ant-x");
        assert_eq!(c.openai_compat_api_key, "sk-oai-y");
    }

    #[test]
    fn pick_key_prefers_the_environment_and_treats_blank_as_missing() {
        // the environment variable wins over the settings file
        assert_eq!(pick_key(Some("env-key"), "file-key"), Some("env-key".to_string()));
        // blank environment values fall through to the settings file
        assert_eq!(pick_key(Some("   "), "file-key"), Some("file-key".to_string()));
        assert_eq!(pick_key(None, "file-key"), Some("file-key".to_string()));
        // whitespace around a key is trimmed
        assert_eq!(pick_key(Some("  env-key  "), ""), Some("env-key".to_string()));
        // blank everywhere means no key
        assert_eq!(pick_key(None, ""), None);
        assert_eq!(pick_key(Some(""), "  \t "), None);
    }

    /// A Settings with everything at its default except the two stored keys. Written out
    /// as a literal instead of `Settings::load()` so the test never depends on (or touches)
    /// the real settings file of the machine it runs on.
    fn settings_with_keys(anthropic: &str, openai: &str) -> Settings {
        Settings {
            meetings_dir: std::path::PathBuf::from("meetings"),
            minutes_model: String::new(),
            minutes_timeout_secs: 900,
            minutes_live: false,
            minutes_engine: Engine::Cli,
            openai_base_url: String::new(),
            openai_model: String::new(),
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
            anthropic_api_key: anthropic.to_string(),
            openai_compat_api_key: openai.to_string(),
            source: None,
        }
    }

    /// Environment variables are process-wide and tests run in parallel threads, so the
    /// two tests that read or write the real key variables serialize on this lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn engine_key_reads_the_settings_value_of_the_right_engine() {
        let _g = ENV_LOCK.lock().unwrap();
        let s = settings_with_keys("sk-ant-test", "sk-oai-test");
        if std::env::var("ANTHROPIC_API_KEY").is_err() {
            assert_eq!(engine_key(&Engine::Anthropic, &s), Some("sk-ant-test".to_string()));
        }
        if std::env::var("OPENAI_COMPAT_API_KEY").is_err() {
            assert_eq!(engine_key(&Engine::OpenAi, &s), Some("sk-oai-test".to_string()));
        }
        // one engine never reads the other engine's key
        let s = settings_with_keys("", "sk-oai-test");
        if std::env::var("ANTHROPIC_API_KEY").is_err() {
            assert_eq!(engine_key(&Engine::Anthropic, &s), None);
        }
        // Claude Code has no key at all
        assert_eq!(engine_key(&Engine::Cli, &s), None);
    }

    #[test]
    fn engine_key_prefers_the_environment_variable_over_the_settings_file() {
        let _g = ENV_LOCK.lock().unwrap();
        // whatever the machine had is restored afterwards, so a developer with a real key
        // set keeps their environment untouched
        let saved = std::env::var("ANTHROPIC_API_KEY").ok();
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "env-wins");
        }
        let s = settings_with_keys("file-key", "");
        assert_eq!(engine_key(&Engine::Anthropic, &s), Some("env-wins".to_string()));
        // a blank variable falls through to the settings file, and removing it does too
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "   ");
        }
        assert_eq!(engine_key(&Engine::Anthropic, &s), Some("file-key".to_string()));
        unsafe {
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
        assert_eq!(engine_key(&Engine::Anthropic, &s), Some("file-key".to_string()));
        unsafe {
            match saved {
                Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
                None => std::env::remove_var("ANTHROPIC_API_KEY"),
            }
        }
    }

    #[test]
    fn write_keys_null_removes_the_key_and_keeps_the_rest() {
        let root = test_dir("remove");
        let path = root.join("meeting-notes.json");
        write_keys(
            &path,
            &[
                ("anthropic_api_key", serde_json::json!("sk-ant-x")),
                ("minutes_engine", serde_json::json!("api")),
            ],
        )
        .unwrap();
        // saving with an empty field writes Null, which removes the key entirely
        write_keys(&path, &[("anthropic_api_key", serde_json::Value::Null)]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(v.get("anthropic_api_key").is_none());
        assert_eq!(v["minutes_engine"], "api");
        std::fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn write_keys_makes_the_file_owner_only_on_linux() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_dir("perms");
        let path = root.join("meeting-notes.json");
        write_keys(&path, &[("minutes_engine", serde_json::json!("api"))]).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // a permissive existing file is tightened on the next write too
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_keys(&path, &[("diarize", serde_json::json!(true))]).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn http_url_is_insecure_external_only_flags_remote_http() {
        assert!(http_url_is_insecure_external("http://api.example.com/v1"));
        assert!(http_url_is_insecure_external("http://172.32.0.10/v1"));
        assert!(!http_url_is_insecure_external("https://api.example.com/v1"));
        assert!(!http_url_is_insecure_external("http://127.0.0.1:8080/v1"));
        assert!(!http_url_is_insecure_external("http://localhost:11434/v1"));
        assert!(!http_url_is_insecure_external("http://[::1]:8080/v1"));
        assert!(!http_url_is_insecure_external("http://192.168.1.5/v1"));
        assert!(!http_url_is_insecure_external("http://10.0.0.2/v1"));
        assert!(!http_url_is_insecure_external("http://172.16.0.10/v1"));
        assert!(!http_url_is_insecure_external("http://172.31.255.1/v1"));
        assert!(!http_url_is_insecure_external("http://nas.local:8000/v1"));
    }

    #[test]
    fn api_key_set_is_true_only_for_a_nonempty_value() {
        // PATH exists in every test process; only its presence is checked, never the value
        assert!(api_key_set("PATH"));
        assert!(!api_key_set("MN_TEST_DEFINITELY_UNSET_KEY_9Z"));
        // a whitespace-only value counts as missing too
        unsafe {
            std::env::set_var("MN_TEST_KEY_WS_ONLY", "  \t ");
        }
        assert!(!api_key_set("MN_TEST_KEY_WS_ONLY"));
        unsafe {
            std::env::remove_var("MN_TEST_KEY_WS_ONLY");
        }
    }

    #[test]
    fn key_env_names_the_variable_each_api_engine_reads() {
        assert_eq!(Engine::Cli.key_env(), None);
        assert_eq!(Engine::Anthropic.key_env(), Some("ANTHROPIC_API_KEY"));
        assert_eq!(Engine::OpenAi.key_env(), Some("OPENAI_COMPAT_API_KEY"));
    }

    #[test]
    fn probe_exit0_is_true_for_exit0_and_false_for_nonzero_or_missing() {
        #[cfg(windows)]
        let (prog, ok, bad) = ("cmd", &["/c", "exit", "0"][..], &["/c", "exit", "3"][..]);
        #[cfg(not(windows))]
        let (prog, ok, bad) = ("sh", &["-c", "exit 0"][..], &["-c", "exit 3"][..]);
        assert!(probe_exit0(std::path::Path::new(prog), ok, 5));
        assert!(!probe_exit0(std::path::Path::new(prog), bad, 5));
        assert!(!probe_exit0(std::path::Path::new("mn-no-such-program-xyz"), &["--version"], 1));
    }

    #[test]
    fn probe_exit0_kills_a_command_that_takes_too_long() {
        #[cfg(windows)]
        let (prog, args) = ("ping", &["-n", "3", "127.0.0.1"][..]); // three pings ~= 2 s
        #[cfg(not(windows))]
        let (prog, args) = ("sleep", &["3"][..]);
        let t0 = std::time::Instant::now();
        assert!(!probe_exit0(std::path::Path::new(prog), args, 1));
        assert!(t0.elapsed() < std::time::Duration::from_secs(3), "the child was not killed on time");
    }

    #[test]
    fn claude_code_found_follows_the_version_exit_code() {
        // fake claude scripts: exit 0 -> "found", nonzero -> "not found"
        let root = test_dir("claude");
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(windows)]
        let (ok, bad) = (root.join("fake-claude.cmd"), root.join("bad-claude.cmd"));
        #[cfg(not(windows))]
        let (ok, bad) = (root.join("fake-claude"), root.join("bad-claude"));
        #[cfg(windows)]
        {
            std::fs::write(&ok, "@exit /b 0\r\n").unwrap();
            std::fs::write(&bad, "@exit /b 7\r\n").unwrap();
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&ok, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::write(&bad, "#!/bin/sh\nexit 7\n").unwrap();
            std::fs::set_permissions(&ok, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(claude_code_found(&ok));
        assert!(!claude_code_found(&bad));
        assert!(!claude_code_found(std::path::Path::new("mn-no-such-claude-xyz")));
        std::fs::remove_dir_all(&root).ok();
    }
}

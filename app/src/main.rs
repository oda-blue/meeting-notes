// Release builds are a GUI app (no console window, pinnable to the taskbar).
// CLI subcommands re-attach to the launching terminal in main().
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod asr;
mod cuda_pack;
mod devices;
mod diarize;
mod gui;
mod gui_text;
mod gui_theme;
mod live;
mod minutes;
mod pipeline;
mod postprocess;
mod settings;
mod vad;
mod wav;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "meeting-notes", about = "Online meeting: record -> transcribe -> append to files (no UI)")]
struct Cli {
    /// No subcommand = open the window (same as `gui`).
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(clap::Args, Clone)]
pub struct Common {
    /// ggml whisper model (default: models/ggml-large-v3.bin found near the exe, else ggml-large-v3-turbo-q8_0.bin or ggml-large-v3-turbo.bin)
    #[arg(long, env = "MN_MODEL")]
    pub model: Option<PathBuf>,
    /// ggml Silero VAD model (default: models/ggml-silero-v5.1.2.bin)
    #[arg(long, env = "MN_VAD_MODEL")]
    pub vad_model: Option<PathBuf>,
    /// whisper CPU threads
    #[arg(long, default_value_t = 4)]
    pub threads: i32,
    /// Max utterances waiting for the transcriber (back-pressure beyond this)
    #[arg(long, default_value_t = pipeline::QUEUE_CAP)]
    pub queue: usize,
}

#[derive(clap::Args, Clone, Default)]
pub struct GuiArgs {
    /// Folder that holds one sub-folder per meeting (default: settings file, else the user's Documents folder)
    #[arg(long)]
    meetings_dir: Option<PathBuf>,
    /// Path to mn-recorder.exe (default: searched near the exe, or MN_RECORDER)
    #[arg(long, env = "MN_RECORDER")]
    recorder: Option<PathBuf>,
    /// Test: feed made-up lines instead of recording
    #[arg(long, hide = true)]
    demo: bool,
    /// Test: start right away
    #[arg(long, hide = true)]
    auto_start: bool,
    /// Test: stop (and close) after this many seconds of recording
    #[arg(long, hide = true)]
    auto_stop_secs: Option<u64>,
    /// Test: save a picture of the window (only the window) to this PNG and close
    #[arg(long, hide = true)]
    shot: Option<PathBuf>,
    #[arg(long, hide = true, default_value_t = 3)]
    shot_after: u64,
    /// Test: switch the minutes mode ("live" / "after") after --auto-mode-secs seconds (saved like a click)
    #[arg(long, hide = true)]
    auto_mode: Option<String>,
    #[arg(long, hide = true, default_value_t = 0)]
    auto_mode_secs: u64,
    /// Test: run one scripted copy action (drag, line, meta, text, min, minmenu) and close
    #[arg(long, hide = true)]
    selftest_copy: Option<String>,
    /// Test: open the settings window, type into the first model field and press 保存
    /// through real egui input events, then close (exit code shows whether it worked)
    #[arg(long, hide = true)]
    selftest_settings: bool,
    /// Test: wait this many seconds before --auto-start
    #[arg(long, hide = true, default_value_t = 0)]
    auto_start_delay_secs: u64,
    /// Test: open the device panel at start
    #[arg(long, hide = true)]
    open_devices: bool,
    /// Test: pick the output (render) device whose name contains this, once the list is known
    #[arg(long, hide = true)]
    pick_system: Option<String>,
    /// Test: pick the input (capture) device whose name contains this
    #[arg(long, hide = true)]
    pick_mic: Option<String>,
    /// Test: close the window after this many seconds (not while recording)
    #[arg(long, hide = true)]
    auto_close_secs: Option<u64>,
    /// Test: window size for --shot, e.g. 440x680
    #[arg(long, hide = true)]
    shot_size: Option<String>,
    /// Test: show a fixed made-up screen state (idle, rec, warn, finishing, done, made, tab-live, tab-final, tab-after, ...)
    #[arg(long, hide = true)]
    scene: Option<String>,
    /// Test: folder with made-up transcript.jsonl / minutes.md for --scene
    #[arg(long, hide = true)]
    scene_dir: Option<PathBuf>,
    /// Test: open the settings window at start (for screenshots)
    #[arg(long, hide = true)]
    open_settings: bool,
    /// Test: keep the OpenAI-compatible model list popup open in the settings window
    #[arg(long, hide = true)]
    openai_list_open: bool,
    /// Test: start the CUDA pack download as soon as the settings window opens
    #[arg(long, hide = true)]
    selftest_cuda_download: bool,
    #[command(flatten)]
    common: CommonOpt,
}

/// `Common` for the window, where every option is optional (defaults as in `Common`).
#[derive(clap::Args, Clone, Default)]
pub struct CommonOpt {
    #[arg(long, env = "MN_MODEL")]
    model: Option<PathBuf>,
    #[arg(long, env = "MN_VAD_MODEL")]
    vad_model: Option<PathBuf>,
    #[arg(long)]
    threads: Option<i32>,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn FreeConsole() -> i32;
}

fn run_gui(g: GuiArgs) -> Result<()> {
    // The window does not need the black console window. Keep it with MN_KEEP_CONSOLE=1 (logs).
    #[cfg(windows)]
    if std::env::var_os("MN_KEEP_CONSOLE").is_none() {
        unsafe {
            FreeConsole();
        }
    }
    let mut settings = settings::Settings::load();
    if let Some(d) = g.meetings_dir {
        settings.meetings_dir = d;
    }
    let common = Common {
        model: g.common.model,
        vad_model: g.common.vad_model,
        threads: g.common.threads.unwrap_or(4),
        queue: pipeline::QUEUE_CAP,
    };
    gui::run(gui::GuiOpts {
        settings,
        common,
        recorder: g.recorder,
        demo: g.demo,
        auto_start: g.auto_start,
        auto_stop_secs: g.auto_stop_secs,
        shot: g.shot.map(|p| (p, g.shot_after)),
        shot_size: g.shot_size.as_deref().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some([w.parse().ok()?, h.parse().ok()?])
        }),
        auto_mode: g.auto_mode.map(|m| (m == "live", g.auto_mode_secs)),
        selftest: g.selftest_copy.or(g.selftest_settings.then(|| "settings".to_string())),
        auto_start_delay_secs: g.auto_start_delay_secs,
        open_devices: g.open_devices,
        pick_system: g.pick_system,
        pick_mic: g.pick_mic,
        auto_close_secs: g.auto_close_secs,
        scene: g.scene,
        scene_dir: g.scene_dir,
        open_settings: g.open_settings,
        openai_list_open: g.openai_list_open,
        selftest_cuda_download: g.selftest_cuda_download,
    })
}

#[derive(Subcommand)]
enum Cmd {
    /// Start mn-recorder and transcribe while the WAVs grow. Ctrl+C to stop.
    Record {
        /// Meeting folder (mic.wav, system.wav, transcript.* are written here)
        #[arg(long)]
        out: PathBuf,
        /// Path to mn-recorder.exe (default: searched near the exe, or MN_RECORDER)
        #[arg(long, env = "MN_RECORDER")]
        recorder: Option<PathBuf>,
        /// Microphone: @auto (default), a device ID or a name (see `mn-recorder --list-devices`)
        #[arg(long)]
        mic: Option<String>,
        /// Speaker audio: @auto (default), a device ID or a name
        #[arg(long)]
        system: Option<String>,
        #[command(flatten)]
        common: Common,
    },
    /// Open the small window (start / stop, live transcript, minutes).
    Gui {
        #[command(flatten)]
        g: GuiArgs,
    },
    /// Make minutes (minutes.md) from <dir>/transcript.jsonl (Claude Code CLI by default, or an HTTP API: Anthropic / OpenAI-compatible).
    Minutes {
        #[arg(long)]
        dir: PathBuf,
        /// Claude model (default: settings file, else claude-sonnet-5-5)
        #[arg(long)]
        model: Option<String>,
        /// Time limit in seconds
        #[arg(long)]
        timeout: Option<u64>,
        /// Minutes engine: cli = `claude -p` (subscription login, default), api/anthropic = Anthropic API
        /// (key: settings file or ANTHROPIC_API_KEY), openai = OpenAI-compatible endpoint (key: settings file or OPENAI_COMPAT_API_KEY)
        #[arg(long, value_parser = ["cli", "api", "anthropic", "openai"])]
        engine: Option<String>,
    },
    /// Transcribe an already recorded folder (mic.wav + system.wav), chunk by chunk.
    Transcribe {
        #[arg(long)]
        dir: PathBuf,
        /// Where to write transcript.* (default: same as --dir)
        #[arg(long)]
        out: Option<PathBuf>,
        #[command(flatten)]
        common: Common,
    },
    /// Split the remote side (system.wav) by speaker after the meeting and rewrite
    /// transcript.* with 相手1/相手2/... (the live transcript is kept as transcript.live.*).
    Diarize {
        #[arg(long)]
        dir: PathBuf,
        #[command(flatten)]
        common: Common,
    },
}

/// Looks for `rel` in the exe's directory first, then in cwd, and all their parents.
pub fn find_up(rel: &str) -> Option<PathBuf> {
    let mut starts: Vec<PathBuf> = Vec::new();
    if let Ok(e) = std::env::current_exe() {
        if let Some(d) = e.parent() {
            starts.push(d.to_path_buf());
        }
    }
    if let Ok(c) = std::env::current_dir() {
        starts.push(c);
    }
    for s in starts {
        for d in s.ancestors() {
            let p = d.join(rel);
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(windows)]
pub const RECORDER_REL: &str = "recorder/bin/mn-recorder.exe";
#[cfg(not(windows))]
pub const RECORDER_REL: &str = "recorder/bin/mn-recorder";
#[cfg(windows)]
pub const RECORDER_WHAT: &str = "mn-recorder.exe";
#[cfg(not(windows))]
pub const RECORDER_WHAT: &str = "mn-recorder";

pub fn resolve(opt: &Option<PathBuf>, rel: &str, what: &str) -> Result<PathBuf> {
    if let Some(p) = opt {
        if p.exists() {
            return Ok(p.clone());
        }
        bail!("{what} not found: {}", p.display());
    }
    match find_up(rel) {
        Some(p) => Ok(p),
        None => bail!("{what} not found (looked for {rel} near cwd and exe); pass it explicitly"),
    }
}

/// Default whisper model: large-v3 (best quality in our Japanese test), else the
/// smaller/faster large-v3-turbo when only that one is installed.
pub fn resolve_whisper(opt: &Option<PathBuf>) -> Result<PathBuf> {
    if opt.is_none() {
        if let Some(p) = find_up("models/ggml-large-v3.bin") {
            return Ok(p);
        }
        if let Some(p) = find_up("models/ggml-large-v3-turbo-q8_0.bin") {
            return Ok(p);
        }
    }
    resolve(opt, "models/ggml-large-v3-turbo.bin", "whisper model")
}

/// A GUI-subsystem exe starts without a console. When launched from a terminal,
/// attach to it so CLI output (`--help`, `minutes`, `record`, ...) still shows.
/// Redirected stdout/stderr (pipes, files) are inherited and work without this.
#[cfg(windows)]
fn attach_parent_console() {
    unsafe extern "system" {
        fn AttachConsole(pid: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console();
    let cli = Cli::parse();
    let Some(cmd) = cli.cmd else {
        return run_gui(GuiArgs::default());
    };
    match cmd {
        Cmd::Gui { g } => run_gui(g),
        Cmd::Minutes { dir, model, timeout, engine } => {
            let mut s = settings::Settings::load();
            if let Some(m) = model {
                s.minutes_model = m;
            }
            if let Some(t) = timeout {
                s.minutes_timeout_secs = t;
            }
            if let Some(e) = engine {
                s.minutes_engine = settings::Engine::from_str(&e);
            }
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let path = minutes::run(&dir, &s, &cancel, &|m| eprintln!("{m}"))?;
            println!("{}", path.display());
            Ok(())
        }
        Cmd::Record { out, recorder, mic, system, common } => {
            let model = resolve_whisper(&common.model)?;
            let vad = resolve(&common.vad_model, "models/ggml-silero-v5.1.2.bin", "VAD model")?;
            let rec = resolve(&recorder, RECORDER_REL, RECORDER_WHAT)?;
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let stop = stop.clone();
                ctrlc::set_handler(move || {
                    if stop.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        eprintln!("second Ctrl+C: aborting now (unprocessed audio stays in the WAV files)");
                        std::process::exit(130);
                    }
                    eprintln!("Ctrl+C: stopping the recorder, then finishing the remaining audio (Ctrl+C again to abort)");
                })?;
            }
            pipeline::record(&out, &rec, &model, &vad, &common, stop, None, &pipeline::RecDevices { mic, system })
        }
        Cmd::Transcribe { dir, out, common } => {
            let model = resolve_whisper(&common.model)?;
            let vad = resolve(&common.vad_model, "models/ggml-silero-v5.1.2.bin", "VAD model")?;
            let out = out.unwrap_or_else(|| dir.clone());
            pipeline::transcribe(Path::new(&dir), &out, &model, &vad, &common)
        }
        Cmd::Diarize { dir, common } => {
            let model = resolve_whisper(&common.model)?;
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let log = |s: String| postprocess::append_log(&dir, &s);
            match diarize::relabel(&dir, &model, common.threads, &cancel, &log) {
                Ok(lines) => {
                    eprintln!("{} 行を書きました: {}", lines.len(), dir.join("transcript.jsonl").display());
                    Ok(())
                }
                Err(e) => {
                    postprocess::append_log(&dir, &format!("話者分け: 失敗しました: {e:#}"));
                    Err(e)
                }
            }
        }
    }
}

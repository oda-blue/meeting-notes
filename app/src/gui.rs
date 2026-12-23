//! Small memo window (eframe / egui), "案 B 議事メモ": light, one column, a thin coloured bar at the
//! left of every utterance.
//!
//! Threads: UI thread (this file) <- bounded channel (256 events) <- one pipeline thread that runs
//! `pipeline::record` (recorder child, 2 reader threads, the transcriber thread). A second, separate
//! thread (`live.rs`) owns every `claude` call (rolling minutes during the meeting, clean minutes at the end).
//! The UI keeps only the latest `max_screen_lines` lines; the full text is in transcript.jsonl / transcript.md.
//! The window repaints only when an event arrives or once per second while recording / updating minutes
//! (clock); idle = no repaint at all.

use crate::devices::{self, Dev, DeviceList, Poller, WEv, Watcher};
use crate::gui_theme::*;
use crate::gui_text::{bold_font, copy_raw, render_md, text_label, FixCopy};
use crate::live::{self, Cmd, Out};
use crate::pipeline::{self, Ev, Notifier, RecDevices, RecStatus};
use crate::settings::{Engine, MinutesConf, Settings};
use crate::Common;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, Rect, RichText, Sense, Stroke, Ui,
};
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const EV_CAP: usize = 256;
/// Seconds without audio from a device before the warning is shown.
const NO_AUDIO_SECS: u64 = 10;
/// Seconds of unread audio at which "transcription is behind" is shown.
const LAG_WARN_SECS: f64 = 20.0;

/// OpenAI-compatible endpoint presets (label, base URL, example model for the field hint).
const OPENAI_PRESETS: [(&str, &str, &str); 3] = [
    ("OpenAI", "https://api.openai.com/v1", "gpt-4o-mini"),
    ("Gemini", "https://generativelanguage.googleapis.com/v1beta/openai", "gemini-3.5-flash"),
    ("OpenRouter", "https://openrouter.ai/api/v1", "anthropic/claude-sonnet-4.5"),
];

fn openai_preset_model_for_base(base: &str) -> Option<&'static str> {
    let base = base.trim().trim_end_matches('/');
    OPENAI_PRESETS.iter().find(|(_, url, _)| url.trim_end_matches('/') == base).map(|(_, _, model)| *model)
}

#[derive(Clone, Debug, PartialEq)]
enum OpenAiModelListState {
    Idle,
    Loading,
    Ready(usize),
    Failed(String),
}


pub struct GuiOpts {
    pub settings: Settings,
    pub common: Common,
    pub recorder: Option<PathBuf>,
    /// Feed made-up lines instead of recording (for look-and-feel checks).
    pub demo: bool,
    pub auto_start: bool,
    pub auto_stop_secs: Option<u64>,
    pub shot: Option<(PathBuf, u64)>,
    pub shot_size: Option<[f32; 2]>,
    pub auto_start_delay_secs: u64,
    pub open_devices: bool,
    pub pick_system: Option<String>,
    pub pick_mic: Option<String>,
    pub auto_close_secs: Option<u64>,
    /// Test: run one scripted copy action (drag, line, meta, text, min, minmenu)
    pub selftest: Option<String>,
    /// Test: (live?, after secs) switch of the minutes mode
    pub auto_mode: Option<(bool, u64)>,
    /// Fixed made-up screen state for screenshots (no recording).
    pub scene: Option<String>,
    pub scene_dir: Option<PathBuf>,
    /// Test: open the settings window at start (for screenshots).
    pub open_settings: bool,
    /// Test: keep the OpenAI-compatible model list popup open (for screenshots).
    pub openai_list_open: bool,
    /// Test: start the CUDA pack download as soon as the settings window opens.
    pub selftest_cuda_download: bool,
}

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Idle,
    /// recorder started, whisper model loading
    Loading,
    Recording,
    Finishing,
    Done,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Text,
    Minutes,
}

struct Line {
    start: f64,
    mine: bool,
    /// Speaker label as written in the transcript (自分 / 相手 / 相手1 ...).
    who: String,
    text: String,
}

struct App {
    o: GuiOpts,
    phase: Phase,
    lines: VecDeque<Line>,
    skipped: u64,
    rx: Option<Receiver<Ev>>,
    stop: Option<Arc<AtomicBool>>,
    started: Instant,
    status: Option<RecStatus>,
    bad_since: [Option<Instant>; 2],
    reconnecting: HashSet<String>,
    rec_error: Option<String>,
    notes: Vec<String>,
    meeting_dir: Option<PathBuf>,
    close_when_done: bool,
    closing_requested: bool,
    /// a second close while busy: ask whether to quit without waiting
    force_close_ask: bool,
    close_after_min: bool,
    top: bool,
    t0: Instant,
    shot_taken: bool,
    auto_started: bool,
    auto_stopped: bool,
    // minutes
    worker: Option<live::Handle>,
    live: Arc<AtomicBool>,
    /// engine + models the minutes calls use; shared with the worker (mid-meeting changes apply)
    minutes_conf: Arc<RwLock<MinutesConf>>,
    /// the settings window is open
    settings_open: bool,
    /// the values being edited in the settings window (None while it is closed)
    conf_draft: Option<MinutesConf>,
    /// why the settings could not be saved (shown inside the window)
    conf_err: Option<String>,
    /// true while the user asks to see the typed API key (default is masked dots)
    conf_show_key: bool,
    /// the OpenAI-endpoint preset last picked on the settings page (screen state only, never saved)
    conf_preset: Option<&'static str>,
    openai_model_list_rx: Option<Receiver<(u64, Result<Vec<String>, String>)>>,
    openai_model_list_state: OpenAiModelListState,
    openai_model_list_items: Vec<String>,
    openai_model_list_input_fp: Option<u64>,
    openai_model_list_pending: Option<(u64, Instant)>,
    openai_model_list_size_pass: bool,
    /// `claude --version` probe for the settings page (`claude_found` = None while the check
    /// still runs). Re-done at startup and every time the settings page opens.
    claude_probe_rx: Option<Receiver<bool>>,
    claude_found: Option<bool>,
    /// NVIDIA GPU / CUDA pack probe for the settings page (None while it runs).
    cuda_probe_rx: Option<Receiver<crate::cuda_pack::Probe>>,
    cuda_probe: Option<crate::cuda_pack::Probe>,
    /// the running CUDA pack download (settings page); progress is read from inside
    cuda_job: Option<crate::cuda_pack::DownloadJob>,
    /// a download just finished: the engines only load at startup, so a restart is needed
    cuda_restart_needed: bool,
    /// why the last CUDA pack download failed (shown with a retry button)
    cuda_error: Option<String>,
    tab: Tab,
    min_text: String,
    /// Some((since, is_final)) while a `claude` call runs
    min_busy: Option<(Instant, bool)>,
    last_update: Option<String>,
    live_clock: Instant,
    live_err: Option<String>,
    final_err: Option<String>,
    final_path: Option<PathBuf>,
    /// After-meeting step progress, shown in place of "処理中".
    progress: Option<String>,
    final_secs: f64,
    /// a clean minutes result arrived while the minutes tab was not shown
    min_unseen: bool,
    /// two columns (true) or tabs (false); switches with a little hysteresis
    wide: Option<bool>,
    /// (0 = transcript, 1 = minutes, since) the copy button shows "コピーしました" for a moment
    copied: Option<(u8, Instant)>,
    selftest: Option<(String, u32)>,
    test_rects: Vec<Rect>,
    test_rows: Vec<Rect>,
    /// where the settings-window fields and its 「保存」 button were last drawn
    /// (only `--selftest-settings` reads them)
    conf_field_rects: Vec<Rect>,
    conf_save_rect: Rect,
    // devices
    /// where each choice field was drawn last (the list hangs under it)
    dev_field: [Rect; 2],
    /// when the device list was last read
    list_at: Instant,
    rec_missing: bool,
    /// which row's dropdown list is open (0 = mic, 1 = system)
    dev_dd: Option<usize>,
    poller: Option<Poller>,
    /// level stream for the selected devices (idle + panel open only); the key is the selection it was started with
    watcher: Option<Watcher>,
    watch_key: (String, String),
    /// smoothed level (dB) shown in the bars, and the one last painted
    dev_db: [f64; 2],
    dev_db_drawn: [f64; 2],
    dev: Option<DeviceList>,
    dev_err: Option<String>,
    /// peak of the selected / running devices (mic, system), 0..1
    dev_peak: [Option<f64>; 2],
    dev_zero_bytes: bool,
    quiet_since: [Option<Instant>; 2],
    rec_peak_at: Instant,
    dev_missing: [bool; 2],
    // layout
    content_h: f32,
}

fn fmt_hms(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}


fn bold(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(bold_font(size))
}

#[cfg(windows)]
fn load_font(names: &[&str]) -> Option<Vec<u8>> {
    let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    names.iter().find_map(|f| std::fs::read(Path::new(&win).join("Fonts").join(f)).ok())
}

#[cfg(windows)]
fn add_system_font(defs: &mut egui::FontDefinitions, name: &str, files: &[&str]) -> bool {
    let Some(bytes) = load_font(files) else { return false };
    defs.font_data.insert(name.to_string(), Arc::new(egui::FontData::from_owned(bytes)));
    true
}

#[cfg(windows)]
fn installed_font_names(defs: &egui::FontDefinitions, names: &[&str]) -> Vec<String> {
    names.iter().filter(|n| defs.font_data.contains_key(**n)).map(|n| (*n).to_string()).collect()
}

#[cfg(windows)]
fn install_fonts(ctx: &egui::Context) {
    let mut defs = egui::FontDefinitions::empty();
    let jp = add_system_font(&mut defs, "jp", &["YuGothM.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc", "yumin.ttf"]);
    add_system_font(&mut defs, "jpb", &["YuGothB.ttc", "meiryob.ttc"]);
    add_system_font(&mut defs, "mono", &["consola.ttf", "cour.ttf"]);
    add_system_font(&mut defs, "mono-jp", &["msgothic.ttc"]);
    add_system_font(&mut defs, "emoji", &["seguiemj.ttf"]);
    add_system_font(&mut defs, "symbols", &["seguisym.ttf"]);
    if !jp {
        eprintln!("日本語フォントが見つかりませんでした（文字が四角になります）");
    }
    defs.families.insert(FontFamily::Proportional, installed_font_names(&defs, &["jp", "emoji", "symbols", "mono", "mono-jp"]));
    defs.families.insert(FontFamily::Monospace, installed_font_names(&defs, &["mono", "mono-jp", "jp", "emoji", "symbols"]));
    // bold: a real bold face under another name; without one, the regular face (emphasis by colour / size)
    defs.families.insert(FontFamily::Name("bold".into()), installed_font_names(&defs, &["jpb", "jp", "emoji", "symbols", "mono", "mono-jp"]));
    ctx.set_fonts(defs);
}

// Linux: eframe's system_fonts fallback (fontconfig through fontique) is asked for
// every glyph no installed font has, so CJK and emoji come from the system's fonts.
#[cfg(not(windows))]
fn install_fonts(ctx: &egui::Context) {
    // egui's bundled fonts for Latin; fontconfig covers CJK/emoji through the
    // system fallback. There is no bold font in the bundle, so bold is the same
    // shape as the body for now.
    let mut defs = egui::FontDefinitions::default();
    if let Some(prop) = defs.families.get(&FontFamily::Proportional).cloned() {
        defs.families.insert(FontFamily::Name("bold".into()), prop);
    }
    ctx.set_fonts(defs);
}

fn install_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Light);
    // The content is always light, so the native title bar must be light too. Without this
    // winit follows the OS dark mode and the bar comes out black over the light app (and on
    // Windows it sometimes keeps the stale dark paint, which egui then has to refresh).
    ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Light));
    let mut v = egui::Visuals::light();
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.extreme_bg_color = SURFACE;
    v.override_text_color = Some(TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    v.selection.bg_fill = ACTION;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = ACTION;
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.text_styles.insert(egui::TextStyle::Body, FontId::new(15.0, FontFamily::Proportional));
        s.text_styles.insert(egui::TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
        s.text_styles.insert(egui::TextStyle::Button, FontId::new(15.0, FontFamily::Proportional));
    });
}

#[derive(Clone, Copy, PartialEq)]
enum Icon {
    None,
    Play,
    Stop,
}

/// Rounded button with an optional triangle / square. Returns true when clicked (and enabled).
fn pill(ui: &mut Ui, icon: Icon, label: &str, fill: Color32, fg: Color32, enabled: bool, size: f32, min_w: f32, h: f32) -> bool {
    let galley = ui.painter().layout_no_wrap(label.to_string(), bold_font(size), fg);
    let off = size * 0.2;
    let icon_w = if icon == Icon::None { 0.0 } else { 11.0 + 8.0 };
    let w = (galley.size().x + icon_w + 36.0).max(min_w);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), if enabled { Sense::click() } else { Sense::hover() });
    let hot = enabled && resp.hovered();
    let fill = if hot { fill.gamma_multiply(0.88) } else { fill };
    if hot {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same((h / 2.0) as u8), fill);
    let total = icon_w + galley.size().x;
    let mut x = rect.center().x - total / 2.0;
    let cy = rect.center().y;
    match icon {
        Icon::Play => {
            let pts = vec![egui::pos2(x, cy - 6.0), egui::pos2(x, cy + 6.0), egui::pos2(x + 10.0, cy)];
            p.add(egui::Shape::convex_polygon(pts, fg, Stroke::NONE));
        }
        Icon::Stop => {
            p.rect_filled(Rect::from_center_size(egui::pos2(x + 5.5, cy), egui::vec2(11.0, 11.0)), 2.0, fg);
        }
        Icon::None => {}
    }
    x += icon_w;
    p.galley(egui::pos2(x, cy - galley.size().y / 2.0 + off), galley, fg);
    enabled && resp.clicked()
}

/// Small quiet button (text only; `on` = filled chip). Tooltip carries the explanation.
fn small_btn(ui: &mut Ui, text: &str, on: bool, tip: &str) -> bool {
    small_btn_rect(ui, text, on, tip).0
}

fn small_btn_rect(ui: &mut Ui, text: &str, on: bool, tip: &str) -> (bool, Rect) {
    let (fg, fill) = if on { (Color32::WHITE, ACTION) } else { (Color32::from_rgb(0x44, 0x4A, 0x52), Color32::from_rgb(0xEC, 0xE9, 0xE0)) };
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::new(12.5, FontFamily::Proportional), fg);
    let off = 2.5;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 18.0, 24.0), Sense::click());
    let resp = resp.on_hover_text(tip);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let fill = if resp.hovered() && !on { Color32::from_rgb(0xE2, 0xDF, 0xD5) } else { fill };
    let p = ui.painter();
    p.rect_filled(rect, 12.0, fill);
    p.galley(egui::pos2(rect.center().x - galley.size().x / 2.0, rect.center().y - galley.size().y / 2.0 + off), galley, fg);
    (resp.clicked(), rect)
}

fn small_tag(ui: &mut Ui, text: &str, fg: Color32, bg: Color32) {
    let g = ui.painter().layout_no_wrap(text.to_string(), bold_font(12.0), fg);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(g.size().x + 14.0, 20.0), Sense::hover());
    ui.painter().rect_filled(rect, 4.0, bg);
    ui.painter().galley(egui::pos2(rect.left() + 7.0, rect.center().y - g.size().y / 2.0 + 2.4), g, fg);
}

/// Segmented level meter (9 small cells, lit from the left; the top two are yellow). `quiet` = nothing lit.
fn level_bar(ui: &mut Ui, frac: Option<f32>, quiet: bool) -> Rect {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(70.0, 12.0), Sense::hover());
    let lit = if quiet { 0 } else { (frac.unwrap_or(0.0) * 9.0).round() as usize };
    let p = ui.painter();
    for i in 0..9 {
        let x = rect.left() + i as f32 * 8.0;
        let cell = Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(6.0, 12.0));
        let col = if i < lit {
            if i >= 7 { WARN_BORDER } else { OK_DOT }
        } else {
            Color32::from_rgb(0xE4, 0xE1, 0xD8)
        };
        p.rect_filled(cell, 2.0, col);
    }
    rect
}

/// A path the OS shell tools understand: absolute, canonicalized when possible.
/// On Windows every separator becomes a backslash and any verbatim prefix goes away.
fn shell_path(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().map(|c| c.join(p)).unwrap_or_else(|_| p.to_path_buf()) };
    let abs = std::fs::canonicalize(&abs).unwrap_or(abs);
    #[cfg(windows)]
    {
        let s = abs.to_string_lossy().replace('/', "\\");
        let s = s.strip_prefix("\\\\?\\").unwrap_or(&s);
        PathBuf::from(s.replace("\\.\\", "\\"))
    }
    #[cfg(not(windows))]
    {
        abs
    }
}

/// Opens a folder in Explorer. A folder that does not exist is created; if that fails the nearest existing parent is opened.
/// Returns the path that was handed to explorer.exe.
fn open_folder(p: &Path) -> Result<PathBuf, String> {
    let mut t = shell_path(p);
    if !t.is_dir() {
        let _ = std::fs::create_dir_all(&t);
        t = shell_path(&t);
    }
    while !t.is_dir() {
        match t.parent() {
            Some(par) if par != t => t = par.to_path_buf(),
            _ => return Err(format!("フォルダを開けません: {}", p.display())),
        }
    }
    #[cfg(windows)]
    {
        eprintln!("open folder: explorer.exe \"{}\"", t.display());
        std::process::Command::new("explorer.exe").arg(&t).spawn().map_err(|e| format!("エクスプローラーを開けません: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        eprintln!("open folder: xdg-open \"{}\"", t.display());
        std::process::Command::new("xdg-open").arg(&t).spawn().map_err(|e| format!("フォルダを開けません: {e}"))?;
    }
    Ok(t)
}

/// Opens a file with its default app (no console window).
fn open_file(p: &Path) -> Result<PathBuf, String> {
    let t = shell_path(p);
    if !t.is_file() {
        return Err(format!("ファイルがありません: {}", t.display()));
    }
    #[cfg(windows)]
    {
        eprintln!("open file: cmd /c start \"\" \"{}\"", t.display());
        let mut c = std::process::Command::new("cmd");
        c.args(["/c", "start", ""]).arg(&t);
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
        c.spawn().map_err(|e| format!("開けません: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        eprintln!("open file: xdg-open \"{}\"", t.display());
        std::process::Command::new("xdg-open").arg(&t).spawn().map_err(|e| format!("開けません: {e}"))?;
    }
    Ok(t)
}

fn clip(s: &str, n: usize) -> String {
    let one: String = s.lines().next().unwrap_or("").chars().take(n).collect();
    if s.chars().count() > n || s.lines().count() > 1 { format!("{one}…") } else { one }
}

fn spawn_startup_asr_warmup(o: &GuiOpts) {
    if o.demo || o.scene.is_some() || o.selftest.is_some() || o.shot.is_some() {
        return;
    }
    let model_opt = o.common.model.clone();
    let threads = o.common.threads;
    let _ = thread::Builder::new().name("asr-startup-warmup".into()).spawn(move || {
        if !crate::asr::warmup_worth_trying() {
            return;
        }
        let model = match crate::resolve_whisper(&model_opt) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("[asr] startup warmup skipped: {e:#}");
                return;
            }
        };
        eprintln!("[asr] startup warmup: preparing the transcription engine");
        let t = Instant::now();
        match crate::asr::warmup_model_once(&model.to_string_lossy(), threads) {
            Ok(()) => eprintln!("[asr] startup warmup: done after {:.1} s", t.elapsed().as_secs_f64()),
            Err(e) => eprintln!("[asr] startup warmup failed: {e:#}"),
        }
    });
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, o: GuiOpts) -> Self {
        install_fonts(&cc.egui_ctx);
        install_style(&cc.egui_ctx);
        spawn_startup_asr_warmup(&o);
        let top = o.settings.always_on_top;
        if top {
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }
        cc.egui_ctx.add_plugin(FixCopy); // added after egui's own plugins, so it runs after the selection copied its text
        let live = Arc::new(AtomicBool::new(o.settings.minutes_live));
        let minutes_conf = Arc::new(RwLock::new(MinutesConf::from_settings(&o.settings)));
        let mut app = App {
            o,
            phase: Phase::Idle,
            lines: VecDeque::new(),
            skipped: 0,
            rx: None,
            stop: None,
            started: Instant::now(),
            status: None,
            bad_since: [None, None],
            reconnecting: HashSet::new(),
            rec_error: None,
            notes: Vec::new(),
            meeting_dir: None,
            close_when_done: false,
            closing_requested: false,
            force_close_ask: false,
            close_after_min: false,
            top,
            t0: Instant::now(),
            shot_taken: false,
            auto_started: false,
            auto_stopped: false,
            worker: None,
            live,
            minutes_conf,
            settings_open: false,
            conf_draft: None,
            conf_err: None,
            conf_show_key: false,
            conf_preset: None,
            openai_model_list_rx: None,
            openai_model_list_state: OpenAiModelListState::Idle,
            openai_model_list_items: Vec::new(),
            openai_model_list_input_fp: None,
            openai_model_list_pending: None,
            openai_model_list_size_pass: false,
            claude_probe_rx: None,
            claude_found: None,
            cuda_probe_rx: None,
            cuda_probe: None,
            cuda_job: None,
            cuda_restart_needed: false,
            cuda_error: None,
            tab: Tab::Text,
            min_text: String::new(),
            min_busy: None,
            last_update: None,
            live_clock: Instant::now(),
            live_err: None,
            final_err: None,
            final_path: None,
            progress: None,
            final_secs: 0.0,
            min_unseen: false,
            wide: None,
            copied: None,
            selftest: None,
            test_rects: Vec::new(),
            test_rows: Vec::new(),
            conf_field_rects: Vec::new(),
            conf_save_rect: Rect::NOTHING,
            dev_field: [Rect::NOTHING; 2],
            list_at: Instant::now(),
            rec_missing: false,
            dev_dd: None,
            poller: None,
            watcher: None,
            watch_key: (String::new(), String::new()),
            dev_db: [-90.0; 2],
            dev_db_drawn: [-90.0; 2],
            dev: None,
            dev_err: None,
            dev_peak: [None, None],
            dev_zero_bytes: false,
            quiet_since: [None, None],
            rec_peak_at: Instant::now(),
            dev_missing: [false, false],
            content_h: 0.0,
        };
        app.selftest = app.o.selftest.clone().map(|m| (m, 0));
        if app.o.open_devices {
            app.dev_dd = Some(1);
        }
        if let Some(sc) = app.o.scene.clone() {
            app.apply_scene(&sc);
        }
        let selftest_settings = matches!(app.selftest.as_ref(), Some((m, _)) if m == "settings");
        if app.o.open_settings || selftest_settings || app.o.selftest_cuda_download {
            app.open_settings(&cc.egui_ctx);
            if app.o.selftest_cuda_download {
                app.start_cuda_download();
            }
        } else {
            app.refresh_claude_probe(&cc.egui_ctx);
        }
        app
    }

    /// Fixed screen states for screenshots (made-up data from `--scene-dir`).
    fn apply_scene(&mut self, name: &str) {
        let dir = self.o.scene_dir.clone().unwrap_or_default();
        if let Ok(raw) = std::fs::read_to_string(dir.join("transcript.jsonl")) {
            for l in raw.lines() {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
                let (Some(t), Some(sp)) = (v["text"].as_str(), v["speaker"].as_str()) else { continue };
                self.lines.push_back(Line { start: v["start"].as_f64().unwrap_or(0.0), mine: sp == "自分", who: sp.to_string(), text: t.to_string() });
            }
        }
        let minutes = std::fs::read_to_string(dir.join("minutes.md")).unwrap_or_default();
        self.meeting_dir = Some(dir.clone());
        let st = |ms: i64, mic: bool, lag: f64| RecStatus { elapsed_ms: ms, mic_ok: Some(mic), sys_ok: Some(true), state: "recording".into(), read_lag_secs: lag, queued: 0, mic_dev: "マイク (USB ヘッドセット)".into(), sys_dev: "スピーカー (USB ヘッドセット)".into() };
        let name = name.to_string();
        let (small, base) = name.split_once(':').map(|(a, b)| (a == "small", b)).unwrap_or((false, name.as_str()));
        let _ = small;
        let n = if base.starts_with("few") { 3 } else { usize::MAX };
        if n != usize::MAX {
            self.lines.truncate(n);
        }
        let base = base.trim_start_matches("few-");
        match base {
            "idle" => {
                self.lines.clear();
            }
            "rec" => {
                self.phase = Phase::Recording;
                self.status = Some(st(65_000, true, 0.0));
            }
            "warn" => {
                self.phase = Phase::Recording;
                self.status = Some(st(136_000, false, 35.0));
                self.bad_since[0] = Some(Instant::now() - Duration::from_secs(13));
                self.reconnecting.insert("mic".into());
            }
            "warn-mic" | "warn-sys" | "warn-both" => {
                self.phase = Phase::Recording;
                let (mic, sys) = (base != "warn-sys", base != "warn-mic");
                self.status = Some(RecStatus {
                    elapsed_ms: 136_000,
                    mic_ok: Some(!mic),
                    sys_ok: Some(!sys),
                    state: "recording".into(),
                    read_lag_secs: 0.0,
                    queued: 0,
                    ..Default::default()
                });
                if mic {
                    self.bad_since[0] = Some(Instant::now() - Duration::from_secs(13));
                }
                if sys {
                    self.bad_since[1] = Some(Instant::now() - Duration::from_secs(13));
                }
            }
            "dev-idle" | "dev-silent" | "dev-missing" | "dev-rec" | "dev-dd" => {
                let mk = |id: &str, name: &str, def: bool, peak: Option<f64>, bytes: Option<i64>| Dev {
                    id: id.into(),
                    name: name.into(),
                    is_default: def,
                    is_comm: def,
                    muted: Some(false),
                    peak,
                    peak_bytes: bytes,
                };
                let silent = base == "dev-silent";
                let mic = mk("{mic1}", "マイク (USB ヘッドセット)", true, Some(if silent { 0.0003 } else { 0.18 }), Some(if silent { 0 } else { 153600 }));
                let outs = vec![
                    mk("{out1}", "スピーカー (USB ヘッドセット)", true, Some(0.04), None),
                    mk("{out2}", "モニター (NVIDIA High Definition Audio)", false, Some(0.0), None),
                    mk("{out3}", "デジタル オーディオ (S/PDIF) (High Definition Audio Device)", false, Some(0.0), None),
                    mk("{out4}", "スピーカー (Realtek(R) Audio)", false, Some(0.0), None),
                ];
                let list = DeviceList { capture: vec![mic.clone()], render: outs.clone(), auto_mic: Some(mic), auto_system: Some(outs[0].clone()) };
                if base == "dev-missing" {
                    self.o.settings.mic_device = "{missing-mic}".into();
                    self.o.settings.mic_device_name = "古いマイク".into();
                }
                if base == "dev-dd" {
                    self.dev_dd = Some(1);
                }
                self.dev = Some(list.clone());
                if base == "dev-rec" {
                    self.phase = Phase::Recording;
                    self.status = Some(st(65_000, true, 0.0));
                    self.dev_peak = [Some(0.12), Some(0.0)];
                } else {
                    self.apply_list(list);
                    self.dev_peak = [Some(if silent { 0.0003 } else { 0.18 }), Some(0.04)];
                    if silent {
                        self.quiet_since[0] = Some(Instant::now() - Duration::from_secs(5));
                    }
                }
            }
            "finishing" => {
                self.phase = Phase::Finishing;
                self.status = Some(st(161_000, true, 0.0));
            }
            "done" => {
                self.phase = Phase::Done;
                self.status = Some(st(161_000, true, 0.0));
            }
            "made" => {
                self.phase = Phase::Done;
                self.status = Some(st(161_000, true, 0.0));
                self.final_path = Some(dir.join("minutes.md"));
                self.final_secs = 38.0;
                self.min_text = minutes;
                self.min_unseen = true;
            }
            "tab-make" => {
                self.phase = Phase::Done;
                self.status = Some(st(161_000, true, 0.0));
                self.tab = Tab::Minutes;
            }
            "tab-live" => {
                self.phase = Phase::Recording;
                self.status = Some(st(65_000, true, 0.0));
                self.live.store(true, Ordering::SeqCst);
                self.tab = Tab::Minutes;
                self.min_text = minutes;
                self.last_update = Some("14:32:08".into());
                self.live_clock = Instant::now() - Duration::from_secs(70);
            }
            "tab-live-busy" => {
                self.phase = Phase::Recording;
                self.status = Some(st(65_000, true, 0.0));
                self.live.store(true, Ordering::SeqCst);
                self.tab = Tab::Minutes;
                self.min_text = minutes;
                self.last_update = Some("14:32:08".into());
                self.min_busy = Some((Instant::now(), false));
            }
            "tab-final" => {
                self.phase = Phase::Done;
                self.status = Some(st(161_000, true, 0.0));
                self.tab = Tab::Minutes;
                self.final_path = Some(dir.join("minutes.md"));
                self.final_secs = 38.0;
                self.min_text = minutes;
            }
            "tab-after" => {
                self.phase = Phase::Recording;
                self.status = Some(st(65_000, true, 0.0));
                self.live.store(false, Ordering::SeqCst);
                self.tab = Tab::Minutes;
            }
            "live-fail" => {
                self.phase = Phase::Recording;
                self.status = Some(st(65_000, true, 0.0));
                self.live.store(true, Ordering::SeqCst);
                self.live_err = Some("claude を起動できません（nonexistent-claude）。Claude Code がインストールされ、ログイン済みか確認してください".into());
            }
            _ => {}
        }
    }

    /// Takes the newest device list from the poller (idle only).
    fn pump_devices(&mut self, ctx: &egui::Context) {
        // level stream
        let mut wev: Vec<WEv> = Vec::new();
        if let Some(w) = &self.watcher {
            while let Ok(e) = w.rx.try_recv() {
                wev.push(e);
            }
        }
        let mut changed = false;
        for e in wev {
            match e {
                WEv::Watching { mic, system, issues } => {
                    eprintln!("watching: mic={mic:?} system={system:?} issues={issues:?}");
                    for (stream, code) in issues {
                        if code == "device-fallback" {
                            let k = if stream == "mic" { 0 } else { 1 };
                            self.dev_missing[k] = true;
                        }
                    }
                }
                WEv::Levels { db, quiet } => {
                    for k in 0..2 {
                        let Some(d) = db[k] else { continue };
                        self.dev_db[k] = d;
                        self.dev_peak[k] = Some(10f64.powf(d / 20.0));
                        match quiet[k] {
                            Some(true) => {
                                if self.quiet_since[k].is_none() {
                                    self.quiet_since[k] = Some(Instant::now());
                                    // the "無音" mark appears after 3 s of silence: wake up once then
                                    ctx.request_repaint_after(Duration::from_millis(3100));
                                }
                            }
                            _ => self.quiet_since[k] = None,
                        }
                    }
                    changed = true;
                }
            }
        }
        if changed {
            ctx.request_repaint();
        }
        let mut got: Vec<Result<DeviceList, String>> = Vec::new();
        if let Some(p) = &self.poller {
            while let Ok(r) = p.rx.try_recv() {
                got.push(r);
            }
        }
        for r in got {
            match r {
                Err(e) => self.dev_err = Some(e),
                Ok(l) => {
                    self.dev_err = None;
                    self.apply_list(l);
                }
            }
        }
    }

    fn selected_dev(&self, kind: usize, l: &DeviceList) -> Option<Dev> {
        let (id, list, auto) = if kind == 0 {
            (&self.o.settings.mic_device, &l.capture, &l.auto_mic)
        } else {
            (&self.o.settings.system_device, &l.render, &l.auto_system)
        };
        if id != "@auto" {
            if let Some(d) = list.iter().find(|d| &d.id == id) {
                return Some(d.clone());
            }
        }
        auto.as_ref().and_then(|a| list.iter().find(|d| d.id == a.id).cloned().or_else(|| Some(a.clone())))
    }

    fn apply_list(&mut self, l: DeviceList) {
        self.list_at = Instant::now();
        eprintln!(
            "devices: {} input / {} output active; auto mic = {:?}, auto system = {:?}; levels mic {:?} system {:?}",
            l.capture.len(),
            l.render.len(),
            l.auto_mic.as_ref().map(|d| d.name.as_str()),
            l.auto_system.as_ref().map(|d| d.name.as_str()),
            l.capture.first().and_then(|d| d.peak),
            l.render.iter().map(|d| d.peak.unwrap_or(-1.0)).collect::<Vec<_>>()
        );
        for kind in 0..2 {
            let (id, list) = if kind == 0 { (&self.o.settings.mic_device, &l.capture) } else { (&self.o.settings.system_device, &l.render) };
            self.dev_missing[kind] = id != "@auto" && !id.is_empty() && !list.iter().any(|d| &d.id == id);
            let sel = self.selected_dev(kind, &l);
            let _ = sel;
        }
        // test hooks: pick a device by (part of) its name
        if let Some(sub) = self.o.pick_system.take() {
            if let Some(d) = l.render.iter().find(|d| d.name.contains(&sub)) {
                let (id, name) = (d.id.clone(), d.name.clone());
                self.set_device(1, id, name);
            }
        }
        if let Some(sub) = self.o.pick_mic.take() {
            if let Some(d) = l.capture.iter().find(|d| d.name.contains(&sub)) {
                let (id, name) = (d.id.clone(), d.name.clone());
                self.set_device(0, id, name);
            }
        }
        self.dev = Some(l);
    }

    fn set_device(&mut self, kind: usize, id: String, name: String) {
        let st = &mut self.o.settings;
        let (k_id, k_name) = if kind == 0 { ("mic_device", "mic_device_name") } else { ("system_device", "system_device_name") };
        if kind == 0 {
            st.mic_device = id.clone();
            st.mic_device_name = name.clone();
        } else {
            st.system_device = id.clone();
            st.system_device_name = name.clone();
        }
        if self.o.scene.is_none() {
            let r1 = self.o.settings.save_key(k_id, serde_json::json!(id));
            let r2 = self.o.settings.save_key(k_name, serde_json::json!(name));
            if let Err(e) = r1.and(r2) {
                self.note(format!("設定を保存できませんでした: {e}"));
            }
        }
        if let Some(l) = self.dev.clone() {
            self.apply_list(l);
        }
    }

    /// Re-reads the device list (one `--list-devices` call, about 1 CPU second): at start, and when a list is opened
    /// if the last reading is older than 10 s.
    fn refresh_list(&mut self, ctx: &egui::Context) {
        if self.o.scene.is_some() || self.list_at.elapsed() < Duration::from_secs(10) {
            return;
        }
        if let Ok(rec) = crate::resolve(&self.o.recorder, crate::RECORDER_REL, crate::RECORDER_WHAT) {
            let c2 = ctx.clone();
            self.list_at = Instant::now();
            self.poller = Some(Poller::spawn(rec, None, 3_600_000, Arc::new(move || c2.request_repaint())));
        }
    }

    /// The opened list (and the click-catching backdrop under it).
    fn device_overlay(&mut self, ctx: &egui::Context) {
        let running = matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing);
        if running {
            self.dev_dd = None;
        }
        let Some(kind) = self.dev_dd else { return };
        let field = self.dev_field[kind];
        if !field.is_positive() {
            return;
        }
        let screen = ctx.content_rect();
        // transparent backdrop: a click (press and release) outside the list closes it
        let bd = egui::Area::new(egui::Id::new("dev_backdrop")).order(egui::Order::Middle).fixed_pos(screen.min).show(ctx, |ui| {
            let (_, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
            resp.clicked()
        });
        if bd.inner {
            self.dev_dd = None;
            return;
        }
        self.device_list(ctx, kind, field);
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.dev_dd = None;
        }
    }

    /// The two device rows (own mic, other side's audio) put straight on the header.
    fn device_block(&mut self, ui: &mut Ui, width: f32) {
        let running = matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing);
        ui.allocate_ui_with_layout(egui::vec2(width, 56.0), Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            for kind in 0..2 {
                self.device_row(ui, kind, running, width);
            }
        });
    }

    /// One row: [colour dot + 自分/相手] [device name, a click opens the list] [level].
    fn device_row(&mut self, ui: &mut Ui, kind: usize, running: bool, width: f32) {
        let (title, tip_title, dot_col) = if kind == 0 { ("自分", "自分のマイク", ME) } else { ("相手", "相手の音（PC から出る音）", OT_BAR) };
        let list: Vec<Dev> = self.dev.as_ref().map(|l| if kind == 0 { l.capture.clone() } else { l.render.clone() }).unwrap_or_default();
        let auto: Option<Dev> = self.dev.as_ref().and_then(|l| if kind == 0 { l.auto_mic.clone() } else { l.auto_system.clone() });
        let saved = if kind == 0 { self.o.settings.mic_device.clone() } else { self.o.settings.system_device.clone() };
        let saved_name = if kind == 0 { self.o.settings.mic_device_name.clone() } else { self.o.settings.system_device_name.clone() };
        let is_auto = saved == "@auto" || saved.is_empty() || self.dev_missing[kind];
        // (dark part, faded part, warn part)
        let (main, faded, warn): (String, String, String) = if running {
            let n = self.status.as_ref().map(|s| if kind == 0 { s.mic_dev.clone() } else { s.sys_dev.clone() }).filter(|t| !t.is_empty());
            (n.unwrap_or_else(|| "自動".to_string()), String::new(), String::new())
        } else if is_auto {
            let muted = auto.as_ref().is_some_and(|a| a.muted == Some(true));
            (
                "自動".to_string(),
                auto.as_ref().map(|a| format!(" · {}", a.name)).unwrap_or_default(),
                if muted { " · ミュート".to_string() } else { String::new() },
            )
        } else {
            let d = list.iter().find(|d| d.id == saved);
            (
                d.map(|d| d.name.clone()).unwrap_or(saved_name.clone()),
                String::new(),
                if d.is_some_and(|d| d.muted == Some(true)) { " · ミュート".to_string() } else { String::new() },
            )
        };
        let peak = self.dev_peak[kind];
        let quiet = peak.is_none_or(devices::is_quiet);
        let silent_long = self.quiet_since[kind].is_some_and(|t| t.elapsed() >= Duration::from_secs(3));
        let silent = kind == 0 && silent_long;

        ui.allocate_ui_with_layout(egui::vec2(width, 26.0), Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // colour dot + short label
            let (r, resp) = ui.allocate_exact_size(egui::vec2(40.0, 26.0), Sense::hover());
            ui.painter().circle_filled(egui::pos2(r.left() + 5.0, r.center().y), 4.5, dot_col);
            let g = ui.painter().layout_no_wrap(title.to_string(), bold_font(13.0), TEXT);
            ui.painter().galley(egui::pos2(r.left() + 15.0, r.center().y - g.size().y / 2.0 + 2.5), g, TEXT);
            resp.on_hover_text(tip_title);
            // name (quiet: no frame; a light ground and a small triangle show that it can be pressed)
            let field_w = (ui.available_width() - 70.0 - 6.0 - if silent { 30.0 } else { 0.0 }).max(60.0);
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(field_w, 24.0), if running { Sense::hover() } else { Sense::click() });
            let full = format!("{main}{faded}{warn}");
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = if running { field_w - 4.0 } else { field_w - 26.0 };
            job.wrap.max_rows = 1;
            job.wrap.break_anywhere = true;
            job.wrap.overflow_character = Some('…');
            let f13 = FontId::new(13.0, FontFamily::Proportional);
            job.append(&main, 0.0, egui::text::TextFormat { font_id: f13.clone(), color: TEXT, ..Default::default() });
            if !faded.is_empty() {
                job.append(&faded, 0.0, egui::text::TextFormat { font_id: f13.clone(), color: Color32::from_rgb(0x8A, 0x8F, 0x96), ..Default::default() });
            }
            if !warn.is_empty() {
                job.append(&warn, 0.0, egui::text::TextFormat { font_id: f13.clone(), color: WARN_TXT, ..Default::default() });
            }
            let galley = ui.painter().layout_job(job);
            let open = self.dev_dd == Some(kind);
            self.dev_field[kind] = rect;
            if running {
                ui.painter().galley(egui::pos2(rect.left() + 2.0, rect.center().y - galley.size().y / 2.0 + 2.0), galley, TEXT);
                resp.on_hover_text(format!("{full}\n次の開始から変えられます"));
            } else {
                let hot = resp.hovered() || open;
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let p = ui.painter();
                if hot {
                    p.rect_filled(rect, 6.0, Color32::from_rgb(0xF3, 0xF1, 0xEB));
                }
                p.galley(egui::pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0 + 2.0), galley, TEXT);
                let c = egui::pos2(rect.right() - 11.0, rect.center().y + 1.0);
                let tri = Color32::from_rgb(0xB5, 0xB9, 0xBF);
                p.add(egui::Shape::convex_polygon(vec![c + egui::vec2(-4.0, -2.0), c + egui::vec2(4.0, -2.0), c + egui::vec2(0.0, 2.5)], tri, Stroke::NONE));
                if resp.clicked() {
                    if !open {
                        self.refresh_list(ui.ctx());
                    }
                    self.dev_dd = if open { None } else { Some(kind) };
                }
                resp.on_hover_text(full);
            }
            // "無音" beside the meter, then the meter
            if silent {
                let g = ui.painter().layout_no_wrap("無音".to_string(), bold_font(11.5), WARN_TXT);
                let (r, _) = ui.allocate_exact_size(egui::vec2(g.size().x, 26.0), Sense::hover());
                ui.painter().galley(egui::pos2(r.left(), r.center().y - g.size().y / 2.0 + 2.0), g, WARN_TXT);
            }
            level_bar(ui, peak.map(devices::level_frac), quiet);
        });
    }

    /// The opened list of a choice field. Returns its rect.
    fn device_list(&mut self, ctx: &egui::Context, kind: usize, field: Rect) -> Option<Rect> {
        let list: Vec<Dev> = self.dev.as_ref().map(|l| if kind == 0 { l.capture.clone() } else { l.render.clone() }).unwrap_or_default();
        let auto: Option<Dev> = self.dev.as_ref().and_then(|l| if kind == 0 { l.auto_mic.clone() } else { l.auto_system.clone() });
        let saved = if kind == 0 { self.o.settings.mic_device.clone() } else { self.o.settings.system_device.clone() };
        let auto_sel = saved == "@auto" || saved.is_empty() || self.dev_missing[kind];
        let mut chosen: Option<(String, String)> = None;
        let mut rows_seen: Vec<Rect> = Vec::new();
        let width = field.width();
        let out = egui::Area::new(egui::Id::new(("dev_list", kind))).order(egui::Order::Tooltip).fixed_pos(field.left_bottom() + egui::vec2(0.0, 4.0)).show(ctx, |ui| {
            egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, Color32::from_rgb(0xDD, 0xD8, 0xCE)))
                .corner_radius(8.0)
                .shadow(egui::Shadow { offset: [0, 3], blur: 14, spread: 0, color: Color32::from_black_alpha(40) })
                .inner_margin(Margin::same(4))
                .show(ui, |ui| {
                    ui.set_width(width - 8.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let mut row = |ui: &mut Ui, selected: bool, name: &str, extra: &str, id: &str, real: &str| {
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), Sense::click());
                        rows_seen.push(rect);
                        let p = ui.painter();
                        if selected {
                            p.rect_filled(rect, 6.0, Color32::from_rgb(0xE8, 0xF0, 0xFA));
                        } else if resp.hovered() {
                            p.rect_filled(rect, 6.0, Color32::from_rgb(0xF3, 0xF1, 0xEB));
                        }
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if selected {
                            p.circle_filled(egui::pos2(rect.left() + 9.0, rect.center().y), 3.0, ACTION);
                        }
                        let mut job = egui::text::LayoutJob::default();
                        job.wrap.max_width = rect.width() - 20.0;
                        job.wrap.max_rows = 1;
                        job.wrap.break_anywhere = true;
                        job.wrap.overflow_character = Some('…');
                        job.append(name, 0.0, egui::text::TextFormat { font_id: FontId::new(13.0, FontFamily::Proportional), color: TEXT, ..Default::default() });
                        if !extra.is_empty() {
                            job.append(extra, 0.0, egui::text::TextFormat { font_id: FontId::new(11.5, FontFamily::Proportional), color: Color32::from_rgb(0x8A, 0x8F, 0x96), ..Default::default() });
                        }
                        let g = ui.painter().layout_job(job);
                        ui.painter().galley(egui::pos2(rect.left() + 18.0, rect.center().y - g.size().y / 2.0 + 2.0), g, TEXT);
                        if resp.clicked() {
                            chosen = Some((id.to_string(), real.to_string()));
                        }
                    };
                    let (an, ae) = match &auto {
                        Some(a) => ("自動".to_string(), format!("  {}", a.name)),
                        None => ("自動".to_string(), String::new()),
                    };
                    row(ui, auto_sel, &an, &ae, "@auto", "");
                    for d in &list {
                        let mut extra = String::new();
                        if d.is_default || d.is_comm {
                            extra.push_str("  既定");
                        }
                        if d.muted == Some(true) {
                            extra.push_str("  ミュート");
                        }
                        row(ui, !auto_sel && d.id == saved, &d.name, &extra, &d.id, &d.name);
                    }
                });
        });
        self.test_rows = rows_seen;
        if let Some((id, name)) = chosen {
            self.set_device(kind, id, name);
            self.dev_dd = None;
        }
        Some(out.response.rect)
    }

    fn is_live(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn set_live(&mut self, on: bool) {
        if self.is_live() == on {
            return;
        }
        self.live.store(on, Ordering::SeqCst);
        self.o.settings.minutes_live = on;
        self.live_clock = Instant::now();
        if self.o.scene.is_none() {
            if let Err(e) = self.o.settings.save_key("minutes_mode", serde_json::json!(if on { "live" } else { "after" })) {
                self.note(format!("設定を保存できませんでした: {e}"));
            }
        }
    }

    /// Opens the settings page: a draft is made from the current values, editing it
    /// changes nothing until 「保存」.
    fn open_settings(&mut self, ctx: &egui::Context) {
        let mut draft = MinutesConf::from_settings(&self.o.settings);
        if draft.engine == Engine::OpenAi && draft.openai_model.trim().is_empty() {
            draft.openai_model = openai_preset_model_for_base(&draft.openai_base_url).unwrap_or("gpt-4o-mini").to_string();
        }
        self.conf_draft = Some(draft);
        self.conf_err = None;
        self.conf_preset = None;
        self.dev_dd = None;
        self.settings_open = true;
        self.refresh_claude_probe(ctx);
        self.refresh_cuda_probe(ctx);
    }

    fn openai_model_list_identity(&self) -> Option<(u64, String, String)> {
        let draft = self.conf_draft.as_ref()?;
        if draft.engine != Engine::OpenAi {
            return None;
        }
        let base = draft.openai_base_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() || !(base.starts_with("https://") || base.starts_with("http://")) {
            return None;
        }
        let env = std::env::var("OPENAI_COMPAT_API_KEY").ok();
        let key = crate::settings::pick_key(env.as_deref(), &draft.openai_compat_api_key)?;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        base.hash(&mut h);
        key.hash(&mut h);
        Some((h.finish(), base, key))
    }

    fn start_openai_model_list_fetch(&mut self, ctx: &egui::Context, fp: u64, base: String, key: String) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.openai_model_list_rx = Some(rx);
        self.openai_model_list_items.clear();
        self.openai_model_list_state = OpenAiModelListState::Loading;
        self.openai_model_list_size_pass = true;
        let c2 = ctx.clone();
        thread::spawn(move || {
            let result = crate::minutes::fetch_openai_models(&base, &key, 8).map_err(|e| format!("{e:#}"));
            let _ = tx.send((fp, result));
            c2.request_repaint();
        });
    }

    fn pump_openai_model_list(&mut self, ctx: &egui::Context) {
        let identity = self.openai_model_list_identity();
        let input_fp = identity.as_ref().map(|(fp, _, _)| *fp);
        if input_fp != self.openai_model_list_input_fp {
            self.openai_model_list_input_fp = input_fp;
            self.openai_model_list_pending = input_fp.map(|fp| (fp, Instant::now()));
            self.openai_model_list_rx = None;
            self.openai_model_list_items.clear();
            self.openai_model_list_state = OpenAiModelListState::Idle;
            self.openai_model_list_size_pass = true;
        }

        if let Some((fp, since)) = self.openai_model_list_pending {
            if Some(fp) == input_fp {
                if since.elapsed() >= Duration::from_millis(800) {
                    self.openai_model_list_pending = None;
                    if let Some((cur_fp, base, key)) = identity.clone() {
                        if cur_fp == fp {
                            self.start_openai_model_list_fetch(ctx, fp, base, key);
                        }
                    }
                } else {
                    ctx.request_repaint_after(Duration::from_millis(100));
                }
            } else {
                self.openai_model_list_pending = None;
            }
        }

        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.openai_model_list_rx {
            match rx.try_recv() {
                Ok(v) => received = Some(v),
                Err(TryRecvError::Disconnected) => disconnected = true,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some((fp, result)) = received {
            self.openai_model_list_rx = None;
            if Some(fp) == self.openai_model_list_input_fp {
                match result {
                    Ok(models) => {
                        self.openai_model_list_state = OpenAiModelListState::Ready(models.len());
                        self.openai_model_list_items = models;
                    }
                    Err(e) => {
                        self.openai_model_list_items.clear();
                        self.openai_model_list_state = OpenAiModelListState::Failed(e);
                    }
                }
                self.openai_model_list_size_pass = true;
            }
        } else if disconnected {
            self.openai_model_list_rx = None;
            if self.openai_model_list_state == OpenAiModelListState::Loading {
                self.openai_model_list_state = OpenAiModelListState::Failed("モデル一覧の読み込みが途中で止まりました".to_string());
            }
        }
    }

    /// Checks on a helper thread whether this PC has an NVIDIA GPU and whether the CUDA
    /// pack next to the exe is complete (the DLL-load probe can take a moment).
    fn refresh_cuda_probe(&mut self, ctx: &egui::Context) {
        let c2 = ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.cuda_probe_rx = Some(rx);
        self.cuda_probe = None;
        thread::spawn(move || {
            let dir = crate::cuda_pack::install_dir().unwrap_or_else(|_| PathBuf::from("."));
            let _ = tx.send(crate::cuda_pack::probe_now(&dir));
            c2.request_repaint();
        });
    }

    /// Starts the CUDA pack download + install on a helper thread. Nothing is written next
    /// to the exe until the zip is fully downloaded and its SHA256 matches the release's list.
    fn start_cuda_download(&mut self) {
        if self.cuda_job.is_some() {
            return;
        }
        let (zip_url, sums_url, zip_name) = crate::cuda_pack::urls();
        let dir = crate::cuda_pack::install_dir().unwrap_or_else(|_| PathBuf::from("."));
        self.cuda_error = None;
        self.cuda_job = Some(crate::cuda_pack::start_download(zip_url, sums_url, zip_name, dir));
    }

    /// Re-checks whether the `claude` command is usable, off the UI thread
    /// (`claude --version` can take a moment). Runs at startup and every time the
    /// settings page opens; the repaint request makes the result show as soon as it lands.
    fn refresh_claude_probe(&mut self, ctx: &egui::Context) {
        let path = self.o.settings.claude_path.clone();
        let c2 = ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.claude_probe_rx = Some(rx);
        self.claude_found = None;
        thread::spawn(move || {
            let _ = tx.send(crate::settings::claude_code_found(&path));
            c2.request_repaint();
        });
    }

    /// The one-line "can this be used now" for a minutes engine on the settings page.
    /// The API engines only look at whether their key's environment variable holds a
    /// value — the value itself is never read or shown.
    fn engine_status(&self, engine: Engine) -> (String, Color32) {
        match engine {
            Engine::Cli => match self.claude_found {
                None => ("Claude Code があるか確かめています…".to_string(), WEAK),
                Some(true) => ("Claude Code が見つかりました".to_string(), OK_DOT),
                Some(false) => (
                    "Claude Code が見つかりません。インストールしてログインしてください".to_string(),
                    WARN_TXT,
                ),
            },
            Engine::Anthropic | Engine::OpenAi => {
                let var = engine.key_env().unwrap_or("");
                if crate::settings::api_key_set(var) {
                    (format!("環境変数 {var} が入っています（設定ファイルより優先されます）"), OK_DOT)
                } else if crate::settings::engine_key(&engine, &self.o.settings).is_some() {
                    ("設定ファイルに API キーが入っています".to_string(), OK_DOT)
                } else {
                    ("API キーが入っていません。下の欄に入れるか、環境変数に入れてください".to_string(), WARN_TXT)
                }
            }
        }
    }

    /// 「保存」: normalize the draft, check it, write every key in one file write, then hand
    /// the same normalized values to the app state and the running minutes worker too
    /// (they apply from the next call).
    fn save_conf_draft(&mut self) {
        let Some(mut draft) = self.conf_draft.clone() else { return };
        draft.normalize();
        if let Err(reason) = draft.validate() {
            self.conf_err = Some(reason);
            return;
        }
        let scene = self.o.scene.is_some();
        let saved = if scene {
            // screenshot runs must not touch the real settings file
            Ok(PathBuf::new())
        } else {
            // Null removes the key from the file: an empty key field erases a stored key
            let key_or_remove = |k: &str| {
                if k.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(k)
                }
            };
            self.o.settings.save_keys(&[
                ("minutes_engine", serde_json::json!(draft.engine.name())),
                ("minutes_model", serde_json::json!(draft.minutes_model)),
                ("live_model", serde_json::json!(draft.live_model)),
                ("openai_base_url", serde_json::json!(draft.openai_base_url)),
                ("openai_model", serde_json::json!(draft.openai_model)),
                ("anthropic_api_key", key_or_remove(&draft.anthropic_api_key)),
                ("openai_compat_api_key", key_or_remove(&draft.openai_compat_api_key)),
            ])
        };
        let path = match saved {
            Ok(p) => p,
            Err(e) => {
                self.conf_err = Some(format!("設定を保存できませんでした: {e}"));
                return;
            }
        };
        draft.apply(&mut self.o.settings);
        if let Ok(mut c) = self.minutes_conf.write() {
            *c = draft.clone();
        }
        self.settings_open = false;
        self.conf_draft = None;
        self.conf_err = None;
        if scene {
            self.note("画面の確認用のため、設定ファイルには保存していません".to_string());
        } else {
            self.note(format!("設定を保存しました（{}）", path.display()));
        }
        if draft.engine.key_env().is_some() && crate::settings::engine_key(&draft.engine, &self.o.settings).is_none() {
            self.note("この作り方には API キーが必要です。設定画面に入れるか、環境変数に入れてください".to_string());
        }
    }

    /// The settings page: it replaces the whole window content (recording and the minutes
    /// worker keep running behind it; only the drawing switches). The scrollable body sits
    /// between a fixed title at the top and a fixed footer with 「保存」/「やめる」; a wrapped
    /// error line goes right above the buttons. 「やめる」/Escape close it saving nothing.
    fn settings_page(&mut self, ui: &mut Ui) {
        if self.conf_draft.is_none() {
            self.conf_draft = Some(MinutesConf::from_settings(&self.o.settings));
        }
        egui::Panel::top("set_head")
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 2 }))
            .show(ui, |ui| {
                ui.label(bold("設定", 15.5));
                ui.label(RichText::new("議事録を作る AI とモデルを選びます").size(12.0).color(WEAK));
            });
        let (mut save, mut cancel) = (false, false);
        let foot = egui::Panel::bottom("set_foot")
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 }))
            .show(ui, |ui| {
                if let Some(e) = self.conf_err.clone() {
                    text_label(ui, &e, 12.5, WARN_TXT, false);
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let sv = ui.scope(|ui| {
                        pill(ui, Icon::None, "保存", ACTION, Color32::WHITE, true, 13.0, 90.0, 28.0)
                    });
                    self.conf_save_rect = sv.response.rect;
                    save = sv.inner;
                    if pill(ui, Icon::None, "やめる", Color32::from_rgb(0xEC, 0xE9, 0xE0), Color32::from_rgb(0x44, 0x4A, 0x52), true, 13.0, 0.0, 28.0) {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).size(11.0).color(WEAK));
                    });
                });
            });
        ui.painter().hline(foot.response.rect.x_range(), foot.response.rect.top(), Stroke::new(1.0, LINE));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG).inner_margin(Margin { left: 16, right: 16, top: 6, bottom: 8 }))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("settings").auto_shrink([false, false]).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    self.settings_ui(ui);
                });
            });
        if save {
            self.save_conf_draft();
        }
        if cancel {
            self.settings_open = false;
            self.conf_draft = None;
            self.conf_err = None;
        }
    }

    /// The scrollable body of the settings page: the three engine cards, then only the fields
    /// the chosen engine needs (model names for Claude Code / Anthropic, the endpoint for
    /// OpenAI-compatible), and for the engines that need a key a small note about the
    /// environment variable it is read from.
    fn settings_ui(&mut self, ui: &mut Ui) {
        let Some(mut draft) = self.conf_draft.take() else { return };
        ui.spacing_mut().item_spacing.y = 6.0;
        self.conf_field_rects.clear();

        ui.label(bold("議事録の作り方", 13.0));
        const ENGINES: [(Engine, &str, &str); 3] = [
            (
                Engine::Cli,
                "Claude Code",
                "ログイン済みの Claude Code で作ります。Pro / Max などのサブスクリプションで動き、従量課金はありません。",
            ),
            (Engine::Anthropic, "Anthropic API", "Anthropic の API で作ります。使った分だけ課金されます。"),
            (
                Engine::OpenAi,
                "OpenAI 互換 API",
                "OpenAI・Gemini・OpenRouter・ローカルサーバーなどで作ります。外部のサービスは使った分だけ課金されます。",
            ),
        ];
        for (engine, name, desc) in ENGINES {
            // an engine that is not picked shows its "usable now" small, under the card text
            let status = if draft.engine == engine { None } else { Some(self.engine_status(engine)) };
            if Self::engine_card(ui, draft.engine == engine, name, desc, status.as_ref().map(|(t, c)| (t.as_str(), *c))) {
                draft.engine = engine;
                if engine == Engine::OpenAi && draft.openai_model.trim().is_empty() {
                    draft.openai_model = openai_preset_model_for_base(&draft.openai_base_url).unwrap_or("gpt-4o-mini").to_string();
                }
            }
            ui.add_space(2.0);
        }
        // the picked engine's "usable now" sits next to its section (never any key material)
        let (msg, col) = self.engine_status(draft.engine);
        text_label(ui, &msg, 12.5, col, false);

        match draft.engine {
            Engine::Cli | Engine::Anthropic => {
                ui.add_space(8.0);
                ui.label(bold("モデル", 13.0));
                self.conf_field_rects
                    .push(Self::conf_field(ui, "最終議事録（清書）のモデル", &mut draft.minutes_model, crate::settings::DEFAULT_MINUTES_MODEL));
                self.conf_field_rects
                    .push(Self::conf_field(ui, "会議中の途中版のモデル", &mut draft.live_model, crate::settings::DEFAULT_LIVE_MODEL));
                if draft.engine == Engine::Anthropic {
                    ui.add_space(8.0);
                    ui.label(bold("API キー", 13.0));
                    self.conf_field_rects.push(Self::conf_key_field(ui, "Anthropic の API キー", &mut draft.anthropic_api_key, "sk-ant-...", &mut self.conf_show_key));
                }
            }
            Engine::OpenAi => {
                ui.add_space(8.0);
                ui.label(bold("接続先", 13.0));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for (name, url, model) in OPENAI_PRESETS {
                        if small_btn(ui, name, self.conf_preset == Some(name), &format!("base URL に {url} を入れます")) {
                            let replace_model = draft.openai_model.trim().is_empty()
                                || OPENAI_PRESETS.iter().any(|(_, _, preset_model)| *preset_model == draft.openai_model.trim());
                            draft.openai_base_url = url.to_string();
                            if replace_model {
                                draft.openai_model = model.to_string();
                            }
                            self.conf_preset = Some(name);
                        }
                    }
                });
                ui.add_space(2.0);
                self.conf_field_rects
                    .push(Self::conf_field(ui, "base URL", &mut draft.openai_base_url, "https://api.openai.com/v1"));
                if crate::settings::http_url_is_insecure_external(&draft.openai_base_url) {
                    ui.add_space(2.0);
                    text_label(ui, "注意: この base URL は http:// の外部サーバーです。通信が暗号化されないため API キーが第三者に見える危険があります。ローカルのサーバー以外では https:// にしてください", 12.0, WARN_TXT, false);
                }
                let model_hint = OPENAI_PRESETS
                    .iter()
                    .find(|(n, _, _)| self.conf_preset == Some(*n))
                    .map(|(_, _, m)| *m)
                    .or_else(|| openai_preset_model_for_base(&draft.openai_base_url))
                    .unwrap_or("gpt-4o-mini");
                let size_pass = self.openai_model_list_size_pass;
                if size_pass {
                    self.openai_model_list_size_pass = false;
                    ui.ctx().request_repaint();
                }
                let model_rect = Self::conf_model_field(
                    ui,
                    "モデル",
                    &mut draft.openai_model,
                    model_hint,
                    &self.openai_model_list_items,
                    &self.openai_model_list_state,
                    self.o.openai_list_open,
                    size_pass,
                );
                self.conf_field_rects.push(model_rect);
                let list_note = match &self.openai_model_list_state {
                    OpenAiModelListState::Idle => "API キーと接続先がそろうとモデル一覧を読み込みます。一覧に無い名前も手入力できます".to_string(),
                    OpenAiModelListState::Loading => "モデル一覧を読み込んでいます…".to_string(),
                    OpenAiModelListState::Ready(n) => format!("API から {n} 件のモデルを読み込みました。一覧に無い名前も手入力できます"),
                    OpenAiModelListState::Failed(e) => format!("モデル一覧を取れませんでした。手入力はそのまま使えます（{e}）"),
                };
                text_label(ui, &list_note, 11.5, WEAK, false);
                ui.add_space(8.0);
                ui.label(bold("API キー", 13.0));
                self.conf_field_rects.push(Self::conf_key_field(ui, "OpenAI 互換 API のキー", &mut draft.openai_compat_api_key, "sk-...", &mut self.conf_show_key));
            }
        }

        let key_note = match draft.engine {
            Engine::Cli => None,
            Engine::Anthropic => Some("キーはこの PC の設定ファイルに保存されます。環境変数 ANTHROPIC_API_KEY が入っている時は、そちらが優先されます。空にして保存するとキーは消えます。"),
            Engine::OpenAi => {
                Some("キーはこの PC の設定ファイルに保存されます。環境変数 OPENAI_COMPAT_API_KEY が入っている時は、そちらが優先されます。空にして保存するとキーは消えます。認証の要らないローカルサーバーなら任意の値で動きます。")
            }
        };
        if let Some(note) = key_note {
            ui.add_space(10.0);
            egui::Frame::new()
                .fill(NOTICE_BG)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(7.0)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    text_label(ui, note, 12.0, WEAK, false);
                });
        }
        // the CUDA pack is a Windows-only artifact (NVIDIA driver + DLL zip);
        // on Linux there is nothing useful to download here
        #[cfg(windows)]
        self.cuda_pack_ui(ui);
        ui.add_space(4.0);
        self.conf_draft = Some(draft);
    }

    /// The CUDA pack part of the settings page: whether this PC has an NVIDIA GPU, whether
    /// the pack is already in, and the download with its progress. The pack only helps PCs
    /// with an NVIDIA GPU; without one there is nothing to do here (Vulkan is already fast).
    #[cfg(windows)]
    fn cuda_pack_ui(&mut self, ui: &mut Ui) {
        ui.add_space(14.0);
        ui.label(bold("CUDA パック", 13.0));
        ui.label(RichText::new("NVIDIA の GPU で文字起こしを速くする追加の部品です").size(12.0).color(WEAK));
        ui.add_space(2.0);

        if let Some(job) = &self.cuda_job {
            let p = job.progress.lock().map(|p| p.clone()).unwrap_or(crate::cuda_pack::Progress { phase: "準備しています".to_string(), done: 0, total: None });
            let txt = match p.total {
                Some(t) if t > 0 => format!("{}（{:.0} / {:.0} MB）", p.phase, p.done as f64 / 1_000_000.0, t as f64 / 1_000_000.0),
                _ => p.phase.clone(),
            };
            let frac = p.total.filter(|t| *t > 0).map(|t| (p.done as f32 / t as f32).clamp(0.0, 1.0));
            match frac {
                Some(f) => {
                    ui.add(egui::ProgressBar::new(f).text(txt));
                }
                None => {
                    text_label(ui, &format!("{txt}…"), 12.5, WEAK, false);
                }
            }
            if small_btn(ui, "中止", false, "ダウンロードをやめます。exe の隣には何も入りません") {
                job.cancel.store(true, Ordering::SeqCst);
            }
            return;
        }

        if self.cuda_restart_needed {
            egui::Frame::new()
                .fill(Color32::from_rgb(0xDD, 0xF3, 0xE5))
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(7.0)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    text_label(ui, "CUDA パックを入れました。使うには meeting-notes をいったん閉じて、開き直してください", 12.5, Color32::from_rgb(0x0F, 0x6B, 0x3A), false);
                });
            return;
        }

        if let Some(e) = self.cuda_error.clone() {
            text_label(ui, &format!("CUDA パックを入れられませんでした: {e}"), 12.5, WARN_TXT, false);
            ui.add_space(2.0);
        }

        let Some(probe) = self.cuda_probe.clone() else {
            text_label(ui, "NVIDIA の GPU があるか確かめています…", 12.5, WEAK, false);
            return;
        };
        match probe.pack {
            crate::cuda_pack::PackState::Installed => {
                text_label(ui, "CUDA パックは入っています", 12.5, OK_DOT, false);
            }
            crate::cuda_pack::PackState::Broken(reason) => {
                text_label(ui, &format!("CUDA パックが途中の状態です: {reason}"), 12.5, WARN_TXT, false);
                ui.add_space(2.0);
                if small_btn(ui, "入れ直す", false, "CUDA パックをもう一度ダウンロードして入れ直します") {
                    self.start_cuda_download();
                }
            }
            crate::cuda_pack::PackState::Missing => match probe.nvidia_gpu {
                Some(gpu) => {
                    text_label(ui, &format!("NVIDIA の GPU（{gpu}）があります。CUDA パック（数百MB）を入れると文字起こしが速くなります"), 12.5, WEAK, false);
                    ui.add_space(2.0);
                    if small_btn(ui, "CUDA パックをダウンロード", false, "GitHub から CUDA パックをダウンロードして exe の隣に入れます") {
                        self.start_cuda_download();
                    }
                }
                None => {
                    text_label(ui, "NVIDIA の GPU が見つかりません。このままでも Vulkan で速く動きます", 12.5, WEAK, false);
                }
            },
        }
    }

    /// One full-width engine choice card: a radio dot, a bold name and a one-line explanation
    /// (the explanation wraps rather than running out of the card on a narrow window), plus an
    /// optional small "usable now" line under it. The whole card is clickable; the selected one
    /// gets an ACTION outline and a pale blue fill.
    fn engine_card(ui: &mut Ui, selected: bool, name: &str, desc: &str, status: Option<(&str, Color32)>) -> bool {
        let w = ui.available_width();
        let p = ui.painter().clone();
        let name_g = p.layout_no_wrap(name.to_string(), bold_font(13.0), TEXT);
        let desc_g = p.layout(desc.to_string(), FontId::new(12.0, FontFamily::Proportional), WEAK, (w - 48.0).max(60.0));
        let status_g = status.map(|(t, c)| (p.layout(t.to_string(), FontId::new(11.5, FontFamily::Proportional), c, (w - 48.0).max(60.0)), c));
        let name_h = name_g.size().y;
        let mut h = 16.0 + name_h + 3.0 + desc_g.size().y;
        if let Some((g, _)) = &status_g {
            h += 2.0 + g.size().y;
        }
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        p.rect_filled(rect, 7.0, if selected { SEL_BG } else { SURFACE });
        p.rect_stroke(rect, 7.0, Stroke::new(if selected { 1.75 } else { 1.0 }, if selected { ACTION } else { LINE }), egui::StrokeKind::Inside);
        let c = egui::pos2(rect.left() + 20.0, rect.center().y);
        p.circle_stroke(c, 7.0, Stroke::new(if selected { 1.5 } else { 1.2 }, if selected { ACTION } else { Color32::from_rgb(0xB4, 0xB8, 0xBF) }));
        if selected {
            p.circle_filled(c, 3.5, ACTION);
        }
        let tx = rect.left() + 38.0;
        let desc_h = desc_g.size().y;
        p.galley(egui::pos2(tx, rect.top() + 8.0), name_g, TEXT);
        let mut y = rect.top() + 8.0 + name_h + 3.0;
        p.galley(egui::pos2(tx, y), desc_g, WEAK);
        if let Some((g, c)) = status_g {
            y += desc_h + 2.0;
            p.galley(egui::pos2(tx, y), g, c);
        }
        resp.clicked() && !selected
    }

    /// The API key field: same look as `conf_field`, but the value is masked with dots
    /// unless the user has pressed 「見る」 — a one-shot peek, not a saved preference.
    /// Returns the field's rect (the ring shows focus like the plain fields).
    fn conf_key_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, show: &mut bool) -> Rect {
        ui.add_space(3.0);
        ui.label(RichText::new(label).size(12.5));
        let mut rect = Rect::NOTHING;
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(6.0)
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let w = (ui.available_width() - 54.0).max(80.0);
                    let r = ui.add(
                        egui::TextEdit::singleline(value)
                            .password(!*show)
                            .desired_width(w)
                            .font(FontId::new(13.0, FontFamily::Monospace))
                            .hint_text(RichText::new(hint).font(FontId::new(13.0, FontFamily::Monospace)).color(GHOST))
                            .frame(egui::Frame::new()),
                    );
                    rect = r.rect;
                    if r.has_focus() {
                        ui.painter()
                            .rect_stroke(r.rect, 6.0, Stroke::new(1.5, ACTION), egui::StrokeKind::Outside);
                    }
                    let eye = if *show { "隠す" } else { "見る" };
                    if small_btn(ui, eye, false, "キーを一時的に見えるようにします。もう一度押すと隠れます") {
                        *show = !*show;
                    }
                });
            });
        rect
    }

    fn conf_model_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str, models: &[String], state: &OpenAiModelListState, force_open: bool, size_pass: bool) -> Rect {
        ui.add_space(3.0);
        ui.label(RichText::new(label).size(12.5));
        let out = egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(6.0)
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                let width = ui.available_width();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let edit_width = (width - 36.0).max(120.0);
                    let edit = ui.add(
                        egui::TextEdit::singleline(value)
                            .desired_width(edit_width)
                            .font(FontId::new(13.0, FontFamily::Monospace))
                            .hint_text(RichText::new(hint).font(FontId::new(13.0, FontFamily::Monospace)).color(GHOST))
                            .frame(egui::Frame::new()),
                    );
                    let button = ui.add(
                        egui::Button::new(RichText::new("▾").font(FontId::new(13.0, FontFamily::Proportional)))
                            .min_size(egui::vec2(28.0, edit.rect.height())),
                    );
                    let popup = egui::Popup::menu(&button).width(width).sizing_pass(size_pass);
                    let popup = if force_open { popup.open(true) } else { popup };
                    popup.show(|ui| {
                        ui.set_width((width - 10.0).max(160.0));
                        if models.is_empty() {
                            let empty = match state {
                                OpenAiModelListState::Loading => "モデル一覧を読み込んでいます…",
                                OpenAiModelListState::Failed(_) => "モデル一覧を取れませんでした",
                                OpenAiModelListState::Ready(_) => "モデル一覧は空でした",
                                OpenAiModelListState::Idle => "API キーを入れるとモデル一覧を読み込みます",
                            };
                            ui.label(RichText::new(empty).size(12.5).color(WEAK));
                        } else {
                            let mut list_hash = std::collections::hash_map::DefaultHasher::new();
                            for model in models {
                                model.hash(&mut list_hash);
                            }
                            egui::ScrollArea::vertical()
                                .id_salt(("openai_model_list", list_hash.finish()))
                                .min_scrolled_height(150.0)
                                .max_height(180.0)
                                .show(ui, |ui| {
                                    for model in models {
                                        if ui.selectable_label(value.trim() == model, model.as_str()).clicked() {
                                            *value = model.clone();
                                        }
                                    }
                                });
                        }
                    });
                    edit
                })
                .inner
            });
        if out.inner.has_focus() {
            ui.painter()
                .rect_stroke(out.response.rect, 6.0, Stroke::new(1.5, ACTION), egui::StrokeKind::Outside);
        }
        out.response.rect
    }

    /// One labelled text field; the example sits inside it as ghost text (`hint_text`), so it
    /// is only seen while the field is empty. The ring shows focus.
    /// Returns the field's rect (`--selftest-settings` clicks it).
    fn conf_field(ui: &mut Ui, label: &str, value: &mut String, hint: &str) -> Rect {
        ui.add_space(3.0);
        ui.label(RichText::new(label).size(12.5));
        let out = egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .corner_radius(6.0)
            .inner_margin(Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(value)
                        .desired_width(f32::INFINITY)
                        .font(FontId::new(13.0, FontFamily::Monospace))
                        .hint_text(RichText::new(hint).font(FontId::new(13.0, FontFamily::Monospace)).color(GHOST))
                        .frame(egui::Frame::new()),
                )
            });
        if out.inner.has_focus() {
            ui.painter()
                .rect_stroke(out.response.rect, 6.0, Stroke::new(1.5, ACTION), egui::StrokeKind::Outside);
        }
        out.response.rect
    }

    fn note(&mut self, s: String) {
        if !self.notes.contains(&s) {
            self.notes.push(s);
            if self.notes.len() > 6 {
                self.notes.remove(0);
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        if !matches!(self.phase, Phase::Idle | Phase::Done) {
            return;
        }
        let dir = self.o.settings.meetings_dir.join(chrono::Local::now().format("%Y-%m-%d_%H%M%S").to_string());
        let prep = (|| -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
            let model = crate::resolve_whisper(&self.o.common.model)?;
            let vad = crate::resolve(&self.o.common.vad_model, "models/ggml-silero-v5.1.2.bin", "VAD model")?;
            let rec = if self.o.demo {
                PathBuf::new()
            } else {
                crate::resolve(&self.o.recorder, crate::RECORDER_REL, crate::RECORDER_WHAT)?
            };
            std::fs::create_dir_all(&dir)?;
            Ok((model, vad, rec))
        })();
        let (model, vad, rec) = match prep {
            Ok(x) => x,
            Err(e) => {
                // the previous meeting stays on screen
                self.note(format!("開始できません: {e:#}"));
                return;
            }
        };
        // checks passed: now clear the previous meeting
        self.poller = None; // no device probing while recording
        self.watcher = None; // stops the level stream and waits for it, so it never competes with the recorder for the devices
        self.worker = None; // joins the previous minutes worker (it is idle or gets cancelled)
        self.lines.clear();
        self.skipped = 0;
        self.status = None;
        self.bad_since = [None, None];
        self.reconnecting.clear();
        self.rec_error = None;
        self.notes.clear();
        self.min_text.clear();
        self.min_busy = None;
        self.last_update = None;
        self.live_err = None;
        self.final_err = None;
        self.final_path = None;
        self.progress = None;
        self.live_clock = Instant::now();
        let (tx, rx) = sync_channel::<Ev>(EV_CAP);
        let c2 = ctx.clone();
        let note = Notifier { tx, wake: Arc::new(move || c2.request_repaint()) };
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(stop.clone());
        self.rx = Some(rx);
        self.meeting_dir = Some(dir.clone());
        self.started = Instant::now();
        self.phase = Phase::Loading;
        self.tab = Tab::Text;
        let c3 = ctx.clone();
        self.worker = Some(live::spawn(dir.clone(), self.o.settings.clone(), self.live.clone(), self.minutes_conf.clone(), Arc::new(move || c3.request_repaint())));
        let common = self.o.common.clone();
        let demo = self.o.demo;
        let pick = |id: &str| if id.is_empty() || id == "@auto" { None } else { Some(id.to_string()) };
        let devs = RecDevices { mic: pick(&self.o.settings.mic_device), system: pick(&self.o.settings.system_device) };
        let do_diarize = self.o.settings.diarize;
        thread::spawn(move || {
            let r = if demo {
                demo_feed(&note, &stop, &dir);
                Ok(())
            } else {
                pipeline::record(&dir, &rec, &model, &vad, &common, stop, Some(note.clone()), &devs)
            };
            // the whisper model is released inside `record` before we get here
            if r.is_ok() && !demo && do_diarize {
                crate::postprocess::relabel_step(&dir, &model, common.threads, &note);
            }
            note.send(Ev::Finished(r.map_err(|e| format!("{e:#}"))));
        });
    }

    fn request_stop(&mut self) {
        if let Some(s) = &self.stop {
            s.store(true, Ordering::SeqCst);
        }
        if matches!(self.phase, Phase::Loading | Phase::Recording) {
            self.phase = Phase::Finishing;
        }
    }

    fn transcript_nonempty(&self) -> bool {
        self.meeting_dir.as_ref().and_then(|d| d.join("transcript.jsonl").metadata().ok()).is_some_and(|m| m.len() > 0)
    }

    fn pump(&mut self, ctx: &egui::Context) {
        let mut finished = false;
        loop {
            let ev = match self.rx.as_ref().map(|r| r.try_recv()) {
                Some(Ok(ev)) => ev,
                Some(Err(TryRecvError::Empty)) | None => break,
                Some(Err(TryRecvError::Disconnected)) => {
                    finished = true;
                    break;
                }
            };
            match ev {
                Ev::ModelReady => {
                    if self.phase == Phase::Loading {
                        self.phase = Phase::Recording;
                    }
                }
                Ev::Finishing => {
                    if self.phase != Phase::Done {
                        self.phase = Phase::Finishing;
                    }
                }
                Ev::Line { start, speaker, text } => {
                    self.lines.push_back(Line { start, mine: speaker == "自分", who: speaker.to_string(), text });
                    while self.lines.len() > self.o.settings.max_screen_lines {
                        self.lines.pop_front();
                        self.skipped += 1;
                    }
                }
                Ev::Rec(st) => {
                    let now = Instant::now();
                    for (k, ok) in [(0, st.mic_ok), (1, st.sys_ok)] {
                        match ok {
                            Some(false) => {
                                self.bad_since[k].get_or_insert(now);
                            }
                            _ => self.bad_since[k] = None,
                        }
                    }
                    if st.state.to_lowercase().contains("reconnect") {
                        self.reconnecting.insert("state".into());
                    } else {
                        self.reconnecting.remove("state");
                    }
                    self.status = Some(st);
                }
                Ev::RecEvent { kind, detail } => match kind.as_str() {
                    "reconnecting" => {
                        self.reconnecting.insert(detail);
                    }
                    "reconnected" => {
                        if detail.is_empty() {
                            self.reconnecting.clear();
                        } else {
                            self.reconnecting.remove(&detail);
                        }
                    }
                    "error" => self.rec_error = Some(if detail.is_empty() { "原因は不明です".into() } else { detail }),
                    _ => {} // started / stopped / unknown: ignored
                },
                Ev::RecIssues(list) => {
                    for (stream, code, _msg) in list {
                        if code == "device-fallback" {
                            let what = if stream == "mic" { "選んだマイク" } else { "選んだ出力機器" };
                            self.note(format!("{what}が見つからないため、自動で選びました"));
                        }
                    }
                }
                Ev::Warn(s) => self.note(s),
                Ev::Progress(s) => self.progress = Some(s),
                Ev::Relabeled(lines) => {
                    // the after-meeting transcript (相手1/相手2/...) replaces the live one on screen
                    self.lines.clear();
                    self.skipped = 0;
                    for (start, who, text) in lines {
                        self.lines.push_back(Line { start, mine: who == "自分", who, text });
                    }
                    while self.lines.len() > self.o.settings.max_screen_lines {
                        self.lines.pop_front();
                        self.skipped += 1;
                    }
                }
                Ev::AsrStopped(s) => {
                    // recording goes on; leave "loading" so the stop button and timer behave
                    if self.phase == Phase::Loading {
                        self.phase = Phase::Recording;
                    }
                    self.note(s);
                }
                Ev::Finished(r) => {
                    if let Err(e) = r {
                        self.note(format!("録音・文字起こしでエラー: {e}"));
                    }
                    finished = true;
                }
            }
        }
        if finished {
            self.progress = None;
            self.rx = None;
            self.stop = None;
            self.phase = Phase::Done;
            self.reconnecting.clear();
            // live mode: the worker now makes the clean minutes from the whole transcript
            let mut waiting_final = false;
            if self.is_live() && self.transcript_nonempty() && !self.closing_requested {
                if let Some(w) = &self.worker {
                    w.send(Cmd::Finish);
                    self.min_busy = Some((Instant::now(), true));
                    waiting_final = true;
                }
            } else if let Some(w) = &self.worker {
                w.send(Cmd::Finish);
            }
            if self.close_when_done {
                if waiting_final {
                    self.close_after_min = true; // test runs: close after the clean minutes are done
                } else {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // minutes worker
        let mut close = false;
        if let Some(w) = &self.worker {
            while let Ok(o) = w.rx.try_recv() {
                match o {
                    Out::Busy { final_ } => self.min_busy = Some((Instant::now(), final_)),
                    Out::LiveOk { text, at } => {
                        self.min_text = text;
                        self.last_update = Some(at);
                        self.live_err = None;
                        self.min_busy = None;
                        self.live_clock = Instant::now();
                    }
                    Out::LiveFail(e) => {
                        self.live_err = Some(e);
                        self.min_busy = None;
                        self.live_clock = Instant::now();
                    }
                    Out::FinalOk { path, secs, text } => {
                        self.min_text = text;
                        self.final_path = Some(path);
                        self.final_secs = secs;
                        self.final_err = None;
                        self.min_unseen = self.tab != Tab::Minutes;
                        self.min_busy = None;
                        close |= self.close_after_min;
                    }
                    Out::FinalFail(e) => {
                        self.final_err = Some(e);
                        self.min_busy = None;
                        close |= self.close_after_min;
                    }
                    Out::Warn(s) => {
                        if !self.notes.contains(&s) {
                            self.notes.push(s);
                        }
                    }
                }
            }
        }
        if close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn warnings(&self) -> Vec<String> {
        let mut w: Vec<String> = Vec::new();
        if matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing) {
            let bad = |k: usize| self.bad_since[k].is_some_and(|t| t.elapsed() >= Duration::from_secs(NO_AUDIO_SECS));
            match (bad(0), bad(1)) {
                (true, true) => w.push("自分のマイクも相手の音も来ていません".into()),
                (true, false) => w.push("自分のマイクが無音です（ミュートになっていませんか）。相手の声は録れています".into()),
                (false, true) => w.push("相手の音（PC から出る音）が来ていません。自分の声は録れています".into()),
                _ => {}
            }
            if !self.reconnecting.is_empty() {
                w.push("録音の機器につなぎ直しています。その間の音は録れていないかもしれません".into());
            }
            if let Some(st) = &self.status {
                if st.read_lag_secs > LAG_WARN_SECS || st.queued >= pipeline::QUEUE_CAP {
                    w.push(format!("文字起こしが遅れています（約{:.0}秒分が待ち）。録音は続いています", st.read_lag_secs));
                }
            }
        }
        if !matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing) {
            if self.dev_missing[0] {
                w.push("前に選んだマイクが見つかりません。自動で選びます".into());
            }
            if self.dev_missing[1] {
                w.push("前に選んだ出力機器が見つかりません。自動で選びます".into());
            }
        }
        if let Some(e) = &self.rec_error {
            w.push(format!("録音の失敗: {e}"));
        }
        if let Some(e) = &self.live_err {
            w.push(format!("議事録の更新に失敗しました（録音は続いています。次の回でやり直します）: {}", clip(e, 60)));
        }
        w.extend(self.notes.iter().cloned());
        w
    }

    fn segment(&mut self, ui: &mut Ui, text: &str, selected: bool, tip: &str) -> bool {
        let galley = ui.painter().layout_no_wrap(
            text.to_string(),
            if selected { bold_font(12.5) } else { FontId::new(12.5, FontFamily::Proportional) },
            Color32::BLACK,
        );
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 22.0, 26.0), Sense::click());
        let resp = resp.on_hover_text(tip);
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let (fill, fg) = if selected { (ACTION, Color32::WHITE) } else { (Color32::from_rgb(0xEC, 0xE9, 0xE0), Color32::from_rgb(0x44, 0x4A, 0x52)) };
        let p = ui.painter();
        p.rect_filled(rect, 13.0, fill);
        let g2 = p.layout_no_wrap(text.to_string(), if selected { bold_font(12.5) } else { FontId::new(12.5, FontFamily::Proportional) }, fg);
        p.galley(egui::pos2(rect.center().x - g2.size().x / 2.0, rect.center().y - g2.size().y / 2.0 + 2.5), g2, fg);
        resp.clicked() && !selected
    }

    fn tab_button(&mut self, ui: &mut Ui, tab: Tab, text: &str) {
        let sel = self.tab == tab;
        let galley = ui.painter().layout_no_wrap(text.to_string(), if sel { bold_font(14.0) } else { FontId::new(14.0, FontFamily::Proportional) }, if sel { TEXT } else { WEAK });
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(galley.size().x + 4.0, 28.0), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.clicked() {
            self.tab = tab;
            if tab == Tab::Minutes {
                self.min_unseen = false;
            }
        }
        let p = ui.painter();
        let col = if sel { TEXT } else { WEAK };
        if tab == Tab::Minutes && self.min_unseen {
            p.circle_filled(egui::pos2(rect.right() + 3.0, rect.top() + 6.0), 3.5, ACTION);
        }
        p.galley(egui::pos2(rect.left() + 2.0, rect.top() + 2.0), galley, col);
        if sel {
            p.rect_filled(Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 2.5), egui::pos2(rect.right(), rect.bottom())), 1.0, ACTION);
        }
    }

    fn minutes_status(&self) -> String {
        let running = matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing);
        if let Some((t, fin)) = self.min_busy {
            return if fin { format!("清書を作っています… {}秒", t.elapsed().as_secs()) } else { "更新中…".to_string() };
        }
        if self.final_path.is_some() && self.phase == Phase::Done {
            return "清書（minutes.md）".to_string();
        }
        let mut s = String::new();
        if let Some(at) = &self.last_update {
            s.push_str(&format!("最終更新 {at}"));
        }
        if self.is_live() && matches!(self.phase, Phase::Loading | Phase::Recording) && running {
            let left = self.o.settings.live_interval_secs.saturating_sub(self.live_clock.elapsed().as_secs());
            if !s.is_empty() {
                s.push_str("　");
            }
            s.push_str(&format!("次の更新まで {left} 秒"));
        }
        s
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let Some(w) = &self.worker {
            w.cancel();
        }
        self.worker = None; // joins; kills a running claude
        if let Some(s) = &self.stop {
            s.store(true, Ordering::SeqCst);
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if self.selftest.is_some() {
            self.selftest_step(ctx, Some(raw_input));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump(&ctx);
        self.pump_openai_model_list(&ctx);

        // the background `claude --version` probe may have answered (settings page)
        let probe = self.claude_probe_rx.as_ref().map(|rx| rx.try_recv());
        match probe {
            Some(Ok(found)) => {
                self.claude_found = Some(found);
                self.claude_probe_rx = None;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.claude_found = Some(false);
                self.claude_probe_rx = None;
            }
            _ => {}
        }

        // the background CUDA pack probe may have answered (settings page)
        if let Some(rx) = &self.cuda_probe_rx {
            match rx.try_recv() {
                Ok(probe) => {
                    self.cuda_probe = Some(probe);
                    self.cuda_probe_rx = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.cuda_probe_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        // a running CUDA pack download: finish / fail once, repaint while it runs
        if let Some(job) = &self.cuda_job {
            match job.rx.try_recv() {
                Ok(Ok(())) => {
                    self.cuda_job = None;
                    self.cuda_restart_needed = true;
                    self.refresh_cuda_probe(&ctx);
                }
                Ok(Err(e)) => {
                    self.cuda_job = None;
                    self.cuda_error = Some(e);
                    self.refresh_cuda_probe(&ctx);
                }
                Err(TryRecvError::Disconnected) => {
                    self.cuda_job = None;
                    self.cuda_error = Some("ダウンロードの処理が途中で止まりました。もう一度試してください".to_string());
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(200));
                }
            }
        }

        // Windows sometimes keeps the dark non-client title bar paint even after the SetTheme
        // sent at startup (egui can only nudge it with an activation refresh, which needs the
        // window visible and focused first). Re-send it for the first couple of seconds so the
        // refresh lands once the window is really up.
        if self.t0.elapsed().as_secs() < 2 {
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(egui::SystemTheme::Light));
            ctx.request_repaint();
        }

        // auto-actions for tests
        if self.o.auto_start && !self.auto_started && self.o.auto_start_delay_secs > 0 && self.t0.elapsed().as_secs() < self.o.auto_start_delay_secs {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if self.o.auto_start && !self.auto_started && self.t0.elapsed().as_secs() >= self.o.auto_start_delay_secs {
            self.auto_started = true;
            self.start(&ctx);
        }
        if let Some(secs) = self.o.auto_stop_secs {
            if !self.auto_stopped && matches!(self.phase, Phase::Loading | Phase::Recording) && self.started.elapsed().as_secs() >= secs {
                self.auto_stopped = true;
                self.close_when_done = true;
                self.request_stop();
            }
        }
        if let Some((on, after)) = self.o.auto_mode {
            if self.t0.elapsed().as_secs() >= after {
                self.o.auto_mode = None;
                self.set_live(on);
            } else {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
        if let Some((path, after)) = self.o.shot.clone() {
            if !self.shot_taken && self.t0.elapsed().as_secs() >= after {
                self.shot_taken = true;
                let c2 = ctx.clone();
                ctx.request_screenshot(move |img| {
                    let mut raw = Vec::with_capacity(img.pixels.len() * 4);
                    for p in &img.pixels {
                        raw.extend_from_slice(&[p.r(), p.g(), p.b(), p.a()]);
                    }
                    if let Some(d) = path.parent() {
                        let _ = std::fs::create_dir_all(d);
                    }
                    let r = image::save_buffer(&path, &raw, img.size[0] as u32, img.size[1] as u32, image::ColorType::Rgba8);
                    eprintln!("screenshot: {} ({:?})", path.display(), r.is_ok());
                    c2.send_viewport_cmd(egui::ViewportCommand::Close);
                    c2.request_repaint();
                });
            }
            if !self.shot_taken {
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }

        // device panel: probe the devices only while it is open and nothing is recording
        {
            let running_now = matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing);
            // always (idle only, not minimized): one level stream for the chosen devices; the device list is read
            // once at start (and again when a list is opened and the reading is older than 10 s)
            let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
            let want = !running_now && self.o.scene.is_none() && !minimized;
            if want {
                let st = &self.o.settings;
                let key = (st.mic_device.clone(), st.system_device.clone());
                let need_watch = self.watcher.is_none() && !(self.rec_missing) || (self.watcher.is_some() && self.watch_key != key);
                let need_list = self.poller.is_none() && self.dev.is_none() && !self.rec_missing;
                if need_watch || need_list {
                    match crate::resolve(&self.o.recorder, crate::RECORDER_REL, crate::RECORDER_WHAT) {
                        Ok(rec) => {
                            if need_list {
                                let c2 = ctx.clone();
                                self.list_at = Instant::now();
                                self.poller = Some(Poller::spawn(rec.clone(), None, 3_600_000, Arc::new(move || c2.request_repaint())));
                            }
                            if need_watch {
                                self.watcher = None; // stops the old one first
                                let pick = |id: &str| if id.is_empty() || id == "@auto" { None } else { Some(id.to_string()) };
                                let c2 = ctx.clone();
                                match Watcher::spawn(&rec, pick(&key.0).as_deref(), pick(&key.1).as_deref(), Arc::new(move || c2.request_repaint())) {
                                    Ok(w) => {
                                        self.watcher = Some(w);
                                        self.dev_missing = [false, false];
                                        self.dev_db = [-90.0; 2];
                                        self.dev_db_drawn = [-90.0; 2];
                                        self.dev_peak = [None, None];
                                        self.quiet_since = [None, None];
                                    }
                                    Err(e) => {
                                        self.rec_missing = true;
                                        self.dev_err = Some(e);
                                    }
                                }
                                self.watch_key = key;
                            }
                        }
                        Err(e) => {
                            self.rec_missing = true;
                            self.dev_err = Some(format!("{e:#}"));
                        }
                    }
                }
            } else if self.watcher.is_some() && !self.o.scene.is_some() {
                self.watcher = None;
            }
            self.pump_devices(&ctx);
            if running_now && self.o.scene.is_none() && self.rec_peak_at.elapsed() >= Duration::from_millis(900) {
                self.rec_peak_at = Instant::now();
                if let Some(d) = &self.meeting_dir {
                    let pk = [devices::wav_tail_peak(&d.join("mic.wav")), devices::wav_tail_peak(&d.join("system.wav"))];
                    self.dev_zero_bytes = false;
                    for k in 0..2 {
                        self.dev_peak[k] = pk[k];
                        match pk[k] {
                            Some(p) if devices::is_quiet(p) => {
                                self.quiet_since[k].get_or_insert(Instant::now());
                            }
                            _ => self.quiet_since[k] = None,
                        }
                    }
                }
            }
            if let Some(secs) = self.o.auto_close_secs {
                if self.t0.elapsed().as_secs() >= secs && !running_now {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else if self.o.scene.is_none() {
                    ctx.request_repaint_after(Duration::from_millis(500));
                }
            }
        }

        // window close
        if ctx.input(|i| i.viewport().close_requested()) {
            if let Some(w) = &self.worker {
                w.cancel();
            }
            if matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing) {
                if self.closing_requested {
                    // closed again while still finishing (or stuck): offer to quit right away
                    self.force_close_ask = true;
                }
                // stop, finish the remaining text, then close by ourselves
                self.closing_requested = true;
                self.close_when_done = true;
                self.request_stop();
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }
        if self.force_close_ask {
            let m = egui::Modal::new(egui::Id::new("force_close")).show(&ctx, |ui| {
                ui.set_max_width(360.0);
                ui.label(RichText::new("残りの文字起こしを待たずに終了しますか？").strong());
                ui.add_space(4.0);
                ui.label("録音した音声（mic.wav / system.wav）は会議フォルダに残ります。まだ画面に出ていない分の文字起こしと、議事録づくりは行われません。");
                ui.add_space(8.0);
                let mut choice = None;
                ui.horizontal(|ui| {
                    if ui.button("すぐ終了").clicked() {
                        choice = Some(true);
                    }
                    if ui.button("待つ").clicked() {
                        choice = Some(false);
                    }
                });
                choice
            });
            match m.inner {
                Some(true) => {
                    // Exit right here: a stuck model load or GPU call would also block a normal
                    // shutdown. The recorder sees its stdin close and finishes the WAVs itself.
                    eprintln!("closed without waiting for the transcriber");
                    std::process::exit(0);
                }
                Some(false) => self.force_close_ask = false,
                None if m.should_close() => self.force_close_ask = false,
                None => {}
            }
        }

        let running = matches!(self.phase, Phase::Loading | Phase::Recording | Phase::Finishing);
        if running || self.min_busy.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // The settings page replaces everything below; Escape is the same as 「やめる」
        // (nothing is saved). Recording and the minutes worker keep running behind it.
        if self.settings_open && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.settings_open = false;
            self.conf_draft = None;
            self.conf_err = None;
        }
        if self.settings_open {
            self.settings_page(ui);
            return;
        }

        // ---------- header: start/stop + time | the two device rows | 手前・フォルダ ----------
        let done = self.phase == Phase::Done;
        egui::Panel::top("head")
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 8 }))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let row_w = ui.available_width();
                // wide enough: the device rows sit between the time and the little buttons; else they get their own rows below
                let inline = row_w >= 800.0;
                let mut narrow = false;
                ui.allocate_ui_with_layout(egui::vec2(row_w, if inline { 56.0 } else { 36.0 }), Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    match self.phase {
                        Phase::Idle | Phase::Done => {
                            if pill(ui, Icon::Play, "開始", ACTION, Color32::WHITE, true, 15.0, 0.0, 36.0) {
                                self.start(&ctx);
                            }
                        }
                        Phase::Loading | Phase::Recording => {
                            if pill(ui, Icon::Stop, "停止", REC, Color32::WHITE, true, 15.0, 0.0, 36.0) {
                                self.request_stop();
                            }
                        }
                        Phase::Finishing => {
                            pill(ui, Icon::Stop, "停止", DISABLED_BG, DISABLED_FG, false, 15.0, 0.0, 36.0);
                        }
                    }
                    let el = match &self.status {
                        Some(s) => s.elapsed_ms.max(0) as f64 / 1000.0,
                        None if running => self.started.elapsed().as_secs_f64(),
                        None => 0.0,
                    };
                    let rec = matches!(self.phase, Phase::Loading | Phase::Recording);
                    if rec {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 5.0, REC);
                    }
                    {
                        let g = ui.painter().layout_no_wrap(fmt_hms(el), bold_font(22.0), if rec { REC } else { TEXT });
                        let (r, _) = ui.allocate_exact_size(egui::vec2(g.size().x, 36.0), Sense::hover());
                        let col = if rec { REC } else { TEXT };
                        ui.painter().galley(egui::pos2(r.left(), r.center().y - g.size().y / 2.0 + 3.0), g, col);
                    }
                    match self.phase {
                        Phase::Finishing => {
                            let t = self.progress.clone().unwrap_or_else(|| "処理中".into());
                            small_tag(ui, &t, WARN_TXT, WARN_BG)
                        }
                        Phase::Done => small_tag(ui, "完了", Color32::from_rgb(0x0F, 0x6B, 0x3A), Color32::from_rgb(0xDD, 0xF3, 0xE5)),
                        _ => {}
                    }
                    if inline {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            self.chips(ui, &ctx);
                            ui.add_space(18.0);
                            self.device_block(ui, 380.0);
                        });
                    } else {
                        let room = row_w - ui.min_rect().width();
                        narrow = room < 130.0;
                        if !narrow {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                self.chips(ui, &ctx);
                            });
                        }
                    }
                });
                if !inline {
                    if narrow {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            self.chips(ui, &ctx);
                        });
                    }
                    self.device_block(ui, row_w);
                }
                let warns = self.warnings();
                if !warns.is_empty() {
                    let r = egui::Frame::new()
                        .fill(WARN_BG)
                        .stroke(Stroke::new(1.0, WARN_BORDER))
                        .corner_radius(6.0)
                        .inner_margin(Margin { left: 16, right: 10, top: 8, bottom: 8 })
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for w in &warns {
                                text_label(ui, w, 13.0, WARN_TXT, false);
                            }
                        });
                    let rc = r.response.rect;
                    ui.painter().rect_filled(
                        Rect::from_min_max(rc.min, egui::pos2(rc.min.x + 5.0, rc.max.y)),
                        CornerRadius { nw: 6, sw: 6, ne: 0, se: 0 },
                        WARN_BORDER,
                    );
                }
            });
        let _ = done;

        // ---------- body: two columns when wide, tabs when narrow ----------
        let w_all = ui.available_width();
        let was = self.wide;
        let now = match was {
            None => w_all >= 700.0,
            Some(true) => w_all >= 670.0,
            Some(false) => w_all >= 700.0,
        };
        self.wide = Some(now);
        if now {
            egui::Panel::left("col_text")
                .resizable(true)
                .default_size(w_all * 0.45)
                .size_range(220.0..=(w_all - 260.0).max(221.0))
                .frame(egui::Frame::new().fill(BG).inner_margin(Margin { left: 16, right: 12, top: 8, bottom: 6 }))
                .show(ui, |ui| self.col_text(ui, true));
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG).inner_margin(Margin { left: 14, right: 12, top: 8, bottom: 6 }))
                .show(ui, |ui| self.col_minutes(ui, true));
        } else {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(BG).inner_margin(Margin { left: 16, right: 12, top: 8, bottom: 6 }))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 16.0;
                        self.tab_button(ui, Tab::Text, "文字起こし");
                        self.tab_button(ui, Tab::Minutes, "議事録");
                    });
                    ui.add_space(2.0);
                    match self.tab {
                        Tab::Text => self.col_text(ui, false),
                        Tab::Minutes => self.col_minutes(ui, false),
                    }
                });
        }
        self.device_overlay(&ctx);
    }
}

impl App {
    fn open_folder_now(&mut self) {
        let target = self.meeting_dir.clone().unwrap_or_else(|| self.o.settings.meetings_dir.clone());
        if let Err(e) = open_folder(&target) {
            self.note(e);
        }
    }

    fn line_text(&self, i: usize, meta: bool) -> String {
        let Some(l) = self.lines.get(i) else { return String::new() };
        if meta {
            format!("[{}] {}: {}", fmt_hms(l.start), l.who, l.text)
        } else {
            l.text.clone()
        }
    }

    /// The whole transcript: `transcript.md` of the meeting folder (read now, only when asked); the screen lines if there is none.
    fn copy_transcript(&mut self, ctx: &egui::Context) {
        let from_file = self.meeting_dir.as_ref().and_then(|d| std::fs::read_to_string(d.join("transcript.md")).ok()).filter(|t| !t.is_empty());
        let text = from_file.unwrap_or_else(|| (0..self.lines.len()).map(|i| self.line_text(i, true)).collect::<Vec<_>>().join("\n"));
        copy_raw(ctx, text);
        self.copied = Some((0, Instant::now()));
        ctx.request_repaint_after(Duration::from_millis(1600));
    }

    fn copy_minutes(&mut self, ctx: &egui::Context) {
        copy_raw(ctx, self.min_text.clone());
        self.copied = Some((1, Instant::now()));
        ctx.request_repaint_after(Duration::from_millis(1600));
    }

    fn copy_label(&self, which: u8, normal: &str) -> String {
        match self.copied {
            Some((w, t)) if w == which && t.elapsed() < Duration::from_millis(1500) => "コピーしました".to_string(),
            _ => normal.to_string(),
        }
    }

    /// Scripted copy actions for checks (`--selftest-copy`); they call the same code as the buttons / menus.
    fn selftest_step(&mut self, ctx: &egui::Context, input: Option<&mut egui::RawInput>) {
        let Some((mode, f)) = self.selftest.clone() else { return };
        // "...-done": stop the demo recording by itself and wait for the Done state before acting
        if mode.ends_with("-done") && f == 5 {
            self.request_stop();
        }
        let f = if mode.ends_with("-done") && self.phase != Phase::Done {
            if f >= 5 { 5 } else { f + 1 }
        } else if mode == "devclick" && (self.dev.is_none() || self.dev_field[1] == Rect::NOTHING) {
            0
        } else if mode == "settings" && (self.conf_field_rects.is_empty() || self.conf_save_rect == Rect::NOTHING) {
            0 // wait until the settings window has drawn its fields and 保存 button once
        } else {
            f + 1
        };
        self.selftest = Some((mode.clone(), f));
        ctx.request_repaint();
        if mode == "devclick" {
            if let Some(inp) = input {
                let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                let fast = std::env::var_os("MN_TEST_FAST").is_some();
                let click = |inp: &mut egui::RawInput, at: u32, pos: egui::Pos2| match f - at {
                    0 => {
                        inp.events.push(egui::Event::PointerMoved(pos));
                        if fast {
                            inp.events.push(btn(pos, true));
                            inp.events.push(btn(pos, false));
                        }
                    }
                    1 if !fast => inp.events.push(btn(pos, true)),
                    2 if !fast => inp.events.push(btn(pos, false)),
                    _ => {}
                };
                let esc = |inp: &mut egui::RawInput| {
                    inp.events.push(egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false, modifiers: Default::default() });
                    inp.events.push(egui::Event::Key { key: egui::Key::Escape, physical_key: None, pressed: false, repeat: false, modifiers: Default::default() });
                };
                let field = |k: usize, me: &Self| me.dev_field[k].center();
                let row = |i: usize, me: &Self| me.test_rows.get(i).map(|r| r.center()).unwrap_or(egui::pos2(1.0, 1.0));
                if f == 5 {
                    eprintln!("STEP start");
                }
                match f {
                    10..=12 => click(inp, 10, field(1, self)),
                    16..=18 => click(inp, 16, row(2, self)),
                    22..=24 => click(inp, 22, field(1, self)),
                    28..=30 => click(inp, 28, row(0, self)),
                    34..=36 => click(inp, 34, field(1, self)),
                    40 => esc(inp),
                    46 => esc(inp),
                    58..=60 => click(inp, 58, field(0, self)),
                    64..=66 => click(inp, 64, egui::pos2(700.0, 500.0)),
                    70..=72 => click(inp, 70, field(0, self)),
                    76..=78 => click(inp, 76, row(1, self)),
                    _ => {}
                }
            }
            if [9, 15, 21, 27, 33, 39, 45, 51, 57, 63, 69, 75, 81].contains(&f) {
                eprintln!(
                    "STATE after step before f={f}: list_open={:?} mic='{}' system='{}'",
                    self.dev_dd, self.o.settings.mic_device, self.o.settings.system_device
                );
            }
        } else if mode == "settings" {
            // click the first model field, type "zz" as a real text event, press 「保存」 —
            // all at the positions the window drew last frame, never fixed coordinates
            if let Some(inp) = input {
                let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                let fast = std::env::var_os("MN_TEST_FAST").is_some();
                let click = |inp: &mut egui::RawInput, at: u32, pos: egui::Pos2| match f - at {
                    0 => {
                        inp.events.push(egui::Event::PointerMoved(pos));
                        if fast {
                            inp.events.push(btn(pos, true));
                            inp.events.push(btn(pos, false));
                        }
                    }
                    1 if !fast => inp.events.push(btn(pos, true)),
                    2 if !fast => inp.events.push(btn(pos, false)),
                    _ => {}
                };
                match f {
                    10..=12 => click(inp, 10, self.conf_field_rects[0].center()),
                    16 => inp.events.push(egui::Event::Text("zz".to_string())),
                    20..=22 => click(inp, 20, self.conf_save_rect.center()),
                    _ => {}
                }
            }
            if f >= 26 {
                // a 「保存」 that validates closes the window; a rejected one leaves conf_err on it
                if let Some(e) = self.conf_err.clone() {
                    println!("selftest-settings: FAIL the save was rejected: {e}");
                    std::process::exit(1);
                }
                if !self.settings_open {
                    let m = &self.o.settings.minutes_model;
                    if m.contains("zz") {
                        println!("selftest-settings: ok (minutes_model saved as '{m}')");
                        std::process::exit(0);
                    }
                    println!("selftest-settings: FAIL the window closed but minutes_model is '{m}'");
                    std::process::exit(1);
                }
                if f >= 120 {
                    println!("selftest-settings: FAIL still waiting for the save to finish");
                    std::process::exit(1);
                }
            }
        } else if mode == "drag" {
            // pick the tallest (wrapped) line; press at its top-left, drag to its end, release, Ctrl+C
            let r = self.test_rects.iter().copied().filter(|r| r.top() > 120.0 && r.bottom() < 640.0).max_by(|a, b| a.height().total_cmp(&b.height()));
            if let (Some(r), Some(inp)) = (r, input) {
                let start = r.left_top() + egui::vec2(1.0, 1.0);
                let end = r.right_bottom() + egui::vec2(-1.0, -1.0);
                let btn = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
                match f {
                    8 => inp.events.push(egui::Event::PointerMoved(start)),
                    9 => inp.events.push(btn(start, true)),
                    10 => inp.events.push(egui::Event::PointerMoved(start + (end - start) * 0.5)),
                    11 => inp.events.push(egui::Event::PointerMoved(end)),
                    12 => inp.events.push(btn(end, false)),
                    14 => inp.events.push(egui::Event::Copy),
                    _ => {}
                }
            }
        } else if f == 8 {
            match mode.as_str() {
                "line" => copy_raw(ctx, self.line_text(3, false)),
                "meta" => copy_raw(ctx, self.line_text(3, true)),
                "text" => self.copy_transcript(ctx),
                "min" | "minmenu" => self.copy_minutes(ctx),
                "folder" | "folder-done" => self.open_folder_now(),
                "file" => {
                    if let Some(p) = self.final_path.clone() {
                        if let Err(e) = open_file(&p) {
                            self.note(e);
                        }
                    }
                }
                _ => {}
            }
        }
        // "settings" exits itself with a verdict; scenes never finish a recording, so a
        // normal close would wait for it
        if mode != "settings" && f == if mode == "devclick" { 90 } else { 22 } {
            std::process::exit(0);
        }
    }

    /// "フォルダ", "手前" (always on top) and "設定" (the AI/model settings window),
    /// added in the current (right-to-left) layout.
    fn chips(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let target = self.meeting_dir.clone().unwrap_or_else(|| self.o.settings.meetings_dir.clone());
        let tip = shell_path(&target).display().to_string();
        if small_btn(ui, "フォルダ", false, &tip) {
            self.open_folder_now();
        }
        if small_btn(ui, "手前", self.top, "常に手前に表示") {
            self.top = !self.top;
            let lvl = if self.top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(lvl));
        }
        if small_btn(ui, "設定", false, "議事録を作る AI とモデルの設定") && !self.settings_open {
            self.open_settings(ctx);
        }
    }

    fn body_text(&mut self, ui: &mut Ui) {
        if self.skipped > 0 {
            ui.label(RichText::new(format!("古い {} 行は画面から消しました（全文は transcript.md）", self.skipped)).size(12.0).color(WEAK));
        }
        let avail_h = ui.available_height();
        let mut new_h = self.content_h;
        egui::ScrollArea::vertical().id_salt("text").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            // short content sits at the bottom, like the mock
            ui.add_space((avail_h - self.content_h - 4.0).max(0.0));
            let top = ui.cursor().min.y;
            let testing = self.selftest.is_some();
            let mut rects: Vec<Rect> = Vec::new();
            for l in &self.lines {
                let (name, bar, name_col) = if l.mine { ("自分", ME, ME) } else { (l.who.as_str(), OT_BAR, OT_NAME) };
                let r = ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.horizontal(|ui| {
                            ui.label(bold(name, 12.0).color(name_col));
                            ui.label(RichText::new(fmt_hms(l.start)).size(12.0).color(WEAK));
                        });
                        let tr = text_label(ui, &l.text, 15.0, TEXT, false);
                        if testing {
                            rects.push(tr.rect);
                        }
                    });
                });
                let rc = r.response.rect;
                // right click on an utterance: copy it (this overlay senses clicks only, so drag selection still works)
                let row = ui.interact(rc, ui.id().with(("row", l.start.to_bits(), l.text.len())), Sense::click());
                row.context_menu(|ui| {
                    if ui.button("この発言をコピー").clicked() {
                        copy_raw(ui.ctx(), l.text.clone());
                        ui.close();
                    }
                    if ui.button("時刻と話者つきでコピー").clicked() {
                        copy_raw(ui.ctx(), format!("[{}] {}: {}", fmt_hms(l.start), name, l.text));
                        ui.close();
                    }
                });
                ui.painter().rect_filled(Rect::from_min_max(rc.min + egui::vec2(0.0, 1.0), egui::pos2(rc.min.x + 4.0, rc.max.y - 1.0)), 0.0, bar);
                ui.add_space(11.0);
            }
            new_h = ui.cursor().min.y - top;
            if testing {
                self.test_rects = rects;
            }
        });
        if (new_h - self.content_h).abs() > 0.5 {
            self.content_h = new_h;
            if new_h < avail_h {
                ui.ctx().request_repaint();
            }
        }
    }

    /// One-line column heading: `add` fills it from the left.
    fn head_row(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
        let w = ui.available_width();
        ui.allocate_ui_with_layout(egui::vec2(w, 26.0), Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            add(ui);
        });
    }

    fn col_text(&mut self, ui: &mut Ui, title: bool) {
        let ctx = ui.ctx().clone();
        Self::head_row(ui, |ui| {
            if title {
                ui.label(bold("文字起こし", 14.0));
            }
            if !self.lines.is_empty() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = self.copy_label(0, "コピー");
                    if small_btn(ui, &label, false, "文字起こしの全文（transcript.md）をコピー") {
                        self.copy_transcript(&ctx);
                    }
                });
            }
        });
        ui.add_space(2.0);
        self.body_text(ui);
    }

    fn col_minutes(&mut self, ui: &mut Ui, title: bool) {
        let ctx = ui.ctx().clone();
        let done = self.phase == Phase::Done;
        let busy_final = matches!(self.min_busy, Some((_, true)));
        let have_text = self.meeting_dir.as_ref().is_some_and(|d| d.join("transcript.jsonl").exists());
        Self::head_row(ui, |ui| {
            if title {
                ui.label(bold("議事録", 14.0));
            }
            ui.spacing_mut().item_spacing.x = 5.0;
            let live = self.is_live();
            if self.segment(ui, "会議中", live, "会議中に作る: 一定の間隔で、新しく増えた分だけを Claude に送って更新する") {
                self.set_live(true);
            }
            if self.segment(ui, "終了後", !live, "終わってから作る: 会議中は何も送らない。終わってから押した時だけ作る") {
                self.set_live(false);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if done && self.final_path.is_some() && !busy_final && small_btn(ui, "作り直す", false, "全文から議事録を作り直す") {
                    if let Some(wk) = &self.worker {
                        wk.send(Cmd::Manual);
                        self.min_busy = Some((Instant::now(), true));
                        self.final_path = None;
                    }
                }
                if done && self.final_path.is_some() && small_btn(ui, "開く", false, "minutes.md を開く") {
                    if let Some(p) = self.final_path.clone() {
                        if let Err(e) = open_file(&p) {
                            self.note(e);
                        }
                    }
                }
                if !self.min_text.trim().is_empty() {
                    let label = self.copy_label(1, "コピー");
                    if small_btn(ui, &label, false, "議事録（Markdown の原文）をコピー") {
                        self.copy_minutes(&ctx);
                    }
                }
            });
        });
        ui.spacing_mut().item_spacing.y = 6.0;
        // the current engine and the model it actually uses (changed in the settings window — the 「設定」 button at the top right)
        let (shown, tip) = {
            let s = &self.o.settings;
            if s.minutes_engine == Engine::OpenAi {
                let m = s.openai_model.trim();
                (
                    format!("作り方: {}（{}）", s.engine_name(), if m.is_empty() { "未設定" } else { m }),
                    "モデルと接続先は右上の「設定」で変えられます".to_string(),
                )
            } else {
                (
                    format!("作り方: {}", s.engine_name()),
                    format!(
                        "最終議事録のモデル: {}\n会議中の途中版のモデル: {}\n右上の「設定」で変えられます",
                        s.minutes_model, s.live_model
                    ),
                )
            }
        };
        ui.label(RichText::new(shown).size(12.0).color(WEAK)).on_hover_text(tip);
        let st = self.minutes_status();
        if !st.is_empty() {
            ui.label(RichText::new(st).size(12.0).color(WEAK));
        }
        let can_make = done && have_text && !busy_final && self.final_path.is_none();
        if let Some(e) = &self.final_err {
            text_label(ui, &format!("議事録づくりに失敗: {}", clip(e, 140)), 12.5, WARN_TXT, false);
        }
        let empty = self.min_text.trim().is_empty();
        if empty {
            // the empty region: the one thing to do sits in its middle
            if busy_final || can_make {
                let h = ui.available_height();
                ui.add_space((h * 0.5 - 30.0).max(8.0));
                ui.vertical_centered(|ui| {
                    if busy_final {
                        ui.label(RichText::new("作成中…").size(14.0).color(WEAK));
                    } else if pill(ui, Icon::None, "議事録を作る", ACTION, Color32::WHITE, true, 14.0, 160.0, 34.0) {
                        if let Some(wk) = &self.worker {
                            wk.send(Cmd::Manual);
                            self.min_busy = Some((Instant::now(), true));
                            self.final_err = None;
                        }
                    }
                });
            }
            return;
        }
        if busy_final {
            ui.vertical_centered(|ui| ui.label(RichText::new("作成中…").size(13.0).color(WEAK)));
        } else if can_make {
            // a clean minutes failed but the rolling one is there: offer the retry above it
            ui.vertical_centered(|ui| {
                if pill(ui, Icon::None, "議事録を作る", ACTION, Color32::WHITE, true, 13.0, 140.0, 30.0) {
                    if let Some(wk) = &self.worker {
                        wk.send(Cmd::Manual);
                        self.min_busy = Some((Instant::now(), true));
                        self.final_err = None;
                    }
                }
            });
        }
        egui::ScrollArea::vertical().id_salt("minutes").auto_shrink([false, false]).show(ui, |ui| {
            ui.set_width((ui.available_width() - 14.0).max(100.0));
            render_md(ui, &self.min_text);
            ui.add_space(8.0);
            // right click anywhere in the text: copy everything (drag selection keeps working: this senses clicks only)
            let area = ui.clip_rect();
            let r = ui.interact(area, ui.id().with("min_menu"), Sense::click());
            r.context_menu(|ui| {
                if ui.button("議事録をすべてコピー").clicked() {
                    copy_raw(ui.ctx(), self.min_text.clone());
                    ui.close();
                }
            });
        });
    }
}

/// Made-up feed for look-and-feel checks (`gui --demo`). Nothing is recorded or transcribed.
/// The made-up lines are also appended to `<dir>/transcript.jsonl` (so the minutes flow can be tried with them).
fn demo_feed(note: &Notifier, stop: &AtomicBool, dir: &Path) {
    const SCRIPT: &[(&str, &str)] = &[
        ("相手", "それでは定例を始めます。まず先週の振り返りからお願いします。"),
        ("自分", "はい。新しい見積もりの画面は、先週の木曜に社内で確認が終わりました。"),
        ("相手", "ありがとうございます。指摘は何かありましたか。"),
        ("自分", "ボタンの位置が分かりにくいという意見が二件ありました。今週中に直します。"),
        ("相手", "分かりました。次に、来月の発表の準備について。"),
        ("自分", "資料の骨子は私が金曜までに作って共有します。"),
        ("相手", "お願いします。日程は、まだ会場の都合で確定していません。"),
        ("自分", "では日程が決まったら連絡をください。"),
        ("相手", "了解です。ほかに何かあれば。"),
        ("自分", "特にありません。以上です。"),
        ("相手", "このリストはダミーの文章で、実際の会話ではありません。"),
        ("自分", "表示の確認用です。色と時刻と自動スクロールを見ています。"),
    ];
    use std::io::Write;
    let mut jl = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("transcript.jsonl")).ok();
    let per_sec: f64 = std::env::var("MN_DEMO_LPS").ok().and_then(|v| v.parse().ok()).unwrap_or(2.0);
    note.send(Ev::ModelReady);
    note.send(Ev::RecEvent { kind: "started".into(), detail: String::new() });
    let t0 = Instant::now();
    let mut i = 0usize;
    let mut last_status = Instant::now() - Duration::from_secs(5);
    let mut reconn_sent = false;
    while !stop.load(Ordering::SeqCst) {
        let el = t0.elapsed().as_secs_f64();
        if last_status.elapsed() >= Duration::from_secs(1) {
            last_status = Instant::now();
            let mic_ok = el < 3.0 || el > 30.0;
            note.try_send(Ev::Rec(RecStatus {
                elapsed_ms: (el * 1000.0) as i64,
                mic_ok: Some(mic_ok),
                sys_ok: Some(true),
                state: "recording".into(),
                read_lag_secs: if el > 8.0 && el < 30.0 { 35.0 } else { 0.0 },
                queued: 0,
                ..Default::default()
            }));
        }
        if !reconn_sent && el > 6.0 {
            reconn_sent = true;
            note.send(Ev::RecEvent { kind: "reconnecting".into(), detail: "mic".into() });
            note.send(Ev::RecEvent { kind: "future_unknown_event".into(), detail: String::new() });
        }
        let due = (el * per_sec) as usize;
        while i < due.min(SCRIPT.len() * 4) {
            let (s, t) = SCRIPT[i % SCRIPT.len()];
            let start = i as f64 * 7.0;
            if let Some(f) = jl.as_mut() {
                let _ = writeln!(f, "{}", serde_json::json!({"start": start, "end": start + 5.0, "speaker": s, "text": t}));
                let _ = f.flush();
            }
            note.send(Ev::Line { start, speaker: if s == "自分" { "自分" } else { "相手" }, text: t.to_string() });
            i += 1;
        }
        thread::sleep(Duration::from_millis(100));
    }
    note.send(Ev::Finishing);
    thread::sleep(Duration::from_millis(500));
}

pub fn run(o: GuiOpts) -> anyhow::Result<()> {
    let [w, h] = o.shot_size.unwrap_or([920.0, 680.0]);
    let mut vp = egui::ViewportBuilder::default()
        .with_inner_size([w, h])
        .with_min_inner_size([320.0, 400.0])
        .with_title("会議メモ");
    // Same artwork as the exe icon (build.rs); without this eframe shows its own logo.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        vp = vp.with_icon(icon);
    }
    if o.settings.always_on_top {
        vp = vp.with_always_on_top();
    }
    let opts = eframe::NativeOptions { viewport: vp, ..Default::default() };
    eframe::run_native("meeting-notes", opts, Box::new(move |cc| Ok(Box::new(App::new(cc, o)))))
        .map_err(|e| anyhow::anyhow!("window: {e}"))
}

//! mn-recorder --out <folder> [--mic NAME] [--system NAME] [--no-system]
//!
//! Records the default microphone and the default output's monitor into two
//! 16 kHz mono 16-bit WAVs (mic.wav, system.wav). Writes one JSON object per
//! line on stdout (started / status / stopped / error); stops on "stop" on
//! stdin, stdin EOF, or SIGTERM/SIGINT. Same protocol as the Windows recorder.


use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mn_recorder::capture;
use mn_recorder::timeline::{self, writer_loop, StreamStats};
use mn_recorder::wav;

struct Emit(Mutex<()>);

impl Emit {
    fn line(&self, v: serde_json::Value) {
        let _g = self.0.lock();
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", serde_json::to_string(&v).unwrap_or_default());
        let _ = out.flush();
    }
}

fn log(m: &str) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{m}");
}

fn usage() -> ! {
    eprintln!("usage: mn-recorder --out <folder> [--mic NAME] [--system NAME] [--no-system]");
    std::process::exit(2);
}

struct Args {
    out: PathBuf,
    mic: Option<String>,
    system: Option<String>,
    capture_system: bool,
}

fn parse_args() -> Args {
    let mut out = None;
    let mut mic = None;
    let mut sys = None;
    let mut capture_system = true;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => out = it.next().map(PathBuf::from),
            "--mic" => mic = it.next(),
            "--system" => sys = it.next(),
            "--no-system" => capture_system = false,
            _ => usage(),
        }
    }
    match out {
        Some(out) => Args {
            out,
            mic,
            system: sys,
            capture_system,
        },
        None => usage(),
    }
}

fn brief(stats: &StreamStats) -> serde_json::Value {
    serde_json::json!({
        "active": stats.active.load(Ordering::SeqCst),
        "receivingAudio": stats.receiving_audio.load(Ordering::SeqCst),
        "device": stats.device.lock().unwrap().clone(),
        "bytes": stats.bytes.load(Ordering::SeqCst),
        "durationMs": stats.duration_ms(),
        "paddedMs": stats.padded_ms(),
        "error": stats.error.lock().unwrap().clone(),
        "reconnects": 0,
        "reconnecting": false,
    })
}

struct StreamHandle {
    stats: Arc<StreamStats>,
    writer: std::thread::JoinHandle<()>,
    capture: std::thread::JoinHandle<Result<(), String>>,
}

fn start_stream(
    kind: &'static str,
    device: Option<String>,
    wav_path: PathBuf,
    session_t0: Instant,
    stop: Arc<AtomicBool>,
) -> Result<StreamHandle, String> {
    let stats = Arc::new(StreamStats::new());
    *stats.device.lock().unwrap() = device.clone().unwrap_or_else(|| "(default)".to_string());

    let (tx, rx) = std::sync::mpsc::sync_channel::<timeline::Chunk>(256);

    let writer_stats = stats.clone();
    let writer_stop = stop.clone();
    let log_kind = kind.to_string();
    let writer = std::thread::spawn(move || {
        writer_loop(rx, &wav_path, session_t0, writer_stats, writer_stop, &move |m| {
            log(&format!("[{log_kind}] {m}"));
        });
    });

    let cap_stop = stop.clone();
    let log_kind = kind.to_string();
    let dev = device.clone();
    let capture = std::thread::spawn(move || {
        capture::capture_loop(dev.as_deref(), kind, tx, session_t0, cap_stop, &move |m| {
            log(&format!("[{log_kind}] {m}"));
        })
    });

    Ok(StreamHandle { stats, writer, capture })
}

fn main() {
    let args = parse_args();
    let out_dir = std::fs::canonicalize(&args.out).unwrap_or_else(|_| args.out.clone());
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        Emit(Mutex::new(())).line(serde_json::json!({"type": "error", "message": format!("cannot create {}: {e}", out_dir.display())}));
        std::process::exit(1);
    }

    let emit = Emit(Mutex::new(()));
    let session_t0 = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));

    // inspect the server: which devices are there
    let devices = match capture::inspect_server() {
        Ok(d) => d,
        Err(e) => {
            emit.line(serde_json::json!({"type": "error", "message": e}));
            std::process::exit(1);
        }
    };

    let mut issues: Vec<serde_json::Value> = Vec::new();

    // mic: explicit name or the server's default source
    let mic_device = match &args.mic {
        Some(name) => Some(name.clone()),
        None => devices.default_source.clone(),
    };
    if args.mic.is_none() && devices.default_source.is_none() {
        issues.push(serde_json::json!({"stream": "mic", "code": "no-default-source", "message": "既定のマイクがありません"}));
    }
    if args.mic.is_none() && devices.default_source_is_monitor {
        issues.push(serde_json::json!({"stream": "mic", "code": "default-is-monitor", "message": "既定の入力はマイクではなくモニターです"}));
    }

    // system: monitor of the named sink or of the default sink
    let sys_device = if args.capture_system {
        match &args.system {
            Some(name) => Some(name.clone()),
            None => devices.default_monitor.clone(),
        }
    } else {
        None
    };
    if args.capture_system && args.system.is_none() && devices.default_monitor.is_none() {
        issues.push(serde_json::json!({"stream": "system", "code": "no-monitor", "message": "既定の出力のモニターがありません"}));
    }

    let mut mic_handle = None;
    if mic_device.is_some() {
        match start_stream("mic", mic_device, out_dir.join("mic.wav"), session_t0, stop.clone()) {
            Ok(h) => mic_handle = Some(h),
            Err(e) => issues.push(serde_json::json!({"stream": "mic", "code": "start-failed", "message": e})),
        }
    }

    let mut sys_handle = None;
    if sys_device.is_some() {
        match start_stream("system", sys_device, out_dir.join("system.wav"), session_t0, stop.clone()) {
            Ok(h) => sys_handle = Some(h),
            Err(e) => issues.push(serde_json::json!({"stream": "system", "code": "start-failed", "message": e})),
        }
    }

    if mic_handle.is_none() && sys_handle.is_none() {
        emit.line(serde_json::json!({
            "type": "error",
            "message": "録音できる入力がひとつもありません",
            "issues": issues,
        }));
        std::process::exit(1);
    }

    emit.line(serde_json::json!({
        "type": "started",
        "outputDirectory": out_dir,
        "message": "recording",
        "issues": issues,
    }));

    // stdin watcher: "stop" or EOF ends the session.
    {
        let stop = stop.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) if l.trim().eq_ignore_ascii_case("stop") => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
    }

    // status emitter: once a second until stopped
    let status_stop = stop.clone();
    let mic_stats = mic_handle.as_ref().map(|h| h.stats.clone());
    let sys_stats = sys_handle.as_ref().map(|h| h.stats.clone());
    let st_mic = mic_stats.clone();
    let st_sys = sys_stats.clone();
    let status_thread = std::thread::spawn(move || {
        while !status_stop.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_secs(1));
            if status_stop.load(Ordering::SeqCst) {
                break;
            }
            let empty = StreamStats::new();
            let mic = st_mic.as_deref().unwrap_or(&empty);
            let sys = st_sys.as_deref().unwrap_or(&empty);
            let line = serde_json::json!({
                "type": "status",
                "state": "recording",
                "elapsedMs": session_t0.elapsed().as_millis() as u64,
                "mic": brief(mic),
                "system": brief(sys),
                "issues": [],
            });
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{}", serde_json::to_string(&line).unwrap_or_default());
            let _ = out.flush();
        }
    });

    // wait for the stop signal, then drain: writers pad to the clock and finish
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    if let Some(h) = mic_handle.take() {
        let _ = h.writer.join();
    }
    if let Some(h) = sys_handle.take() {
        let _ = h.writer.join();
    }
    let _ = status_thread.join();

    let empty = StreamStats::new();
    let mic = mic_stats.as_deref().unwrap_or(&empty);
    let sys = sys_stats.as_deref().unwrap_or(&empty);
    let duration_ms = session_t0.elapsed().as_millis() as u64;
    emit.line(serde_json::json!({
        "type": "stopped",
        "success": true,
        "message": "stopped",
        "durationMs": duration_ms,
        "mic": brief(mic),
        "system": brief(sys),
        "issues": [],
    }));
}

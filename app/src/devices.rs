//! Audio device list from the recorder (`mn-recorder.exe --list-devices [--levels <ms>]`).
//!
//! The recorder prints one JSON line and exits. `Poller` runs it again and again on its own thread
//! (never two at once, never while a recording runs: the caller only starts it when idle) and hands
//! the newest answer over a bounded channel. Dropping the `Poller` stops the thread and kills a running child.

use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct Dev {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_comm: bool,
    pub muted: Option<bool>,
    /// 0.0..1.0 (only with --levels)
    pub peak: Option<f64>,
    /// capture only: bytes that arrived during the measurement (0 = nothing arrived)
    pub peak_bytes: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct DeviceList {
    /// active input devices
    pub capture: Vec<Dev>,
    /// active output devices
    pub render: Vec<Dev>,
    /// ids the recorder would pick without a choice
    pub auto_mic: Option<Dev>,
    pub auto_system: Option<Dev>,
}

fn dev_from(v: &Value) -> Dev {
    Dev {
        id: v["id"].as_str().unwrap_or("").to_string(),
        name: v["name"].as_str().unwrap_or("").to_string(),
        is_default: v["isDefault"].as_bool().unwrap_or(false),
        is_comm: v["isDefaultCommunications"].as_bool().unwrap_or(false),
        muted: v["muted"].as_bool(),
        peak: v["peak"].as_f64(),
        peak_bytes: v["peakBytes"].as_i64(),
    }
}

pub fn parse(line: &str) -> Result<DeviceList, String> {
    let v: Value = serde_json::from_str(line.trim()).map_err(|e| format!("機器の一覧を読めません: {e}"))?;
    if v["type"].as_str() == Some("error") {
        return Err(v["message"].as_str().unwrap_or("機器の一覧を取れません").to_string());
    }
    let active = |key: &str| -> Vec<Dev> {
        v[key]
            .as_array()
            .map(|a| a.iter().filter(|d| d["state"].as_str() == Some("active")).map(dev_from).collect())
            .unwrap_or_default()
    };
    let auto = |k: &str| -> Option<Dev> {
        let a = &v["auto"][k];
        if a.is_object() {
            Some(dev_from(a))
        } else {
            None
        }
    };
    Ok(DeviceList { capture: active("capture"), render: active("render"), auto_mic: auto("mic"), auto_system: auto("system") })
}

/// Runs the recorder once. `stop` kills the child early; 12 s at most.
pub fn query(recorder: &Path, levels_ms: Option<u32>, stop: &AtomicBool) -> Result<DeviceList, String> {
    let mut cmd = Command::new(recorder);
    cmd.arg("--list-devices");
    if let Some(ms) = levels_ms {
        cmd.arg("--levels").arg(ms.to_string());
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut child = cmd.spawn().map_err(|e| format!("録音プログラムを起動できません: {e}"))?;
    let mut so = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => return Err(format!("{e}")),
        }
        if stop.load(Ordering::SeqCst) || t0.elapsed() > Duration::from_secs(12) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("中断しました".into());
        }
        thread::sleep(Duration::from_millis(40));
    }
    let out = reader.join().unwrap_or_default();
    parse(&String::from_utf8_lossy(&out))
}

pub struct Poller {
    pub rx: Receiver<Result<DeviceList, String>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Poller {
    /// Calls `--list-devices` right away and then every `period_ms` (never two at once). One call costs about 1 CPU second,
    /// so keep the period long; the level bars come from `Watcher`, not from here.
    pub fn spawn(recorder: PathBuf, levels_ms: Option<u32>, period_ms: u64, wake: Arc<dyn Fn() + Send + Sync>) -> Poller {
        let (tx, rx) = sync_channel::<Result<DeviceList, String>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let join = thread::Builder::new()
            .name("devices".into())
            .spawn(move || {
                while !s2.load(Ordering::SeqCst) {
                    let r = query(&recorder, levels_ms, &s2);
                    if s2.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = tx.try_send(r);
                    wake();
                    let mut waited = 0;
                    while waited < period_ms {
                        if s2.load(Ordering::SeqCst) {
                            return;
                        }
                        thread::sleep(Duration::from_millis(50));
                        waited += 50;
                    }
                }
            })
            .ok();
        Poller { rx, stop, join }
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Events from `mn-recorder --watch-levels`.
pub enum WEv {
    /// First line: which devices were opened (names; None = no such side) and the issues (stream, code).
    Watching { mic: Option<String>, system: Option<String>, issues: Vec<(String, String)> },
    /// Smoothed level in dB (up at once, down 4 dB per update) and whether the raw peak is nearly silent. Only sent when
    /// the shown value moved by about 1 dB or the silent flag flipped, so a steady (e.g. silent) signal costs no repaint.
    Levels { db: [Option<f64>; 2], quiet: [Option<bool>; 2] },
}

/// One `mn-recorder --watch-levels` child that streams the levels of the chosen devices (about 1% of a core).
/// Dropping it stops the child (`stop` on stdin, then kill) and waits until it is gone.
pub struct Watcher {
    pub rx: Receiver<WEv>,
    child: Option<std::process::Child>,
    stdin: Option<std::process::ChildStdin>,
    join: Option<JoinHandle<()>>,
}

impl Watcher {
    /// `mic` / `system`: None = automatic.
    pub fn spawn(recorder: &Path, mic: Option<&str>, system: Option<&str>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Watcher, String> {
        let mut cmd = Command::new(recorder);
        cmd.arg("--watch-levels");
        if let Some(m) = mic {
            cmd.arg("--mic").arg(m);
        }
        if let Some(s) = system {
            cmd.arg("--system").arg(s);
        }
        cmd.args(["--interval", "150"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
        let mut child = cmd.spawn().map_err(|e| format!("録音プログラムを起動できません: {e}"))?;
        let stdin = child.stdin.take();
        let so = child.stdout.take().unwrap();
        let (tx, rx) = sync_channel::<WEv>(16);
        let join = thread::Builder::new()
            .name("levels".into())
            .spawn(move || {
                use std::io::BufRead;
                let mut cur = [-90.0f64; 2];
                let mut sent = [-1000.0f64; 2];
                let mut last_q: [Option<bool>; 2] = [None, None];
                // read to the end (an unread pipe would block the child)
                for line in std::io::BufReader::new(so).lines().map_while(|l| l.ok()) {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    let ev = match v["type"].as_str() {
                        Some("watching") => {
                            let name = |k: &str| v[k]["name"].as_str().map(|x| x.to_string());
                            let issues = v["issues"]
                                .as_array()
                                .map(|a| a.iter().map(|i| (i["stream"].as_str().unwrap_or("").to_string(), i["code"].as_str().unwrap_or("").to_string())).collect())
                                .unwrap_or_default();
                            WEv::Watching { mic: name("mic"), system: name("system"), issues }
                        }
                        Some("levels") => {
                            let raw = [v["mic"]["peak"].as_f64(), v["system"]["peak"].as_f64()];
                            let mut dirty = false;
                            let mut db: [Option<f64>; 2] = [None, None];
                            let mut quiet: [Option<bool>; 2] = [None, None];
                            for k in 0..2 {
                                let Some(p) = raw[k] else { continue };
                                let d = 20.0 * p.max(1e-6).log10();
                                cur[k] = if d >= cur[k] { d } else { d.max(cur[k] - 4.0) };
                                let q = is_quiet(p);
                                if (cur[k] - sent[k]).abs() >= 1.0 || last_q[k] != Some(q) {
                                    dirty = true;
                                }
                                db[k] = Some(cur[k]);
                                quiet[k] = Some(q);
                            }
                            if !dirty {
                                continue; // nothing new to show: no message, no repaint
                            }
                            for k in 0..2 {
                                if db[k].is_some() {
                                    sent[k] = cur[k];
                                    last_q[k] = quiet[k];
                                }
                            }
                            WEv::Levels { db, quiet }
                        }
                        _ => continue,
                    };
                    let _ = tx.try_send(ev);
                    wake();
                }
            })
            .ok();
        Ok(Watcher { rx, child: Some(child), stdin, join })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        use std::io::Write;
        if let Some(mut si) = self.stdin.take() {
            let _ = si.write_all(b"stop\n");
            let _ = si.flush();
        }
        if let Some(mut c) = self.child.take() {
            let t0 = Instant::now();
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if t0.elapsed() < Duration::from_millis(2500) => thread::sleep(Duration::from_millis(30)),
                    _ => {
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                }
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Peak (0.0..1.0) of the last ~0.4 s of a growing 16 kHz mono 16-bit WAV (the recorder's own file; no device is opened).
pub fn wav_tail_peak(path: &Path) -> Option<f64> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len < 44 + 6400 {
        return None;
    }
    let n = 12_800u64; // 0.4 s
    f.seek(SeekFrom::Start((len - n) & !1)).ok()?;
    let mut buf = vec![0u8; n as usize];
    f.read_exact(&mut buf).ok()?;
    let m = buf.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs() as f64).fold(0.0, f64::max);
    Some(m / 32768.0)
}

/// 0.0..1.0 bar length for a peak: -60 dB .. 0 dB.
pub fn level_frac(peak: f64) -> f32 {
    if peak <= 0.0 {
        return 0.0;
    }
    ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0) as f32
}

/// Nearly silent (below -55 dB).
pub fn is_quiet(peak: f64) -> bool {
    peak < 0.00178
}

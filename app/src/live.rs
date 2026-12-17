//! Minutes worker: one thread that owns every `claude` call of the window.
//!
//! - Live mode ("会議中に作る"): every `live_interval_secs`, if the transcript grew, it sends ONLY the
//!   current rolling minutes + the transcript lines added since the last successful update, and
//!   overwrites `minutes.live.md` with the answer. A failed update keeps the unsent lines for the next round.
//! - After the recording ended (`Finish`) in live mode, or on `Manual`, it makes the clean minutes from the whole
//!   transcript (`minutes.md`).
//! - One `claude` at a time (this is one thread), and the hand-over is a bounded channel (commands in, events out).
//! - It reads `transcript.jsonl` itself (the pipeline appends and flushes one line per utterance), so the
//!   recording / transcription threads never wait for it.

use crate::minutes;
use crate::settings::{MinutesConf, Settings};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A rolling minutes text longer than this only produces a warning.
pub const LIVE_WARN_CHARS: usize = 20_000;
const POLL: Duration = Duration::from_millis(500);

pub enum Cmd {
    /// Recording and transcription are over. In live mode: make the clean minutes.
    Finish,
    /// The user pressed "議事録を作る".
    Manual,
    Shutdown,
}

pub enum Out {
    /// A `claude` call started (`final_` = clean minutes).
    Busy { final_: bool },
    LiveOk { text: String, at: String },
    LiveFail(String),
    FinalOk { path: PathBuf, secs: f64, text: String },
    FinalFail(String),
    Warn(String),
}

pub struct Handle {
    tx: SyncSender<Cmd>,
    pub rx: Receiver<Out>,
    cancel: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.try_send(c);
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(Cmd::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join(); // kills a running claude within ~200 ms
        }
    }
}

pub fn spawn(dir: PathBuf, s: Settings, live: Arc<AtomicBool>, conf: Arc<RwLock<MinutesConf>>, wake: Arc<dyn Fn() + Send + Sync>) -> Handle {
    let (tx, crx) = sync_channel::<Cmd>(4);
    let (otx, rx) = sync_channel::<Out>(64);
    let cancel = Arc::new(AtomicBool::new(false));
    let c2 = cancel.clone();
    let join = thread::Builder::new()
        .name("minutes".into())
        .spawn(move || worker(dir, s, live, conf, c2, crx, otx, wake))
        .ok();
    Handle { tx, rx, cancel, join }
}

fn log_line(dir: &Path, msg: &str) {
    eprintln!("{msg}");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("minutes.log")) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%H:%M:%S"));
    }
}

/// Complete new lines of transcript.jsonl after byte offset `off`: (formatted text, new offset, line count).
fn read_new(dir: &Path, off: u64) -> (String, u64, usize) {
    let p = dir.join("transcript.jsonl");
    let Ok(mut f) = std::fs::File::open(&p) else { return (String::new(), off, 0) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= off || f.seek(SeekFrom::Start(off)).is_err() {
        return (String::new(), off, 0);
    }
    let mut buf = Vec::new();
    if f.take(len - off).read_to_end(&mut buf).is_err() {
        return (String::new(), off, 0);
    }
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else { return (String::new(), off, 0) };
    buf.truncate(last_nl + 1);
    let raw = String::from_utf8_lossy(&buf);
    let text = minutes::format_transcript(&raw);
    let n = text.lines().count();
    (text, off + buf.len() as u64, n)
}

fn worker(
    dir: PathBuf,
    s: Settings,
    live: Arc<AtomicBool>,
    conf: Arc<RwLock<MinutesConf>>,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Cmd>,
    out: SyncSender<Out>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let emit = |o: Out| {
        let _ = out.send(o);
        wake();
    };
    let (live_prompt, live_prompt_from) = minutes::load_prompt("minutes_live.md", minutes::DEFAULT_LIVE_PROMPT);
    let mut off: u64 = 0; // bytes of transcript.jsonl already sent (and accepted)
    let mut rolling = String::new();
    let mut last_try = Instant::now();
    let mut prev_live = live.load(Ordering::SeqCst);
    let mut force = false; // catch-up right away after switching to live
    let mut ended = false;
    let mut warned_big = false;
    log_line(
        &dir,
        &format!(
            "minutes worker: start (live={prev_live}, engine={}, live_model={}, interval={}s, prompt={live_prompt_from})",
            s.minutes_engine.name(),
            s.live_update_model(), s.live_interval_secs
        ),
    );

    let do_final = |auto: bool| {
        emit(Out::Busy { final_: true });
        let t0 = Instant::now();
        let log = |m: String| {
            log_line(&dir, &m);
            if m.starts_with("警告") {
                emit(Out::Warn(m));
            }
        };
        // the engine and models can change mid-meeting: take them from the shared conf each time
        let mut s_now = s.clone();
        if let Ok(c) = conf.read() {
            c.apply(&mut s_now);
        }
        log_line(&dir, &format!("final minutes: start (auto={auto}, engine={}, model={})", s_now.minutes_engine.name(), s_now.final_model()));
        match minutes::run(&dir, &s_now, &cancel, &log) {
            Ok(path) => {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                emit(Out::FinalOk { path, secs: t0.elapsed().as_secs_f64(), text });
            }
            Err(e) => {
                log_line(&dir, &format!("final minutes: failed: {e:#}"));
                emit(Out::FinalFail(format!("{e:#}")));
            }
        }
    };

    loop {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        match rx.recv_timeout(POLL) {
            Ok(Cmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Cmd::Finish) => {
                ended = true;
                if live.load(Ordering::SeqCst) {
                    let has = dir.join("transcript.jsonl").metadata().map(|m| m.len() > 0).unwrap_or(false);
                    if has {
                        do_final(true);
                    }
                }
                continue;
            }
            Ok(Cmd::Manual) => {
                do_final(false);
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now_live = live.load(Ordering::SeqCst);
        if now_live && !prev_live {
            force = true;
        }
        prev_live = now_live;
        if !now_live || ended {
            continue;
        }
        if !force && last_try.elapsed() < Duration::from_secs(s.live_interval_secs) {
            continue;
        }
        let (new_text, new_off, n) = read_new(&dir, off);
        if n == 0 {
            // nothing new: no claude call (`force` stays so the first new line is sent at the next poll)
            continue;
        }
        force = false;
        last_try = Instant::now();
        emit(Out::Busy { final_: false });
        let base = if rolling.is_empty() { "（まだありません。これが最初の更新です）" } else { rolling.as_str() };
        let input = format!("## 今までの議事録（途中版）\n{base}\n\n## 前回以降に増えた文字起こし\n{new_text}");
        // the engine and models can change mid-meeting: take them from the shared conf each time
        let mut s_now = s.clone();
        if let Ok(c) = conf.read() {
            c.apply(&mut s_now);
        }
        log_line(
            &dir,
            &format!(
                "live update: send {} chars (minutes {} + new transcript {} chars / {n} lines, offset {off}->{new_off}), model {}",
                input.chars().count(),
                rolling.chars().count(),
                new_text.chars().count(),
                s_now.live_update_model()
            ),
        );
        let t0 = Instant::now();
        match minutes::call(&s_now, s_now.live_update_model(), &live_prompt, &input, s_now.live_timeout_secs, &cancel) {
            Ok(text) => {
                let path = dir.join("minutes.live.md");
                let tmp = dir.join("minutes.live.md.tmp");
                let _ = std::fs::write(&tmp, format!("{text}\n")).and_then(|_| std::fs::rename(&tmp, &path));
                off = new_off;
                let chars = text.chars().count();
                log_line(&dir, &format!("live update: ok ({:.1} s, minutes now {chars} chars)", t0.elapsed().as_secs_f64()));
                if chars > LIVE_WARN_CHARS && !warned_big {
                    warned_big = true;
                    emit(Out::Warn(format!("警告: 途中版の議事録が {chars} 文字になりました。長すぎると更新が遅く・薄くなります")));
                }
                rolling = text.clone();
                emit(Out::LiveOk { text, at: chrono::Local::now().format("%H:%M:%S").to_string() });
            }
            Err(e) => {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                log_line(&dir, &format!("live update: failed ({:.1} s): {e:#} (unsent lines are kept)", t0.elapsed().as_secs_f64()));
                emit(Out::LiveFail(format!("{e:#}")));
            }
        }
    }
    log_line(&dir, "minutes worker: end");
}

#[cfg(test)]
mod tests {
    use super::read_new;
    use std::io::Write;

    #[test]
    fn read_new_reads_only_complete_lines_and_resumes() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-tmp")
            .join(format!("live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let first = "{\"start\":1.0,\"end\":2.0,\"speaker\":\"自分\",\"text\":\"こんにちは\"}\n";
        let second = "{\"start\":3.0,\"end\":4.0,\"speaker\":\"相手\",\"text\":\"はい\"}\n";
        let second_head = "{\"start\":3.0";
        let second_rest = ",\"end\":4.0,\"speaker\":\"相手\",\"text\":\"はい\"}\n";
        std::fs::write(&path, format!("{first}{second_head}")).unwrap();

        let (text, off, n) = read_new(&dir, 0);
        assert_eq!(text, "[00:00:01] 自分: こんにちは\n");
        assert_eq!(n, 1);
        assert_eq!(off, first.len() as u64);

        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(second_rest.as_bytes()).unwrap();
        drop(f);
        let (text, off2, n) = read_new(&dir, off);
        assert_eq!(text, "[00:00:03] 相手: はい\n");
        assert_eq!(n, 1);
        assert_eq!(off2, (first.len() + second.len()) as u64);
        std::fs::remove_dir_all(&dir).ok();
    }
}

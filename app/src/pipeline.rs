//! record / transcribe pipelines.
//!
//! Threads: one reader+VAD thread per WAV (mic, system) -> bounded channel
//! (QUEUE_CAP utterances) -> one transcriber thread. Nothing else holds audio.
//!
//! Memory policy: each reader holds one pending buffer (<= ~35 s, see vad.rs)
//! plus a 64 KiB read chunk. The channel holds at most QUEUE_CAP utterances
//! (<= 30 s each). When the transcriber falls behind, the channel fills and
//! `send` blocks the reader; the reader then simply stops reading, and the
//! not-yet-read audio stays on disk in the growing WAV (the disk is the
//! unbounded queue, memory is not). Nothing is dropped; the lag is logged.

use crate::asr::{drop_reason, Asr};
use crate::vad::{Cutter, Utterance, VadConfig};
use crate::wav::{WavTail, SAMPLE_RATE};
use crate::Common;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Events sent to a UI (the `gui` command). The channel is bounded; the pipeline
/// never keeps more than the channel holds.
pub enum Ev {
    /// whisper model loaded; transcription is running.
    ModelReady,
    /// Recorder stopped; the remaining audio is being processed.
    Finishing,
    Line { start: f64, speaker: &'static str, text: String },
    /// Once per recorder `status` (about 1/s).
    Rec(RecStatus),
    /// Any other recorder event (`started`, `stopped`, `error`, `reconnecting`, ...). Unknown ones are passed on too.
    RecEvent { kind: String, detail: String },
    /// Issues the recorder reported in `started` (e.g. code "device-fallback"): (stream, code, message).
    RecIssues(Vec<(String, String, String)>),
    /// Something the user should know (read failure, transcriber failure, ...).
    Warn(String),
    /// The transcriber stopped for good (model load failure, repeated errors).
    /// Recording goes on; the WAVs keep the audio.
    AsrStopped(String),
    /// Progress of the after-meeting step (shown in the "処理中" tag).
    Progress(String),
    /// The after-meeting transcript (start, speaker, text) replaces the live one on screen.
    Relabeled(Vec<(f64, String, String)>),
    /// The pipeline ended (model released). `Err` carries the message.
    Finished(Result<(), String>),
}

#[derive(Clone, Default)]
pub struct RecStatus {
    pub elapsed_ms: i64,
    pub mic_ok: Option<bool>,
    pub sys_ok: Option<bool>,
    pub state: String,
    /// seconds of audio written by the recorder but not yet read by the pipeline (worst of the two)
    pub read_lag_secs: f64,
    /// utterances waiting for the transcriber
    pub queued: usize,
    /// device names the recorder is using right now
    pub mic_dev: String,
    pub sys_dev: String,
}

/// Device choice handed to the recorder (`--mic` / `--system`); None = automatic.
#[derive(Clone, Default)]
pub struct RecDevices {
    pub mic: Option<String>,
    pub system: Option<String>,
}

#[derive(Clone)]
pub struct Notifier {
    pub tx: std::sync::mpsc::SyncSender<Ev>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}
impl Notifier {
    /// Blocks while the UI is behind (back-pressure). Ignored once the UI is gone.
    pub fn send(&self, ev: Ev) {
        let _ = self.tx.send(ev);
        (self.wake)();
    }
    /// Drops the event if the channel is full (periodic status only). Does not wake
    /// the UI: while recording it already repaints once a second, and an extra
    /// repaint per status only cost CPU (the status is picked up on that tick).
    pub fn try_send(&self, ev: Ev) {
        let _ = self.tx.try_send(ev);
    }
}

type Note<'a> = Option<&'a Notifier>;

/// Max utterances waiting for the transcriber.
pub const QUEUE_CAP: usize = 4;
/// Audio (in samples) the transcriber may hold back, besides the channel, to
/// restore time order between the two streams (120 s = 7.7 MB). When over, the
/// oldest utterance is processed even if a stream could still produce an earlier one.
const PENDING_MAX_SAMPLES: usize = 120 * SAMPLE_RATE as usize;
/// Bytes read from a WAV per call (2 s of audio).
const READ_CHUNK: usize = 64 * 1024;
/// In `transcribe`, a stream may run at most this far ahead of the other (samples)
/// so that the output stays roughly ordered by time.
const LOCKSTEP_AHEAD: u64 = 20 * SAMPLE_RATE as u64;

#[derive(Clone, Copy)]
enum Speaker {
    Mic = 0,
    System = 1,
}
impl Speaker {
    fn label(self) -> &'static str {
        match self {
            Speaker::Mic => "自分",
            Speaker::System => "相手",
        }
    }
}

struct Item {
    speaker: Speaker,
    utt: Utterance,
}

struct Shared {
    pos: [AtomicU64; 2],
    /// Absolute sample index before which this stream can no longer produce an
    /// utterance start (its cutter's buffer origin). Used to order the output.
    safe: [AtomicU64; 2],
    done: [AtomicBool; 2],
    /// Input will not grow any more: read to EOF and finish.
    finished: AtomicBool,
    lockstep: bool,
    queued: AtomicUsize,
}

/// This many transcription failures in a row end the transcriber (the GPU is
/// likely gone); fewer are skipped one by one.
const ASR_FAIL_LIMIT: u32 = 10;
/// A stream's WAV that has not appeared after this long is reported, and the
/// other stream's lines stop waiting for it (time order between them is given up).
const WAV_WAIT_WARN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Stats {
    /// utterances skipped because whisper failed on them
    asr_failed: u64,
    asr_fail_run: u32,
    /// transcript.* could not be written (disk full, ...); reported once
    write_failed: bool,
    utterances: u64,
    kept: u64,
    dropped: u64,
    chars: u64,
    audio_secs: f64,
    busy_secs: f64,
}

fn fmt_hms(sec: f64) -> String {
    let s = sec as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

fn reader(
    spk: Speaker,
    path: std::path::PathBuf,
    vad_model: String,
    shared: Arc<Shared>,
    tx: std::sync::mpsc::SyncSender<Item>,
    wait_for_file: bool,
    note: Option<Notifier>,
) -> Result<()> {
    let idx = spk as usize;
    let warn = |m: String| {
        eprintln!("[{}] {m}", spk.label());
        if let Some(n) = &note {
            n.send(Ev::Warn(m));
        }
    };
    let res = (|| -> Result<()> {
        let started = Instant::now();
        let mut late = false;
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut tail = loop {
            match WavTail::open(&path) {
                Ok(t) => break t,
                Err(e) => {
                    if !wait_for_file {
                        return Err(e);
                    }
                    if shared.finished.load(Ordering::SeqCst) {
                        warn(format!("{}の音声（{name}）ができないまま録音が終わりました。この側は文字起こしされていません", spk.label()));
                        return Ok(());
                    }
                    if !late && started.elapsed() > WAV_WAIT_WARN {
                        late = true;
                        // don't hold the other stream's lines back for this one any more
                        shared.done[idx].store(true, Ordering::SeqCst);
                        warn(format!("{}の音声（{name}）が {} 秒たってもできません。できしだい文字起こしします（{e}）", spk.label(), WAV_WAIT_WARN.as_secs()));
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            }
        };
        if late {
            warn(format!("{}の音声の読み取りを始めました", spk.label()));
        }
        let mut cutter = Cutter::new(&vad_model, VadConfig::default())?;
        let mut chunk: Vec<f32> = Vec::with_capacity(READ_CHUNK / 2);
        let mut utts: Vec<Utterance> = Vec::new();
        let mut total: u64 = 0;
        loop {
            if shared.lockstep {
                // Don't run far ahead of the other stream.
                loop {
                    let other = 1 - idx;
                    if shared.done[other].load(Ordering::SeqCst)
                        || total <= shared.pos[other].load(Ordering::SeqCst) + LOCKSTEP_AHEAD
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            let fin = shared.finished.load(Ordering::SeqCst);
            chunk.clear();
            let n = tail.read_new(&mut chunk, READ_CHUNK)?;
            if n > 0 {
                total += n as u64;
                shared.pos[idx].store(total, Ordering::SeqCst);
                cutter.push(&chunk, &mut utts)?;
            } else if fin {
                cutter.flush(&mut utts)?;
            } else {
                thread::sleep(Duration::from_millis(200));
            }
            for utt in utts.drain(..) {
                shared.queued.fetch_add(1, Ordering::SeqCst);
                if tx.send(Item { speaker: spk, utt }).is_err() {
                    // the transcriber ended and has reported why; the WAV keeps the audio
                    eprintln!("[{}] transcriber is gone; stop reading", spk.label());
                    return Ok(());
                }
            }
            shared.safe[idx].store(cutter.origin(), Ordering::SeqCst);
            if n == 0 && fin {
                break;
            }
        }
        eprintln!(
            "[{}] input finished: {:.1} s of audio read from {}",
            spk.label(),
            total as f64 / SAMPLE_RATE as f64,
            tail.path().display()
        );
        Ok(())
    })();
    shared.done[idx].store(true, Ordering::SeqCst);
    res
}

fn open_out(path: &Path, append: bool) -> Result<File> {
    let mut o = OpenOptions::new();
    o.create(true).write(true);
    if append {
        o.append(true);
    } else {
        o.truncate(true);
    }
    o.open(path).with_context(|| format!("open {}", path.display()))
}

fn handle(
    asr: &mut Asr,
    item: Item,
    st: &mut Stats,
    jsonl: &mut File,
    md: &mut File,
    shared: &Shared,
    note: Note,
) -> Result<()> {
    shared.queued.fetch_sub(1, Ordering::SeqCst);
    let t = Instant::now();
    let tr = match asr.transcribe(&item.utt.samples) {
        Ok(tr) => {
            st.asr_fail_run = 0;
            tr
        }
        Err(e) => {
            st.asr_failed += 1;
            st.asr_fail_run += 1;
            eprintln!("[{}] transcription failed, utterance skipped: {e:#}", item.speaker.label());
            if st.asr_fail_run >= ASR_FAIL_LIMIT {
                return Err(e.context(format!("{ASR_FAIL_LIMIT} 回続けて文字起こしに失敗しました")));
            }
            if let Some(n) = note {
                if st.asr_failed == 1 || st.asr_failed % 20 == 0 {
                    n.send(Ev::Warn(format!("文字起こしできなかった発話を飛ばしました（計 {} 件）: {e:#}", st.asr_failed)));
                }
            }
            return Ok(());
        }
    };
    let took = t.elapsed().as_secs_f64();
    st.busy_secs += took;
    st.utterances += 1;
    st.audio_secs += item.utt.samples.len() as f64 / SAMPLE_RATE as f64;
    let start = item.utt.speech_start as f64 / SAMPLE_RATE as f64;
    let end = item.utt.speech_end as f64 / SAMPLE_RATE as f64;
    let nchar = tr.text.chars().count();
    let queue = shared.queued.load(Ordering::SeqCst);
    match drop_reason(&tr, end - start) {
        Some(reason) => {
            st.dropped += 1;
            eprintln!(
                "[{}] {} drop({reason}) {} chars, {:.1}s speech, {:.1}s, queue={}",
                item.speaker.label(), fmt_hms(start), nchar, end - start, took, queue
            );
        }
        None => {
            st.kept += 1;
            st.chars += nchar as u64;
            let line = json!({
                "start": (start * 100.0).round() / 100.0,
                "end": (end * 100.0).round() / 100.0,
                "speaker": item.speaker.label(),
                "text": tr.text,
            });
            let wr = (|| -> std::io::Result<()> {
                writeln!(jsonl, "{line}")?;
                jsonl.flush()?;
                writeln!(md, "[{}] {}: {}", fmt_hms(start), item.speaker.label(), tr.text)?;
                md.flush()
            })();
            if let Err(e) = wr {
                eprintln!("write transcript failed: {e}");
                if !st.write_failed {
                    st.write_failed = true;
                    if let Some(n) = note {
                        n.send(Ev::Warn(format!("文字起こしをファイルに書けません（ディスクの空きを確認してください）。画面には表示を続けます: {e}")));
                    }
                }
            }
            if let Some(n) = note {
                n.send(Ev::Line { start, speaker: item.speaker.label(), text: tr.text.clone() });
            }
            eprintln!(
                "[{}] {} {} chars, {:.1}s speech, {:.1}s, queue={}",
                item.speaker.label(), fmt_hms(start), nchar, end - start, took, queue
            );
        }
    }
    Ok(())
}

fn pending_samples(p: &[Item]) -> usize {
    p.iter().map(|i| i.utt.samples.len()).sum()
}

fn worker(
    model: String,
    threads: i32,
    out_dir: std::path::PathBuf,
    append: bool,
    shared: Arc<Shared>,
    rx: std::sync::mpsc::Receiver<Item>,
    note: Option<Notifier>,
) -> Result<Stats> {
    let mut jsonl = open_out(&out_dir.join("transcript.jsonl"), append)?;
    let mut md = open_out(&out_dir.join("transcript.md"), append)?;
    let t0 = Instant::now();
    let mut asr = Asr::load(&model, threads)?;
    eprintln!("[asr] model loaded in {:.1} s", t0.elapsed().as_secs_f64());
    if let Some(n) = &note {
        n.send(Ev::ModelReady);
    }
    let mut st = Stats::default();
    let mut pending: Vec<Item> = Vec::new();
    let mut disconnected = false;
    loop {
        // Read the ordering limit BEFORE draining the channel: a reader sends its
        // utterances first and publishes `safe` after, so everything below
        // `limit` is already in the channel by the time we drain it.
        let limit = (0..2)
            .map(|k| if shared.done[k].load(Ordering::SeqCst) { u64::MAX } else { shared.safe[k].load(Ordering::SeqCst) })
            .min()
            .unwrap();
        // Intake (bounded: at most ~PENDING_MAX_SAMPLES held here, QUEUE_CAP in the channel).
        if !disconnected {
            if pending.is_empty() {
                match rx.recv() {
                    Ok(i) => pending.push(i),
                    Err(_) => disconnected = true,
                }
            } else {
                match rx.recv_timeout(Duration::from_millis(300)) {
                    Ok(i) => pending.push(i),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => disconnected = true,
                }
            }
        }
        let mut drained_all = true;
        while !disconnected {
            if pending_samples(&pending) >= PENDING_MAX_SAMPLES {
                drained_all = false;
                break;
            }
            match rx.try_recv() {
                Ok(i) => pending.push(i),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        // Release in start-time order once neither stream can still produce an
        // earlier utterance (or when we must make room).
        loop {
            let Some((k, _)) = pending.iter().enumerate().min_by_key(|(_, it)| it.utt.speech_start) else { break };
            if disconnected || (drained_all && pending[k].utt.speech_start <= limit) || pending_samples(&pending) >= PENDING_MAX_SAMPLES {
                let item = pending.swap_remove(k);
                handle(&mut asr, item, &mut st, &mut jsonl, &mut md, &shared, note.as_ref())?;
            } else {
                break;
            }
        }
        if disconnected && pending.is_empty() {
            break;
        }
    }
    Ok(st)
}

fn new_shared(lockstep: bool, finished: bool) -> Arc<Shared> {
    Arc::new(Shared {
        pos: [AtomicU64::new(0), AtomicU64::new(0)],
        safe: [AtomicU64::new(0), AtomicU64::new(0)],
        done: [AtomicBool::new(false), AtomicBool::new(false)],
        finished: AtomicBool::new(finished),
        lockstep,
        queued: AtomicUsize::new(0),
    })
}

fn print_stats(st: &Stats, wall: f64) {
    eprintln!(
        "done: {} utterances ({} kept, {} dropped, {} failed), {} chars, {:.1} s of utterance audio, transcribe time {:.1} s, wall {:.1} s",
        st.utterances, st.kept, st.dropped, st.asr_failed, st.chars, st.audio_secs, st.busy_secs, wall
    );
}

pub fn transcribe(dir: &Path, out: &Path, model: &Path, vad: &Path, c: &Common) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let shared = new_shared(true, true);
    let (tx, rx) = sync_channel::<Item>(c.queue.max(1));
    let wall = Instant::now();
    let model_s = model.to_string_lossy().into_owned();
    let vad_s = vad.to_string_lossy().into_owned();
    let w = {
        let (sh, o, th) = (shared.clone(), out.to_path_buf(), c.threads);
        thread::spawn(move || worker(model_s, th, o, false, sh, rx, None))
    };
    let mut readers = Vec::new();
    for (spk, name) in [(Speaker::Mic, "mic.wav"), (Speaker::System, "system.wav")] {
        let p = dir.join(name);
        if !p.exists() {
            bail!("{} not found", p.display());
        }
        let (sh, txc, v) = (shared.clone(), tx.clone(), vad_s.clone());
        readers.push(thread::spawn(move || reader(spk, p, v, sh, txc, false, None)));
    }
    drop(tx);
    for r in readers {
        r.join().map_err(|_| anyhow!("reader panicked"))??;
    }
    let st = w.join().map_err(|_| anyhow!("worker panicked"))??;
    print_stats(&st, wall.elapsed().as_secs_f64());
    Ok(())
}

/// Records (starts `recorder`) and transcribes while the WAVs grow, until `stop` is set
/// or the recorder exits by itself. Then processes the remaining audio. The whisper
/// model is released before this returns.
pub fn record(
    out: &Path,
    recorder: &Path,
    model: &Path,
    vad: &Path,
    c: &Common,
    stop: Arc<AtomicBool>,
    note: Option<Notifier>,
    dev: &RecDevices,
) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let shared = new_shared(false, false);

    // stderr: inherit when there is a console (logs); a window launched without one has no valid
    // stderr handle and the spawn fails, so retry with stderr discarded.
    let spawn_rec = |err: Stdio| {
        let mut rec_cmd = Command::new(recorder);
        // No console window of its own (matters when the GUI has detached from the console).
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut rec_cmd, 0x0800_0000);
        rec_cmd.arg("--out").arg(out);
        if let Some(m) = &dev.mic {
            rec_cmd.arg("--mic").arg(m);
        }
        if let Some(s) = &dev.system {
            rec_cmd.arg("--system").arg(s);
        }
        rec_cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(err).spawn()
    };
    let mut child = match spawn_rec(Stdio::inherit()) {
        Ok(c) => c,
        Err(_) => spawn_rec(Stdio::null()).with_context(|| format!("start {}", recorder.display()))?,
    };
    let mut child_in = child.stdin.take();
    let child_out = child.stdout.take().unwrap();
    let status_thread = {
        let (shared, note) = (shared.clone(), note.clone());
        thread::spawn(move || {
            let mut n = 0u64;
            for line in BufReader::new(child_out).lines().map_while(|l| l.ok()) {
                let v: serde_json::Value = match serde_json::from_str(&line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                match v["type"].as_str() {
                    Some("status") => {
                        n += 1;
                        if n % 15 == 1 {
                            eprintln!(
                                "[rec] {} {} s  mic: recv={} {} KiB  system: recv={} {} KiB",
                                v["state"].as_str().unwrap_or("?"),
                                v["elapsedMs"].as_i64().unwrap_or(0) / 1000,
                                v["mic"]["receivingAudio"],
                                v["mic"]["bytes"].as_i64().unwrap_or(0) / 1024,
                                v["system"]["receivingAudio"],
                                v["system"]["bytes"].as_i64().unwrap_or(0) / 1024,
                            );
                        }
                        if let Some(nt) = &note {
                            // bytes written by the recorder -> samples (16-bit mono) minus samples read
                            let lag = |k: usize, key: &str| -> f64 {
                                let written = v[key]["bytes"].as_i64().unwrap_or(0).max(0) as f64 / 2.0;
                                let read = shared.pos[k].load(Ordering::SeqCst) as f64;
                                ((written - read) / SAMPLE_RATE as f64).max(0.0)
                            };
                            nt.try_send(Ev::Rec(RecStatus {
                                elapsed_ms: v["elapsedMs"].as_i64().unwrap_or(0),
                                mic_ok: v["mic"]["receivingAudio"].as_bool(),
                                sys_ok: v["system"]["receivingAudio"].as_bool(),
                                state: v["state"].as_str().unwrap_or("").to_string(),
                                read_lag_secs: lag(0, "mic").max(lag(1, "system")),
                                queued: shared.queued.load(Ordering::SeqCst),
                                mic_dev: v["mic"]["device"].as_str().unwrap_or("").to_string(),
                                sys_dev: v["system"]["device"].as_str().unwrap_or("").to_string(),
                            }));
                        }
                    }
                    Some(t) => {
                        eprintln!("[rec] {t}: {line}");
                        if t == "started" {
                            if let (Some(nt), Some(arr)) = (&note, v["issues"].as_array()) {
                                let issues: Vec<(String, String, String)> = arr
                                    .iter()
                                    .map(|i| {
                                        let g = |k: &str| i[k].as_str().unwrap_or("").to_string();
                                        (g("stream"), g("code"), g("message"))
                                    })
                                    .collect();
                                if !issues.is_empty() {
                                    nt.send(Ev::RecIssues(issues));
                                }
                            }
                        }
                        if let Some(nt) = &note {
                            let detail = ["message", "error", "detail", "device", "source"]
                                .iter()
                                .filter_map(|k| v[*k].as_str())
                                .collect::<Vec<_>>()
                                .join(" ");
                            nt.send(Ev::RecEvent { kind: t.to_string(), detail });
                        }
                    }
                    None => {}
                }
            }
        })
    };

    let (tx, rx) = sync_channel::<Item>(c.queue.max(1));
    let wall = Instant::now();
    let model_s = model.to_string_lossy().into_owned();
    let vad_s = vad.to_string_lossy().into_owned();
    let w = {
        let (sh, o, th, nt) = (shared.clone(), out.to_path_buf(), c.threads, note.clone());
        thread::spawn(move || {
            let r = worker(model_s, th, o, true, sh, rx, nt.clone());
            if let (Err(e), Some(nt)) = (&r, &nt) {
                nt.send(Ev::AsrStopped(format!("文字起こしが止まりました。録音は続いています（音声は mic.wav / system.wav に残ります）: {e:#}")));
            }
            r
        })
    };
    let mut readers = Vec::new();
    for (spk, name) in [(Speaker::Mic, "mic.wav"), (Speaker::System, "system.wav")] {
        let p = out.join(name);
        let (sh, txc, v, nt) = (shared.clone(), tx.clone(), vad_s.clone(), note.clone());
        readers.push(thread::spawn(move || {
            let r = reader(spk, p, v, sh, txc, true, nt.clone());
            if let (Err(e), Some(nt)) = (&r, &nt) {
                nt.send(Ev::Warn(format!("{}の音声の読み取りに失敗しました: {e:#}", spk.label())));
            }
            r
        }));
    }
    drop(tx);

    // Wait for the stop request or for the recorder to end by itself.
    let mut exited = None;
    while !stop.load(Ordering::SeqCst) {
        if let Some(s) = child.try_wait()? {
            eprintln!("recorder exited by itself: {s}");
            if let Some(nt) = &note {
                nt.send(Ev::Warn(format!("録音プログラムが止まりました（{s}）。ここまでの音声を処理します")));
            }
            exited = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if let Some(nt) = &note {
        nt.send(Ev::Finishing);
    }
    if exited.is_none() {
        if let Some(mut si) = child_in.take() {
            let _ = si.write_all(b"stop
");
            let _ = si.flush();
        }
        let t = Instant::now();
        loop {
            if child.try_wait()?.is_some() {
                break;
            }
            if t.elapsed() > Duration::from_secs(20) {
                eprintln!("recorder did not stop in 20 s; killing it");
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    drop(child_in);
    let _ = status_thread.join();
    eprintln!("recorder stopped; processing the remaining audio");
    shared.finished.store(true, Ordering::SeqCst);

    let mut first_err: Option<anyhow::Error> = None;
    for r in readers {
        match r.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => first_err = first_err.or(Some(e)),
            Err(_) => first_err = first_err.or(Some(anyhow!("reader panicked"))),
        }
    }
    match w.join() {
        Ok(Ok(st)) => print_stats(&st, wall.elapsed().as_secs_f64()),
        Ok(Err(e)) => first_err = first_err.or(Some(e)),
        Err(_) => first_err = first_err.or(Some(anyhow!("worker panicked"))),
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

//! After-meeting speaker diarization of the remote side (system.wav).
//!
//! Nemotron 3 Diarization (speech.cpp on ggml; the GPU through Vulkan, else the CPU) splits
//! system.wav into speaker turns. It finds the number of speakers itself (at most 8), and a
//! person who joins late gets a new number. Each turn is transcribed again with whisper, and the
//! `相手` lines of transcript.jsonl/.md are replaced by `相手1`, `相手2`, ... lines.
//! The live transcript is kept as transcript.live.jsonl/.md.
//!
//! speech.dll is loaded at run time from models/diarize/ (next to the .gguf model), so the
//! app still starts and records without it; only this step is skipped. sherpa-onnx (CPU)
//! was used first: on a 75-min meeting it took ~6 min against 107 s and split one person
//! into several small clusters.

use crate::asr::{drop_reason, Asr};
use crate::wav::{WavTail, SAMPLE_RATE};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

pub const DIR: &str = "models/diarize";
#[cfg(windows)]
const DLL: &str = "speech.dll";
#[cfg(not(windows))]
const DLL: &str = "libspeech.so";
const MODEL: &str = "Nemotron-3-Diarization-99M-Q8_0.gguf";
/// Same speaker and at most this gap -> one turn (one transcript line). 1 s cut
/// sentences at every breath and whisper lost the context ("を加味" -> "おかみ").
const MERGE_GAP: f32 = 2.5;
/// whisper's window; longer turns are split.
const MAX_TURN: f32 = 28.0;
/// Turns shorter than this carry no words worth a line.
const MIN_TURN: f32 = 0.3;
/// Padding around each turn for whisper (s).
const PAD: f32 = 0.2;
/// Clusters with less speech than this (and under 3 % of all) are not a real
/// person in practice (laughs, noise, a fragment); their lines stay plain "相手".
const MINOR_SECS: f32 = 10.0;

// ---------------------------------------------------------------- C API (speech.h, speech.cpp 0.11.0, C API 4.2)

const SPEECH_OK: i32 = 0;
type LoadFn = unsafe extern "C" fn(*const c_char, *const c_void, *mut *mut c_void) -> i32;
type FreeFn = unsafe extern "C" fn(*mut c_void);
type ReqNewFn = unsafe extern "C" fn(*mut c_void, *mut *mut c_void) -> i32;
type SetAudioFn = unsafe extern "C" fn(*mut c_void, *const f32, usize, i32) -> i32;
type Progress = unsafe extern "C" fn(f64, *mut c_void) -> i32;
type SetProgressFn = unsafe extern "C" fn(*mut c_void, Option<Progress>, *mut c_void) -> i32;
type RunFn = unsafe extern "C" fn(*mut c_void) -> i32;
type ResultFn = unsafe extern "C" fn(*const c_void) -> *const c_void;
type CountFn = unsafe extern "C" fn(*const c_void) -> usize;
type SegFn = unsafe extern "C" fn(*const c_void, usize, *mut f64, *mut f64, *mut *const c_char) -> i32;
type SpeakerFn = unsafe extern "C" fn(*const c_void, usize) -> i32;
type ErrFn = unsafe extern "C" fn() -> *const c_char;

/// One diarized span of system.wav (seconds).
#[derive(Clone, Copy, Debug)]
pub struct Seg {
    pub start: f32,
    pub end: f32,
    pub speaker: i32,
}

struct ProgressCtx<'a> {
    cancel: &'a AtomicBool,
    log: &'a dyn Fn(String),
    last: i32,
}

unsafe extern "C" fn on_progress(done: f64, arg: *mut c_void) -> i32 {
    let ctx = unsafe { &mut *(arg as *mut ProgressCtx) };
    let pct = (done.clamp(0.0, 1.0) * 100.0) as i32;
    if pct / 20 > ctx.last / 20 {
        (ctx.log)(format!("話者分け {pct}%"));
    }
    ctx.last = pct;
    // non-zero stops the request
    i32::from(ctx.cancel.load(Ordering::SeqCst))
}

/// The diarize folder (speech.dll + the Nemotron model), or None when not installed.
pub fn find_dir() -> Option<PathBuf> {
    let d = crate::find_up(DIR)?;
    (d.join(DLL).exists() && d.join(MODEL).exists()).then_some(d)
}

/// Runs Nemotron 3 Diarization (speech.cpp; the GPU through Vulkan, else the CPU) on 16 kHz mono audio.
/// It finds the number of speakers itself (at most 8).
pub fn diarize(samples: &[f32], cancel: &AtomicBool, log: &dyn Fn(String)) -> Result<Vec<Seg>> {
    let dir = find_dir().ok_or_else(|| anyhow!("話者分けの部品がありません（{DIR} に {DLL} と {MODEL} を置いてください）"))?;
    let lib = load_lib(&dir.join(DLL))?;
    unsafe {
        let load: libloading::Symbol<LoadFn> = lib.get(b"speech_model_load\0")?;
        let model_free: libloading::Symbol<FreeFn> = lib.get(b"speech_model_free\0")?;
        let req_new: libloading::Symbol<ReqNewFn> = lib.get(b"speech_request_new\0")?;
        let req_free: libloading::Symbol<FreeFn> = lib.get(b"speech_request_free\0")?;
        let set_audio: libloading::Symbol<SetAudioFn> = lib.get(b"speech_request_set_audio\0")?;
        let set_progress: libloading::Symbol<SetProgressFn> = lib.get(b"speech_request_set_progress\0")?;
        let run: libloading::Symbol<RunFn> = lib.get(b"speech_diarize\0")?;
        let result: libloading::Symbol<ResultFn> = lib.get(b"speech_request_result\0")?;
        let count: libloading::Symbol<CountFn> = lib.get(b"speech_result_segment_count\0")?;
        let segment: libloading::Symbol<SegFn> = lib.get(b"speech_result_segment\0")?;
        let speaker: libloading::Symbol<SpeakerFn> = lib.get(b"speech_result_segment_speaker\0")?;
        let last_error: libloading::Symbol<ErrFn> = lib.get(b"speech_last_error\0")?;
        let err = || {
            let p = last_error();
            if p.is_null() { String::new() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() }
        };

        let path = CString::new(dir.join(MODEL).to_string_lossy().as_bytes()).map_err(|e| anyhow!("{e}"))?;
        let mut model: *mut c_void = std::ptr::null_mut();
        if load(path.as_ptr(), std::ptr::null(), &mut model) != SPEECH_OK || model.is_null() {
            bail!("話者分けのモデルを読めません: {}", err());
        }
        let mut req: *mut c_void = std::ptr::null_mut();
        if req_new(model, &mut req) != SPEECH_OK || req.is_null() {
            let e = err();
            model_free(model);
            bail!("話者分けを準備できませんでした: {e}");
        }
        let mut ctx = ProgressCtx { cancel, log, last: 0 };
        let mut st = set_audio(req, samples.as_ptr(), samples.len(), SAMPLE_RATE as i32);
        if st == SPEECH_OK {
            st = set_progress(req, Some(on_progress), &mut ctx as *mut ProgressCtx as *mut c_void);
        }
        if st == SPEECH_OK {
            st = run(req);
        }
        let mut out = Vec::new();
        let res = if st == SPEECH_OK { result(req) } else { std::ptr::null() };
        if !res.is_null() {
            for i in 0..count(res) {
                let (mut a, mut b, mut t) = (0f64, 0f64, std::ptr::null());
                if segment(res, i, &mut a, &mut b, &mut t) == SPEECH_OK {
                    out.push(Seg { start: a as f32, end: b as f32, speaker: speaker(res, i) });
                }
            }
        }
        let e = err();
        req_free(req);
        model_free(model);
        if cancel.load(Ordering::SeqCst) {
            bail!("中止しました");
        }
        if st != SPEECH_OK {
            bail!("話者分けに失敗しました: {e}");
        }
        out.retain(|s| s.speaker >= 0 && s.end > s.start);
        Ok(out)
    }
}

fn load_lib(path: &Path) -> Result<libloading::Library> {
    // LOAD_WITH_ALTERED_SEARCH_PATH: DLLs beside speech.dll are found first.
    #[cfg(windows)]
    {
        const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
        let lib = unsafe { libloading::os::windows::Library::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH) }
            .with_context(|| format!("{} を読み込めません（GPU のドライバーが古い可能性があります）", path.display()))?;
        Ok(lib.into())
    }
    #[cfg(not(windows))]
    {
        Ok(unsafe { libloading::Library::new(path) }.with_context(|| format!("{} を読み込めません", path.display()))?)
    }
}

// ---------------------------------------------------------------- turns

/// One remote turn to transcribe: one speaker, gaps <= MERGE_GAP, at most MAX_TURN long.
#[derive(Clone, Copy, Debug)]
pub struct Turn {
    pub start: f32,
    pub end: f32,
    pub speaker: i32,
}

pub fn turns(segs: &[Seg]) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    for s in segs {
        if let Some(t) = out.last_mut() {
            if t.speaker == s.speaker && s.start - t.end <= MERGE_GAP && s.end - t.start <= MAX_TURN {
                t.end = t.end.max(s.end);
                continue;
            }
        }
        // a single segment longer than the window is cut into pieces
        let mut a = s.start;
        while s.end - a > MAX_TURN {
            out.push(Turn { start: a, end: a + MAX_TURN, speaker: s.speaker });
            a += MAX_TURN;
        }
        out.push(Turn { start: a, end: s.end, speaker: s.speaker });
    }
    out.retain(|t| t.end - t.start >= MIN_TURN);
    out
}

/// Gives fragments of minor clusters to the neighbouring real speaker (previous one
/// when close, else the next one), so a sentence is not cut by a stray 0.5 s label.
pub fn absorb_minor(segs: &mut [Seg]) {
    let mut total: HashMap<i32, f32> = HashMap::new();
    for s in segs.iter() {
        *total.entry(s.speaker).or_default() += s.end - s.start;
    }
    let all: f32 = total.values().sum();
    let minor = |id: i32| total[&id] < MINOR_SECS && total[&id] < all * 0.03;
    for i in 0..segs.len() {
        if !minor(segs[i].speaker) {
            continue;
        }
        let prev = segs[..i].iter().rev().find(|p| !minor(p.speaker)).copied();
        let next = segs[i + 1..].iter().find(|n| !minor(n.speaker)).copied();
        let s = segs[i];
        let pick = match (prev, next) {
            (Some(p), _) if s.start - p.end <= MERGE_GAP => Some(p.speaker),
            (_, Some(n)) if n.start - s.end <= MERGE_GAP => Some(n.speaker),
            _ => None,
        };
        if let Some(sp) = pick {
            segs[i].speaker = sp;
        }
    }
}

/// Speaker id -> label: real speakers get 相手1, 相手2, ... in order of first appearance;
/// minor clusters get plain 相手.
pub fn labels(segs: &[Seg]) -> HashMap<i32, String> {
    let mut total: HashMap<i32, f32> = HashMap::new();
    for s in segs {
        *total.entry(s.speaker).or_default() += s.end - s.start;
    }
    let all: f32 = total.values().sum();
    let minor = |id: &i32| {
        let t = total[id];
        t < MINOR_SECS && t < all * 0.03
    };
    let mut map = HashMap::new();
    let mut n = 0;
    for s in segs {
        if map.contains_key(&s.speaker) {
            continue;
        }
        let label = if minor(&s.speaker) {
            "相手".to_string()
        } else {
            n += 1;
            format!("相手{n}")
        };
        map.insert(s.speaker, label);
    }
    // only one real person: no number needed
    if n == 1 {
        for v in map.values_mut() {
            *v = "相手".to_string();
        }
    }
    map
}

// ---------------------------------------------------------------- the whole step

/// One transcript line (as in transcript.jsonl).
#[derive(Clone, Debug)]
pub struct TLine {
    pub start: f64,
    pub end: f64,
    pub speaker: String,
    pub text: String,
}

fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let mut w = WavTail::open(path)?;
    let mut out = Vec::new();
    while w.read_new(&mut out, 64 << 20)? > 0 {}
    Ok(out)
}

fn read_transcript(path: &Path) -> Result<Vec<TLine>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("読めません: {}", path.display()))?;
    Ok(raw
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            Some(TLine {
                start: v["start"].as_f64()?,
                end: v["end"].as_f64().unwrap_or(0.0),
                speaker: v["speaker"].as_str()?.to_string(),
                text: v["text"].as_str()?.to_string(),
            })
        })
        .collect())
}

fn fmt_hms(sec: f64) -> String {
    let s = sec.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// Diarizes `dir/system.wav`, transcribes each remote turn again and rewrites
/// transcript.jsonl/.md with 相手1/相手2/... (the live ones are kept as transcript.live.*).
/// Returns the new lines.
pub fn relabel(dir: &Path, model: &Path, threads: i32, cancel: &AtomicBool, log: &dyn Fn(String)) -> Result<Vec<TLine>> {
    let t0 = std::time::Instant::now();
    let jsonl = dir.join("transcript.jsonl");
    let live_jsonl = dir.join("transcript.live.jsonl");
    // re-runs start from the live transcript, never from an already relabeled one
    let src = if live_jsonl.exists() { &live_jsonl } else { &jsonl };
    let old = read_transcript(src)?;
    let samples = read_wav(&dir.join("system.wav"))?;
    let secs = samples.len() as f64 / SAMPLE_RATE as f64;
    if secs < 1.0 {
        bail!("相手側の音声がありません");
    }
    log(format!("相手側の話者分けを始めます（{:.0} 分）", secs / 60.0));
    let mut segs = diarize(&samples, cancel, log)?;
    let names = labels(&segs);
    absorb_minor(&mut segs);
    let turns = turns(&segs);
    let people = names.values().filter(|v| v.as_str() != "相手").count().max(1);
    log(format!("相手は {people} 人と判定しました。相手側を {} 回の発言に分けて、文字起こしし直します", turns.len()));

    let mut asr = Asr::load(&model.to_string_lossy(), threads)?;
    let sr = SAMPLE_RATE as f32;
    let mut remote = Vec::new();
    let mut last_pct = 0;
    for (i, t) in turns.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            bail!("中止しました");
        }
        let a = (((t.start - PAD).max(0.0)) * sr) as usize;
        let b = ((((t.end + PAD) * sr) as usize).min(samples.len())).max(a);
        let tr = asr.transcribe(&samples[a..b])?;
        if drop_reason(&tr, (t.end - t.start) as f64).is_none() {
            remote.push(TLine {
                start: (t.start as f64 * 100.0).round() / 100.0,
                end: (t.end as f64 * 100.0).round() / 100.0,
                speaker: names.get(&t.speaker).cloned().unwrap_or_else(|| "相手".into()),
                text: tr.text,
            });
        }
        let pct = (i + 1) * 100 / turns.len().max(1);
        if pct / 20 > last_pct / 20 {
            log(format!("文字起こしし直し {pct}%"));
        }
        last_pct = pct;
    }
    drop(asr);

    // overlapping segments of two clusters can yield the same words twice
    remote.dedup_by(|b, a| a.text == b.text && b.start < a.end);
    let mut lines: Vec<TLine> = old.into_iter().filter(|l| l.speaker == "自分").collect();
    lines.extend(remote);
    lines.sort_by(|a, b| a.start.total_cmp(&b.start));

    // keep the live transcript once (a copy, so transcript.jsonl never goes missing even if
    // the app is killed here), then replace the files with the new ones via tmp files
    if !live_jsonl.exists() {
        std::fs::copy(&jsonl, &live_jsonl).context("transcript.live.jsonl を作れません")?;
        let md = dir.join("transcript.md");
        if md.exists() {
            std::fs::copy(&md, dir.join("transcript.live.md")).ok();
        }
    }
    let tmp_j = dir.join("transcript.jsonl.tmp");
    let tmp_m = dir.join("transcript.md.tmp");
    {
        let mut j = std::fs::File::create(&tmp_j)?;
        let mut m = std::fs::File::create(&tmp_m)?;
        for l in &lines {
            writeln!(j, "{}", json!({"start": l.start, "end": l.end, "speaker": l.speaker, "text": l.text}))?;
            writeln!(m, "[{}] {}: {}", fmt_hms(l.start), l.speaker, l.text)?;
        }
    }
    std::fs::rename(&tmp_j, &jsonl)?;
    std::fs::rename(&tmp_m, dir.join("transcript.md"))?;
    log(format!("相手の話者分けが終わりました（{:.0} 秒）", t0.elapsed().as_secs_f64()));
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(start: f32, end: f32, speaker: i32) -> Seg {
        Seg { start, end, speaker }
    }

    #[test]
    fn merges_same_speaker_and_splits_long() {
        let t = turns(&[s(0.0, 2.0, 0), s(2.5, 4.0, 0), s(4.2, 5.0, 1), s(8.0, 9.0, 1), s(12.0, 72.0, 0), s(75.0, 75.1, 1)]);
        let v: Vec<_> = t.iter().map(|t| (t.start, t.end, t.speaker)).collect();
        assert_eq!(v, vec![(0.0, 4.0, 0), (4.2, 5.0, 1), (8.0, 9.0, 1), (12.0, 40.0, 0), (40.0, 68.0, 0), (68.0, 72.0, 0)]);
    }

    #[test]
    fn labels_by_first_appearance_and_minor_clusters() {
        let segs = [s(0.0, 100.0, 5), s(100.0, 101.0, 9), s(101.0, 200.0, 2), s(200.0, 300.0, 5)];
        let m = labels(&segs);
        assert_eq!(m[&5], "相手1");
        assert_eq!(m[&2], "相手2");
        assert_eq!(m[&9], "相手");
    }

    #[test]
    fn minor_fragment_joins_neighbour() {
        let mut segs = vec![s(0.0, 100.0, 1), s(100.2, 100.8, 7), s(101.0, 200.0, 2), s(300.0, 300.5, 7), s(400.0, 500.0, 2)];
        absorb_minor(&mut segs);
        let v: Vec<_> = segs.iter().map(|s| s.speaker).collect();
        assert_eq!(v, vec![1, 1, 2, 7, 2]); // the isolated one stays (shown as plain 相手)
    }

    #[test]
    fn one_person_has_no_number() {
        let m = labels(&[s(0.0, 100.0, 0), s(100.0, 101.0, 1)]);
        assert_eq!(m[&0], "相手");
    }
}

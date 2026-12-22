//! whisper.cpp wrapper and the minimal hallucination filter.

use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{LazyLock, Mutex, Once};
use std::time::{Instant, UNIX_EPOCH};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState};

// Value of cudaDeviceScheduleBlockingSync.
#[cfg(feature = "cuda")]
const CUDA_SCHEDULE_BLOCKING_SYNC: u32 = 4;

pub(crate) fn load_ggml_backends() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        // By default the CUDA runtime spins a CPU core while it waits for the GPU
        // (cudaStreamSynchronize). Blocking sync sleeps instead; it must be set
        // before the CUDA context is created. Best effort: errors are ignored.
        #[cfg(feature = "cuda")]
        set_cuda_blocking_sync();
        whisper_rs_sys::ggml_backend_load_all();
        eprintln!(
            "[asr] ggml backends: {} registries, {} devices",
            whisper_rs_sys::ggml_backend_reg_count(),
            whisper_rs_sys::ggml_backend_dev_count()
        );
    });
}

pub(crate) fn gpu_device_available() -> bool {
    load_ggml_backends();
    unsafe {
        for i in 0..whisper_rs_sys::ggml_backend_dev_count() {
            let dev = whisper_rs_sys::ggml_backend_dev_get(i);
            if dev.is_null() {
                continue;
            }
            let kind = whisper_rs_sys::ggml_backend_dev_type(dev);
            if kind == whisper_rs_sys::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU
                || kind == whisper_rs_sys::ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU
            {
                return true;
            }
        }
    }
    false
}

static WARMED_MODELS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn warmup_key(model: &str) -> String {
    let path = Path::new(model);
    let shown = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut key = shown.to_string_lossy().replace('/', "\\");
    if let Ok(meta) = std::fs::metadata(path) {
        let stamp = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        key.push_str(&format!("|{}|{stamp}", meta.len()));
    }
    key
}

fn warmup_forced() -> bool {
    matches!(std::env::var("MN_WARMUP").as_deref(), Ok("1") | Ok("yes") | Ok("true"))
}

fn warmup_disabled() -> bool {
    matches!(std::env::var("MN_WARMUP").as_deref(), Ok("0") | Ok("no") | Ok("false"))
}

pub(crate) fn warmup_worth_trying() -> bool {
    !warmup_disabled() && (gpu_device_available() || warmup_forced())
}

fn warmup_samples() -> Vec<f32> {
    const RATE: usize = 16_000;
    let n = RATE * 2;
    (0..n)
        .map(|i| {
            let t = i as f32 / RATE as f32;
            let edge = ((i.min(n - i)) as f32 / 1600.0).min(1.0);
            let tone = (2.0 * std::f32::consts::PI * 190.0 * t).sin() * 0.22
                + (2.0 * std::f32::consts::PI * 330.0 * t).sin() * 0.12
                + (2.0 * std::f32::consts::PI * 71.0 * t).sin() * 0.05;
            tone * edge
        })
        .collect()
}

#[cfg(feature = "cuda")]
fn set_cuda_blocking_sync() {
    // cudart is a runtime dependency of ggml-cuda.dll in the optional CUDA pack,
    // so load it dynamically instead of linking it into the main executable.
    for dll in ["cudart64_13.dll", "cudart64_12.dll"] {
        unsafe {
            let Ok(lib) = libloading::Library::new(dll) else {
                continue;
            };
            if let Ok(set_flags) = lib.get::<unsafe extern "C" fn(u32) -> i32>(b"cudaSetDeviceFlags\0") {
                let _ = set_flags(CUDA_SCHEDULE_BLOCKING_SYNC);
            }
            std::mem::forget(lib);
        }
    }
}

/// Beam width for decoding (quality first; see transcribe()).
pub const BEAM_SIZE: i32 = 5;

pub struct Asr {
    // The context must outlive the state.
    _ctx: WhisperContext,
    state: WhisperState,
    threads: i32,
}

pub struct Transcript {
    pub text: String,
    /// Highest no-speech probability among the decoded segments.
    pub no_speech: f32,
}

fn warm_state_once(ctx: &WhisperContext, threads: i32) {
    eprintln!("[asr] warmup: one synthetic 2 s input");
    let t = Instant::now();
    let result = (|| -> Result<()> {
        let mut warm_state = ctx.create_state().map_err(|e| anyhow!("create_state for warmup: {e:?}"))?;
        transcribe_with_state(&mut warm_state, threads, &warmup_samples())?;
        Ok(())
    })();
    match result {
        Ok(()) => eprintln!("[asr] warmup finished in {:.1} s", t.elapsed().as_secs_f64()),
        Err(e) => eprintln!("[asr] warmup failed (the first utterance will be tried as before): {e:#}"),
    }
}

pub(crate) fn warmup_model_once(model: &str, threads: i32) -> Result<()> {
    let key = warmup_key(model);
    if WARMED_MODELS.lock().unwrap().contains(&key) {
        return Ok(());
    }
    let mut warmed = WARMED_MODELS.lock().unwrap();
    if !warmed.contains(&key) {
        drop(Asr::load_raw(model, threads, true)?);
        warmed.insert(key);
    }
    Ok(())
}

impl Asr {
    pub fn load(model: &str, threads: i32) -> Result<Self> {
        let key = warmup_key(model);
        if WARMED_MODELS.lock().unwrap().contains(&key) {
            return Self::load_raw(model, threads, false);
        }

        let mut warmed = WARMED_MODELS.lock().unwrap();
        if warmed.contains(&key) {
            drop(warmed);
            return Self::load_raw(model, threads, false);
        }
        let asr = Self::load_raw(model, threads, true)?;
        warmed.insert(key);
        Ok(asr)
    }

    fn load_raw(model: &str, threads: i32, warm: bool) -> Result<Self> {
        load_ggml_backends();
        let mut p = WhisperContextParameters::default();
        p.use_gpu(true);
        let ctx = WhisperContext::new_with_params(model, p).map_err(|e| anyhow!("model load: {e:?}"))?;
        if warm && warmup_worth_trying() {
            warm_state_once(&ctx, threads);
        }
        let state = ctx.create_state().map_err(|e| anyhow!("create_state: {e:?}"))?;
        Ok(Self { _ctx: ctx, state, threads })
    }

    pub fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript> {
        transcribe_with_state(&mut self.state, self.threads, samples)
    }
}

fn transcribe_with_state(state: &mut WhisperState, threads: i32, samples: &[f32]) -> Result<Transcript> {
    // whisper.cpp ignores input shorter than 1 s; pad with silence.
    let mut padded;
    let audio: &[f32] = if samples.len() < 17_600 {
        padded = samples.to_vec();
        padded.resize(17_600, 0.0);
        &padded
    } else {
        samples
    };
    // Quality over speed: beam search (whisper.cpp's CLI default is 5). MN_BEAM=1 = greedy (old, fastest).
    let beam = std::env::var("MN_BEAM").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(BEAM_SIZE);
    let strategy = if beam <= 1 {
        SamplingStrategy::Greedy { best_of: 1 }
    } else {
        SamplingStrategy::BeamSearch { beam_size: beam, patience: -1.0 }
    };
    let mut params = FullParams::new(strategy);
    params.set_language(Some("ja"));
    params.set_translate(false);
    params.set_no_context(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_suppress_blank(true);
    params.set_n_threads(threads);
    params.set_no_speech_thold(0.6);
    state.full(params, audio).map_err(|e| anyhow!("whisper full: {e:?}"))?;
    let mut text = String::new();
    let mut no_speech = 0f32;
    for seg in state.as_iter() {
        let t = seg.to_str_lossy().map_err(|e| anyhow!("segment text: {e:?}"))?;
        text.push_str(t.trim());
        no_speech = no_speech.max(seg.no_speech_probability());
    }
    Ok(Transcript { text: strip_speaker_tag(text.trim()).to_string(), no_speech })
}

/// whisper sometimes starts a short utterance with a subtitle-style speaker tag
/// ("話し手2: なるほど", "ナレーター:そうです"); drop such a tag.
pub fn strip_speaker_tag(t: &str) -> &str {
    for tag in ["話し手", "話者", "ナレーター"] {
        if let Some(rest) = t.strip_prefix(tag) {
            let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == ' ');
            if let Some(r) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('：')) {
                return r.trim_start();
            }
        }
    }
    t
}

// ---------------------------------------------------------------- filter

/// Phrases whisper emits on silence/noise. Dropped when the whole utterance is
/// one of them AND the no-speech probability is raised (they are also things
/// people really say).
const SOFT: &[&str] = &[
    "ありがとうございました",
    "ありがとうございます",
    "ご視聴ありがとうございました",
    "ご視聴ありがとうございます",
    "ご清聴ありがとうございました",
    "最後までご視聴いただきありがとうございました",
    "最後までご視聴いただきありがとうございます",
    "それではまた次回お会いしましょう",
    "また次の動画でお会いしましょう",
    "おやすみなさい",
    "お疲れ様でした",
    "はいはいはい",
    "うーん",
    "ん",
    "はい",
    "thankyouforwatching",
    "thanksforwatching",
];

/// Dropped regardless of probability (nobody says these in a meeting).
const HARD: &[&str] = &[
    "チャンネル登録お願いします",
    "チャンネル登録よろしくお願いします",
    "チャンネル登録をお願いします",
    "高評価チャンネル登録お願いします",
    "字幕作成者",
    "字幕byamaraorg",
    "字幕視聴ありがとうございました",
    "ご視聴いただきありがとうございました",
    "次の動画でお会いしましょう",
    "mbc",
];

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace() && !"。、,.!?！？…・「」『』()（）-ー~〜".contains(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// True if a short unit repeats back-to-back many times (decoder loop).
fn is_repetition_loop(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 24 {
        return false;
    }
    for unit in 1..=12usize {
        let mut best = 1usize;
        let mut run = 1usize;
        for i in unit..chars.len() {
            if chars[i] == chars[i - unit] {
                run += 1;
                best = best.max(run);
            } else {
                run = 1;
            }
        }
        // `run` counts matching characters, i.e. (repeats-1)*unit + 1.
        if best >= unit * 7 && best >= 20 {
            return true;
        }
    }
    false
}

/// Returns the reason the utterance should be dropped, or None to keep it.
pub fn drop_reason(t: &Transcript, speech_secs: f64) -> Option<&'static str> {
    let n = normalize(&t.text);
    if n.is_empty() {
        return Some("empty");
    }
    if t.no_speech > 0.8 {
        return Some("no-speech>0.8");
    }
    if HARD.iter().any(|p| normalize(p) == n) {
        return Some("hallucination-phrase");
    }
    if t.no_speech > 0.4 && SOFT.iter().any(|p| normalize(p) == n) {
        return Some("hallucination-phrase+no-speech>0.4");
    }
    // A sub-1.2 s blip that decodes to a stock thank-you phrase is the classic
    // whisper-on-noise hallucination, whatever the no-speech probability says.
    if speech_secs < 1.2
        && SOFT.iter().any(|p| {
            let p = normalize(p);
            n.contains(&p) && n.chars().count() <= p.chars().count() + 4
        })
    {
        return Some("short-stock-phrase");
    }
    if is_repetition_loop(&n) {
        return Some("repetition-loop");
    }
    None
}

#[cfg(test)]
mod tag_tests {
    use super::strip_speaker_tag;

    #[test]
    fn strips_subtitle_speaker_tags_only() {
        assert_eq!(strip_speaker_tag("話し手2: なるほど"), "なるほど");
        assert_eq!(strip_speaker_tag("ナレーター:そうです"), "そうです");
        assert_eq!(strip_speaker_tag("話者：はい"), "はい");
        assert_eq!(strip_speaker_tag("話し手が少ないですね"), "話し手が少ないですね");
        assert_eq!(strip_speaker_tag("そうです"), "そうです");
    }
}

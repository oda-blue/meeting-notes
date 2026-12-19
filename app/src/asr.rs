//! whisper.cpp wrapper and the minimal hallucination filter.

use anyhow::{anyhow, Result};
use std::sync::Once;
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

impl Asr {
    pub fn load(model: &str, threads: i32) -> Result<Self> {
        load_ggml_backends();
        let mut p = WhisperContextParameters::default();
        p.use_gpu(true);
        let ctx = WhisperContext::new_with_params(model, p).map_err(|e| anyhow!("model load: {e:?}"))?;
        let state = ctx.create_state().map_err(|e| anyhow!("create_state: {e:?}"))?;
        Ok(Self { _ctx: ctx, state, threads })
    }

    pub fn transcribe(&mut self, samples: &[f32]) -> Result<Transcript> {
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
        params.set_n_threads(self.threads);
        params.set_no_speech_thold(0.6);
        self.state.full(params, audio).map_err(|e| anyhow!("whisper full: {e:?}"))?;
        let mut text = String::new();
        let mut no_speech = 0f32;
        for seg in self.state.as_iter() {
            let t = seg.to_str_lossy().map_err(|e| anyhow!("segment text: {e:?}"))?;
            text.push_str(t.trim());
            no_speech = no_speech.max(seg.no_speech_probability());
        }
        Ok(Transcript { text: strip_speaker_tag(text.trim()).to_string(), no_speech })
    }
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

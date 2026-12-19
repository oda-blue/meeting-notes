//! Streaming utterance cutter on top of whisper.cpp's built-in Silero VAD.
//!
//! The cutter keeps one bounded buffer per audio stream (at most ~35 s) plus the
//! per-frame speech probabilities of that buffer. Whenever about a second of new
//! audio has arrived, only the *new* frames are run through the VAD, preceded by
//! a short lead-in (LEAD_FRAMES) so the LSTM state has warmed up. The
//! probabilities are cached, so the cost per second no longer grows with the
//! length of the utterance. Blocks of digital silence skip the VAD entirely.
//! A finished utterance is handed out and removed from the buffer.
//!
//! Cut rules (same as the old app): speech threshold 0.2, cut after 3 s of
//! silence, or at 30 s of continuous speech (at the quietest spot near the end).

use anyhow::{anyhow, Result};
use whisper_rs::{WhisperVadContext, WhisperVadContextParams};

pub const FRAME: usize = 512; // Silero frame = 32 ms at 16 kHz
const SR: usize = 16_000;
/// Frames re-run before the new ones to warm up the (reset) LSTM state: ~0.77 s.
const LEAD_FRAMES: usize = 24;
/// Peak amplitude at or below which a block counts as digital silence (2 LSB of 16-bit).
const SILENT_PEAK: f32 = 2.0 / 32768.0;

#[derive(Clone, Debug)]
pub struct VadConfig {
    pub threshold: f32,
    pub max_silence_frames: usize,
    pub max_utterance_samples: usize,
    pub pad_samples: usize,
    pub min_speech_frames: usize,
}

impl Default for VadConfig {
    fn default() -> Self {
        Self {
            threshold: 0.2,
            max_silence_frames: 3 * SR / FRAME, // 3 s
            max_utterance_samples: 30 * SR,
            pad_samples: SR * 3 / 10, // 0.3 s each side
            min_speech_frames: 7,     // ~0.22 s
        }
    }
}

/// One cut-out utterance. `samples` includes padding; `speech_start`/`speech_end`
/// are absolute sample indices of the speech itself (for reported timestamps).
pub struct Utterance {
    pub samples: Vec<f32>,
    pub speech_start: u64,
    pub speech_end: u64,
}

pub struct Cutter {
    vad: WhisperVadContext,
    cfg: VadConfig,
    buf: Vec<f32>,
    /// Absolute sample index of `buf[0]`.
    origin: u64,
    probed_len: usize,
    /// Frame k covers `buf[grid + k*FRAME ..][..FRAME]`; `grid < FRAME`.
    grid: usize,
    /// Speech probability per frame, from frame 0. Bounded by the buffer length.
    probs: Vec<f32>,
}

impl Cutter {
    pub fn new(vad_model: &str, cfg: VadConfig) -> Result<Self> {
        crate::asr::load_ggml_backends();
        let mut p = WhisperVadContextParams::new();
        p.set_use_gpu(false);
        p.set_n_threads(1);
        let vad = WhisperVadContext::new(vad_model, p).map_err(|e| anyhow!("VAD load: {e:?}"))?;
        Ok(Self { vad, cfg, buf: Vec::new(), origin: 0, probed_len: 0, grid: 0, probs: Vec::new() })
    }

    /// Absolute sample index of the start of the pending buffer: no later
    /// utterance can start before it.
    pub fn origin(&self) -> u64 {
        self.origin
    }

    /// Feed new audio; returns zero or more finished utterances.
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<Utterance>) -> Result<()> {
        self.buf.extend_from_slice(samples);
        if self.buf.len() - self.probed_len >= SR {
            self.process(false, out)?;
        }
        Ok(())
    }

    /// End of input: emit whatever speech is pending.
    pub fn flush(&mut self, out: &mut Vec<Utterance>) -> Result<()> {
        self.process(true, out)?;
        self.buf.clear();
        self.buf.shrink_to(0);
        self.probs.clear();
        Ok(())
    }

    fn drop_front(&mut self, n: usize) {
        let n = n.min(self.buf.len());
        self.buf.drain(..n);
        self.origin += n as u64;
        self.probed_len = self.buf.len();
        // Keep the frame grid: drop the frames that now start before the buffer.
        let d = if n > self.grid { (n - self.grid).div_ceil(FRAME) } else { 0 };
        self.probs.drain(..d.min(self.probs.len()));
        self.grid = self.grid + d * FRAME - n;
    }

    /// Sample index (in `buf`) where frame `k` starts.
    fn fs(&self, k: usize) -> usize {
        self.grid + k * FRAME
    }

    /// Compute the probabilities of the frames not seen yet.
    fn update_probs(&mut self, flush: bool) -> Result<()> {
        let avail = self.buf.len().saturating_sub(self.grid);
        let mut target = avail / FRAME;
        if flush && avail % FRAME != 0 {
            target += 1; // last partial frame (zero-padded by the VAD)
        }
        let have = self.probs.len();
        if target <= have {
            return Ok(());
        }
        let start = have.saturating_sub(LEAD_FRAMES);
        let lo = self.fs(start);
        let hi = self.fs(target).min(self.buf.len());
        let new_lo = self.fs(have);
        if self.buf[new_lo..hi].iter().all(|v| v.abs() <= SILENT_PEAK) {
            self.probs.resize(target, 0.0);
            return Ok(());
        }
        self.vad
            .detect_speech(&self.buf[lo..hi])
            .map_err(|e| anyhow!("VAD detect: {e:?}"))?;
        let p = self.vad.probabilities();
        let skip = have - start;
        let add = target - have;
        if p.len() < skip + add {
            return Err(anyhow!("VAD returned {} frames, expected {}", p.len(), skip + add));
        }
        self.probs.extend_from_slice(&p[skip..skip + add]);
        Ok(())
    }

    fn process(&mut self, flush: bool, out: &mut Vec<Utterance>) -> Result<()> {
        loop {
            if self.buf.len() < FRAME {
                self.probed_len = self.buf.len();
                return Ok(());
            }
            self.update_probs(flush)?;
            self.probed_len = self.buf.len();
            let thr = self.cfg.threshold;
            let nf = self.probs.len();

            let Some(first) = (0..nf).find(|&k| self.probs[k] >= thr) else {
                // Only silence: keep a short pre-roll so a word that starts
                // right after is not clipped.
                let keep = self.cfg.pad_samples + FRAME;
                if self.buf.len() > keep {
                    let d = self.buf.len() - keep;
                    self.drop_front(d);
                }
                return Ok(());
            };

            // Walk forward to find where this utterance ends.
            let mut last_speech = first;
            let mut ended_by_silence = false;
            let mut i = first;
            while i < nf {
                if self.probs[i] >= thr {
                    last_speech = i;
                } else if i - last_speech >= self.cfg.max_silence_frames {
                    ended_by_silence = true;
                    break;
                }
                i += 1;
            }

            let utt_start = self.fs(first).saturating_sub(self.cfg.pad_samples);
            let too_long = (nf - first) * FRAME >= self.cfg.max_utterance_samples && !ended_by_silence;

            let (cut_end, speech_end_frame) = if ended_by_silence || flush {
                let end = (self.fs(last_speech + 1) + self.cfg.pad_samples).min(self.buf.len());
                (end, last_speech + 1)
            } else if too_long {
                // Cut at 30 s from speech start, preferring the longest quiet
                // run in the last 10 s of that window.
                let limit_frame = first + self.cfg.max_utterance_samples / FRAME;
                let lo = limit_frame.saturating_sub(10 * SR / FRAME).max(first + 1);
                let hi = limit_frame.min(nf);
                let (mut best_len, mut best_mid) = (0usize, hi);
                let mut run = 0usize;
                for f in lo..hi {
                    if self.probs[f] < thr {
                        run += 1;
                        if run > best_len {
                            best_len = run;
                            best_mid = f - run / 2;
                        }
                    } else {
                        run = 0;
                    }
                }
                let mid = if best_len >= 6 { best_mid } else { hi };
                (self.fs(mid).min(self.buf.len()), mid)
            } else {
                return Ok(()); // utterance still open; wait for more audio
            };

            let speech_frames = (first..speech_end_frame.min(nf)).filter(|&k| self.probs[k] >= thr).count();
            if speech_frames >= self.cfg.min_speech_frames {
                let s0 = utt_start.min(cut_end);
                out.push(Utterance {
                    samples: self.buf[s0..cut_end].to_vec(),
                    speech_start: self.origin + self.fs(first) as u64,
                    speech_end: self.origin + self.fs(speech_end_frame).min(self.buf.len()) as u64,
                });
            }
            let consumed = cut_end.max(1);
            self.drop_front(consumed);
            // Loop again: more utterances may already be pending.
            if self.buf.len() < FRAME || (!flush && self.buf.len() < SR) {
                return Ok(());
            }
        }
    }
}

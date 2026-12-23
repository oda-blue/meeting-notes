//! One writer thread per captured stream: holds the WAV file on the session's
//! wall clock, a port of the Windows recorder's AudioStreamRecorder writer
//! side. Audio that does not arrive (silent endpoint, dead endpoint) becomes
//! written silence, so the file's length tracks the meeting's elapsed time.

use crate::wav::WavWriter;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Gap at or under this is scheduling jitter and is left alone.
pub const GAP_THRESHOLD_MS: u64 = 250;
/// The writer's idle tick: how often a silent stream is padded forward.
pub const WRITER_IDLE_TICK_MS: u64 = 100;
/// Samples at or under this amplitude count as digital silence.
const SILENCE_FLOOR: i16 = 1;

pub const SAMPLE_RATE: u32 = 16000;

/// One chunk of captured PCM (s16le mono 16 kHz) plus when its capture ended,
/// in milliseconds on the session clock.
pub struct Chunk {
    pub bytes: Vec<u8>,
    pub captured_at_ms: u64,
}

/// Live counters the status emitter reads. All atomics so the writer thread
/// never locks against the reporter.
pub struct StreamStats {
    pub bytes: AtomicU64,
    pub padded_frames: AtomicU64,
    pub receiving_audio: AtomicBool,
    pub active: AtomicBool,
    pub reconnects: AtomicU64,
    pub reconnecting: AtomicBool,
    pub device: std::sync::Mutex<String>,
    pub error: std::sync::Mutex<Option<String>>,
}

impl StreamStats {
    pub fn new() -> Self {
        Self {
            bytes: AtomicU64::new(0),
            padded_frames: AtomicU64::new(0),
            receiving_audio: AtomicBool::new(false),
            active: AtomicBool::new(false),
            reconnects: AtomicU64::new(0),
            reconnecting: AtomicBool::new(false),
            device: std::sync::Mutex::new(String::new()),
            error: std::sync::Mutex::new(None),
        }
    }

    pub fn padded_ms(&self) -> u64 {
        self.padded_frames.load(Ordering::SeqCst) * 1000 / SAMPLE_RATE as u64
    }

    pub fn duration_ms(&self) -> u64 {
        // 16-bit mono: one frame is 2 bytes
        self.bytes.load(Ordering::SeqCst) / 2 * 1000 / SAMPLE_RATE as u64
    }
}

fn has_audio_content(bytes: &[u8]) -> bool {
    bytes
        .chunks_exact(2)
        .any(|b| i16::from_le_bytes([b[0], b[1]]).abs() > SILENCE_FLOOR)
}

/// Frames of 16 kHz audio covering `ms` milliseconds.
pub fn frames_for_ms(ms: u64) -> u64 {
    ms * SAMPLE_RATE as u64 / 1000
}

/// Runs the writer loop until `rx` closes or `stop` is set; pads the file to
/// the session clock at the end and finalizes the header. Returns the join
/// error text, if any.
pub fn writer_loop(
    rx: Receiver<Chunk>,
    path: &Path,
    session_t0: Instant,
    stats: Arc<StreamStats>,
    stop: Arc<AtomicBool>,
    log: &dyn Fn(&str),
) {
    let elapsed_ms = move || session_t0.elapsed().as_millis() as u64;
    let mut writer = match WavWriter::new(path, SAMPLE_RATE, 1) {
        Ok(w) => w,
        Err(e) => {
            *stats.error.lock().unwrap() = Some(format!("wav-open-failed: {e}"));
            stats.active.store(false, Ordering::SeqCst);
            log(&format!("cannot open {}: {e}", path.display()));
            return;
        }
    };
    stats.active.store(true, Ordering::SeqCst);

    loop {
        match rx.recv_timeout(Duration::from_millis(WRITER_IDLE_TICK_MS)) {
            Ok(chunk) => {
                fill_gap_before(&chunk, &mut writer, &stats, elapsed_ms());
                // A burst of backlogged audio (a monitor source that was
                // suspended and delivers its catch-up all at once) timestamps
                // too late for where the file already is. The overlapping head
                // of the chunk is dropped: the file never runs ahead of the
                // session clock.
                let overlap_frames = (writer.frame_count() as i64 - frames_for_ms(chunk_start_ms(&chunk)) as i64).max(0) as u64;
                let bytes = if overlap_frames > 0 {
                    let drop_bytes = (overlap_frames * 2).min(chunk.bytes.len() as u64) as usize;
                    if drop_bytes >= chunk.bytes.len() {
                        continue;
                    }
                    &chunk.bytes[drop_bytes..]
                } else {
                    &chunk.bytes[..]
                };
                if !stats.receiving_audio.load(Ordering::SeqCst) && has_audio_content(bytes) {
                    stats.receiving_audio.store(true, Ordering::SeqCst);
                    log("audio content detected");
                }
                if let Err(e) = writer.write_bytes(bytes) {
                    *stats.error.lock().unwrap() = Some(format!("write-failed: {e}"));
                    log(&format!("write failed: {e}"));
                    break;
                }
                stats.bytes.store(writer.data_bytes(), Ordering::SeqCst);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                pad_to_session_clock(&mut writer, &stats, elapsed_ms());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Ordering::SeqCst) && rx.try_recv().is_err() {
            break;
        }
    }

    // The file ends where the session ends: pad the remainder and finalize.
    pad_to(elapsed_ms(), &mut writer, &stats, 0);
    writer.finish();
    stats.bytes.store(writer.data_bytes(), Ordering::SeqCst);
    stats.active.store(false, Ordering::SeqCst);
}

fn chunk_start_ms(chunk: &Chunk) -> u64 {
    let chunk_frames = chunk.bytes.len() as u64 / 2;
    let chunk_ms = chunk_frames * 1000 / SAMPLE_RATE as u64;
    chunk.captured_at_ms.saturating_sub(chunk_ms)
}

fn fill_gap_before(chunk: &Chunk, writer: &mut WavWriter, stats: &StreamStats, _now_ms: u64) {
    pad_to(chunk_start_ms(chunk), writer, stats, GAP_THRESHOLD_MS);
}

fn pad_to_session_clock(writer: &mut WavWriter, stats: &StreamStats, now_ms: u64) {
    pad_to(now_ms.saturating_sub(GAP_THRESHOLD_MS), writer, stats, GAP_THRESHOLD_MS);
}

/// Write silence until the file covers `target_ms` of the session clock.
pub fn pad_to(target_ms: u64, writer: &mut WavWriter, stats: &StreamStats, threshold_ms: u64) {
    if target_ms == 0 {
        return;
    }
    let expected_frames = frames_for_ms(target_ms);
    let deficit = expected_frames.saturating_sub(writer.frame_count());
    if deficit <= frames_for_ms(threshold_ms) {
        return;
    }
    if writer.write_silence(deficit).is_ok() {
        stats.padded_frames.fetch_add(deficit, Ordering::SeqCst);
        stats.bytes.store(writer.data_bytes(), Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_for_ms_is_16_per_ms() {
        assert_eq!(frames_for_ms(1000), 16000);
        assert_eq!(frames_for_ms(250), 4000);
        assert_eq!(frames_for_ms(0), 0);
    }

    #[test]
    fn silence_floor_treats_zero_and_one_as_silence() {
        assert!(!has_audio_content(&[0, 0, 0, 0]));
        assert!(!has_audio_content(&[1, 0, 255, 255])); // +1 and -1
        assert!(has_audio_content(&[2, 0, 0, 0]));
        assert!(has_audio_content(&[0, 0, 100, 0]));
    }

    #[test]
    fn pad_to_writes_exactly_the_deficit() {
        let dir = std::env::temp_dir().join(format!("mn-padtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let mut w = WavWriter::new(&path, SAMPLE_RATE, 1).unwrap();
        let stats = StreamStats::new();
        // file is empty; asking for 1 s of clock with the ordinary threshold
        pad_to(1000, &mut w, &stats, GAP_THRESHOLD_MS);
        assert_eq!(w.frame_count(), 16000);
        assert_eq!(stats.padded_frames.load(Ordering::SeqCst), 16000);
        // asking again does not double-write
        pad_to(1000, &mut w, &stats, GAP_THRESHOLD_MS);
        assert_eq!(w.frame_count(), 16000);
        // a target under the threshold away is not padded
        pad_to(1000 + GAP_THRESHOLD_MS, &mut w, &stats, GAP_THRESHOLD_MS);
        assert_eq!(w.frame_count(), 16000);
        w.finish();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn writer_fills_gaps_between_chunks() {
        let dir = std::env::temp_dir().join(format!("mn-writertest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let stats = Arc::new(StreamStats::new());
        let stop = Arc::new(AtomicBool::new(false));
        let t0 = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel::<Chunk>();

        // one 100 ms chunk stamped at 2 s on the clock: 1.9 s of silence must
        // be written before it (gap beyond the threshold)
        tx.send(Chunk {
            bytes: vec![7u8; 3200],
            captured_at_ms: 2000,
        })
        .unwrap();
        drop(tx);
        writer_loop(rx, &path, t0, stats.clone(), stop, &|_| {});
        let frames = stats.bytes.load(Ordering::SeqCst) / 2;
        // 1900 ms silence + 100 ms audio = the full 2 s, plus the final pad
        // to the real elapsed time (small, the test runs fast)
        assert!(frames >= 32000, "frames: {frames}");
        assert!(stats.padded_frames.load(Ordering::SeqCst) >= frames_for_ms(1900) - 100);
        std::fs::remove_dir_all(&dir).ok();
    }
}

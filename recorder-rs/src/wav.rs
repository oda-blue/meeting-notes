//! Incremental 16-bit PCM WAV writer, a port of the Windows recorder's
//! StreamingWavWriter. The 44-byte header is written up front with zero sizes
//! and patched in place every 5 seconds of audio, so a process killed
//! mid-meeting still leaves a playable file.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const HEADER_BYTES: u64 = 44;
const BYTES_PER_SAMPLE: u64 = 2;
const HEADER_PATCH_INTERVAL: Duration = Duration::from_secs(5);

pub struct WavWriter {
    file: File,
    data_bytes: u64,
    sample_rate: u32,
    channels: u16,
    last_patch: Instant,
    last_patched_data_bytes: u64,
    finalized: bool,
}

impl WavWriter {
    pub fn new(path: &Path, sample_rate: u32, channels: u16) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = File::create(path)?;
        write_header(&mut file, sample_rate, channels)?;
        Ok(Self {
            file,
            data_bytes: 0,
            sample_rate,
            channels,
            last_patch: Instant::now(),
            last_patched_data_bytes: 0,
            finalized: false,
        })
    }

    /// Frames on disk (a frame is one sample across all channels).
    pub fn frame_count(&self) -> u64 {
        self.data_bytes / (BYTES_PER_SAMPLE * self.channels as u64)
    }

    pub fn duration_ms(&self) -> u64 {
        self.frame_count() * 1000 / self.sample_rate as u64
    }

    pub fn data_bytes(&self) -> u64 {
        self.data_bytes
    }

    /// Append 16-bit PCM bytes (little-endian, already in the file's format).
    pub fn write_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.finalized {
            return Err(std::io::Error::new(std::io::ErrorKind::Other, "wav writer already finished"));
        }
        self.file.write_all(bytes)?;
        self.data_bytes += bytes.len() as u64;
        self.patch_header_if_due()?;
        Ok(())
    }

    /// Append frames of digital silence to hold the file on the session clock.
    pub fn write_silence(&mut self, frames: u64) -> std::io::Result<()> {
        if frames == 0 {
            return Ok(());
        }
        if self.finalized {
            return Err(std::io::Error::new(std::io::ErrorKind::Other, "wav writer already finished"));
        }
        let zeros = [0u8; 8192];
        let mut remaining = frames * BYTES_PER_SAMPLE * self.channels as u64;
        while remaining > 0 {
            let batch = remaining.min(zeros.len() as u64) as usize;
            self.file.write_all(&zeros[..batch])?;
            self.data_bytes += batch as u64;
            remaining -= batch as u64;
        }
        self.patch_header_if_due()?;
        Ok(())
    }

    /// Patch the RIFF and data lengths and push the file to disk.
    pub fn checkpoint(&mut self) -> std::io::Result<()> {
        if self.finalized {
            return Ok(());
        }
        self.patch_header(true)
    }

    /// Final patch and close. Idempotent.
    pub fn finish(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let _ = self.patch_header(true);
    }

    fn patch_header_if_due(&mut self) -> std::io::Result<()> {
        if self.data_bytes == self.last_patched_data_bytes {
            return Ok(());
        }
        if self.last_patch.elapsed() < HEADER_PATCH_INTERVAL {
            return Ok(());
        }
        self.patch_header(true)
    }

    fn patch_header(&mut self, flush: bool) -> std::io::Result<()> {
        let position = self.file.stream_position()?;
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&((self.data_bytes + HEADER_BYTES - 8) as u32).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(40))?;
        self.file.write_all(&(self.data_bytes as u32).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(position))?;
        if flush {
            self.file.flush()?;
        }
        self.last_patched_data_bytes = self.data_bytes;
        self.last_patch = Instant::now();
        Ok(())
    }
}

fn write_header(file: &mut File, sample_rate: u32, channels: u16) -> std::io::Result<()> {
    let byte_rate = sample_rate * channels as u32 * BYTES_PER_SAMPLE as u32;
    let block_align = channels * BYTES_PER_SAMPLE as u16;
    let mut h = Vec::with_capacity(HEADER_BYTES as usize);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&0u32.to_le_bytes()); // patched on the way
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&block_align.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    h.extend_from_slice(b"data");
    h.extend_from_slice(&0u32.to_le_bytes()); // patched on the way
    debug_assert_eq!(h.len(), HEADER_BYTES as usize);
    file.write_all(&h)
}

impl Drop for WavWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_header(path: &Path) -> Vec<u8> {
        let mut f = File::open(path).unwrap();
        let mut h = vec![0u8; 44];
        use std::io::Read;
        f.read_exact(&mut h).unwrap();
        h
    }

    #[test]
    fn sizes_are_patched_into_the_header() {
        let dir = std::env::temp_dir().join(format!("mn-wavtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        {
            let mut w = WavWriter::new(&path, 16000, 1).unwrap();
            w.write_bytes(&[1, 0, 2, 0, 3, 0, 4, 0]).unwrap();
            w.checkpoint().unwrap();
            w.write_silence(100).unwrap();
            w.finish();
        }
        let h = read_header(&path);
        let data = u32::from_le_bytes([h[40], h[41], h[42], h[43]]);
        let riff = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
        assert_eq!(data, 8 + 200);
        assert_eq!(riff, data + 44 - 8);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 44 + data as u64);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn killed_writer_still_leaves_a_playable_header() {
        // simulate a crash: write, checkpoint, then drop without finish
        let dir = std::env::temp_dir().join(format!("mn-wavtest-crash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        {
            let mut w = WavWriter::new(&path, 16000, 1).unwrap();
            w.write_bytes(&[0u8; 3200]).unwrap();
            w.checkpoint().unwrap();
            // forget() skips Drop, like a kill -9 right after the checkpoint
            std::mem::forget(w);
        }
        let h = read_header(&path);
        let data = u32::from_le_bytes([h[40], h[41], h[42], h[43]]);
        assert_eq!(data, 3200);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn frame_count_counts_samples_not_bytes() {
        let dir = std::env::temp_dir().join(format!("mn-wavtest-frames-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.wav");
        let mut w = WavWriter::new(&path, 16000, 1).unwrap();
        w.write_bytes(&[0u8; 100]).unwrap();
        assert_eq!(w.frame_count(), 50);
        assert_eq!(w.duration_ms(), 3);
        w.finish();
        std::fs::remove_dir_all(&dir).ok();
    }
}

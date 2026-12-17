//! Tail reader for a (possibly still growing) 16 kHz mono 16-bit PCM WAV.
//!
//! The header's data length is only patched every few seconds while recording,
//! so it is never trusted: we read whatever bytes exist past the data offset.
//! Reads are always bounded by the caller's `max_bytes`; the file is never
//! loaded whole.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const SAMPLE_RATE: u32 = 16_000;

pub struct WavTail {
    path: PathBuf,
    file: File,
    /// Absolute byte offset of the next unread byte.
    pos: u64,
    /// A dangling odd byte from the previous read (a sample split across reads).
    carry: Option<u8>,
    scratch: Vec<u8>,
}

impl WavTail {
    /// Opens `path` and parses the header. Fails if the file is not
    /// 16 kHz / mono / 16-bit PCM or has no `data` chunk yet.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut head = [0u8; 4096];
        let n = file.read(&mut head)?;
        let head = &head[..n];
        if head.len() < 44 || &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
            bail!("{}: not a WAV file (or header incomplete)", path.display());
        }
        let mut off = 12usize;
        let mut fmt_ok = false;
        let data_off;
        loop {
            if off + 8 > head.len() {
                bail!("{}: no data chunk found in first 4 KiB", path.display());
            }
            let id = &head[off..off + 4];
            let size = u32::from_le_bytes(head[off + 4..off + 8].try_into().unwrap()) as usize;
            if id == b"fmt " {
                let b = &head[off + 8..];
                let tag = u16::from_le_bytes(b[0..2].try_into().unwrap());
                let ch = u16::from_le_bytes(b[2..4].try_into().unwrap());
                let sr = u32::from_le_bytes(b[4..8].try_into().unwrap());
                let bits = u16::from_le_bytes(b[14..16].try_into().unwrap());
                if tag != 1 || ch != 1 || sr != SAMPLE_RATE || bits != 16 {
                    bail!(
                        "{}: expected 16 kHz mono 16-bit PCM, got tag={tag} ch={ch} sr={sr} bits={bits}",
                        path.display()
                    );
                }
                fmt_ok = true;
            } else if id == b"data" {
                data_off = off + 8;
                break;
            }
            off += 8 + size + (size & 1);
        }
        if !fmt_ok {
            bail!("{}: data chunk before fmt chunk", path.display());
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
            pos: data_off as u64,
            carry: None,
            scratch: Vec::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads at most `max_bytes` of new data and appends it to `out` as f32 in
    /// [-1, 1]. Returns the number of samples appended (0 = nothing new yet).
    pub fn read_new(&mut self, out: &mut Vec<f32>, max_bytes: usize) -> Result<usize> {
        self.file.seek(SeekFrom::Start(self.pos))?;
        self.scratch.clear();
        if let Some(b) = self.carry.take() {
            self.scratch.push(b);
        }
        let want = max_bytes.saturating_sub(self.scratch.len());
        let mut limited = (&mut self.file).take(want as u64);
        let got = limited.read_to_end(&mut self.scratch)?;
        self.pos += got as u64;
        let usable = self.scratch.len() & !1;
        if self.scratch.len() != usable {
            self.carry = Some(self.scratch[usable]);
        }
        let n = usable / 2;
        out.reserve(n);
        for c in self.scratch[..usable].chunks_exact(2) {
            out.push(i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0);
        }
        Ok(n)
    }
}

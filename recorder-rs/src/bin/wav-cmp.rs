//! Test helper: compare two 16kHz mono s16 WAVs. Finds where the first
//! `probe_secs` of the probe file appears in the recording by cross-correlation
//! over a limited lag window, and reports the best lag and correlation.
//!
//! Usage: wav-cmp <probe-wav> <recorded-wav> [probe_secs]

use std::io::Read;

fn read_wav(path: &str) -> Vec<i16> {
    let mut f = std::fs::File::open(path).expect("open wav");
    let mut data = Vec::new();
    f.read_to_end(&mut data).expect("read");
    assert_eq!(&data[0..4], b"RIFF", "not a wav");
    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        if id == b"data" {
            let end = (pos + 8 + size).min(data.len());
            return data[pos + 8..end]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
        }
        pos += 8 + size + (size % 2);
    }
    Vec::new()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let probe_path = args.get(1).expect("usage: wav-cmp <probe> <recorded> [probe_secs]");
    let rec_path = args.get(2).expect("usage: wav-cmp <probe> <recorded> [probe_secs]");
    let probe_secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(8);

    let probe_all = read_wav(probe_path);
    let rec = read_wav(rec_path);
    let probe_len = (probe_secs as usize * 16000).min(probe_all.len());
    // skip the first half second of the probe (playback ramp-up) for a cleaner signal
    let skip = 8000usize.min(probe_len / 4);
    let probe = &probe_all[skip..probe_len];
    println!(
        "probe {} samples ({:.2}s), recorded {} samples ({:.2}s)",
        probe.len(),
        probe.len() as f64 / 16000.0,
        rec.len(),
        rec.len() as f64 / 16000.0
    );
    if probe.is_empty() || rec.len() < probe.len() {
        println!("RESULT too-short");
        std::process::exit(1);
    }

    let probe_mean = probe.iter().map(|&x| x as f64).sum::<f64>() / probe.len() as f64;
    let probe_var: f64 = probe.iter().map(|&x| (x as f64 - probe_mean).powi(2)).sum();
    if probe_var < 1.0 {
        println!("RESULT probe-is-silence");
        std::process::exit(1);
    }

    let n = probe.len();
    let max_start = rec.len() - n;
    let mut best_r = -1.0f64;
    let mut best_start = 0usize;
    // Coarse scan every 8 samples, then refine around the best.
    let mut start = 0usize;
    while start <= max_start {
        let mut dot = 0.0f64;
        let mut rec_var = 0.0f64;
        let mut rec_sum = 0.0f64;
        // subsample by 4 for speed in the coarse pass
        let mut count = 0usize;
        let mut i = 0usize;
        while i < n {
            let rv = rec[start + i] as f64;
            rec_sum += rv;
            i += 4;
            count += 1;
        }
        let rec_mean = rec_sum / count as f64;
        i = 0;
        while i < n {
            let rv = rec[start + i] as f64 - rec_mean;
            let pv = probe[i] as f64 - probe_mean;
            dot += rv * pv;
            rec_var += rv * rv;
            i += 4;
        }
        // probe var subsampled consistently
        let mut pv2 = 0.0f64;
        i = 0;
        while i < n {
            let pv = probe[i] as f64 - probe_mean;
            pv2 += pv * pv;
            i += 4;
        }
        let denom = (pv2 * rec_var).sqrt();
        if denom > 0.0 {
            let r = dot / denom;
            if r > best_r {
                best_r = r;
                best_start = start;
            }
        }
        start += 8;
    }

    println!(
        "RESULT r={:.3} at {:.3}s of the recording (probe starts at sample {})",
        best_r,
        best_start as f64 / 16000.0,
        best_start
    );
}

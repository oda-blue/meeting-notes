//! After-meeting post-processing owned outside the GUI: currently speaker relabeling.
//! Writes only operational logs (counts, progress, errors), never transcript text.

use crate::pipeline::{Ev, Notifier};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub(crate) fn append_log(dir: &Path, msg: &str) {
    eprintln!("{msg}");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("diarize.log")) {
        let _ = writeln!(f, "{} {msg}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

/// After the meeting: split the remote side by speaker and rewrite the transcript
/// (see diarize.rs). Failures only warn; the live transcript stays.
pub fn relabel_step(dir: &Path, model: &Path, threads: i32, note: &Notifier) {
    let has_remote = std::fs::read_to_string(dir.join("transcript.jsonl"))
        .map(|t| t.lines().any(|l| l.contains("\"speaker\":\"相手")))
        .unwrap_or(false);
    if !has_remote {
        append_log(dir, "話者分け: 相手の行が無いため省略しました");
        return;
    }
    if crate::diarize::find_dir().is_none() {
        let msg = format!("相手の話者分けの部品が無いため、相手は分けずに残します（{}）", crate::diarize::DIR);
        append_log(dir, &format!("話者分け: {msg}"));
        note.send(Ev::Warn(msg));
        return;
    }
    note.send(Ev::Progress("話者分け中".into()));
    let cancel = AtomicBool::new(false);
    let log = |s: String| {
        append_log(dir, &s);
        if let Some(p) = s.strip_suffix('%') {
            note.send(Ev::Progress(format!("{p}%")));
        }
    };
    match crate::diarize::relabel(dir, model, threads, &cancel, &log) {
        Ok(lines) => note.send(Ev::Relabeled(lines.into_iter().map(|l| (l.start, l.speaker, l.text)).collect())),
        Err(e) => {
            let msg = format!("相手の話者分けができませんでした。録音中の文字起こしをそのまま使います: {e:#}");
            append_log(dir, &format!("話者分け: {msg}"));
            note.send(Ev::Warn(msg));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{append_log, relabel_step};
    use crate::pipeline::Notifier;
    use std::sync::Arc;

    fn test_root(name: &str) -> std::path::PathBuf {
        std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-tmp")
            .join(format!("{name}-{}", std::process::id()))
    }

    #[test]
    fn append_log_writes_the_reason_without_transcript() {
        let root = test_root("postprocess-log");
        std::fs::create_dir_all(&root).unwrap();
        append_log(&root, "話者分け: テストの理由");
        let text = std::fs::read_to_string(root.join("diarize.log")).unwrap();
        assert!(text.contains("話者分け: テストの理由"));
        assert!(!text.contains("transcript"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn relabel_step_without_remote_lines_writes_the_skip_reason() {
        let root = test_root("postprocess-no-remote");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("transcript.jsonl"),
            "{\"start\":0.0,\"end\":1.0,\"speaker\":\"自分\",\"text\":\"テスト\"}\n",
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let note = Notifier { tx, wake: Arc::new(|| {}) };
        relabel_step(&root, std::path::Path::new("missing-model"), 1, &note);
        let text = std::fs::read_to_string(root.join("diarize.log")).unwrap();
        assert!(text.contains("相手の行が無いため省略しました"));
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(&root).ok();
    }
}

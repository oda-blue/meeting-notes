use anyhow::{bail, Result};
use sha2::Digest;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TEMP_DIR: &str = ".cuda-pack-download";

#[derive(Clone, Debug)]
pub struct Progress {
    pub phase: String,
    pub done: u64,
    pub total: Option<u64>,
}

pub struct DownloadJob {
    pub progress: Arc<Mutex<Progress>>,
    pub rx: Receiver<Result<(), String>>,
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone, Debug)]
pub enum PackState {
    Missing,
    Installed,
    Broken(String),
}

#[derive(Clone, Debug)]
pub struct Probe {
    pub nvidia_gpu: Option<String>,
    pub pack: PackState,
}

pub fn install_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(".")))
}

pub fn zip_file_name() -> String {
    format!("meeting-notes-v{}-windows-x64-cuda-pack.zip", env!("CARGO_PKG_VERSION"))
}

pub fn urls() -> (String, String, String) {
    let name = zip_file_name();
    let base = std::env::var("MN_CUDA_PACK_BASE_URL").unwrap_or_else(|_| {
        format!(
            "https://github.com/oda-blue/meeting-notes/releases/download/v{}/",
            env!("CARGO_PKG_VERSION")
        )
    });
    let base = base.trim_end_matches('/');
    let zip_url = std::env::var("MN_CUDA_PACK_ZIP_URL").unwrap_or_else(|_| format!("{base}/{name}"));
    let sums_url = std::env::var("MN_CUDA_PACK_SUMS_URL").unwrap_or_else(|_| format!("{base}/SHA256SUMS.txt"));
    (zip_url, sums_url, name)
}

pub fn probe_now(install_dir: &Path) -> Probe {
    Probe {
        nvidia_gpu: detect_nvidia_gpu(),
        pack: inspect_install(install_dir),
    }
}

pub fn start_download(zip_url: String, sums_url: String, zip_name: String, install_dir: PathBuf) -> DownloadJob {
    let progress = Arc::new(Mutex::new(Progress {
        phase: "準備しています".to_string(),
        done: 0,
        total: None,
    }));
    let (tx, rx) = std::sync::mpsc::channel();
    let p2 = progress.clone();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let c2 = cancel.clone();
    std::thread::spawn(move || {
        let r = run_download(&zip_url, &sums_url, &zip_name, &install_dir, &p2, &c2).map_err(|e| e.to_string());
        if r.is_err() {
            let _ = fs::remove_dir_all(temp_root(&install_dir));
        }
        let _ = tx.send(r);
    });
    DownloadJob { progress, rx, cancel }
}

fn set_progress(progress: &Mutex<Progress>, phase: &str, done: u64, total: Option<u64>) {
    if let Ok(mut p) = progress.lock() {
        p.phase = phase.to_string();
        p.done = done;
        p.total = total;
    }
}

fn run_download(zip_url: &str, sums_url: &str, zip_name: &str, install_dir: &Path, progress: &Mutex<Progress>, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    set_progress(progress, "指紋の一覧を取得しています", 0, None);
    let sums = download_text(sums_url)?;
    let expected = hash_for_zip(&sums, zip_name).ok_or_else(|| anyhow::anyhow!("指紋の一覧に CUDA パックの項目がありませんでした"))?;

    let temp = temp_root(install_dir);
    if temp.exists() {
        fs::remove_dir_all(&temp).map_err(|e| anyhow::anyhow!("前回の途中のファイルを片付けられませんでした: {e}"))?;
    }
    let stage = temp.join("stage");
    fs::create_dir_all(&stage)?;
    let zip_path = temp.join("cuda-pack.zip");

    download_file(zip_url, &zip_path, progress, cancel)?;
    set_progress(progress, "指紋を確かめています", 0, None);
    let actual = sha256_file(&zip_path)?;
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!("ダウンロードしたファイルの指紋が合いません。ファイルは入れずに消しました");
    }

    extract_pack(&zip_path, &stage, progress, cancel)?;
    install_staged(&stage, install_dir, progress)?;
    let _ = fs::remove_dir_all(&temp);
    set_progress(progress, "完了しました", 1, Some(1));
    Ok(())
}

fn temp_root(install_dir: &Path) -> PathBuf {
    install_dir.join(TEMP_DIR)
}

fn http_agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(None)
        .timeout_per_read(Some(Duration::from_secs(30)))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn download_text(url: &str) -> Result<String> {
    let agent = http_agent();
    let mut res = agent.get(url).call().map_err(|e| anyhow::anyhow!("指紋の一覧を取れませんでした: {e}"))?;
    let status = res.status().as_u16();
    if !(200..300).contains(&status) {
        bail!("指紋の一覧を取れませんでした（サーバーの応答 {status}）");
    }
    res.body_mut()
        .read_to_string()
        .map_err(|e| anyhow::anyhow!("指紋の一覧を読めませんでした: {e}"))
}

fn download_file(url: &str, out: &Path, progress: &Mutex<Progress>, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    let agent = http_agent();
    let mut res = agent.get(url).call().map_err(|e| anyhow::anyhow!("CUDA パックを取れませんでした: {e}"))?;
    let status = res.status().as_u16();
    if !(200..300).contains(&status) {
        bail!("CUDA パックを取れませんでした（サーバーの応答 {status}）");
    }
    let total = res
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut file = fs::File::create(out)?;
    let mut reader = res.body_mut().as_reader();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    let mut reported = 0u64;
    set_progress(progress, "ダウンロードしています", 0, total);
    loop {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("中止しました");
        }
        let n = reader.read(&mut buf).map_err(|e| anyhow::anyhow!("ダウンロードの途中で切れました: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        done += n as u64;
        if done / (1024 * 1024) != reported / (1024 * 1024) {
            set_progress(progress, "ダウンロードしています", done, total);
            reported = done;
        }
    }
    file.flush()?;
    if let Some(t) = total {
        if done != t {
            bail!("ダウンロードの途中で切れました（{done} / {t} バイト）");
        }
    }
    set_progress(progress, "ダウンロードしています", done, total);
    Ok(())
}

fn hash_for_zip(sums: &str, zip_name: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else { continue };
        if name.trim_start_matches('*') == zip_name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_lowercase());
        }
    }
    None
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let digest = h.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

fn allowed_entry(name: &str) -> bool {
    if matches!(name, "ggml-cuda.dll" | "BUILD-INFO-cuda-pack.txt" | "licenses/NVIDIA-CUDA-EULA.txt" | "licenses/NVIDIA-CUDA-NOTICE.txt") {
        return true;
    }
    for prefix in ["cudart64_", "cublas64_", "cublasLt64_"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.strip_suffix(".dll").is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()));
        }
    }
    false
}

fn extract_pack(zip_path: &Path, stage: &Path, progress: &Mutex<Progress>, cancel: &std::sync::atomic::AtomicBool) -> Result<()> {
    set_progress(progress, "展開しています", 0, None);
    let file = fs::File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| anyhow::anyhow!("zip を開けませんでした: {e}"))?;
    let mut total = 0u64;
    for i in 0..archive.len() {
        total += archive.by_index(i)?.size();
    }
    let mut extracted = 0u64;
    let mut saw = std::collections::HashSet::new();
    for i in 0..archive.len() {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            bail!("中止しました");
        }
        let mut entry = archive.by_index(i)?;
        let name = entry.name().map_err(|e| anyhow::anyhow!("zip のファイル名を読めませんでした: {e}"))?.replace('\\', "/");
        if name.ends_with('/') {
            continue;
        }
        if !allowed_entry(&name) {
            bail!("zip の中に予定していないファイルがありました: {name}");
        }
        let rel = entry.enclosed_name().ok_or_else(|| anyhow::anyhow!("zip の中のファイル名が安全ではありません: {name}"))?;
        let out = stage.join(rel);
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        if name == "ggml-cuda.dll" || name == "BUILD-INFO-cuda-pack.txt" || name.starts_with("cudart64_") || name.starts_with("cublas64_") || name.starts_with("cublasLt64_") {
            saw.insert(name.clone());
        }
        let mut w = fs::File::create(&out)?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            w.write_all(&buf[..n])?;
            extracted += n as u64;
            set_progress(progress, "展開しています", extracted, Some(total));
        }
        w.flush()?;
    }
    for required in ["ggml-cuda.dll", "BUILD-INFO-cuda-pack.txt"] {
        if !saw.contains(required) {
            bail!("CUDA パックに必要なファイルがありません: {required}");
        }
    }
    for prefix in ["cudart64_", "cublas64_", "cublasLt64_"] {
        if !saw.iter().any(|n| n.starts_with(prefix)) {
            bail!("CUDA パックに必要なファイルがありません: {prefix}*.dll");
        }
    }
    Ok(())
}

fn collect_files(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(&path, base, out)?;
        } else {
            out.push(path.strip_prefix(base)?.to_path_buf());
        }
    }
    Ok(())
}

fn install_staged(stage: &Path, install_dir: &Path, progress: &Mutex<Progress>) -> Result<()> {
    set_progress(progress, "ファイルを入れています", 0, None);
    let mut files = Vec::new();
    collect_files(stage, stage, &mut files)?;
    let total = files.len() as u64;
    let backup_root = temp_root(install_dir).join("backup");
    let mut installed: Vec<PathBuf> = Vec::new();
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut error: Option<anyhow::Error> = None;
    for (idx, rel) in files.iter().enumerate() {
        set_progress(progress, "ファイルを入れています", idx as u64, Some(total));
        let source = stage.join(rel);
        let target = install_dir.join(rel);
        let backup = backup_root.join(rel);
        if let Some(parent) = target.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                error = Some(e.into());
                break;
            }
        }
        if target.exists() {
            if let Some(parent) = backup.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    error = Some(e.into());
                    break;
                }
            }
            if let Err(e) = fs::rename(&target, &backup) {
                error = Some(anyhow::anyhow!("今あるファイルを退かせませんでした（{}）: {e}", target.display()));
                break;
            }
            backups.push((backup, target.clone()));
        }
        if let Err(e) = fs::rename(&source, &target) {
            error = Some(anyhow::anyhow!("ファイルを置けませんでした（{}）: {e}", target.display()));
            break;
        }
        installed.push(target);
    }
    if let Some(e) = error {
        for target in installed.iter().rev() {
            let _ = fs::remove_file(target);
        }
        for (backup, target) in backups.iter().rev() {
            let _ = fs::rename(backup, target);
        }
        return Err(e);
    }
    set_progress(progress, "ファイルを入れています", total, Some(total));
    Ok(())
}

fn inspect_install(install_dir: &Path) -> PackState {
    let ggml = install_dir.join("ggml-cuda.dll");
    let has_runtime = has_versioned_dll(install_dir, "cudart64_");
    let has_cublas = has_versioned_dll(install_dir, "cublas64_");
    let has_cublaslt = has_versioned_dll(install_dir, "cublasLt64_");
    if !ggml.exists() && !has_runtime && !has_cublas && !has_cublaslt {
        return PackState::Missing;
    }
    if !ggml.exists() || !has_runtime || !has_cublas || !has_cublaslt {
        return PackState::Broken("CUDA パックのファイルが足りません".to_string());
    }
    #[cfg(windows)]
    {
        const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
        match unsafe { libloading::os::windows::Library::load_with_flags(&ggml, LOAD_WITH_ALTERED_SEARCH_PATH) } {
            Ok(lib) => {
                // unloading the CUDA runtime can race its worker threads; the mapping is
                // one per process (same path is refcounted), so keep it instead of dropping
                std::mem::forget(lib);
                PackState::Installed
            }
            Err(e) => PackState::Broken(format!("CUDA パックを読み込めません: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        PackState::Installed
    }
}

fn has_versioned_dll(dir: &Path, prefix: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        name.starts_with(&prefix.to_ascii_lowercase()) && name.ends_with(".dll")
    })
}

fn detect_nvidia_gpu() -> Option<String> {
    #[cfg(windows)]
    if let Some(name) = detect_nvidia_gpu_powershell() {
        return Some(name);
    }
    detect_nvidia_gpu_smi()
}

#[cfg(windows)]
fn detect_nvidia_gpu_powershell() -> Option<String> {
    let query = "Get-CimInstance Win32_VideoController | Where-Object { $_.PNPDeviceID -like 'PCI\\VEN_10DE*' } | Select-Object -First 1 -ExpandProperty Name";
    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", query])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let out = output_with_timeout(cmd, 6)?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    name.contains("NVIDIA").then(|| name.to_string())
}

fn detect_nvidia_gpu_smi() -> Option<String> {
    #[cfg(windows)]
    let mut cmd = Command::new("nvidia-smi.exe");
    #[cfg(not(windows))]
    let mut cmd = Command::new("nvidia-smi");
    cmd.args(["--query-gpu=name", "--format=csv,noheader"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let out = output_with_timeout(cmd, 4)?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)
}

fn output_with_timeout(mut cmd: Command, secs: u64) -> Option<std::process::Output> {
    let mut child = cmd.spawn().ok()?;
    let limit = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if std::time::Instant::now() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::hash_for_zip;

    #[test]
    fn hash_for_zip_finds_the_requested_asset() {
        let sums = "aaa  meeting-notes-v0.1.2-windows-x64.zip\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  meeting-notes-v0.1.2-windows-x64-cuda-pack.zip\n";
        assert_eq!(
            hash_for_zip(sums, "meeting-notes-v0.1.2-windows-x64-cuda-pack.zip"),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string())
        );
        assert_eq!(hash_for_zip(sums, "missing.zip"), None);
    }
}

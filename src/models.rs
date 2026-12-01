//! Model catalog, location, status and download.
//!
//! Models are never fetched implicitly: only `tetron-stt models download`
//! or the TUI's Download button (an explicit click or key) touch the network. Archives come from the sherpa-onnx GitHub releases,
//! download into `<models>/.download/` (resumable with curl -C -), are checked
//! against the pinned sha256, unpacked with tar, then the archive is removed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const BASE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models";

pub struct Model {
    pub role: &'static str,
    pub name: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Default tier: Nemotron 3.5 streaming (live partials, segment mode) and
/// Parakeet TDT 0.6B v2 (final pass). Both are int8 transducers with the same
/// file layout, and both run faster than real time on a laptop CPU.
pub const MODELS: &[Model] = &[
    Model {
        role: "live",
        name: "sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11",
        bytes: 475_271_763,
        sha256: "c6bf5e0df765f9d5b43bc9e0536d4b4b3e7d40bdf5ecf13e45f134c51c05ae3a",
    },
    Model {
        role: "final",
        name: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8",
        bytes: 482_440_461,
        sha256: "6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714",
    },
];

pub const FILES: &[&str] = &["encoder.int8.onnx", "decoder.int8.onnx", "joiner.int8.onnx", "tokens.txt"];

/// Models a system image ships (the TetronOS Desktop ISO pre-seeds them here).
pub const SYSTEM_MODELS_DIR: &str = "/usr/share/tetron-stt/models";

/// The directory models are read from: TETRON_STT_MODELS if set, else the
/// system directory when it holds every model, else the user's own.
pub fn models_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("TETRON_STT_MODELS") {
        return d.into();
    }
    pick_dir(Path::new(SYSTEM_MODELS_DIR), user_models_dir())
}

fn pick_dir(system: &Path, user: PathBuf) -> PathBuf {
    if all_installed(system) { system.to_path_buf() } else { user }
}

fn user_models_dir() -> PathBuf {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    data.join("tetron-stt/models")
}

pub fn model_path(dir: &Path, role: &str) -> PathBuf {
    let m = MODELS.iter().find(|m| m.role == role).expect("known role");
    dir.join(m.name)
}

pub fn installed(dir: &Path, m: &Model) -> bool {
    FILES.iter().all(|f| dir.join(m.name).join(f).is_file())
}

pub fn all_installed(dir: &Path) -> bool {
    MODELS.iter().all(|m| installed(dir, m))
}

pub fn status(json: bool) {
    let dir = models_dir();
    if json {
        let list: Vec<_> = MODELS
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "name": m.name, "bytes": m.bytes, "installed": installed(&dir, m)}))
            .collect();
        let v = serde_json::json!({"dir": dir, "installed": all_installed(&dir), "models": list});
        println!("{v}");
        return;
    }
    println!("models dir: {}", dir.display());
    for m in MODELS {
        let st = if installed(&dir, m) { "installed" } else { "missing" };
        println!("  {:5}  {:9}  {:4} MB  {}", m.role, st, m.bytes / 1_000_000, m.name);
    }
    if !all_installed(&dir) {
        println!("run: tetron-stt models download");
    }
}

/// One step of [`fetch`], for the CLI (text or JSON lines) and the TUI.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    Url { model: &'static str, url: String },
    Bytes { model: &'static str, bytes: u64, total: u64 },
    Verify(&'static str),
    Unpack(&'static str),
    Installed(&'static str),
    Done,
}

impl Progress {
    /// The JSON line `models download --json` prints (read by tetron-wm).
    pub fn json(&self) -> serde_json::Value {
        use serde_json::json;
        match self {
            Progress::Url { model, url } => json!({"model": model, "url": url}),
            Progress::Bytes { model, bytes, total } => json!({"model": model, "bytes": bytes, "total": total}),
            Progress::Verify(m) => json!({"model": m, "verify": true}),
            Progress::Unpack(m) => json!({"model": m, "unpack": true}),
            Progress::Installed(m) => json!({"installed": m}),
            Progress::Done => json!({"done": true}),
        }
    }
    pub fn human(&self) -> String {
        match self {
            Progress::Url { url, .. } => format!("downloading {url}"),
            Progress::Bytes { bytes, total, .. } => format!("  {} / {} MB", bytes / 1_000_000, total / 1_000_000),
            Progress::Verify(m) => format!("verifying {m}"),
            Progress::Unpack(m) => format!("unpacking {m}"),
            Progress::Installed(m) => format!("{m}: installed"),
            Progress::Done => "all models installed".into(),
        }
    }
}

fn sha256(path: &Path) -> Result<String, String> {
    let tries: [(&str, &[&str]); 2] = [("sha256sum", &[]), ("shasum", &["-a", "256"])];
    for (cmd, args) in tries {
        if let Ok(o) = Command::new(cmd).args(args).arg(path).stderr(Stdio::null()).output()
            && o.status.success()
        {
            let s = String::from_utf8_lossy(&o.stdout);
            return Ok(s.split_whitespace().next().unwrap_or("").to_string());
        }
    }
    Err("neither sha256sum nor shasum found".into())
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

/// `models download`: [`fetch`] into the models directory. JSON mode prints
/// one object per line on stdout ({"model","bytes","total"} progress, then
/// {"installed":name} per model and {"done":true}); errors are {"error":...}.
pub fn download(json: bool) -> Result<(), String> {
    fetch(&models_dir(), &AtomicBool::new(false), |p| {
        if json {
            println!("{}", p.json());
        } else {
            eprintln!("{}", p.human());
        }
    })
}

/// Download, verify and unpack every missing model into `dir`, reporting each
/// step to `on`. Setting `cancel` stops curl; the partial archive stays in
/// `<dir>/.download/` and the next run resumes it.
pub fn fetch(dir: &Path, cancel: &AtomicBool, mut on: impl FnMut(Progress)) -> Result<(), String> {
    let dl = dir.join(".download");
    std::fs::create_dir_all(&dl).map_err(|e| format!("{}: {e}", dl.display()))?;
    for m in MODELS {
        if installed(dir, m) {
            on(Progress::Installed(m.name));
            continue;
        }
        let arc = archive(dir, m);
        if size(&arc) != m.bytes {
            let url = format!("{BASE_URL}/{}.tar.bz2", m.name);
            on(Progress::Url { model: m.name, url: url.clone() });
            let mut child = Command::new("curl")
                .args(["-fsSL", "--retry", "3", "-C", "-", "-o"])
                .arg(&arc)
                .arg(&url)
                .stdin(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("curl: {e}"))?;
            let mut last = u64::MAX;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("download cancelled; start it again to resume".into());
                }
                let done = child.try_wait().map_err(|e| e.to_string())?;
                let b = size(&arc);
                if b != last || done.is_some() {
                    last = b;
                    on(Progress::Bytes { model: m.name, bytes: b, total: m.bytes });
                }
                if let Some(st) = done {
                    if !st.success() {
                        let mut err = String::new();
                        if let Some(mut e) = child.stderr.take() {
                            let _ = std::io::Read::read_to_string(&mut e, &mut err);
                        }
                        let err = err.trim();
                        let why = if err.is_empty() { st.to_string() } else { format!("{st}: {err}") };
                        return Err(format!("curl failed ({why}) for {url}; run again to resume"));
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        on(Progress::Verify(m.name));
        let sum = sha256(&arc)?;
        if sum != m.sha256 {
            let _ = std::fs::remove_file(&arc);
            return Err(format!("{}: sha256 mismatch (got {sum}), archive removed; run again", m.name));
        }
        on(Progress::Unpack(m.name));
        let st = Command::new("tar").arg("xjf").arg(&arc).arg("-C").arg(dir).status().map_err(|e| format!("tar: {e}"))?;
        if !st.success() || !installed(dir, m) {
            return Err(format!("{}: unpack failed", m.name));
        }
        let _ = std::fs::remove_file(&arc);
        on(Progress::Installed(m.name));
    }
    on(Progress::Done);
    Ok(())
}

/// Bytes of a model's archive already in `<dir>/.download/` (resume point).
pub fn partial_bytes(dir: &Path, m: &Model) -> u64 {
    size(&archive(dir, m))
}

fn archive(dir: &Path, m: &Model) -> PathBuf {
    dir.join(".download").join(format!("{}.tar.bz2", m.name))
}

pub fn total_bytes() -> u64 {
    MODELS.iter().map(|m| m.bytes).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_dir_wins_only_when_it_holds_every_model() {
        let base = std::env::temp_dir().join(format!("tetron-stt-models-test-{}", std::process::id()));
        let user = PathBuf::from("/home/u/.local/share/tetron-stt/models");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        assert_eq!(pick_dir(&base, user.clone()), user, "empty system dir");
        for (i, m) in MODELS.iter().enumerate() {
            for f in FILES {
                let p = base.join(m.name).join(f);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, b"x").unwrap();
            }
            let want = if i + 1 == MODELS.len() { base.clone() } else { user.clone() };
            assert_eq!(pick_dir(&base, user.clone()), want, "after {} model(s)", i + 1);
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn json_lines_keep_the_shape_tetron_wm_reads() {
        let n = "m";
        let cases = [
            (Progress::Url { model: n, url: "u".into() }, r#"{"model":"m","url":"u"}"#),
            (Progress::Bytes { model: n, bytes: 1, total: 2 }, r#"{"bytes":1,"model":"m","total":2}"#),
            (Progress::Verify(n), r#"{"model":"m","verify":true}"#),
            (Progress::Unpack(n), r#"{"model":"m","unpack":true}"#),
            (Progress::Installed(n), r#"{"installed":"m"}"#),
            (Progress::Done, r#"{"done":true}"#),
        ];
        for (p, want) in cases {
            assert_eq!(p.json().to_string(), want);
        }
    }

    #[test]
    fn fetch_skips_installed_models_without_network() {
        let base = std::env::temp_dir().join(format!("tetron-stt-fetch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for m in MODELS {
            for f in FILES {
                let p = base.join(m.name).join(f);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, b"x").unwrap();
            }
        }
        let mut seen = Vec::new();
        fetch(&base, &AtomicBool::new(false), |p| seen.push(p)).unwrap();
        let want: Vec<_> = MODELS.iter().map(|m| Progress::Installed(m.name)).chain([Progress::Done]).collect();
        assert_eq!(seen, want);
        std::fs::remove_dir_all(&base).unwrap();
    }
}

//! Runtime resource, home directory, and GUI-safe subprocess environment resolution.
//!
//! In development (`pnpm dev` / `cargo test`), bundled assets live inside the
//! workspace root (`CARGO_MANIFEST_DIR/..`). In a packaged macOS `.app` bundle
//! or Windows NSIS/MSI install, `CARGO_MANIFEST_DIR` points to the build
//! machine's source tree, whereas actual resources live inside
//! `Contents/Resources/` (macOS) or next to the installed `.exe` (Windows).

#[cfg(target_os = "windows")]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use tauri::{AppHandle, Manager};

static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Cache Tauri's runtime resource directory at app startup.
pub fn init(app: &AppHandle) {
    if let Ok(dir) = app.path().resource_dir() {
        let _ = RESOURCE_DIR.set(dir);
    }
}

/// If the current executable resides inside a packaged app bundle, return its
/// sibling resources directory when it exists.
fn exe_bundle_resources_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidates = [Some(exe.clone()), std::fs::canonicalize(&exe).ok()];
    #[cfg(target_os = "macos")]
    {
        for path in candidates.into_iter().flatten() {
            let Some(macos_dir) = path.parent() else {
                continue;
            };
            if macos_dir.file_name().and_then(|s| s.to_str()) != Some("MacOS") {
                continue;
            }
            let Some(contents_dir) = macos_dir.parent() else {
                continue;
            };
            if contents_dir.file_name().and_then(|s| s.to_str()) != Some("Contents") {
                continue;
            }
            let resources = contents_dir.join("Resources");
            if resources.is_dir() {
                return Some(resources);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        for path in candidates.into_iter().flatten() {
            let Some(exe_dir) = path.parent() else {
                continue;
            };
            let norm = exe_dir.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
            if norm.contains("/target/debug")
                || norm.contains("/target/release")
                || norm.ends_with("/deps")
            {
                continue;
            }
            if exe_dir.join("assets").is_dir() || exe_dir.join("resources").is_dir() {
                return Some(exe_dir.to_path_buf());
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = candidates;
    }
    None
}

/// True when running from inside a packaged app bundle (macOS `.app` or Windows install).
pub fn is_bundled_app() -> bool {
    exe_bundle_resources_dir().is_some()
}

/// Development repository root derived from `CARGO_MANIFEST_DIR`.
pub fn dev_repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve the current user's home directory across macOS, Windows, and Unix.
pub fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            if !profile.is_empty() {
                return Some(PathBuf::from(profile));
            }
        }
        if let (Some(drive), Some(path)) =
            (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
        {
            if !drive.is_empty() && !path.is_empty() {
                let mut combined = drive;
                combined.push(path);
                return Some(PathBuf::from(combined));
            }
        }
    }
    #[cfg(unix)]
    {
        for key in ["USER", "LOGNAME"] {
            if let Ok(user) = std::env::var(key) {
                let trimmed = user.trim();
                if !trimmed.is_empty() {
                    let candidate = PathBuf::from("/Users").join(trimmed);
                    if candidate.is_dir() {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

/// Expand a leading `~`, `~/`, or `~\` against `home_dir()`.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}

/// Resolve a bundled resource path (e.g. `"assets"`, `"scripts/analyze_music.py"`,
/// `"integrations/crawler-components"`).
pub fn resolve_resource(rel: &str) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(3);
    let cached_res = RESOURCE_DIR.get().cloned();
    let exe_res = exe_bundle_resources_dir();
    let dev_res = dev_repo_root().join(rel);

    if is_bundled_app() {
        if let Some(dir) = cached_res {
            candidates.push(dir.join(rel));
        }
        if let Some(dir) = exe_res {
            let p = dir.join(rel);
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
        if !candidates.contains(&dev_res) {
            candidates.push(dev_res);
        }
    } else {
        candidates.push(dev_res);
        if let Some(dir) = cached_res {
            let p = dir.join(rel);
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
        if let Some(dir) = exe_res {
            let p = dir.join(rel);
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
    }

    for cand in &candidates {
        if cand.exists() {
            return cand.clone();
        }
    }
    candidates
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from(rel))
}

/// Prevent console window flashing when spawning CLI tools from a Windows GUI app.
pub fn hide_console_window(cmd: &mut Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

/// Inject UTF-8 locale and GUI-safe `PATH` / process flags so child processes
/// (`python`, `ffmpeg`, `curl`, external crawler scripts) work identically when
/// launched from Finder/Launchpad or a Windows Start Menu shortcut.
pub fn apply_gui_safe_env(cmd: &mut Command) {
    cmd.env("PYTHONUTF8", "1");
    cmd.env("PYTHONIOENCODING", "utf-8");
    hide_console_window(cmd);

    #[cfg(unix)]
    {
        let needs_utf8_lang = std::env::var("LANG")
            .map(|v| {
                let lower = v.to_ascii_lowercase();
                !lower.contains("utf-8") && !lower.contains("utf8")
            })
            .unwrap_or(true);
        if needs_utf8_lang {
            cmd.env("LANG", "en_US.UTF-8");
        }

        let needs_utf8_ctype = std::env::var("LC_CTYPE")
            .map(|v| {
                let lower = v.to_ascii_lowercase();
                !lower.contains("utf-8") && !lower.contains("utf8")
            })
            .unwrap_or(true);
        if needs_utf8_ctype {
            cmd.env("LC_CTYPE", "en_US.UTF-8");
        }

        let base_path = std::env::var("PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".to_string());
        let mut parts: Vec<&str> = Vec::new();
        for prefix in ["/opt/homebrew/bin", "/usr/local/bin"] {
            if !base_path.split(':').any(|p| p == prefix) {
                parts.push(prefix);
            }
        }
        parts.push(&base_path);
        cmd.env("PATH", parts.join(":"));
    }
}

/// Build a cross-platform `curl` command (macOS `/usr/bin/curl`, Windows `curl.exe`).
pub fn curl_command() -> Command {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("/usr/bin/curl");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let sys = Path::new(r"C:\Windows\System32\curl.exe");
        if sys.is_file() {
            Command::new(sys)
        } else {
            Command::new("curl")
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = Command::new("curl");

    hide_console_window(&mut cmd);
    cmd
}

/// Build a cross-platform `tar` command (macOS `/usr/bin/tar`, Windows `bsdtar` `tar.exe`).
pub fn tar_command() -> Command {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("/usr/bin/tar");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let sys = Path::new(r"C:\Windows\System32\tar.exe");
        if sys.is_file() {
            Command::new(sys)
        } else {
            Command::new("tar")
        }
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = Command::new("tar");

    hide_console_window(&mut cmd);
    cmd
}

/// Build a hidden, non-interactive Windows PowerShell command.
#[cfg(target_os = "windows")]
pub fn powershell_command() -> Command {
    let sys = Path::new(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut cmd = if sys.is_file() {
        Command::new(sys)
    } else {
        Command::new("powershell")
    };
    cmd.args(["-NoProfile", "-NonInteractive"]);
    hide_console_window(&mut cmd);
    cmd
}

/// Resolve the best Python interpreter on macOS or Windows.
pub fn resolve_python_bin(preferred: &str) -> String {
    let pref = preferred.trim();
    if !pref.is_empty() {
        let expanded = expand_tilde(pref);
        if expanded.is_file() {
            return expanded.to_string_lossy().to_string();
        }
        // Keep bare command names like `"python"` or `"python3"` when explicitly configured
        // and no file separator is present.
        if !pref.contains('/') && !pref.contains('\\') {
            #[cfg(target_os = "windows")]
            if pref != "python3" {
                return pref.to_string();
            }
            #[cfg(not(target_os = "windows"))]
            return pref.to_string();
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Some(h) = home_dir() {
            candidates.push(h.join(r"miniconda3\envs\sbv2\python.exe"));
            candidates.push(h.join(r"anaconda3\envs\sbv2\python.exe"));
            candidates.push(h.join(r"miniconda3\python.exe"));
            candidates.push(h.join(r"anaconda3\python.exe"));
        }
        candidates.push(PathBuf::from(r"D:\Miniconda\envs\sbv2\python.exe"));
        candidates.push(PathBuf::from(r"D:\Miniconda\python.exe"));
        candidates.push(PathBuf::from(r"C:\ProgramData\miniconda3\python.exe"));
        for p in candidates {
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
        "python".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(h) = home_dir() {
            candidates.push(h.join("miniconda3/envs/sbv2/bin/python"));
            candidates.push(h.join("anaconda3/envs/sbv2/bin/python"));
            candidates.push(h.join("miniconda3/envs/research/bin/python"));
            candidates.push(h.join("miniconda3/bin/python"));
        }
        candidates.push(PathBuf::from("/opt/homebrew/bin/python3"));
        candidates.push(PathBuf::from("/usr/local/bin/python3"));
        candidates.push(PathBuf::from("/usr/bin/python3"));
        for p in candidates {
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
        "python3".to_string()
    }
}

/// Open a local file, directory, or HTTP(S) URL with the OS default handler.
pub fn open_path_or_url(target: &str) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let mut cmd = Command::new("rundll32.exe");
            cmd.args(["url.dll,FileProtocolHandler", trimmed])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_console_window(&mut cmd);
            let _ = cmd.spawn();
        } else {
            let mut cmd = Command::new("explorer.exe");
            cmd.arg(trimmed)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = cmd.spawn();
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = Command::new("xdg-open")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_core_dev_resources() {
        let assets = resolve_resource("assets");
        assert!(assets.is_dir(), "expected assets dir at {}", assets.display());
        assert!(assets.join("no").is_dir());

        let script = resolve_resource("scripts/analyze_music.py");
        assert!(script.is_file(), "expected analyze_music.py at {}", script.display());

        let components = resolve_resource("integrations/crawler-components");
        assert!(
            components.is_dir(),
            "expected crawler-components dir at {}",
            components.display()
        );
    }

    #[test]
    fn expands_tilde_paths() {
        let expanded = expand_tilde("~/Library/Application Support");
        if let Some(home) = home_dir() {
            assert_eq!(expanded, home.join("Library/Application Support"));
        }
    }
}

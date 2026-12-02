//! Runtime resource, home directory, and GUI-safe subprocess environment resolution.
//!
//! In development (`pnpm dev` / `cargo test`), bundled assets live inside the
//! workspace root (`CARGO_MANIFEST_DIR/..`). In a packaged macOS `.app` bundle
//! built locally or via GitHub Actions, `CARGO_MANIFEST_DIR` points to the build
//! machine's source tree (e.g. `/Users/runner/work/...`), whereas the actual
//! resources live inside `Contents/Resources/` (`app.path().resource_dir()`).

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use tauri::{AppHandle, Manager};

static RESOURCE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Cache Tauri's runtime resource directory at app startup.
pub fn init(app: &AppHandle) {
    if let Ok(dir) = app.path().resource_dir() {
        let _ = RESOURCE_DIR.set(dir);
    }
}

/// If the current executable resides inside `<App>.app/Contents/MacOS/<bin>`,
/// return its sibling `Contents/Resources` directory when it exists.
fn exe_bundle_resources_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidates = [Some(exe.clone()), std::fs::canonicalize(&exe).ok()];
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
    None
}

/// True when running from inside a packaged macOS `.app` bundle.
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

/// Resolve the current user's home directory, falling back to `/Users/<USER>`
/// on macOS/Unix if `HOME` is unset in a Finder-launched environment.
pub fn home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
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

/// Expand a leading `~` or `~/` against `home_dir()`.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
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
///
/// * Inside a packaged `.app`, prefers `Contents/Resources/<rel>` first so local
///   bundle tests never accidentally mask missing bundle files via the dev repo.
/// * Outside a `.app` (`pnpm dev` / `cargo test`), prefers `<dev_repo>/<rel>`
///   first so edits take effect immediately without rebuilding resources.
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

/// Inject UTF-8 locale and standard Homebrew/system `PATH` entries so child
/// processes (`python3`, `ffmpeg`, `osascript`, external crawler scripts) work
/// identically when the `.app` is launched from Finder/Launchpad.
pub fn apply_gui_safe_env(cmd: &mut Command) {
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

    cmd.env("PYTHONUTF8", "1");
    cmd.env("PYTHONIOENCODING", "utf-8");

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
        let expanded = expand_tilde("~/Music/LyricsX");
        if let Some(home) = home_dir() {
            assert_eq!(expanded, home.join("Music/LyricsX"));
        }
        assert_eq!(expand_tilde("/tmp/foo"), PathBuf::from("/tmp/foo"));
    }
}

//! Shell-side settings: how Asumi looks, sounds, and presents herself.
//!
//! These are the settings that belong to the desktop shell rather than to the
//! agent. Anything about the model, the persona, or skills lives in the
//! engine's own settings document and is edited in the engine's UI; nothing is
//! duplicated here.
//!
//! The store is a small JSON file in the app's config directory, so it is
//! shared by the tray, the pet window, and the settings window, and survives
//! restarts.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// How Asumi enters and leaves the screen. There is no top-right peek: the
/// sprite form is anchored to the bottom-right corner.
pub const APPEARANCES: [&str; 2] = ["fade", "peek-bottom"];

/// Whether and how long Asumi stays on screen.
pub const PRESENCES: [&str; 3] = ["always", "ghost", "hidden"];

/// Which engine voices Asumi.
pub const VOICE_BACKENDS: [&str; 2] = ["asumi", "system"];

/// What the pet is wearing: the chibi sticker, or the layered game sprite.
pub const PET_FORMS: [&str; 2] = ["sd", "tachie"];

/// Resolution packs shipped in the bundle (unified on high-res `z1`).
pub const SPRITE_PACKS: [&str; 1] = ["z1"];

/// How a sprite body is chosen for each appearance.
pub const SPRITE_MODES: [&str; 3] = ["fixed", "subset", "all"];

/// Settings window visual theme preference.
pub const SETTINGS_THEMES: [&str; 3] = ["system", "light", "dark"];

/// Quick Chat popup layout modes.
pub const QUICK_CHAT_LAYOUTS: [&str; 2] = ["beside-pet", "spotlight"];

/// Quick Chat LLM provider options.
pub const CHAT_PROVIDERS: [&str; 4] = ["auto", "deepseek", "gemini", "openai"];

/// Known external agent desktop applications that Asumi can launch.
pub const KNOWN_HARNESSES: [&str; 3] = [
    "DeepSeek Harness Uncensored",
    "DeepSeek Harness",
    "Antigravity",
];

/// One discovered (or user-selected) external agent workbench application.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredHarness {
    pub name: String,
    pub path: String,
}

static HARNESS_CACHE: Mutex<Option<Vec<DiscoveredHarness>>> = Mutex::new(None);

/// Pure-Rust parser for Windows `.lnk` (`[MS-SHLLINK]`) files extracting the
/// local target path from `LinkInfo` (preferring UTF-16LE `LocalBasePathOffsetUnicode`).
pub fn parse_lnk_target_path(bytes: &[u8]) -> Option<PathBuf> {
    // ShellLinkHeader is 76 bytes (0x4C) starting with header size 0x0000004C.
    if bytes.len() < 76 {
        return None;
    }
    let header_size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if header_size != 0x4C {
        return None;
    }
    let link_flags = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    let has_id_list = (link_flags & 0x01) != 0;
    let has_link_info = (link_flags & 0x02) != 0;
    if !has_link_info {
        return None;
    }

    let mut pos = 76usize;
    if has_id_list {
        if pos + 2 > bytes.len() {
            return None;
        }
        let id_list_size = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos = pos.checked_add(2 + id_list_size)?;
    }

    // LinkInfo header is at least 28 bytes.
    if pos + 28 > bytes.len() {
        return None;
    }
    let link_info_size =
        u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
    let link_info_header_size =
        u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]])
            as usize;
    let link_info_flags =
        u32::from_le_bytes([bytes[pos + 8], bytes[pos + 9], bytes[pos + 10], bytes[pos + 11]]);
    let info_end = pos.saturating_add(link_info_size).min(bytes.len());
    if (link_info_flags & 0x01) == 0 {
        return None;
    }

    // Prefer Unicode path when LinkInfoHeaderSize >= 0x24 (36 bytes).
    if link_info_header_size >= 0x24 && pos + 32 <= info_end {
        let uni_off = u32::from_le_bytes([
            bytes[pos + 28],
            bytes[pos + 29],
            bytes[pos + 30],
            bytes[pos + 31],
        ]) as usize;
        if uni_off > 0 && pos + uni_off + 2 <= info_end {
            let mut u16s = Vec::new();
            let mut cur = pos + uni_off;
            while cur + 1 < info_end {
                let code = u16::from_le_bytes([bytes[cur], bytes[cur + 1]]);
                if code == 0 {
                    break;
                }
                u16s.push(code);
                cur += 2;
            }
            if !u16s.is_empty() {
                let s = String::from_utf16_lossy(&u16s).trim().to_string();
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
        }
    }

    // Fallback: ANSI/GBK LocalBasePathOffset at +16.
    let ansi_off = u32::from_le_bytes([
        bytes[pos + 16],
        bytes[pos + 17],
        bytes[pos + 18],
        bytes[pos + 19],
    ]) as usize;
    if ansi_off > 0 && pos + ansi_off < info_end {
        let slice = &bytes[pos + ansi_off..info_end];
        let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let raw = &slice[..nul];
        let text = match std::str::from_utf8(raw) {
            Ok(s) => s.trim().to_string(),
            Err(_) => encoding_rs::GB18030.decode(raw).0.trim().to_string(),
        };
        if !text.is_empty() {
            return Some(PathBuf::from(text));
        }
    }
    None
}

/// Resolve a Windows `.lnk` shortcut (or directory containing a single workbench `.exe`)
/// to its actual launchable executable path.
#[cfg(target_os = "windows")]
pub fn resolve_windows_shortcut_or_path(path: &std::path::Path) -> Option<PathBuf> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "lnk" && path.is_file() {
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(target) = parse_lnk_target_path(&bytes) {
                if target.is_file() {
                    return Some(target);
                }
            }
        }
        // Fallback via WScript.Shell when `.lnk` omits LinkInfo.
        let script = r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $sh = New-Object -ComObject WScript.Shell; $s = $sh.CreateShortcut($env:ASUMI_LNK_PATH); if ($s.TargetPath) { Write-Output $s.TargetPath }"#;
        if let Ok(out) = crate::paths::powershell_command()
            .args(["-Command", script])
            .env("ASUMI_LNK_PATH", path)
            .output()
        {
            if out.status.success() {
                let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !raw.is_empty() {
                    let target = PathBuf::from(raw);
                    if target.is_file() {
                        return Some(target);
                    }
                }
            }
        }
        return Some(path.to_path_buf());
    }
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        // If user pointed at an install folder, find its primary `.exe`.
        let dir_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut fallback = None;
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let e = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if e != "exe" {
                    continue;
                }
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if stem.contains("unins") || stem.contains("update") || stem.contains("setup") {
                    continue;
                }
                if !dir_name.is_empty() && stem.contains(&dir_name) {
                    return Some(p);
                }
                if fallback.is_none() {
                    fallback = Some(p);
                }
            }
        }
        return fallback;
    }
    None
}

#[cfg(target_os = "windows")]
fn collect_start_menu_lnk_files(dir: &std::path::Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_start_menu_lnk_files(&p, depth - 1, out);
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

fn match_known_harness_name(stem: &str) -> Option<&'static str> {
    let lower = stem.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains("uninstall") || lower.contains("卸载") {
        return None;
    }
    for &known in &KNOWN_HARNESSES {
        let kl = known.to_ascii_lowercase();
        if lower == kl || lower == kl.replace(' ', "") || lower == kl.replace(' ', "-") {
            return Some(known);
        }
    }
    None
}

/// Normalize a user-picked executable / `.app` stem into a canonical known
/// workbench name when recognized, or keep the trimmed stem as-is.
pub fn canonical_harness_name(stem: &str) -> String {
    let trimmed = stem.trim();
    if let Some(known) = match_known_harness_name(trimmed) {
        return known.to_string();
    }
    if trimmed.is_empty() {
        "自定义工作台".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(target_os = "windows")]
fn find_windows_harness_in_dirs(name: &str) -> Option<PathBuf> {
    let compact = name.replace(' ', "");
    let slug = name.to_ascii_lowercase().replace(' ', "-");
    let mut dirs = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(&local).join("Programs");
        dirs.push(base.join(name));
        dirs.push(base.join(&compact));
        dirs.push(base.join(&slug));
        dirs.push(PathBuf::from(&local).join(name));
    }
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(pf) = std::env::var(env_key) {
            dirs.push(PathBuf::from(&pf).join(name));
            dirs.push(PathBuf::from(&pf).join(&compact));
        }
    }
    // Check common root install folders across mounted drives (e.g. D:\DSHU, D:\Antigravity).
    for letter in b'C'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if !root.is_dir() {
            continue;
        }
        dirs.push(root.join(name));
        dirs.push(root.join(&compact));
        if name == "DeepSeek Harness Uncensored" {
            dirs.push(root.join("DSHU"));
        } else if name == "DeepSeek Harness" {
            dirs.push(root.join("DSH"));
        }
    }
    for dir in dirs {
        for exe_name in [
            format!("{name}.exe"),
            format!("{compact}.exe"),
            format!("{slug}.exe"),
        ] {
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn scan_windows_harnesses() -> Vec<DiscoveredHarness> {
    let mut found: Vec<DiscoveredHarness> = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    // 1. Start Menu Programs (Windows' equivalent of macOS `/Applications` + `~/Applications`).
    let mut lnks = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        let user_sm = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs");
        collect_start_menu_lnk_files(&user_sm, 3, &mut lnks);
    }
    if let Ok(progdata) = std::env::var("ProgramData") {
        let sys_sm = PathBuf::from(progdata).join(r"Microsoft\Windows\Start Menu\Programs");
        collect_start_menu_lnk_files(&sys_sm, 3, &mut lnks);
    }
    for lnk in lnks {
        let stem = lnk.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if let Some(known) = match_known_harness_name(stem) {
            if !seen_names.contains(known) {
                if let Some(target) = resolve_windows_shortcut_or_path(&lnk) {
                    if target.is_file() {
                        seen_names.insert(known.to_string());
                        found.push(DiscoveredHarness {
                            name: known.to_string(),
                            path: target.to_string_lossy().to_string(),
                        });
                    }
                }
            }
        }
    }

    // 2. Standard Program Files / LocalAppData\Programs / drive-root directories for any remaining known harnesses.
    for &known in &KNOWN_HARNESSES {
        if seen_names.contains(known) {
            continue;
        }
        if let Some(exe) = find_windows_harness_in_dirs(known) {
            seen_names.insert(known.to_string());
            found.push(DiscoveredHarness {
                name: known.to_string(),
                path: exe.to_string_lossy().to_string(),
            });
        }
    }

    // Order by KNOWN_HARNESSES priority.
    found.sort_by_key(|h| {
        KNOWN_HARNESSES
            .iter()
            .position(|&k| k == h.name)
            .unwrap_or(usize::MAX)
    });
    found
}

/// Locate an installed Windows `.exe` for a known external Harness desktop app.
#[cfg(target_os = "windows")]
pub fn find_windows_harness_exe(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(hit) = discovered_harnesses()
        .into_iter()
        .find(|h| h.name.eq_ignore_ascii_case(trimmed))
    {
        let p = PathBuf::from(&hit.path);
        if p.is_file() {
            return Some(p);
        }
    }
    find_windows_harness_in_dirs(trimmed)
}

/// Scan OS application locations (macOS `/Applications` & `~/Applications`;
/// Windows Start Menu shortcuts + standard program folders across drives) for
/// installed supported Harnesses. Cached in memory for snappy Settings opens.
pub fn discovered_harnesses() -> Vec<DiscoveredHarness> {
    if let Ok(guard) = HARNESS_CACHE.lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }
    let result = {
        #[cfg(target_os = "macos")]
        {
            let mut out = Vec::new();
            for &name in &KNOWN_HARNESSES {
                let bundle = format!("{name}.app");
                let sys = PathBuf::from("/Applications").join(&bundle);
                if sys.exists() {
                    out.push(DiscoveredHarness {
                        name: name.to_string(),
                        path: sys.to_string_lossy().to_string(),
                    });
                    continue;
                }
                if let Some(home) = crate::paths::home_dir() {
                    let usr = home.join("Applications").join(&bundle);
                    if usr.exists() {
                        out.push(DiscoveredHarness {
                            name: name.to_string(),
                            path: usr.to_string_lossy().to_string(),
                        });
                    }
                }
            }
            out
        }
        #[cfg(target_os = "windows")]
        {
            scan_windows_harnesses()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Vec::new()
        }
    };
    if let Ok(mut guard) = HARNESS_CACHE.lock() {
        *guard = Some(result.clone());
    }
    result
}

/// Clear the cached harness scan so the next lookup re-scans disk.
pub fn refresh_harness_cache() {
    if let Ok(mut guard) = HARNESS_CACHE.lock() {
        *guard = None;
    }
}

/// Check whether an external Harness desktop app with `name` is installed.
pub fn harness_installed(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    discovered_harnesses()
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case(trimmed))
}

/// Names of auto-discovered Harnesses on this machine.
pub fn detected_harnesses() -> Vec<String> {
    discovered_harnesses().into_iter().map(|h| h.name).collect()
}

fn merge_harnesses(
    discovered: Vec<DiscoveredHarness>,
    custom: &[DiscoveredHarness],
    legacy_name: &str,
    legacy_path: &str,
) -> Vec<DiscoveredHarness> {
    let mut list = discovered;
    let mut upsert = |raw_name: &str, raw_path: &str| {
        let path = raw_path.trim();
        if path.is_empty() {
            return;
        }
        let p = PathBuf::from(path);
        if !p.exists() {
            return;
        }
        let label = if !raw_name.trim().is_empty() {
            canonical_harness_name(raw_name)
        } else {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            canonical_harness_name(stem)
        };
        if let Some(existing) = list.iter_mut().find(|h| h.name.eq_ignore_ascii_case(&label)) {
            existing.path = path.to_string();
        } else if !list.iter().any(|h| h.path.eq_ignore_ascii_case(path)) {
            list.push(DiscoveredHarness {
                name: label,
                path: path.to_string(),
            });
        }
    };

    for entry in custom {
        upsert(&entry.name, &entry.path);
    }
    if !legacy_path.trim().is_empty() {
        upsert(legacy_name, legacy_path);
    }
    list
}

/// Auto-discovered Harnesses merged with all valid user-browsed `custom_harnesses`
/// (and any legacy `dsh_app_path`).
pub fn effective_harnesses(current: &ShellSettings) -> Vec<DiscoveredHarness> {
    merge_harnesses(
        discovered_harnesses(),
        &current.custom_harnesses,
        &current.dsh_app,
        &current.dsh_app_path,
    )
}

/// Resolve any available workbench `(display_name, launch_path)` by name (case-insensitive).
pub fn resolve_harness_by_name(name: &str) -> Option<(String, PathBuf)> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let current = get();
    if let Some(hit) = effective_harnesses(&current)
        .into_iter()
        .find(|h| h.name.eq_ignore_ascii_case(trimmed))
    {
        return Some((hit.name, PathBuf::from(hit.path)));
    }
    None
}

/// Resolve the currently configured default primary workbench `(display_name, launch_path)`.
/// Returns `None` when no default primary workbench is selected (`dsh_app` is empty).
pub fn resolve_active_harness() -> Option<(String, PathBuf)> {
    let current = get();
    let name = current.dsh_app.trim();
    if name.is_empty() {
        return None;
    }
    if let Some(hit) = effective_harnesses(&current)
        .into_iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
    {
        return Some((hit.name, PathBuf::from(hit.path)));
    }
    let custom = current.dsh_app_path.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if p.exists() {
            return Some((name.to_string(), p));
        }
    }
    None
}

/// Short display label of the active workbench, or empty string when unconfigured.
pub fn effective_harness_label() -> String {
    resolve_active_harness()
        .map(|(name, _)| name)
        .unwrap_or_default()
}

const FILE: &str = "shell-settings.json";

/// One configured information source for periodic / on-demand digest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeedSource {
    /// Human-readable label, e.g. "Hacker News" or "DeepSeek Blog".
    pub name: String,
    /// Website, RSS/Atom feed, or social URL.
    pub url: String,
    /// Optional focus note, e.g. "关注 AI Agent 与 Rust 相关动态".
    pub note: String,
}

/// One model entry inside a managed provider (Cherry Studio style).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct ManagedModel {
    /// Model ID sent to the backend API (e.g. `deepseek-chat`, `gpt-4o`, `gemini-2.5-flash`).
    pub id: String,
    /// Human-friendly display name (defaults to `id` when empty).
    pub name: String,
}

/// One provider entry in the Unified Model Management list (Cherry Studio style).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct ManagedProvider {
    /// Unique provider ID (e.g. `deepseek`, `gemini`, `openai`, ..., or `custom_<slug>`).
    pub id: String,
    /// Display name shown in the provider list.
    pub name: String,
    /// Wire protocol: `"openai"` (OpenAI-compatible) or `"gemini"` (Google generateContent).
    pub protocol: String,
    /// API base URL (trailing `#` sends exact URL without appending `/chat/completions`).
    pub base_url: String,
    /// Explicit API key (if empty on built-in presets, env/DSH credential discovery still applies).
    pub api_key: String,
    /// Whether this provider is active in model selectors across Settings & Quick Chat.
    pub enabled: bool,
    /// True for built-in presets from `providers::PRESETS`; false for user-added custom providers.
    pub is_builtin: bool,
    /// Configured models under this provider.
    pub models: Vec<ManagedModel>,
}

/// Flattened selectable model item returned to Settings & Quick Chat dropdowns.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SelectableModelOption {
    /// Canonical reference `<provider_id>::<model_id>`.
    pub model_ref: String,
    pub provider_id: String,
    pub provider_name: String,
    pub protocol: String,
    pub model_id: String,
    pub model_name: String,
}

/// Persisted shell settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ShellSettings {
    /// Appearance module: `fade` | `peek-bottom`.
    pub appearance: String,
    /// Presence mode: `always` | `ghost` | `hidden`.
    pub presence: String,
    /// Voice for every script; empty means "pick by script".
    pub voice: String,
    /// Voice for kana text.
    pub voice_ja: String,
    /// Voice for Han text without kana.
    pub voice_zh: String,
    /// Voice for everything else.
    pub voice_en: String,
    /// When true the pet ignores the pointer, so clicks pass through to
    /// whatever is behind her. Turning it off is what lets the pet be dragged
    /// and right-clicked.
    pub click_through: bool,
    /// Whether the pet window floats above every other window.
    pub on_top: bool,
    /// Whether the pet follows the user across virtual desktops / Spaces.
    pub all_spaces: bool,
    /// When true the pet cannot be dragged; she stays where she is.
    pub no_move: bool,
    /// Saved top-left position of the pet in physical pixels. `None` means she
    /// is parked in the bottom-right corner and should follow the work area.
    pub pet_x: Option<i32>,
    /// See [`pet_x`].
    pub pet_y: Option<i32>,
    /// Voice backend: `asumi` (the cloned voice service) or `system` (`say`).
    pub voice_backend: String,
    /// Where the Asumi-TTS repository lives. Empty means "do not launch".
    pub tts_repo: String,
    /// Base URL of the voice service.
    pub tts_url: String,
    /// Start the service on first use instead of requiring it to be running.
    pub tts_lazy_start: bool,
    /// Interpreter used to start the service.
    pub tts_python: String,
    /// Speech rate: the service's `length`, where >1 is slower.
    pub tts_length: f64,
    /// Base URL of the Asumi-RVC AI singing backend (e.g. `http://127.0.0.1:5050` or `http://os-cw-pc:5050`).
    /// When empty on upgrade from an older settings file, automatically derives the host from `tts_url`.
    pub rvc_url: String,
    /// Default RVC `.pth` voice model filename (e.g. `asumi.pth`).
    pub rvc_model: String,
    /// Default FAISS feature retrieval strength (`0.0..=1.0`).
    pub rvc_index_rate: f32,
    /// Automatically adapt octave/pitch to Asumi's singing comfort range.
    pub rvc_auto_pitch: bool,
    /// Manual semitone pitch shift (`-24..=24`) when `rvc_auto_pitch` is false.
    pub rvc_pitch: i32,
    /// Automatically separate lead vocals and instrumental before conversion.
    pub rvc_separate: bool,
    /// Conversion quality preset: `fast` (DirectML MDX-Net + RVC) or `hq` (+ QC Auto + GAME Pitchfix + Orig Patch).
    pub rvc_quality: String,
    /// Persistent cover library storage format: `m4a` (AAC 256k/160k, default), `flac` (lossless), or `wav` (uncompressed).
    pub rvc_audio_format: String,
    /// When dragging audio files onto the pet, open the Singing Studio pre-loaded with the track.
    pub drop_audio_to_sing: bool,
    /// Which form the pet wears: `sd` (the chibi sticker) or `tachie` (the
    /// layered game sprite).
    pub pet_form: String,
    /// Where the layered sprite art lives. Empty means `<repo>/assets`.
    pub sprite_root: String,
    /// Resolution pack to load for the sprite form: `no` | `z1` | `z2` | `fa`.
    pub sprite_pack: String,
    /// How a body is chosen for each appearance: `fixed` | `subset` | `all`.
    pub sprite_mode: String,
    /// The one body loaded in `fixed` mode.
    pub sprite_body: String,
    /// The bodies eligible in `subset` mode.
    pub sprite_bodies: Vec<String>,
    /// macOS Shortcuts the agent is allowed to run, by name.
    pub shortcuts: Vec<String>,
    /// Shell scripts the agent is allowed to run, as absolute paths.
    pub scripts: Vec<String>,
    /// Local port for the Streamable HTTP MCP server (`127.0.0.1:<port>/mcp`).
    pub mcp_port: u16,
    /// When true, `asumi_say` speaks even long replies (replaces `/asumi`).
    pub force_speak: bool,
    /// Default primary external agent app opened by double-click / tray left-click / handoff.
    pub dsh_app: String,
    /// Resolved executable / `.app` path of the default primary workbench.
    pub dsh_app_path: String,
    /// Additional user-browsed workbench applications (persisted across restarts).
    pub custom_harnesses: Vec<DiscoveredHarness>,
    /// Directory containing ambient/character audio files. Empty means `<repo>/assets/audio`.
    pub audio_dir: String,
    /// Default playback volume for `audio.rs` (0.05..=2.0).
    pub audio_volume: f32,
    /// Configured information sources for Asumi's digest skill.
    pub feeds: Vec<FeedSource>,
    /// Enable gentle local startup greetings & late-night rest reminders.
    pub companion_reminders: bool,
    /// Independently toggle periodic stretch / water reminders.
    pub stretch_reminder_enabled: bool,
    /// Interval in minutes for stretch reminders (`5..=720`, default `60`).
    pub stretch_interval_mins: u64,
    /// Independently toggle scheduled fullscreen `asumi_look` interaction.
    pub auto_look_enabled: bool,
    /// Base interval in minutes for scheduled `asumi_look` (`5..=1440`, default `120` = 2h).
    pub auto_look_interval_mins: u64,
    /// Enable uniform random offset around `auto_look_interval_mins`.
    pub auto_look_jitter_enabled: bool,
    /// Random offset span (± minutes) for scheduled `asumi_look` (`0..=360`, default `10`).
    pub auto_look_jitter_mins: u64,
    /// Copy a ready-to-paste DSH prompt when files are dropped onto Asumi.
    pub inbox_auto_copy: bool,
    /// Unix day (`secs / 86400`) when Asumi first met the user, for companionship day count.
    pub first_met_day: u64,
    /// Subtitle backdrop hex color, e.g. `#180c2e`.
    pub caption_bg_color: String,
    /// Subtitle backdrop opacity (`0.0` = transparent, `1.0` = opaque).
    pub caption_bg_opacity: f32,
    /// Enable official Gemini API multimodal audio listening in `asumi_music_analyze`.
    pub gemini_enable_audio: bool,
    /// Optional official Gemini API Key (if empty, falls back to env / DSH `.credentials.yaml`).
    pub gemini_api_key: String,
    /// Gemini model id used for multimodal audio listening, e.g. `gemini-2.5-flash`.
    pub gemini_audio_model: String,
    /// When launching Antigravity, inject scoped local proxy env vars (matching `antigravity-proxy-macos.command`).
    pub agy_inject_proxy: bool,
    /// Optional explicit local proxy port for Antigravity launch (e.g. `7890`); empty = auto-detect.
    pub agy_proxy_port: String,
    /// Settings UI color theme: `system` | `light` | `dark`.
    pub settings_theme: String,
    /// Pet window overall opacity (`0.15..=1.0`).
    pub pet_opacity: f64,
    /// Pet window scale multiplier (`0.65..=1.35`).
    pub pet_scale: f64,
    /// Require holding `Shift` while left-dragging to move the pet window.
    pub shift_drag: bool,
    /// Manual quiet mode: mutes TTS playback and proactive reminders.
    pub quiet_mode: bool,
    /// Automatically enter quiet mode while a fullscreen app is frontmost.
    pub auto_quiet_fullscreen: bool,
    /// Automatic outfit schedule: `08:00–20:00` school uniform, `20:00–08:00` casual wear.
    pub outfit_schedule: bool,
    /// Automatically wear cat-ear headphones (`headphone` / `cloth4`) while music is playing.
    pub music_headphones: bool,
    /// Show synced desktop lyrics capsule above the pet while music plays.
    pub desktop_lyrics: bool,
    /// Open Quick Chat immediately when files are dragged onto the pet.
    pub drop_to_chat: bool,
    /// Enable rich DSH / DSHU agent event linkage on the pet.
    pub agent_link_enabled: bool,
    /// Global shortcut to toggle the Quick Chat window (default `CommandOrControl+E`).
    pub hotkey_quick_chat: String,
    /// Global shortcut to capture the screen and open Quick Chat (`CommandOrControl+Shift+E`).
    pub hotkey_look_screen: String,
    /// Quick Chat layout: `beside-pet` | `spotlight`.
    pub quick_chat_layout: String,
    /// Speak Quick Chat replies aloud via Asumi-TTS when not in quiet mode.
    pub quick_chat_voice: bool,
    /// Quick Chat LLM provider preset id (see `crate::providers::PRESETS`).
    pub chat_provider: String,
    /// Optional custom OpenAI-compatible API base URL for Quick Chat.
    pub chat_api_base: String,
    /// Optional explicit API Key for Quick Chat (empty = auto-discover DSH/Gemini credentials).
    pub chat_api_key: String,
    /// Optional explicit model name for Quick Chat.
    pub chat_model: String,
    /// Automatically generate a concise session title after the first Quick Chat reply.
    pub chat_auto_title: bool,
    /// Cherry-Studio-style unified provider & model registry.
    pub model_providers: Vec<ManagedProvider>,
    /// Internal one-time migration marker for legacy `v0.2.0` chat/audio model fields.
    pub models_migrated_v1: bool,
    /// Active Quick Chat model reference (`"auto"` or `"<provider_id>::<model_id>"`).
    pub active_chat_model: String,
    /// Vision / screen-look model reference (`"follow_chat"` or `"<provider_id>::<model_id>"`).
    pub vision_model: String,
    /// Audio / music appreciation model reference (`"follow_chat"` or `"<provider_id>::<model_id>"`).
    pub audio_model: String,
    /// Enable sending compressed audio clips to the selected backend model for music appreciation.
    pub enable_audio_model: bool,
    /// WebDAV server base URL (e.g. `https://dav.jianguoyun.com/dav/`).
    pub webdav_url: String,
    /// WebDAV login username / email.
    pub webdav_user: String,
    /// Remote directory path on WebDAV (default `/Asumi-Agent`).
    pub webdav_path: String,
    /// Maximum number of cloud backup archives to keep (`0` = unlimited).
    pub webdav_max_backups: u32,
    /// Automatic WebDAV backup interval in minutes (`0` = manual only).
    pub webdav_auto_interval_mins: u64,
    /// Include user-imported custom wallpapers in backup archives.
    pub backup_include_wallpapers: bool,
    /// Enable full-bleed Asumi theme wallpapers in DSH/DSHU and Antigravity.
    pub bg_enabled: bool,
    /// Enable click-through hardware backdrop overlay tracking Antigravity's working window.
    pub agy_bg_overlay: bool,
    /// Background selection mode: `all` | `subset` | `fixed`.
    pub bg_mode: String,
    /// Active fixed background ID when `bg_mode == "fixed"`.
    pub bg_fixed: String,
    /// Selected background IDs when `bg_mode == "subset"`.
    pub bg_subset: Vec<String>,
    /// Wallpaper visibility strength (`0.08..=0.75`).
    pub bg_opacity: f64,
    /// Optional subtle wallpaper blur in px (`0.0..=12.0`).
    pub bg_blur: f64,
    /// Automatic random rotation interval in seconds (`0` = manual/startup only).
    pub bg_interval_secs: u64,
}

impl Default for ShellSettings {
    fn default() -> Self {
        let first_discovered = discovered_harnesses().into_iter().next();
        let (default_harness, default_harness_path) = match first_discovered {
            Some(h) => (h.name, h.path),
            None => (String::new(), String::new()),
        };
        Self {
            appearance: "fade".to_string(),
            presence: "always".to_string(),
            voice: crate::voice::default_voice_all(),
            voice_ja: crate::voice::default_voice("ja"),
            voice_zh: crate::voice::default_voice("zh"),
            voice_en: crate::voice::default_voice("en"),
            click_through: false,
            on_top: true,
            all_spaces: true,
            no_move: false,
            pet_x: None,
            pet_y: None,
            voice_backend: "asumi".to_string(),
            tts_repo: String::new(),
            tts_url: "http://127.0.0.1:8077".to_string(),
            tts_lazy_start: true,
            tts_python: "python3".to_string(),
            tts_length: 1.0,
            rvc_url: String::new(),
            rvc_model: "asumi.pth".to_string(),
            rvc_index_rate: 0.75,
            rvc_auto_pitch: true,
            rvc_pitch: 0,
            rvc_separate: true,
            rvc_quality: "fast".to_string(),
            rvc_audio_format: "m4a".to_string(),
            drop_audio_to_sing: true,
            pet_form: "sd".to_string(),
            sprite_root: String::new(),
            sprite_pack: "z1".to_string(),
            sprite_mode: "all".to_string(),
            sprite_body: String::new(),
            sprite_bodies: Vec::new(),
            shortcuts: Vec::new(),
            scripts: Vec::new(),
            mcp_port: crate::mcp::DEFAULT_PORT,
            force_speak: false,
            dsh_app: default_harness,
            dsh_app_path: default_harness_path,
            custom_harnesses: Vec::new(),
            audio_dir: String::new(),
            audio_volume: 0.8,
            feeds: Vec::new(),
            companion_reminders: true,
            stretch_reminder_enabled: true,
            stretch_interval_mins: 60,
            auto_look_enabled: false,
            auto_look_interval_mins: 120,
            auto_look_jitter_enabled: true,
            auto_look_jitter_mins: 10,
            inbox_auto_copy: true,
            first_met_day: 0,
            caption_bg_color: "#180c2e".to_string(),
            caption_bg_opacity: 0.76,
            gemini_enable_audio: true,
            gemini_api_key: String::new(),
            gemini_audio_model: "gemini-2.5-flash".to_string(),
            agy_inject_proxy: false,
            agy_proxy_port: String::new(),
            settings_theme: "dark".to_string(),
            pet_opacity: 1.0,
            pet_scale: 1.0,
            shift_drag: false,
            quiet_mode: false,
            auto_quiet_fullscreen: true,
            outfit_schedule: true,
            music_headphones: true,
            desktop_lyrics: true,
            drop_to_chat: true,
            agent_link_enabled: true,
            hotkey_quick_chat: "CommandOrControl+E".to_string(),
            hotkey_look_screen: "CommandOrControl+Shift+E".to_string(),
            quick_chat_layout: "beside-pet".to_string(),
            quick_chat_voice: true,
            chat_provider: "auto".to_string(),
            chat_api_base: String::new(),
            chat_api_key: String::new(),
            chat_model: String::new(),
            chat_auto_title: true,
            model_providers: Vec::new(),
            models_migrated_v1: false,
            active_chat_model: "auto".to_string(),
            vision_model: "follow_chat".to_string(),
            audio_model: "follow_chat".to_string(),
            enable_audio_model: true,
            webdav_url: String::new(),
            webdav_user: String::new(),
            webdav_path: "/Asumi-Agent".to_string(),
            webdav_max_backups: 10,
            webdav_auto_interval_mins: 0,
            backup_include_wallpapers: false,
            bg_enabled: true,
            agy_bg_overlay: true,
            bg_mode: "all".to_string(),
            bg_fixed: "bg-1.webp".to_string(),
            bg_subset: Vec::new(),
            bg_opacity: 0.36,
            bg_blur: 1.5,
            bg_interval_secs: 300,
        }
    }
}

impl ShellSettings {
    /// Clamp free-form values, so a hand-edited file cannot put the shell in a
    /// state no surface can select its way out of.
    fn normalized(mut self) -> Self {
        if !APPEARANCES.contains(&self.appearance.as_str()) {
            self.appearance = ShellSettings::default().appearance;
        }
        if !PRESENCES.contains(&self.presence.as_str()) {
            self.presence = ShellSettings::default().presence;
        }
        if !VOICE_BACKENDS.contains(&self.voice_backend.as_str()) {
            self.voice_backend = ShellSettings::default().voice_backend;
        }
        if !PET_FORMS.contains(&self.pet_form.as_str()) {
            self.pet_form = ShellSettings::default().pet_form;
        }
        if !SPRITE_PACKS.contains(&self.sprite_pack.as_str()) {
            self.sprite_pack = ShellSettings::default().sprite_pack;
        }
        if !SPRITE_MODES.contains(&self.sprite_mode.as_str()) {
            self.sprite_mode = ShellSettings::default().sprite_mode;
        }
        // A rate outside this range is a hand-edit mistake; clamp rather than
        // let it reach the model.
        self.tts_length = self.tts_length.clamp(0.5, 2.0);
        self.rvc_url = self.rvc_url.trim().trim_end_matches('/').to_string();
        if self.rvc_url.is_empty() {
            self.rvc_url = derive_rvc_url_from_tts(&self.tts_url);
        }
        self.rvc_model = self.rvc_model.trim().to_string();
        if self.rvc_model.is_empty() {
            self.rvc_model = "asumi.pth".to_string();
        }
        self.rvc_index_rate = if self.rvc_index_rate.is_finite() {
            self.rvc_index_rate.clamp(0.0, 1.0)
        } else {
            0.75
        };
        self.rvc_pitch = self.rvc_pitch.clamp(-24, 24);
        if !matches!(self.rvc_quality.as_str(), "fast" | "hq") {
            self.rvc_quality = "fast".to_string();
        }
        let fmt_lower = self.rvc_audio_format.trim().to_ascii_lowercase();
        self.rvc_audio_format = match fmt_lower.as_str() {
            "m4a" | "flac" | "wav" => fmt_lower,
            _ => "m4a".to_string(),
        };
        if self.mcp_port == 0 {
            self.mcp_port = crate::mcp::DEFAULT_PORT;
        }
        // Sanitize persisted custom workbenches (drop missing paths, deduplicate by name).
        let mut clean_custom: Vec<DiscoveredHarness> = Vec::new();
        for entry in std::mem::take(&mut self.custom_harnesses) {
            let path = entry.path.trim().to_string();
            if path.is_empty() || !PathBuf::from(&path).exists() {
                continue;
            }
            let name = if !entry.name.trim().is_empty() {
                canonical_harness_name(&entry.name)
            } else {
                let stem = PathBuf::from(&path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                canonical_harness_name(&stem)
            };
            if let Some(existing) = clean_custom
                .iter_mut()
                .find(|h| h.name.eq_ignore_ascii_case(&name))
            {
                existing.path = path;
            } else {
                clean_custom.push(DiscoveredHarness { name, path });
            }
        }
        self.custom_harnesses = clean_custom;

        // Migrate any valid legacy `dsh_app_path` into `custom_harnesses` so switching
        // the default primary workbench never loses a user-browsed executable.
        self.dsh_app = self.dsh_app.trim().to_string();
        self.dsh_app_path = self.dsh_app_path.trim().to_string();
        let installed = discovered_harnesses();
        if !self.dsh_app_path.is_empty() && PathBuf::from(&self.dsh_app_path).exists() {
            let mig_name = if !self.dsh_app.is_empty() {
                canonical_harness_name(&self.dsh_app)
            } else {
                let stem = PathBuf::from(&self.dsh_app_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                canonical_harness_name(&stem)
            };
            let matches_discovered = installed.iter().any(|h| {
                h.name.eq_ignore_ascii_case(&mig_name)
                    && h.path.eq_ignore_ascii_case(&self.dsh_app_path)
            });
            let already_custom = self
                .custom_harnesses
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case(&mig_name));
            if !matches_discovered && !already_custom {
                self.custom_harnesses.push(DiscoveredHarness {
                    name: mig_name,
                    path: self.dsh_app_path.clone(),
                });
            }
        }

        // Normalize default primary workbench (`dsh_app` / `dsh_app_path`):
        // - Explicitly empty `dsh_app` stays empty ("不设默认").
        // - Non-empty `dsh_app` resolves against merged discovered + custom workbenches,
        //   falling back to the first available workbench if the previous one was uninstalled.
        let available = merge_harnesses(installed, &self.custom_harnesses, "", "");
        if self.dsh_app.is_empty() {
            self.dsh_app_path.clear();
        } else if let Some(matched) = available
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(&self.dsh_app))
        {
            self.dsh_app = matched.name.clone();
            self.dsh_app_path = matched.path.clone();
        } else if let Some(first) = available.into_iter().next() {
            self.dsh_app = first.name;
            self.dsh_app_path = first.path;
        } else {
            self.dsh_app.clear();
            self.dsh_app_path.clear();
        }
        self.audio_volume = self.audio_volume.clamp(0.05, 2.0);
        self.caption_bg_opacity = self.caption_bg_opacity.clamp(0.0, 1.0);
        if !is_hex_color(&self.caption_bg_color) {
            self.caption_bg_color = "#180c2e".to_string();
        }
        if self.gemini_audio_model.trim().is_empty() {
            self.gemini_audio_model = "gemini-2.5-flash".to_string();
        }
        if !SETTINGS_THEMES.contains(&self.settings_theme.as_str()) {
            self.settings_theme = "dark".to_string();
        }
        self.pet_opacity = if self.pet_opacity.is_finite() {
            self.pet_opacity.clamp(0.15, 1.0)
        } else {
            1.0
        };
        self.pet_scale = if self.pet_scale.is_finite() {
            self.pet_scale.clamp(0.45, 2.0)
        } else {
            1.0
        };
        if !QUICK_CHAT_LAYOUTS.contains(&self.quick_chat_layout.as_str()) {
            self.quick_chat_layout = "beside-pet".to_string();
        }
        if !crate::providers::is_valid_id(&self.chat_provider) {
            self.chat_provider = "auto".to_string();
        }
        self.webdav_url = self.webdav_url.trim().to_string();
        self.webdav_user = self.webdav_user.trim().to_string();
        let clean_dav_path = self.webdav_path.trim().to_string();
        self.webdav_path = if clean_dav_path.is_empty() {
            "/Asumi-Agent".to_string()
        } else if clean_dav_path.starts_with('/') {
            clean_dav_path
        } else {
            format!("/{clean_dav_path}")
        };
        self.webdav_max_backups = self.webdav_max_backups.min(100);
        self.webdav_auto_interval_mins = self.webdav_auto_interval_mins.min(10080);
        if !matches!(self.bg_mode.as_str(), "all" | "subset" | "fixed") {
            self.bg_mode = "all".to_string();
        }
        self.bg_fixed = migrate_builtin_bg_id(&self.bg_fixed);
        for item in &mut self.bg_subset {
            *item = migrate_builtin_bg_id(item);
        }
        self.bg_opacity = if self.bg_opacity.is_finite() {
            self.bg_opacity.clamp(0.08, 0.75)
        } else {
            0.36
        };
        self.bg_blur = if self.bg_blur.is_finite() {
            self.bg_blur.clamp(0.0, 12.0)
        } else {
            1.5
        };
        self.bg_interval_secs = self.bg_interval_secs.min(3600);
        self.hotkey_quick_chat = self.hotkey_quick_chat.trim().to_string();
        self.hotkey_look_screen = self.hotkey_look_screen.trim().to_string();
        self.chat_api_base = self.chat_api_base.trim().to_string();
        self.chat_api_key = self.chat_api_key.trim().to_string();
        self.chat_model = self.chat_model.trim().to_string();
        self.agy_proxy_port = self.agy_proxy_port.trim().to_string();
        self.feeds.retain(|f| !f.url.trim().is_empty());
        self.stretch_interval_mins = if self.stretch_interval_mins == 0 {
            60
        } else {
            self.stretch_interval_mins.clamp(5, 720)
        };
        self.auto_look_interval_mins = if self.auto_look_interval_mins == 0 {
            120
        } else {
            self.auto_look_interval_mins.clamp(5, 1440)
        };
        self.auto_look_jitter_mins = self.auto_look_jitter_mins.min(360);
        self.normalize_and_migrate_models();
        self
    }

    fn normalize_and_migrate_models(&mut self) {
        if !self.models_migrated_v1 && self.model_providers.is_empty() {
            // Seed built-in presets (excluding `"auto"` and `"custom"`).
            for preset in crate::providers::PRESETS {
                if preset.id == "auto" || preset.id == "custom" {
                    continue;
                }
                let models = preset
                    .models
                    .iter()
                    .map(|m| ManagedModel {
                        id: (*m).to_string(),
                        name: (*m).to_string(),
                    })
                    .collect();
                let default_enabled = matches!(preset.id, "deepseek" | "gemini" | "openai");
                self.model_providers.push(ManagedProvider {
                    id: preset.id.to_string(),
                    name: preset.name.to_string(),
                    protocol: preset.protocol.to_string(),
                    base_url: preset.default_base_url.to_string(),
                    api_key: String::new(),
                    enabled: default_enabled,
                    is_builtin: true,
                    models,
                });
            }

            // Migrate legacy audio toggle & key/model if present.
            self.enable_audio_model = self.gemini_enable_audio;
            let legacy_gem_key = self.gemini_api_key.trim().to_string();
            let legacy_gem_model = self.gemini_audio_model.trim().to_string();
            if !legacy_gem_key.is_empty() {
                if let Some(gem) = self.model_providers.iter_mut().find(|p| p.id == "gemini") {
                    gem.api_key = legacy_gem_key;
                    gem.enabled = true;
                    if !legacy_gem_model.is_empty()
                        && !gem.models.iter().any(|m| m.id == legacy_gem_model)
                    {
                        gem.models.insert(
                            0,
                            ManagedModel {
                                id: legacy_gem_model.clone(),
                                name: legacy_gem_model.clone(),
                            },
                        );
                    }
                    if self.audio_model.trim().is_empty() || self.audio_model == "follow_chat" {
                        let target_m = if !legacy_gem_model.is_empty() {
                            legacy_gem_model
                        } else {
                            "gemini-2.5-flash".to_string()
                        };
                        self.audio_model = format!("gemini::{target_m}");
                    }
                }
            }

            // Migrate legacy chat provider/key/base/model if configured.
            let legacy_prov = self.chat_provider.trim().to_string();
            let legacy_base = self.chat_api_base.trim().to_string();
            let legacy_key = self.chat_api_key.trim().to_string();
            let legacy_model = self.chat_model.trim().to_string();
            if legacy_prov != "auto" && legacy_prov != "custom" && !legacy_prov.is_empty() {
                if let Some(p) = self
                    .model_providers
                    .iter_mut()
                    .find(|item| item.id == legacy_prov)
                {
                    p.enabled = true;
                    if !legacy_base.is_empty() {
                        p.base_url = legacy_base;
                    }
                    if !legacy_key.is_empty() {
                        p.api_key = legacy_key;
                    }
                    let chosen_model = if !legacy_model.is_empty() {
                        if !p.models.iter().any(|m| m.id == legacy_model) {
                            p.models.insert(
                                0,
                                ManagedModel {
                                    id: legacy_model.clone(),
                                    name: legacy_model.clone(),
                                },
                            );
                        }
                        legacy_model
                    } else {
                        p.models
                            .first()
                            .map(|m| m.id.clone())
                            .unwrap_or_default()
                    };
                    if !chosen_model.is_empty()
                        && (self.active_chat_model.trim().is_empty()
                            || self.active_chat_model == "auto")
                    {
                        self.active_chat_model = format!("{}::{chosen_model}", p.id);
                    }
                }
            } else if legacy_prov == "custom" || !legacy_key.is_empty() || !legacy_base.is_empty() {
                let chosen_model = if !legacy_model.is_empty() {
                    legacy_model
                } else {
                    "deepseek-chat".to_string()
                };
                let chosen_base = if !legacy_base.is_empty() {
                    legacy_base
                } else {
                    "https://api.deepseek.com".to_string()
                };
                self.model_providers.push(ManagedProvider {
                    id: "custom_migrated".to_string(),
                    name: "自定义服务".to_string(),
                    protocol: "openai".to_string(),
                    base_url: chosen_base,
                    api_key: legacy_key,
                    enabled: true,
                    is_builtin: false,
                    models: vec![ManagedModel {
                        id: chosen_model.clone(),
                        name: chosen_model.clone(),
                    }],
                });
                if self.active_chat_model.trim().is_empty() || self.active_chat_model == "auto" {
                    self.active_chat_model = format!("custom_migrated::{chosen_model}");
                }
            }

            self.models_migrated_v1 = true;
        }

        // Ensure all built-in presets exist in `model_providers` (appending missing ones disabled).
        for preset in crate::providers::PRESETS {
            if preset.id == "auto" || preset.id == "custom" {
                continue;
            }
            if !self.model_providers.iter().any(|p| p.id == preset.id) {
                self.model_providers.push(ManagedProvider {
                    id: preset.id.to_string(),
                    name: preset.name.to_string(),
                    protocol: preset.protocol.to_string(),
                    base_url: preset.default_base_url.to_string(),
                    api_key: String::new(),
                    enabled: false,
                    is_builtin: true,
                    models: preset
                        .models
                        .iter()
                        .map(|m| ManagedModel {
                            id: (*m).to_string(),
                            name: (*m).to_string(),
                        })
                        .collect(),
                });
            }
        }

        // Sanitize all providers & deduplicate models.
        let mut seen_ids = std::collections::HashSet::new();
        let mut clean_providers = Vec::with_capacity(self.model_providers.len());
        for mut p in std::mem::take(&mut self.model_providers) {
            p.id = p.id.trim().to_string();
            if p.id.is_empty() || !seen_ids.insert(p.id.clone()) {
                continue;
            }
            p.name = p.name.trim().to_string();
            if p.name.is_empty() {
                p.name = p.id.clone();
            }
            p.protocol = if p.protocol.trim().eq_ignore_ascii_case("gemini") {
                "gemini".to_string()
            } else {
                "openai".to_string()
            };
            p.base_url = p.base_url.trim().to_string();
            p.api_key = p.api_key.trim().to_string();

            let mut seen_models = std::collections::HashSet::new();
            let mut clean_models = Vec::new();
            for mut m in p.models {
                m.id = m.id.trim().to_string();
                if m.id.is_empty() || !seen_models.insert(m.id.clone()) {
                    continue;
                }
                m.name = m.name.trim().to_string();
                if m.name.is_empty() {
                    m.name = m.id.clone();
                }
                clean_models.push(m);
            }
            p.models = clean_models;
            clean_providers.push(p);
        }
        self.model_providers = clean_providers;

        // Validate role model refs against current `model_providers`.
        let ref_exists = |r: &str, providers: &[ManagedProvider]| -> bool {
            let Some((pid, mid)) = r.split_once("::") else {
                return false;
            };
            providers
                .iter()
                .any(|p| p.id == pid && p.models.iter().any(|m| m.id == mid))
        };

        self.active_chat_model = self.active_chat_model.trim().to_string();
        if self.active_chat_model.is_empty()
            || (self.active_chat_model != "auto"
                && !ref_exists(&self.active_chat_model, &self.model_providers))
        {
            self.active_chat_model = "auto".to_string();
        }

        self.vision_model = self.vision_model.trim().to_string();
        if self.vision_model.is_empty()
            || (self.vision_model != "follow_chat"
                && !ref_exists(&self.vision_model, &self.model_providers))
        {
            self.vision_model = "follow_chat".to_string();
        }

        self.audio_model = self.audio_model.trim().to_string();
        if self.audio_model.is_empty()
            || (self.audio_model != "follow_chat"
                && !ref_exists(&self.audio_model, &self.model_providers))
        {
            self.audio_model = "follow_chat".to_string();
        }
    }
}

/// Flatten all models belonging to enabled providers in the unified registry.
pub fn selectable_models(current: &ShellSettings) -> Vec<SelectableModelOption> {
    let mut out = Vec::new();
    for p in &current.model_providers {
        if !p.enabled {
            continue;
        }
        for m in &p.models {
            if m.id.trim().is_empty() {
                continue;
            }
            out.push(SelectableModelOption {
                model_ref: format!("{}::{}", p.id, m.id),
                provider_id: p.id.clone(),
                provider_name: p.name.clone(),
                protocol: p.protocol.clone(),
                model_id: m.id.clone(),
                model_name: if m.name.trim().is_empty() {
                    m.id.clone()
                } else {
                    m.name.clone()
                },
            });
        }
    }
    out
}

fn migrate_builtin_bg_id(id: &str) -> String {
    let trimmed = id.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "bg-1.png" => "bg-1.webp".to_string(),
        "bg-2.png" => "bg-2.webp".to_string(),
        "bg-3.png" => "bg-3.webp".to_string(),
        "bg-4.png" => "bg-4.webp".to_string(),
        "bg-5.png" => "bg-5.webp".to_string(),
        "bg-6.png" => "bg-6.webp".to_string(),
        _ => trimmed.to_string(),
    }
}

fn is_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

fn derive_rvc_url_from_tts(tts_url: &str) -> String {
    let trimmed = tts_url.trim();
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let scheme = match parsed.scheme() {
            "https" => "https",
            _ => "http",
        };
        if let Some(host) = parsed.host_str() {
            if !host.is_empty() {
                return format!("{scheme}://{host}:5050");
            }
        }
    }
    "http://127.0.0.1:5050".to_string()
}

static SETTINGS: Mutex<Option<ShellSettings>> = Mutex::new(None);

fn path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(FILE))
}

/// Absolute path to the persisted `shell-settings.json` file.
pub fn config_file_path(app: &AppHandle) -> Option<PathBuf> {
    path(app)
}

/// Read the settings from disk into the process cache.
pub fn load(app: &AppHandle) -> ShellSettings {
    let loaded = path(app)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<ShellSettings>(&text).ok())
        .unwrap_or_default()
        .normalized();

    if let Ok(mut guard) = SETTINGS.lock() {
        *guard = Some(loaded.clone());
    }
    loaded
}

/// The current settings, falling back to defaults before `load` has run.
pub fn get() -> ShellSettings {
    SETTINGS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

/// Replace the settings in memory, then persist them.
///
/// Writing is best-effort: losing the file costs the user their preferences,
/// which must not stop the tray or the pet from responding.
pub fn put(app: &AppHandle, next: ShellSettings) -> ShellSettings {
    let next = next.normalized();
    if let Ok(mut guard) = SETTINGS.lock() {
        *guard = Some(next.clone());
    }
    if let Some(path) = path(app) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&next) {
            Ok(text) => {
                if let Err(error) = std::fs::write(&path, format!("{text}\n")) {
                    eprintln!("[asumi] could not save shell settings: {error}");
                }
            }
            Err(error) => eprintln!("[asumi] could not encode shell settings: {error}"),
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_lnk_unicode_and_ansi_target_paths() {
        // Minimal valid [MS-SHLLINK] with HasLinkInfo (0x02) + LinkInfoHeaderSize=0x24
        // + VolumeIDAndLocalBasePath (0x01) + UTF-16LE LocalBasePathOffsetUnicode.
        let mut buf = vec![0u8; 76];
        buf[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        buf[20..24].copy_from_slice(&0x02u32.to_le_bytes()); // HasLinkInfo

        let target = r"D:\DSHU\DeepSeek Harness Uncensored.exe";
        let ansi = format!("{target}\0").into_bytes();
        let uni: Vec<u8> = target
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|u| u.to_le_bytes())
            .collect();

        let header_size: u32 = 36;
        let ansi_off = header_size;
        let uni_off = ansi_off + ansi.len() as u32;
        let info_size = uni_off + uni.len() as u32;

        let mut info = vec![0u8; header_size as usize];
        info[0..4].copy_from_slice(&info_size.to_le_bytes());
        info[4..8].copy_from_slice(&header_size.to_le_bytes());
        info[8..12].copy_from_slice(&0x01u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        info[16..20].copy_from_slice(&ansi_off.to_le_bytes());
        info[28..32].copy_from_slice(&uni_off.to_le_bytes());

        buf.extend_from_slice(&info);
        buf.extend_from_slice(&ansi);
        buf.extend_from_slice(&uni);

        let parsed = parse_lnk_target_path(&buf).expect("should parse .lnk target");
        assert_eq!(parsed, PathBuf::from(target));
    }

    #[test]
    fn canonicalizes_known_and_custom_harness_names() {
        assert_eq!(canonical_harness_name("antigravity"), "Antigravity");
        assert_eq!(
            canonical_harness_name("deepseek-harness-uncensored"),
            "DeepSeek Harness Uncensored"
        );
        assert_eq!(canonical_harness_name("DeepSeekHarness"), "DeepSeek Harness");
        assert_eq!(canonical_harness_name("Cursor"), "Cursor");
        assert_eq!(canonical_harness_name("   "), "自定义工作台");
    }

    #[test]
    fn merges_and_migrates_custom_harnesses_without_losing_entries() {
        let dir = std::env::temp_dir().join(format!(
            "asumi-harness-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let p1 = dir.join("CustomA.app");
        let p2 = dir.join("CustomB.app");
        let _ = std::fs::write(&p1, b"a");
        let _ = std::fs::write(&p2, b"b");
        let p1_s = p1.to_string_lossy().to_string();
        let p2_s = p2.to_string_lossy().to_string();

        // 1. merge_harnesses preserves multiple custom entries and deduplicates by name.
        let merged = merge_harnesses(
            vec![DiscoveredHarness {
                name: "CustomA".to_string(),
                path: p1_s.clone(),
            }],
            &[
                DiscoveredHarness {
                    name: "CustomA".to_string(),
                    path: p2_s.clone(),
                },
                DiscoveredHarness {
                    name: "CustomB".to_string(),
                    path: p2_s.clone(),
                },
            ],
            "",
            "",
        );
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "CustomA");
        assert_eq!(merged[0].path, p2_s);

        let merged_distinct = merge_harnesses(
            Vec::new(),
            &[
                DiscoveredHarness {
                    name: "CustomA".to_string(),
                    path: p1_s.clone(),
                },
                DiscoveredHarness {
                    name: "CustomB".to_string(),
                    path: p2_s.clone(),
                },
            ],
            "",
            "",
        );
        assert_eq!(merged_distinct.len(), 2);

        // 2. normalized() migrates legacy `dsh_app_path` into `custom_harnesses`.
        let mut legacy = ShellSettings::default();
        legacy.dsh_app = "CustomA".to_string();
        legacy.dsh_app_path = p1_s.clone();
        legacy.custom_harnesses.clear();
        let norm = legacy.normalized();
        assert_eq!(norm.dsh_app, "CustomA");
        assert_eq!(norm.dsh_app_path, p1_s);
        assert!(norm
            .custom_harnesses
            .iter()
            .any(|h| h.name == "CustomA" && h.path == p1_s));

        // 3. Explicit empty `dsh_app` stays empty ("不设默认") while keeping custom_harnesses.
        let mut cleared = norm;
        cleared.dsh_app.clear();
        cleared.dsh_app_path.clear();
        let cleared = cleared.normalized();
        assert!(cleared.dsh_app.is_empty());
        assert!(cleared.dsh_app_path.is_empty());
        assert!(cleared
            .custom_harnesses
            .iter()
            .any(|h| h.name == "CustomA" && h.path == p1_s));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_model_config_and_clamps_companion_intervals() {
        let mut legacy = ShellSettings::default();
        legacy.chat_provider = "siliconflow".to_string();
        legacy.chat_api_key = "sk-sf-test".to_string();
        legacy.chat_model = "Qwen/Qwen2.5-VL-72B-Instruct".to_string();
        legacy.gemini_api_key = "gem-key-test".to_string();
        legacy.gemini_audio_model = "gemini-2.5-pro".to_string();
        legacy.gemini_enable_audio = false;
        legacy.stretch_interval_mins = 2;
        legacy.auto_look_interval_mins = 5000;
        legacy.auto_look_jitter_mins = 999;

        let norm = legacy.normalized();
        assert!(norm.models_migrated_v1);
        assert!(!norm.enable_audio_model);
        assert_eq!(norm.active_chat_model, "siliconflow::Qwen/Qwen2.5-VL-72B-Instruct");
        assert_eq!(norm.audio_model, "gemini::gemini-2.5-pro");
        assert_eq!(norm.stretch_interval_mins, 5);
        assert_eq!(norm.auto_look_interval_mins, 1440);
        assert_eq!(norm.auto_look_jitter_mins, 360);

        let sf = norm
            .model_providers
            .iter()
            .find(|p| p.id == "siliconflow")
            .expect("siliconflow provider");
        assert!(sf.enabled);
        assert_eq!(sf.api_key, "sk-sf-test");
        assert!(sf.models.iter().any(|m| m.id == "Qwen/Qwen2.5-VL-72B-Instruct"));

        let gem = norm
            .model_providers
            .iter()
            .find(|p| p.id == "gemini")
            .expect("gemini provider");
        assert!(gem.enabled);
        assert_eq!(gem.api_key, "gem-key-test");
        assert!(gem.models.iter().any(|m| m.id == "gemini-2.5-pro"));

        // Re-normalizing is idempotent and preserves custom edits.
        let again = norm.clone().normalized();
        assert_eq!(again.active_chat_model, norm.active_chat_model);
        assert_eq!(again.audio_model, norm.audio_model);
    }

    #[test]
    fn migrates_custom_openai_provider_from_legacy_fields() {
        let mut legacy = ShellSettings::default();
        legacy.chat_provider = "custom".to_string();
        legacy.chat_api_base = "https://relay.example.com/v1".to_string();
        legacy.chat_api_key = "sk-custom-123".to_string();
        legacy.chat_model = "my-custom-model".to_string();

        let norm = legacy.normalized();
        assert_eq!(norm.active_chat_model, "custom_migrated::my-custom-model");
        let custom = norm
            .model_providers
            .iter()
            .find(|p| p.id == "custom_migrated")
            .expect("custom_migrated provider");
        assert!(!custom.is_builtin);
        assert!(custom.enabled);
        assert_eq!(custom.base_url, "https://relay.example.com/v1");
        assert_eq!(custom.api_key, "sk-custom-123");
    }

    #[test]
    fn derives_rvc_url_from_tts_url_and_clamps_rvc_fields() {
        let mut s = ShellSettings::default();
        s.tts_url = "http://os-cw-pc:8077".to_string();
        s.rvc_url = String::new();
        s.rvc_model = String::new();
        s.rvc_index_rate = 3.5;
        s.rvc_pitch = -40;
        s.rvc_quality = "unknown".to_string();
        s.rvc_audio_format = "ogg".to_string();
        let norm = s.normalized();
        assert_eq!(norm.rvc_url, "http://os-cw-pc:5050");
        assert_eq!(norm.rvc_model, "asumi.pth");
        assert!((norm.rvc_index_rate - 1.0).abs() < f32::EPSILON);
        assert_eq!(norm.rvc_pitch, -24);
        assert_eq!(norm.rvc_quality, "fast");
        assert_eq!(norm.rvc_audio_format, "m4a");

        let mut local = ShellSettings::default();
        local.tts_url = "http://127.0.0.1:8077".to_string();
        local.rvc_url = String::new();
        assert_eq!(local.normalized().rvc_url, "http://127.0.0.1:5050");
    }
}

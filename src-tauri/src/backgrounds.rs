//! Theme wallpaper catalog, custom image import, and random rotation state
//! shared by Settings, DSH/DSHU (`dsh-asumi-theme`), and Antigravity's MCP App.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::settings::{self, ShellSettings};

const CUSTOM_PREFIX: &str = "custom__";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundItem {
    pub id: String,
    pub title: String,
    pub source: String, // "builtin" | "custom"
    pub file_name: String,
}

struct BgRuntime {
    active_id: String,
    last_switch: Instant,
    revision: u64,
}

static STATE: Mutex<Option<BgRuntime>> = Mutex::new(None);
static THUMB_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static RNG_COUNTER: AtomicU64 = AtomicU64::new(1);

fn repo_assets_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(|p| p.join("assets"))
        .unwrap_or_else(|| PathBuf::from("assets"))
}

fn custom_dir(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| repo_assets_dir().join(".custom-bg"))
        .join("backgrounds");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn is_image_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp")
}

fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

fn builtin_title(file_name: &str) -> String {
    match file_name.to_ascii_lowercase().as_str() {
        "bg-1.png" => "黄昏长椅 · 肉包时光".to_string(),
        "bg-2.png" => "星夜雪灯 · 冬装微笑".to_string(),
        "bg-3.png" => "录音棚内 · 猫耳试音".to_string(),
        "bg-4.png" => "二人房间 · 突然表白".to_string(),
        "bg-5.png" => "耳机专柜 · 挑选试听".to_string(),
        "bg-6.png" => "冬雪舞台 · 闪耀偶像".to_string(),
        _ => Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file_name)
            .to_string(),
    }
}

fn natural_bg_key(name: &str) -> (u8, u32, String) {
    let lower = name.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("bg-") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            return (0, n, lower);
        }
    }
    (1, 0, lower)
}

/// Discover all built-in `assets/bg-*.*` images plus user-imported images.
pub fn list_items_in(builtin_dir: &Path, custom_bg_dir: Option<&Path>) -> Vec<BackgroundItem> {
    let mut builtin: Vec<BackgroundItem> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(builtin_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || !is_image_ext(&path) {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !file_name.to_ascii_lowercase().starts_with("bg-") {
                continue;
            }
            builtin.push(BackgroundItem {
                id: file_name.to_string(),
                title: builtin_title(file_name),
                source: "builtin".to_string(),
                file_name: file_name.to_string(),
            });
        }
    }
    builtin.sort_by(|a, b| natural_bg_key(&a.file_name).cmp(&natural_bg_key(&b.file_name)));

    let mut custom: Vec<BackgroundItem> = Vec::new();
    if let Some(dir) = custom_bg_dir {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() || !is_image_ext(&path) {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or(file_name);
                custom.push(BackgroundItem {
                    id: format!("{CUSTOM_PREFIX}{file_name}"),
                    title: stem.to_string(),
                    source: "custom".to_string(),
                    file_name: file_name.to_string(),
                });
            }
        }
    }
    custom.sort_by(|a, b| a.file_name.to_lowercase().cmp(&b.file_name.to_lowercase()));

    builtin.extend(custom);
    builtin
}

pub fn list_items(app: &AppHandle) -> Vec<BackgroundItem> {
    let cdir = custom_dir(app);
    list_items_in(&repo_assets_dir(), Some(&cdir))
}

fn eligible_items(cfg: &ShellSettings, all: &[BackgroundItem]) -> Vec<BackgroundItem> {
    if all.is_empty() {
        return Vec::new();
    }
    match cfg.bg_mode.as_str() {
        "fixed" => {
            if let Some(found) = all.iter().find(|it| it.id == cfg.bg_fixed) {
                vec![found.clone()]
            } else {
                vec![all[0].clone()]
            }
        }
        "subset" => {
            if cfg.bg_subset.is_empty() {
                all.to_vec()
            } else {
                let sub: Vec<BackgroundItem> = all
                    .iter()
                    .filter(|it| cfg.bg_subset.iter().any(|s| s == &it.id))
                    .cloned()
                    .collect();
                if sub.is_empty() {
                    all.to_vec()
                } else {
                    sub
                }
            }
        }
        _ => all.to_vec(),
    }
}

fn pick_random_index(len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = RNG_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    (x as usize) % len
}

fn pick_from_pool(pool: &[BackgroundItem], avoid_id: Option<&str>) -> Option<String> {
    if pool.is_empty() {
        return None;
    }
    if pool.len() == 1 {
        return Some(pool[0].id.clone());
    }
    if let Some(avoid) = avoid_id {
        let filtered: Vec<&BackgroundItem> = pool.iter().filter(|it| it.id != avoid).collect();
        if !filtered.is_empty() {
            return Some(filtered[pick_random_index(filtered.len())].id.clone());
        }
    }
    Some(pool[pick_random_index(pool.len())].id.clone())
}

fn ensure_active(cfg: &ShellSettings, all: &[BackgroundItem], force_next: bool) -> (String, u64) {
    let pool = eligible_items(cfg, all);
    let Ok(mut guard) = STATE.lock() else {
        return (
            pool.first().map(|i| i.id.clone()).unwrap_or_default(),
            1,
        );
    };
    let now = Instant::now();
    let rt = guard.get_or_insert_with(|| BgRuntime {
        active_id: String::new(),
        last_switch: now,
        revision: 1,
    });

    if pool.is_empty() {
        rt.active_id.clear();
        return (String::new(), rt.revision);
    }

    let in_pool = pool.iter().any(|it| it.id == rt.active_id);
    let timed_due = cfg.bg_mode != "fixed"
        && cfg.bg_interval_secs > 0
        && rt.last_switch.elapsed().as_secs() >= cfg.bg_interval_secs;

    if force_next || !in_pool || timed_due {
        let avoid = if force_next || timed_due {
            Some(rt.active_id.as_str())
        } else {
            None
        };
        if let Some(next_id) = pick_from_pool(&pool, avoid) {
            rt.active_id = next_id;
            rt.last_switch = now;
            rt.revision = rt.revision.wrapping_add(1);
        }
    }

    (rt.active_id.clone(), rt.revision)
}

fn base_origin() -> String {
    let endpoint = crate::mcp::endpoint_url();
    endpoint
        .strip_suffix("/mcp")
        .unwrap_or(&endpoint)
        .to_string()
}

fn encode_uri_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn build_snapshot(app: &AppHandle, force_next: bool) -> Value {
    let cfg = settings::get();
    let all = list_items(app);
    let (active_id, revision) = ensure_active(&cfg, &all, force_next);
    let origin = base_origin();

    let items: Vec<Value> = all
        .iter()
        .map(|it| {
            let url = format!("{origin}/backgrounds/file/{}", encode_uri_segment(&it.id));
            json!({
                "id": it.id,
                "title": it.title,
                "source": it.source,
                "fileName": it.file_name,
                "url": url,
            })
        })
        .collect();

    let active_item = all.iter().find(|it| it.id == active_id);
    let active_url = if active_id.is_empty() {
        String::new()
    } else {
        format!("{origin}/backgrounds/file/{}", encode_uri_segment(&active_id))
    };

    json!({
        "ok": true,
        "enabled": cfg.bg_enabled,
        "mode": cfg.bg_mode,
        "fixed": cfg.bg_fixed,
        "subset": cfg.bg_subset,
        "opacity": cfg.bg_opacity,
        "blur": cfg.bg_blur,
        "intervalSecs": cfg.bg_interval_secs,
        "activeId": active_id,
        "activeTitle": active_item.map(|i| i.title.as_str()).unwrap_or(""),
        "activeUrl": active_url,
        "revision": revision,
        "items": items,
    })
}

/// Current wallpaper configuration, catalog, and active background (rotating automatically if due).
pub fn snapshot(app: &AppHandle) -> Value {
    build_snapshot(app, false)
}

/// Immediately advance to a different eligible background wallpaper.
pub fn next(app: &AppHandle) -> Value {
    let snap = build_snapshot(app, true);
    crate::agy_backdrop::push_snapshot(app);
    snap
}

/// Reconcile active wallpaper and bump revision whenever settings change.
pub fn on_settings_changed(app: &AppHandle) {
    let cfg = settings::get();
    let all = list_items(app);
    let pool = eligible_items(&cfg, &all);
    if let Ok(mut guard) = STATE.lock() {
        let now = Instant::now();
        let rt = guard.get_or_insert_with(|| BgRuntime {
            active_id: String::new(),
            last_switch: now,
            revision: 1,
        });
        if !pool.is_empty() && !pool.iter().any(|it| it.id == rt.active_id) {
            if let Some(id) = pick_from_pool(&pool, None) {
                rt.active_id = id;
                rt.last_switch = now;
            }
        }
        rt.revision = rt.revision.wrapping_add(1);
    }
    crate::agy_backdrop::push_snapshot(app);
}

fn resolve_path(builtin_dir: &Path, custom_bg_dir: Option<&Path>, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    if let Some(name) = id.strip_prefix(CUSTOM_PREFIX) {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return None;
        }
        let path = custom_bg_dir?.join(name);
        if path.is_file() && is_image_ext(&path) {
            return Some(path);
        }
        return None;
    }
    if !id.to_ascii_lowercase().starts_with("bg-") {
        return None;
    }
    let path = builtin_dir.join(id);
    if path.is_file() && is_image_ext(&path) {
        Some(path)
    } else {
        None
    }
}

/// Read raw image bytes + Content-Type for `/backgrounds/file/<id>`.
pub fn read_image_bytes(app: &AppHandle, id: &str) -> Option<(&'static str, Vec<u8>)> {
    let cdir = custom_dir(app);
    let path = resolve_path(&repo_assets_dir(), Some(&cdir), id)?;
    let bytes = std::fs::read(&path).ok()?;
    Some((mime_for_path(&path), bytes))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Generate and cache a compact 320px JPEG thumbnail data URL for the Settings UI grid.
pub fn thumbnail_data_url(app: &AppHandle, id: &str) -> Result<String, String> {
    if let Ok(guard) = THUMB_CACHE.lock() {
        if let Some(url) = guard.as_ref().and_then(|m| m.get(id)) {
            return Ok(url.clone());
        }
    }
    let cdir = custom_dir(app);
    let path = resolve_path(&repo_assets_dir(), Some(&cdir), id)
        .ok_or_else(|| format!("background not found: {id}"))?;

    let mut data_url = None;
    #[cfg(target_os = "macos")]
    {
        let seq = RNG_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!("asumi-bg-thumb-{}-{seq}.jpg", std::process::id()));
        let ok = Command::new("/usr/bin/sips")
            .args([
                "-Z",
                "320",
                "-s",
                "format",
                "jpeg",
                "-s",
                "formatOptions",
                "78",
            ])
            .arg(&path)
            .arg("--out")
            .arg(&tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && tmp.is_file() {
            if let Ok(bytes) = std::fs::read(&tmp) {
                data_url = Some(format!("data:image/jpeg;base64,{}", encode_base64(&bytes)));
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }

    let url = match data_url {
        Some(u) => u,
        None => {
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            format!("data:{};base64,{}", mime_for_path(&path), encode_base64(&bytes))
        }
    };

    if let Ok(mut guard) = THUMB_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        map.insert(id.to_string(), url.clone());
    }
    Ok(url)
}

fn unique_dest_name(dir: &Path, src: &Path) -> String {
    let raw_stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wallpaper")
        .trim();
    let safe_stem: String = raw_stem
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let stem = if safe_stem.is_empty() {
        "wallpaper".to_string()
    } else {
        safe_stem
    };
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "png" | "jpg" | "jpeg" | "webp"))
        .unwrap_or_else(|| "png".to_string());

    let mut candidate = format!("{stem}.{ext}");
    let mut n = 2_u32;
    while dir.join(&candidate).exists() {
        candidate = format!("{stem}-{n}.{ext}");
        n += 1;
    }
    candidate
}

/// Open a native macOS multi-file picker and copy chosen images into `<app_config_dir>/backgrounds/`.
pub fn import_via_picker(app: &AppHandle) -> Result<Vec<String>, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        return Err("仅支持在 macOS 上调用原生文件选择器".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        let script = r#"
try
    set picked to choose file of type {"public.image"} with prompt "选择要导入的工作台背景图片（可多选）" with multiple selections allowed
    set out to ""
    repeat with f in picked
        set out to out & (POSIX path of f) & linefeed
    end repeat
    return out
on error number -128
    return ""
end try
"#;
        let out = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(script)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法打开文件选择器：{e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err.contains("-128") || err.is_empty() {
                return Ok(Vec::new());
            }
            return Err(err);
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let dest_dir = custom_dir(app);
        let mut imported = Vec::new();
        for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let src = PathBuf::from(line);
            if !src.is_file() {
                continue;
            }
            let dest_name = unique_dest_name(&dest_dir, &src);
            let dest_path = dest_dir.join(&dest_name);
            if is_image_ext(&src) {
                std::fs::copy(&src, &dest_path)
                    .map_err(|e| format!("复制图片失败（{}）：{e}", src.display()))?;
            } else {
                // Convert HEIC / TIFF / BMP to PNG via sips so browsers render cleanly.
                let png_name = Path::new(&dest_name)
                    .with_extension("png")
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wallpaper.png")
                    .to_string();
                let png_path = dest_dir.join(&png_name);
                let ok = Command::new("/usr/bin/sips")
                    .args(["-s", "format", "png"])
                    .arg(&src)
                    .arg("--out")
                    .arg(&png_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if !ok {
                    continue;
                }
                imported.push(format!("{CUSTOM_PREFIX}{png_name}"));
                continue;
            }
            imported.push(format!("{CUSTOM_PREFIX}{dest_name}"));
        }
        if !imported.is_empty() {
            let mut next_cfg = settings::get();
            if !next_cfg.bg_subset.is_empty() {
                for id in &imported {
                    if !next_cfg.bg_subset.contains(id) {
                        next_cfg.bg_subset.push(id.clone());
                    }
                }
                settings::put(app, next_cfg);
            }
            on_settings_changed(app);
        }
        Ok(imported)
    }
}

/// Delete a user-imported background (`custom__*`); built-in `bg-*` files cannot be deleted.
pub fn remove_custom(app: &AppHandle, id: &str) -> Result<(), String> {
    let Some(name) = id.strip_prefix(CUSTOM_PREFIX) else {
        return Err("内置背景图不可删除".to_string());
    };
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("非法背景文件名".to_string());
    }
    let path = custom_dir(app).join(name);
    if path.is_file() {
        std::fs::remove_file(&path).map_err(|e| format!("删除背景失败：{e}"))?;
    }
    if let Ok(mut guard) = THUMB_CACHE.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(id);
        }
    }
    let mut next_cfg = settings::get();
    next_cfg.bg_subset.retain(|s| s != id);
    if next_cfg.bg_fixed == id {
        next_cfg.bg_fixed = "bg-1.png".to_string();
    }
    settings::put(app, next_cfg);
    on_settings_changed(app);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_builtin_bg_pngs_with_natural_titles() {
        let items = list_items_in(&repo_assets_dir(), None);
        assert!(items.len() >= 6, "expected at least 6 bg-*.png files, got {}", items.len());
        assert_eq!(items[0].id, "bg-1.png");
        assert_eq!(items[0].title, "黄昏长椅 · 肉包时光");
        assert_eq!(items[5].id, "bg-6.png");
        assert_eq!(items[5].title, "冬雪舞台 · 闪耀偶像");
    }

    #[test]
    fn eligible_items_and_random_pick_respect_modes_and_avoid_id() {
        let items = list_items_in(&repo_assets_dir(), None);
        let mut cfg = ShellSettings::default();

        cfg.bg_mode = "fixed".to_string();
        cfg.bg_fixed = "bg-3.png".to_string();
        let fixed = eligible_items(&cfg, &items);
        assert_eq!(fixed.len(), 1);
        assert_eq!(fixed[0].id, "bg-3.png");

        cfg.bg_mode = "subset".to_string();
        cfg.bg_subset = vec!["bg-2.png".to_string(), "bg-5.png".to_string()];
        let sub = eligible_items(&cfg, &items);
        assert_eq!(sub.len(), 2);
        let picked = pick_from_pool(&sub, Some("bg-2.png")).unwrap();
        assert_eq!(picked, "bg-5.png");
    }

    #[test]
    fn rejects_path_traversal_on_background_id() {
        let dir = repo_assets_dir();
        assert!(resolve_path(&dir, None, "../Cargo.toml").is_none());
        assert!(resolve_path(&dir, None, "custom__../secret.png").is_none());
        assert!(resolve_path(&dir, None, "asumi-sd.png").is_none());
        assert!(resolve_path(&dir, None, "bg-1.png").is_some());
    }
}

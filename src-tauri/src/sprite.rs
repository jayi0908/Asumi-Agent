//! The sprite (立绘) form: the game's layered art, shown as a bust.
//!
//! The art is a set of PNG *layers* — a body with a blank face and a separate
//! face for each expression — that only line up when each is drawn at the
//! offset recorded in its own `tEXt` `comment\0pos,x,y,w,h` block. The shell
//! reads those offsets and hands the whole catalog to the UI, which composites
//! the layers on a canvas (so a later expression switch is just another face
//! file, not another renderer).
//!
//! The art is copyrighted game material, so it is not part of this repository:
//! it lives wherever the user keeps it, pointed at by the sprite-root setting
//! (falling back to `<repo>/assets` in development). Nothing here fails when it
//! is absent — the catalog simply comes back empty and the UI offers the SD
//! form alone.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Map, Value};
use tauri::{AppHandle, Manager};

use crate::settings;

static CATALOG_CACHE: Mutex<Option<(PathBuf, Value)>> = Mutex::new(None);

/// The resolution packs the game ships, largest last.
pub const PACKS: [&str; 4] = ["no", "z1", "z2", "fa"];

/// Expression used until the diff-to-face mapping exists.
pub const DEFAULT_FACE: &str = "0004";

/// Where the layered art lives: the setting when set, else the bundled/dev `assets` directory.
pub fn root() -> PathBuf {
    let configured = settings::get().sprite_root.trim().to_string();
    if !configured.is_empty() {
        return crate::paths::expand_tilde(&configured);
    }
    crate::paths::resolve_resource("assets")
}

/// Let the webviews load files straight out of the sprite root.
///
/// The pet and settings pages show the layers by URL, so the asset protocol has
/// to be allowed to read that directory (and only that directory).
pub fn allow(app: &AppHandle) {
    let root = root();
    let scope = app.asset_protocol_scope();
    let mut dirs = vec![root.clone()];
    if let Ok(canon) = std::fs::canonicalize(&root) {
        if !dirs.contains(&canon) {
            dirs.push(canon);
        }
    }
    let bundled = crate::paths::resolve_resource("assets");
    if !dirs.contains(&bundled) {
        dirs.push(bundled.clone());
    }
    if let Ok(canon_bundled) = std::fs::canonicalize(&bundled) {
        if !dirs.contains(&canon_bundled) {
            dirs.push(canon_bundled);
        }
    }
    for dir in dirs {
        if dir.is_dir() {
            if let Err(error) = scope.allow_directory(&dir, true) {
                eprintln!("[asumi] sprite scope {}: {error}", dir.display());
            }
        }
    }
}

/// Read one layer's canvas offset and size from its `tEXt` comment block using
/// streaming chunk seeks so we never read megabytes of `IDAT` pixel payloads.
fn layer(path: &Path) -> Option<(i64, i64, u32, u32)> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut sig = [0u8; 8];
    file.read_exact(&mut sig).ok()?;
    if &sig != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let mut hdr = [0u8; 8];
    while file.read_exact(&mut hdr).is_ok() {
        let length = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
        let kind = &hdr[4..8];
        if kind == b"tEXt" && length <= 4096 {
            let mut payload = vec![0u8; length];
            file.read_exact(&mut payload).ok()?;
            if let Some(at) = payload.windows(4).position(|window| window == b"pos,") {
                let text = String::from_utf8_lossy(&payload[at + 4..]);
                let mut numbers = text.split(',').filter_map(|part| part.trim().parse::<i64>().ok());
                let x = numbers.next()?;
                let y = numbers.next()?;
                let w = numbers.next().unwrap_or(0).max(0) as u32;
                let h = numbers.next().unwrap_or(0).max(0) as u32;
                return Some((x, y, w, h));
            }
            file.seek(SeekFrom::Current(4)).ok()?;
            continue;
        }
        if kind == b"IEND" {
            break;
        }
        let skip = (length as i64).checked_add(4)?;
        file.seek(SeekFrom::Current(skip)).ok()?;
    }
    None
}

/// A face layer's name is a group letter (`a`/`b`), four digits, and an
/// optional single-letter variant suffix (`a0004`, `a0004g` blush, `a0032` blink).
fn is_face(name: &str) -> bool {
    let bytes = name.as_bytes();
    let valid_len = bytes.len() == 5 || (bytes.len() == 6 && bytes[5].is_ascii_lowercase());
    valid_len && matches!(bytes[0], b'a' | b'b') && bytes[1..5].iter().all(u8::is_ascii_digit)
}

/// Parse a body layer stem into `(group, outfit, action)`.
///
/// Supports both:
/// - Repo renamed layout: `{a|b}__action{1|2}__cloth{1|2|3|4}`
/// - Original `hamidashi/imgs` layout: `asu_{no|z1|z2}{a|b}{0200|0210|0300|0310|0500|0510|0600|0610}`
///
/// Bare (`0000`/`0010`) and non-selected outfits (`0700`/`0800`/`0900`) are intentionally excluded.
pub fn parse_body_meta(name: &str) -> Option<(&'static str, &'static str, &'static str)> {
    if name.contains("__") {
        let mut parts = name.split("__");
        let group = match parts.next()? {
            "a" => "a",
            "b" => "b",
            _ => return None,
        };
        let action = match parts.next()? {
            "action1" => "action1",
            "action2" => "action2",
            _ => return None,
        };
        let outfit = match parts.next()? {
            "cloth1" => "uniform",
            "cloth2" => "casual",
            "cloth3" => "hoodie",
            "cloth4" => "headphone",
            _ => return None,
        };
        if parts.next().is_some() {
            return None;
        }
        return Some((group, outfit, action));
    }

    let rest = name.strip_prefix("asu_")?;
    let after_pack = rest
        .strip_prefix("no")
        .or_else(|| rest.strip_prefix("z1"))
        .or_else(|| rest.strip_prefix("z2"))?;
    let (group, code) = if let Some(c) = after_pack.strip_prefix('a') {
        ("a", c)
    } else if let Some(c) = after_pack.strip_prefix('b') {
        ("b", c)
    } else {
        return None;
    };
    let (outfit, action) = match code {
        "0200" => ("uniform", "action1"),
        "0210" => ("uniform", "action2"),
        "0300" => ("headphone", "action1"),
        "0310" => ("headphone", "action2"),
        "0500" => ("casual", "action1"),
        "0510" => ("casual", "action2"),
        "0600" => ("hoodie", "action1"),
        "0610" => ("hoodie", "action2"),
        _ => return None,
    };
    Some((group, outfit, action))
}

/// Clear the cached sprite catalog (e.g. if the user changes `sprite_root`).
#[allow(dead_code)]
pub fn invalidate_cache() {
    if let Ok(mut guard) = CATALOG_CACHE.lock() {
        *guard = None;
    }
}

/// The catalog the UI renders from: per pack, the body and face layers with the
/// offsets they must be composited at. Cached per `root()` directory.
pub fn catalog() -> Value {
    let root = root();
    if let Ok(guard) = CATALOG_CACHE.lock() {
        if let Some((cached_root, cached_val)) = guard.as_ref() {
            if *cached_root == root {
                return cached_val.clone();
            }
        }
    }
    let mut packs = Map::new();
    for pack in PACKS {
        let directory = root.join(pack);
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut bodies = Vec::new();
        let mut faces = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("png") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_string)
            else {
                continue;
            };
            let Some((x, y, w, h)) = layer(&path) else {
                continue;
            };
            if is_face(&name) {
                let group = name.chars().next().unwrap_or('a').to_string();
                let expression = name[1..].to_string();
                faces.push(json!({
                    "id": name, "group": group, "expr": expression,
                    "x": x, "y": y, "w": w, "h": h
                }));
            } else if let Some((group, outfit, action)) = parse_body_meta(&name) {
                bodies.push(json!({
                    "id": name, "group": group, "outfit": outfit, "action": action,
                    "x": x, "y": y, "w": w, "h": h
                }));
            }
        }
        bodies.sort_by_key(|value| value["id"].as_str().unwrap_or("").to_string());
        faces.sort_by_key(|value| value["id"].as_str().unwrap_or("").to_string());
        packs.insert(pack.to_string(), json!({ "bodies": bodies, "faces": faces }));
    }
    let val = json!({
        "root": root.to_string_lossy(),
        "defaultFace": DEFAULT_FACE,
        "packs": packs,
    });
    if let Ok(mut guard) = CATALOG_CACHE.lock() {
        *guard = Some((root, val.clone()));
    }
    val
}

/// Read one sprite layer PNG as a `data:image/png;base64,...` URL for reliable
/// thumbnail rendering in the settings webview without asset-protocol quirks.
pub fn layer_data_url(pack: &str, id: &str) -> Result<String, String> {
    if !PACKS.contains(&pack) {
        return Err(format!("invalid sprite pack: {pack}"));
    }
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("invalid sprite layer id: {id}"));
    }
    let dir = root().join(pack);
    let mut path = dir.join(format!("{id}.png"));
    // In original `hamidashi/imgs`, `fa/` stores `asu_no*` filenames while `z1/` & `z2/` store `asu_z1*` / `asu_z2*`.
    if !path.is_file() && pack == "fa" {
        if let Some(rest) = id
            .strip_prefix("asu_z2")
            .or_else(|| id.strip_prefix("asu_z1"))
        {
            let fallback = dir.join(format!("asu_no{rest}.png"));
            if fallback.is_file() {
                path = fallback;
            }
        }
    }
    let bytes = std::fs::read(&path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok(format!("data:image/png;base64,{}", encode_base64(&bytes)))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_fa_layer_as_png_data_url() {
        let url = layer_data_url("fa", "a__action1__cloth1").expect("fa body png should exist");
        assert!(url.starts_with("data:image/png;base64,iVBORw0KGgo"));
        let hp = layer_data_url("fa", "a__action1__cloth4").expect("headphone cloth4 should exist");
        assert!(hp.starts_with("data:image/png;base64,iVBORw0KGgo"));
    }

    #[test]
    fn parses_renamed_and_original_hamidashi_bodies_and_excludes_bare() {
        assert_eq!(parse_body_meta("a__action1__cloth4"), Some(("a", "headphone", "action1")));
        assert_eq!(parse_body_meta("asu_z2a0300"), Some(("a", "headphone", "action1")));
        assert_eq!(parse_body_meta("asu_nob0610"), Some(("b", "hoodie", "action2")));
        assert_eq!(parse_body_meta("asu_z2a0000"), None);
        assert_eq!(parse_body_meta("asu_z2a0700"), None);
        assert_eq!(parse_body_meta("asu_z2a0900"), None);
    }

    #[test]
    fn rejects_invalid_pack_or_path_traversal() {
        assert!(layer_data_url("bad", "a__action1__cloth1").is_err());
        assert!(layer_data_url("fa", "../secret").is_err());
    }

    #[test]
    fn streaming_layer_reads_text_chunk_and_caches_catalog() {
        let p = root().join("no").join("a__action1__cloth1.png");
        let meta = layer(&p).expect("streaming PNG tEXt pos should parse");
        assert!(meta.2 > 0 && meta.3 > 0);
        invalidate_cache();
        let c1 = catalog();
        let c2 = catalog();
        assert_eq!(c1, c2);
        assert!(c1["packs"]["no"]["bodies"].as_array().map(|a| !a.is_empty()).unwrap_or(false));
    }
}

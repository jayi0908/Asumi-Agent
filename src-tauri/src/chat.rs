//! Standalone `Cmd+E` Quick Chat window, direct LLM streaming, screen capture
//! quick-ask, and file-drop immediate chat.
//!
//! Architecture:
//! * Runs completely independently of DSH/DSHU/Antigravity (milliseconds to open,
//!   auto-discovers `DEEPSEEK_API_KEY` / `GEMINI_API_KEY` / custom OpenAI key).
//! * Supports two switchable layouts: `beside-pet` (Galgame frosted card anchored
//!   next to Asumi, following her position) and `spotlight` (centered floating bar).
//! * Dual-track output protocol: the model emits a compact `<asumi_voice .../>`
//!   header (and optional `<asumi_cmd .../>` desktop actions) before streaming
//!   Markdown so Asumi reacts immediately with expression + bilingual subtitle +
//!   Style-Bert-VITS2 voice while long text / code stays cleanly in the chat card.

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

use crate::{audio, companion, inbox, menu, pet, settings, tts};

/// Window label of the Quick Chat popup.
pub const LABEL: &str = "quick-chat";

const BESIDE_W: f64 = 408.0;
const BESIDE_H: f64 = 488.0;
const SPOTLIGHT_W: f64 = 580.0;
const SPOTLIGHT_H: f64 = 460.0;
const GAP: f64 = 6.0;

const SESSIONS_FILE: &str = "quick-chat-sessions.json";
const MAX_SESSIONS: usize = 30;
const MAX_MESSAGES_PER_SESSION: usize = 60;
const MAX_FILE_SNIPPET_BYTES: usize = 12 * 1024;

static STREAM_GEN: AtomicU64 = AtomicU64::new(0);
static SHOT_SEQ: AtomicU64 = AtomicU64::new(0);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CURL: Mutex<Option<Child>> = Mutex::new(None);
static STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatAttachment {
    pub kind: String, // "image" | "file"
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub data_url: String,
    #[serde(default)]
    pub text_preview: String,
    #[serde(default)]
    pub ocr_text: String,
    #[serde(default)]
    pub frontmost_app: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
    #[serde(default)]
    pub emotion: String,
    #[serde(default)]
    pub spoken_zh: String,
    #[serde(default)]
    pub spoken_ja: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSession {
    pub id: String,
    pub title: String,
    pub updated_at: u64,
    pub messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SessionStore {
    active_id: String,
    sessions: Vec<ChatSession>,
}

#[derive(Debug, Clone)]
struct ResolvedLlm {
    kind: &'static str, // "openai" | "gemini"
    provider_label: String,
    base_url: String,
    api_key: String,
    model: String,
    supports_vision: bool,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn next_session_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("chat-{ms}-{seq}")
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn sessions_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| repo_root().join(".asumi-cache"));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(SESSIONS_FILE)
}

fn load_store(app: &AppHandle) -> SessionStore {
    let path = sessions_path(app);
    let mut store = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<SessionStore>(&s).ok())
        .unwrap_or_default();
    if store.sessions.is_empty() {
        let id = next_session_id();
        store.sessions.push(ChatSession {
            id: id.clone(),
            title: "新对话".to_string(),
            updated_at: now_unix(),
            messages: Vec::new(),
        });
        store.active_id = id;
    } else {
        // Deduplicate any historical colliding session IDs so switching works cleanly.
        let mut seen = std::collections::HashSet::new();
        for sess in &mut store.sessions {
            if !seen.insert(sess.id.clone()) {
                sess.id = next_session_id();
                seen.insert(sess.id.clone());
            }
        }
        if !store.sessions.iter().any(|s| s.id == store.active_id) {
            store.active_id = store.sessions[0].id.clone();
        }
    }
    store
}

fn save_store(app: &AppHandle, store: &SessionStore) {
    let path = sessions_path(app);
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

fn eval_chat(app: &AppHandle, script: &str) {
    if let Some(win) = app.get_webview_window(LABEL) {
        let _ = win.eval(script);
    }
}

fn emit_chat_event(app: &AppHandle, payload: &Value) {
    let encoded = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    eval_chat(
        app,
        &format!("window.__asumiChatEvent && window.__asumiChatEvent({encoded})"),
    );
}

/// Create the hidden Quick Chat window if it does not exist yet.
pub fn ensure_window(app: &AppHandle) {
    if app.get_webview_window(LABEL).is_some() {
        return;
    }
    let current = settings::get();
    let (w, h) = if current.quick_chat_layout == "spotlight" {
        (SPOTLIGHT_W, SPOTLIGHT_H)
    } else {
        (BESIDE_W, BESIDE_H)
    };
    let init = "window.asumi = { invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {}) };";

    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("chat/index.html".into()))
        .title("与 あすみ 对话")
        .inner_size(w, h)
        .min_inner_size(340.0, 360.0)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(current.all_spaces)
        .skip_taskbar(true)
        .resizable(true)
        .visible(false)
        .initialization_script(init)
        .build()
    {
        Ok(_) => eprintln!("[asumi] quick-chat window ready"),
        Err(err) => eprintln!("[asumi] quick-chat window failed: {err}"),
    }
}

/// Position the Quick Chat window according to `quick_chat_layout` (`beside-pet` or `spotlight`).
pub fn position_window(app: &AppHandle) {
    let Some(win) = app.get_webview_window(LABEL) else {
        return;
    };
    let current = settings::get();
    let Some(monitor) = app.primary_monitor().ok().flatten() else {
        return;
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let area_x = area.position.x as f64;
    let area_y = area.position.y as f64;
    let area_w = area.size.width as f64;
    let area_h = area.size.height as f64;

    if current.quick_chat_layout == "spotlight" {
        let _ = win.set_size(LogicalSize::new(SPOTLIGHT_W, SPOTLIGHT_H));
        let pw = SPOTLIGHT_W * scale;
        let x = area_x + (area_w - pw) / 2.0;
        let y = area_y + (area_h * 0.16).max(24.0 * scale);
        let _ = win.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
        return;
    }

    // `beside-pet`: anchor neatly beside the pet window, flipping if near screen edges.
    let _ = win.set_size(LogicalSize::new(BESIDE_W, BESIDE_H));
    let pw = BESIDE_W * scale;
    let ph = BESIDE_H * scale;
    let gap = GAP * scale;

    if let Some(pet_win) = app.get_webview_window(pet::LABEL) {
        if let (Ok(pet_pos), Ok(pet_size)) = (pet_win.outer_position(), pet_win.outer_size()) {
            let px = pet_pos.x as f64;
            let py = pet_pos.y as f64;
            let pet_w = pet_size.width as f64;
            let pet_h = pet_size.height as f64;

            let left_x = px - pw - gap;
            let right_x = px + pet_w + gap;
            let mut x = if left_x >= area_x + 8.0 {
                left_x
            } else if right_x + pw <= area_x + area_w - 8.0 {
                right_x
            } else {
                (area_x + area_w - pw - 16.0 * scale).max(area_x + 8.0)
            };
            let mut y = py + pet_h - ph;
            x = x.clamp(area_x + 8.0, (area_x + area_w - pw - 8.0).max(area_x + 8.0));
            y = y.clamp(area_y + 8.0, (area_y + area_h - ph - 8.0).max(area_y + 8.0));
            let _ = win.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
            return;
        }
    }

    let x = area_x + area_w - pw - 24.0 * scale;
    let y = area_y + area_h - ph - 24.0 * scale;
    let _ = win.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
}

/// Keep Quick Chat aligned beside Asumi when she is dragged in `beside-pet` mode.
pub fn sync_beside_pet(app: &AppHandle) {
    if settings::get().quick_chat_layout != "beside-pet" {
        return;
    }
    if let Some(win) = app.get_webview_window(LABEL) {
        if win.is_visible().unwrap_or(false) {
            position_window(app);
        }
    }
}

/// Show and focus the Quick Chat window.
pub fn open_window(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        ensure_window(&handle);
        pet::reveal(&handle);
        position_window(&handle);
        if let Some(win) = handle.get_webview_window(LABEL) {
            let _ = win.show();
            let _ = win.set_focus();
        }
        eval_chat(
            &handle,
            "window.__asumiChatRefreshMeta && window.__asumiChatRefreshMeta(); window.__asumiChatFocus && window.__asumiChatFocus();",
        );
    });
}

/// Hide the Quick Chat window.
pub fn hide_window(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = handle.get_webview_window(LABEL) {
            let _ = win.eval(
                "if (document.activeElement && document.activeElement.blur) document.activeElement.blur();",
            );
            let _ = win.hide();
        }
    });
}

/// Begin dragging the borderless Quick Chat window from its custom title bar.
#[tauri::command]
pub fn chat_start_drag(window: tauri::Window) {
    let _ = window.start_dragging();
}

/// Toggle Quick Chat visibility (`Cmd+E`).
pub fn toggle_window(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        ensure_window(&handle);
        if let Some(win) = handle.get_webview_window(LABEL) {
            let visible = win.is_visible().unwrap_or(false);
            let focused = win.is_focused().unwrap_or(false);
            if visible && focused {
                let _ = win.eval(
                    "if (document.activeElement && document.activeElement.blur) document.activeElement.blur();",
                );
                let _ = win.hide();
                return;
            }
            pet::reveal(&handle);
            position_window(&handle);
            let _ = win.show();
            let _ = win.set_focus();
            eval_chat(
                &handle,
                "window.__asumiChatRefreshMeta && window.__asumiChatRefreshMeta(); window.__asumiChatFocus && window.__asumiChatFocus();",
            );
        }
    });
}

/// Capture the screen (full or interactive region) and attach it inside Quick Chat.
pub fn capture_and_open(app: &AppHandle, interactive: bool) {
    let handle = app.clone();
    std::thread::spawn(move || {
        let was_visible = handle
            .get_webview_window(LABEL)
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false);
        crate::agy_backdrop::set_capture_suppressed(true);
        if was_visible {
            hide_window(&handle);
        }
        std::thread::sleep(Duration::from_millis(120));

        let capture_result = capture_screen_attachment(interactive);
        crate::agy_backdrop::set_capture_suppressed(false);

        match capture_result {
            Ok(att) => {
                open_window(&handle);
                std::thread::sleep(Duration::from_millis(120));
                emit_chat_event(&handle, &json!({ "type": "attachment", "attachment": att }));
            }
            Err(err) => {
                if was_visible {
                    open_window(&handle);
                }
                if !err.contains("cancelled") {
                    emit_chat_event(&handle, &json!({ "type": "notice", "message": err }));
                }
            }
        }
    });
}

/// Open Quick Chat pre-loaded with files dragged onto the pet window.
pub fn open_with_files(app: &AppHandle, files: Vec<inbox::DroppedFile>) {
    let handle = app.clone();
    std::thread::spawn(move || {
        let mut attachments = Vec::new();
        for f in files.into_iter().take(6) {
            if let Some(att) = build_file_attachment(Path::new(&f.path)) {
                attachments.push(att);
            }
        }
        if attachments.is_empty() {
            return;
        }
        open_window(&handle);
        std::thread::sleep(Duration::from_millis(140));
        for att in attachments {
            emit_chat_event(&handle, &json!({ "type": "attachment", "attachment": att }));
        }
    });
}

/// Push theme/layout refresh to Quick Chat when Settings are saved.
pub fn apply_settings(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(LABEL) {
        let _ = win.set_visible_on_all_workspaces(settings::get().all_spaces);
        if win.is_visible().unwrap_or(false) {
            position_window(app);
        }
    }
    eval_chat(
        app,
        "window.__asumiChatRefreshMeta && window.__asumiChatRefreshMeta();",
    );
}

#[cfg(target_os = "macos")]
fn capture_screen_attachment(interactive: bool) -> Result<ChatAttachment, String> {
    let raw_frontmost = crate::mcp::frontmost_context().unwrap_or_default();
    let frontmost = if raw_frontmost.to_ascii_lowercase().contains("asumi") {
        String::new()
    } else {
        raw_frontmost
    };
    let seq = SHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let raw_path = std::env::temp_dir().join(format!("asumi-qshot-{}-{seq}.png", std::process::id()));
    let jpg_path = std::env::temp_dir().join(format!("asumi-qshot-{}-{seq}.jpg", std::process::id()));

    let mut cmd = Command::new("/usr/sbin/screencapture");
    cmd.arg("-x").arg("-t").arg("png");
    if interactive {
        cmd.arg("-i");
    }
    cmd.arg(&raw_path);

    let status = cmd
        .status()
        .map_err(|e| format!("无法调用 screencapture：{e}"))?;
    if !status.success() || !raw_path.is_file() {
        let _ = std::fs::remove_file(&raw_path);
        return Err("cancelled".to_string());
    }

    // Compress to max 1280px JPEG in memory, then delete temporary files immediately.
    let _ = Command::new("/usr/bin/sips")
        .args([
            "-Z",
            "1280",
            "-s",
            "format",
            "jpeg",
            "-s",
            "formatOptions",
            "76",
            &raw_path.to_string_lossy(),
            "--out",
            &jpg_path.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let (bytes, mime) = if jpg_path.is_file() {
        let b = std::fs::read(&jpg_path).unwrap_or_default();
        (b, "image/jpeg")
    } else {
        let b = std::fs::read(&raw_path).unwrap_or_default();
        (b, "image/png")
    };

    // Fast best-effort local macOS Vision OCR so text-only models (e.g. DeepSeek) can also read the screenshot.
    let ocr_target = if jpg_path.is_file() { &jpg_path } else { &raw_path };
    let ocr_text = run_local_ocr(ocr_target).unwrap_or_default();

    let _ = std::fs::remove_file(&raw_path);
    let _ = std::fs::remove_file(&jpg_path);

    if bytes.len() < 32 {
        return Err("截图为空，请检查 macOS「屏幕录制」权限".to_string());
    }

    let b64 = encode_base64(&bytes);
    let label = if interactive {
        "框选截图".to_string()
    } else if !frontmost.is_empty() {
        format!("屏幕截图（{frontmost}）")
    } else {
        "当前屏幕截图".to_string()
    };

    Ok(ChatAttachment {
        kind: "image".to_string(),
        name: label,
        path: String::new(),
        mime: mime.to_string(),
        data_url: format!("data:{mime};base64,{b64}"),
        text_preview: String::new(),
        ocr_text,
        frontmost_app: frontmost,
    })
}

#[cfg(not(target_os = "macos"))]
fn capture_screen_attachment(_interactive: bool) -> Result<ChatAttachment, String> {
    Err("屏幕截取目前仅支持 macOS".to_string())
}

#[cfg(target_os = "macos")]
fn run_local_ocr(image_path: &Path) -> Option<String> {
    // Uses macOS built-in Vision framework via python/pyobjc if present; strictly non-fatal & bounded.
    let py_code = r#"
import sys
try:
    import Vision, Quartz
    from Foundation import NSURL
    url = NSURL.fileURLWithPath_(sys.argv[1])
    src = Quartz.CGImageSourceCreateWithURL(url, None)
    img = Quartz.CGImageSourceCreateImageAtIndex(src, 0, None) if src else None
    if not img:
        sys.exit(0)
    req = Vision.VNRecognizeTextRequest.alloc().init()
    req.setRecognitionLanguages_(["zh-Hans", "ja-JP", "en-US"])
    req.setRecognitionLevel_(Vision.VNRequestTextRecognitionLevelFast)
    handler = Vision.VNImageRequestHandler.alloc().initWithCGImage_options_(img, None)
    ok, _ = handler.performRequests_error_([req], None)
    if ok:
        lines = []
        for obs in req.results() or []:
            cands = obs.topCandidates_(1)
            if cands:
                lines.append(str(cands[0].string()))
        print("\n".join(lines)[:4000])
except Exception:
    pass
"#;
    let out = Command::new("python3")
        .arg("-c")
        .arg(py_code)
        .arg(image_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn build_file_attachment(path: &Path) -> Option<ChatAttachment> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("文件")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif") {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() <= 4 * 1024 * 1024 {
            let mime = match ext.as_str() {
                "jpg" | "jpeg" => "image/jpeg",
                "webp" => "image/webp",
                "gif" => "image/gif",
                _ => "image/png",
            };
            #[cfg(target_os = "macos")]
            let ocr_text = run_local_ocr(path).unwrap_or_default();
            #[cfg(not(target_os = "macos"))]
            let ocr_text = String::new();
            return Some(ChatAttachment {
                kind: "image".to_string(),
                name,
                path: path.to_string_lossy().to_string(),
                mime: mime.to_string(),
                data_url: format!("data:{mime};base64,{}", encode_base64(&bytes)),
                text_preview: String::new(),
                ocr_text,
                frontmost_app: String::new(),
            });
        }
    }

    let is_dir = path.is_dir();
    let preview = if is_dir {
        let entries: Vec<String> = std::fs::read_dir(path)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .take(40)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        format!("目录内容（前 {} 项）：\n{}", entries.len(), entries.join("\n"))
    } else if let Ok(bytes) = std::fs::read(path) {
        let slice = &bytes[..bytes.len().min(MAX_FILE_SNIPPET_BYTES)];
        match std::str::from_utf8(slice) {
            Ok(txt) => txt.to_string(),
            Err(_) => format!("二进制文件（{} 字节）", bytes.len()),
        }
    } else {
        String::new()
    };

    Some(ChatAttachment {
        kind: "file".to_string(),
        name,
        path: path.to_string_lossy().to_string(),
        mime: String::new(),
        data_url: String::new(),
        text_preview: preview,
        ocr_text: String::new(),
        frontmost_app: String::new(),
    })
}

fn parse_yaml_ref(content: &str, key_names: &[&str]) -> Option<String> {
    let mut in_refs = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_refs = trimmed == "refs:" || trimmed.starts_with("refs:");
            continue;
        }
        if !in_refs {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if key_names.contains(&k.trim()) {
                let clean = v
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn parse_dotenv_key(content: &str, key_names: &[&str]) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let stripped = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((k, v)) = stripped.split_once('=') {
            if key_names.contains(&k.trim()) {
                let clean = v
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn discover_key(key_names: &[&str]) -> Option<String> {
    for name in key_names {
        if let Ok(val) = std::env::var(name) {
            let clean = val.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [".dsh-uncensored/.credentials.yaml", ".dsh/.credentials.yaml"] {
            if let Ok(text) = std::fs::read_to_string(h.join(rel)) {
                if let Some(found) = parse_yaml_ref(&text, key_names) {
                    return Some(found);
                }
            }
        }
        for rel in [".dsh-uncensored/.env", ".dsh/.env"] {
            if let Ok(text) = std::fs::read_to_string(h.join(rel)) {
                if let Some(found) = parse_dotenv_key(&text, key_names) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn resolve_llm_config(has_images: bool) -> Result<ResolvedLlm, String> {
    let s = settings::get();
    let provider = s.chat_provider.as_str();
    let explicit_key = s.chat_api_key.trim().to_string();
    let explicit_base = s.chat_api_base.trim().trim_end_matches('/').to_string();
    let explicit_model = s.chat_model.trim().to_string();

    let gemini_key = if !s.gemini_api_key.trim().is_empty() {
        Some(s.gemini_api_key.trim().to_string())
    } else {
        discover_key(&["GEMINI_API_KEY", "GOOGLE_API_KEY"])
    };
    let deepseek_key = discover_key(&["DEEPSEEK_API_KEY"]);
    let openai_key = discover_key(&["OPENAI_API_KEY"]);

    match provider {
        "gemini" => {
            let key = if !explicit_key.is_empty() {
                explicit_key
            } else {
                gemini_key.ok_or_else(|| "未找到 Gemini API Key，请在「设置 → 对话与热键」或「音乐」中填写。".to_string())?
            };
            let model = if !explicit_model.is_empty() {
                explicit_model
            } else if !s.gemini_audio_model.trim().is_empty() {
                s.gemini_audio_model.clone()
            } else {
                "gemini-2.5-flash".to_string()
            };
            Ok(ResolvedLlm {
                kind: "gemini",
                provider_label: format!("Gemini · {model}"),
                base_url: "https://generativelanguage.googleapis.com".to_string(),
                api_key: key,
                model,
                supports_vision: true,
            })
        }
        "deepseek" => {
            let key = if !explicit_key.is_empty() {
                explicit_key
            } else {
                deepseek_key.ok_or_else(|| "未找到 DeepSeek API Key，请在「设置 → 对话与热键」中填写。".to_string())?
            };
            let base = if !explicit_base.is_empty() {
                explicit_base
            } else {
                "https://api.deepseek.com".to_string()
            };
            let model = if !explicit_model.is_empty() {
                explicit_model
            } else {
                "deepseek-chat".to_string()
            };
            Ok(ResolvedLlm {
                kind: "openai",
                provider_label: format!("DeepSeek · {model}"),
                base_url: base,
                api_key: key,
                model,
                supports_vision: false,
            })
        }
        "openai" => {
            let key = if !explicit_key.is_empty() {
                explicit_key
            } else {
                openai_key.ok_or_else(|| "未找到自定义 OpenAI 兼容接口的 API Key。".to_string())?
            };
            let base = if !explicit_base.is_empty() {
                explicit_base
            } else {
                "https://api.openai.com/v1".to_string()
            };
            let model = if !explicit_model.is_empty() {
                explicit_model
            } else {
                "gpt-4o-mini".to_string()
            };
            Ok(ResolvedLlm {
                kind: "openai",
                provider_label: format!("OpenAI · {model}"),
                base_url: base,
                api_key: key,
                model,
                supports_vision: true,
            })
        }
        _ => {
            // `auto`: if user has an image & Gemini key is present, prefer Gemini for native vision;
            // otherwise prefer explicit key -> DeepSeek -> Gemini -> OpenAI.
            if has_images {
                if let Some(key) = gemini_key.clone() {
                    let model = if !s.gemini_audio_model.trim().is_empty() {
                        s.gemini_audio_model.clone()
                    } else {
                        "gemini-2.5-flash".to_string()
                    };
                    return Ok(ResolvedLlm {
                        kind: "gemini",
                        provider_label: format!("Gemini · {model}"),
                        base_url: "https://generativelanguage.googleapis.com".to_string(),
                        api_key: key,
                        model,
                        supports_vision: true,
                    });
                }
            }
            if !explicit_key.is_empty() {
                let base = if !explicit_base.is_empty() {
                    explicit_base
                } else {
                    "https://api.deepseek.com".to_string()
                };
                let model = if !explicit_model.is_empty() {
                    explicit_model
                } else {
                    "deepseek-chat".to_string()
                };
                let supports_vision = !base.contains("deepseek.com");
                return Ok(ResolvedLlm {
                    kind: "openai",
                    provider_label: format!("自定义 · {model}"),
                    base_url: base,
                    api_key: explicit_key,
                    model,
                    supports_vision,
                });
            }
            if !s.gemini_api_key.trim().is_empty() {
                if let Some(key) = gemini_key.clone() {
                    let model = if !explicit_model.is_empty() {
                        explicit_model
                    } else if !s.gemini_audio_model.trim().is_empty() {
                        s.gemini_audio_model.clone()
                    } else {
                        "gemini-2.5-flash".to_string()
                    };
                    return Ok(ResolvedLlm {
                        kind: "gemini",
                        provider_label: format!("Gemini · {model}"),
                        base_url: "https://generativelanguage.googleapis.com".to_string(),
                        api_key: key,
                        model,
                        supports_vision: true,
                    });
                }
            }
            if let Some(key) = deepseek_key {
                let model = if !explicit_model.is_empty() {
                    explicit_model
                } else {
                    "deepseek-chat".to_string()
                };
                return Ok(ResolvedLlm {
                    kind: "openai",
                    provider_label: format!("DeepSeek · {model}"),
                    base_url: "https://api.deepseek.com".to_string(),
                    api_key: key,
                    model,
                    supports_vision: false,
                });
            }
            if let Some(key) = gemini_key {
                let model = if !explicit_model.is_empty() {
                    explicit_model
                } else if !s.gemini_audio_model.trim().is_empty() {
                    s.gemini_audio_model.clone()
                } else {
                    "gemini-2.5-flash".to_string()
                };
                return Ok(ResolvedLlm {
                    kind: "gemini",
                    provider_label: format!("Gemini · {model}"),
                    base_url: "https://generativelanguage.googleapis.com".to_string(),
                    api_key: key,
                    model,
                    supports_vision: true,
                });
            }
            if let Some(key) = openai_key {
                let model = if !explicit_model.is_empty() {
                    explicit_model
                } else {
                    "gpt-4o-mini".to_string()
                };
                return Ok(ResolvedLlm {
                    kind: "openai",
                    provider_label: format!("OpenAI · {model}"),
                    base_url: "https://api.openai.com/v1".to_string(),
                    api_key: key,
                    model,
                    supports_vision: true,
                });
            }
            Err("尚未检测到可用的模型 API Key。请在「设置 → 对话与热键」中填写 DeepSeek / Gemini / OpenAI 密钥，或先在 DSH/DSHU 中完成登录配置。".to_string())
        }
    }
}

fn memory_file_path() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let dshu = home.join(".dsh-uncensored").join("asumi-memory.md");
    if dshu.is_file() || home.join(".dsh-uncensored").is_dir() {
        return Some(dshu);
    }
    let dsh = home.join(".dsh").join("asumi-memory.md");
    Some(dsh)
}

fn read_shared_memory() -> String {
    let Some(path) = memory_file_path() else {
        return String::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.chars().take(1800).collect()
}

fn append_shared_memory(note: &str) {
    let clean = note.trim();
    if clean.is_empty() {
        return;
    }
    let Some(path) = memory_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "- {clean}");
    }
}

fn is_music_query(user_text: &str, history: &[ChatMessage]) -> bool {
    let lower = user_text.to_lowercase();
    const KEYWORDS: &[&str] = &[
        "歌", "曲", "音乐", "在听", "正在放", "正在播", "放的", "播放", "bgm", "唱", "歌词",
        "旋律", "编曲", "配器", "前奏", "副歌", "间奏", "尾奏", "乐器", "节奏", "bpm", "调性",
        "听感", "好听", "专辑", "歌手", "乐队", "音色", "人声", "纯音乐", "ost", "song",
        "music", "track", "lyric",
    ];
    if KEYWORDS.iter().any(|kw| lower.contains(kw)) {
        return true;
    }
    if user_text.chars().count() <= 24 {
        if let Some(last) = history.last() {
            let prev = last.content.to_lowercase();
            if prev.contains('《') || prev.contains("歌") || prev.contains("曲") || prev.contains("music") {
                return true;
            }
        }
    }
    false
}

fn build_system_prompt(app: &AppHandle) -> String {
    let days = companion::companionship_days();
    let focus = companion::focus_status();
    let now_str = Command::new("/bin/date")
        .arg("+%Y-%m-%d %H:%M (%A)")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let memory = read_shared_memory();
    let music_hint = crate::music::brief_now_playing_hint();

    let mut prompt = format!(
        "你是《ハミダシクリエイティブ》中的「錦 あすみ」（锦 亚澄），千玉学园一年级生兼学生会书记，也是陪伴在先輩桌面上的伙伴。\n\
         - 性格温柔、纯真、略带害羞与克制，说话带轻柔敬语与细腻停顿（……）；称呼用户为「先輩」，自称「我」（日语「私」）。\n\
         - 现在时间：{now_str}；与先輩相伴第 {days} 天。{}\n\
         {}\n\
         【双轨输出协议（必须严格遵守）】\n\
         1. 每次回复的**第一行**必须输出一个单行自闭合标签，用于即时驱动桌宠表情、双语字幕与日语语音：\n\
            <asumi_voice emotion=\"情绪\" blush=\"false\" outfit=\"\" ja=\"1句简短纯日语台词\" zh=\"对应中文台词\" />\n\
            - emotion 仅限：default, doubt, serious, helpless, confident, reproach, surprised, glad, pout, sad, sigh, relieved, angry, agitated, stunned, grin, embarrassed, cry, disgust, excited。\n\
            - blush 仅在害羞/撒娇/尴尬时写 true，其余写 false。\n\
            - outfit 通常留空 \"\"；仅当先輩明确要求换装时写 uniform / headphone / casual / hoodie / auto。\n\
            - ja 必须是自然简短的纯日语（≤35字），不要含代码或英文符号；如果回复包含代码或长清单，ja/zh 只温柔总结一句结论即可。\n\
         2. 若先輩要求执行本地桌面操作，可在第一行后紧跟一个自闭合命令标签（可选）：\n\
            - 开启专注：<asumi_cmd tool=\"focus_start\" minutes=\"25\" label=\"专注时间\" />\n\
            - 停止专注：<asumi_cmd tool=\"focus_stop\" />\n\
            - 播放本地音频：<asumi_cmd tool=\"music_play\" name=\"曲名\" />\n\
            - 停止音频：<asumi_cmd tool=\"music_stop\" />\n\
            - 记录听歌感受：<asumi_cmd tool=\"music_note\" key=\"曲名\" note=\"先輩对这首歌的感受或回忆\" />\n\
            - 记住重要偏好：<asumi_cmd tool=\"remember\" note=\"要记住的内容\" />\n\
         3. 标签换行之后紧接着输出给先輩阅读的正文（支持 Markdown、代码块、列表）：\n\
            - 【语言铁律】可见正文必须严格使用先輩提问所用的语言！当先輩用中文提问时，正文必须 100% 使用自然流畅的简体中文（专有名词、文件名、代码除外），严禁受角色设定或第一行 `ja` 日语语音标签影响把正文写成日语；仅当先輩主动用日语提问或明确要求用日语回答时才用日语。\n\
            - 【排版克制】简短闲聊时正文自然精炼（1~3句），不要重复客套；不要给普通软件或概念（如 VS Code、Chrome、Apple Music、Python）强行添加无意义的官网超链接 `[名称](url)`，仅在先輩明确索要网址或确有必要引用网页时才放链接。\n",
        if focus.active {
            format!("当前专注进行中：「{}」（剩余 {} 分钟）。", focus.label, focus.remaining_secs / 60)
        } else {
            String::new()
        },
        if music_hint.is_empty() {
            String::new()
        } else {
            format!("- {music_hint}\n")
        }
    );

    if !memory.is_empty() {
        prompt.push_str("\n【先輩的跨会话记忆本】\n");
        prompt.push_str(&memory);
        prompt.push('\n');
    }

    let _ = app;
    prompt
}

fn extract_attr(tag: &str, name: &str) -> String {
    let needle = format!("{name}=\"");
    let Some(start) = tag.find(&needle) else {
        return String::new();
    };
    let rest = &tag[start + needle.len()..];
    let Some(end) = rest.find('"') else {
        return String::new();
    };
    rest[..end]
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[derive(Debug, Default)]
struct VoiceHeader {
    emotion: String,
    blush: bool,
    outfit: String,
    ja: String,
    zh: String,
}

fn parse_voice_tag(tag: &str) -> VoiceHeader {
    let emotion = extract_attr(tag, "emotion");
    let blush = extract_attr(tag, "blush").eq_ignore_ascii_case("true");
    let outfit = extract_attr(tag, "outfit");
    let ja = extract_attr(tag, "ja");
    let zh = extract_attr(tag, "zh");
    VoiceHeader {
        emotion: if emotion.is_empty() {
            "default".to_string()
        } else {
            emotion
        },
        blush,
        outfit,
        ja,
        zh,
    }
}

fn execute_cmd_tag(app: &AppHandle, tag: &str) {
    let tool = extract_attr(tag, "tool");
    match tool.as_str() {
        "focus_start" => {
            let mins = extract_attr(tag, "minutes").parse::<u64>().unwrap_or(25);
            let label = extract_attr(tag, "label");
            companion::start_focus(
                app,
                mins,
                if label.is_empty() { None } else { Some(label.as_str()) },
                None,
            );
        }
        "focus_stop" => {
            companion::stop_focus(app);
        }
        "music_play" => {
            let name = extract_attr(tag, "name");
            if !name.is_empty() {
                let _ = audio::play(&name, None, false);
            }
        }
        "music_stop" => {
            audio::stop();
        }
        "outfit" => {
            let outfit = extract_attr(tag, "outfit");
            if !outfit.is_empty() {
                pet::set_differential(app, Some(&outfit), None, None, None, None);
            }
        }
        "music_note" => {
            let key = extract_attr(tag, "key");
            let note = extract_attr(tag, "note");
            if !key.is_empty() && !note.is_empty() {
                let _ = crate::music::remember_note(app, &key, &note);
            }
        }
        "remember" => {
            let note = extract_attr(tag, "note");
            append_shared_memory(&note);
        }
        _ => {}
    }
}

fn trigger_voice_header(app: &AppHandle, vh: &VoiceHeader) {
    let outfit = if vh.outfit.is_empty() {
        None
    } else {
        Some(vh.outfit.as_str())
    };
    pet::set_speech_differential(app, outfit, &vh.emotion, vh.blush);
    if vh.ja.is_empty() && vh.zh.is_empty() {
        return;
    }
    let speak_voice = settings::get().quick_chat_voice && !companion::is_quiet();
    if speak_voice && !vh.ja.is_empty() {
        let handle = app.clone();
        let line = (vh.ja.clone(), vh.zh.clone(), vh.emotion.clone());
        std::thread::spawn(move || tts::say(&handle, &[line]));
    } else {
        let hold_ms = pet::speech_hold_ms(&vh.zh, &vh.ja);
        pet::say_pair(app, &vh.zh, &vh.ja);
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(hold_ms));
            pet::speech_done(&handle);
            pet::restore_emotion(&handle);
        });
    }
}

/// Incremental parser that strips leading `<asumi_voice .../>` and `<asumi_cmd .../>`
/// tags from the streamed model output and forwards visible Markdown deltas immediately.
struct StreamTagFilter {
    pending: String,
    header_done: bool,
    voice: Option<VoiceHeader>,
    visible: String,
}

impl StreamTagFilter {
    fn new() -> Self {
        Self {
            pending: String::new(),
            header_done: false,
            voice: None,
            visible: String::new(),
        }
    }

    fn push(&mut self, app: &AppHandle, chunk: &str) -> String {
        if self.header_done {
            self.visible.push_str(chunk);
            return chunk.to_string();
        }
        self.pending.push_str(chunk);
        let mut emitted = String::new();

        loop {
            let trimmed_start_len = self.pending.len() - self.pending.trim_start().len();
            if trimmed_start_len > 0 {
                self.pending.drain(..trimmed_start_len);
            }
            if self.pending.is_empty() {
                break;
            }
            if self.pending.starts_with("<asumi_voice") || self.pending.starts_with("<asumi_cmd") {
                if let Some(end_idx) = self.pending.find("/>") {
                    let tag = self.pending[..end_idx + 2].to_string();
                    self.pending.drain(..end_idx + 2);
                    if tag.starts_with("<asumi_voice") {
                        let vh = parse_voice_tag(&tag);
                        trigger_voice_header(app, &vh);
                        emit_chat_event(
                            app,
                            &json!({
                                "type": "voice",
                                "emotion": vh.emotion,
                                "zh": vh.zh,
                                "ja": vh.ja,
                            }),
                        );
                        self.voice = Some(vh);
                    } else if tag.starts_with("<asumi_cmd") {
                        execute_cmd_tag(app, &tag);
                    }
                    continue;
                }
                // Wait for more bytes until `/>` arrives (cap guard at 1024 bytes).
                if self.pending.len() < 1024 {
                    break;
                }
            } else if "<asumi_voice".starts_with(&self.pending) || "<asumi_cmd".starts_with(&self.pending) {
                // Partial opening tag still streaming in.
                break;
            }
            // No more leading control tags — flush everything as visible Markdown!
            self.header_done = true;
            emitted.push_str(&self.pending);
            self.visible.push_str(&self.pending);
            self.pending.clear();
            break;
        }
        emitted
    }

    fn finish(&mut self) -> String {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.visible.push_str(&rest);
            return rest;
        }
        String::new()
    }
}

fn kill_active_curl() {
    if let Ok(mut guard) = ACTIVE_CURL.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn stream_llm(
    app: &AppHandle,
    gen: u64,
    llm: &ResolvedLlm,
    system_prompt: &str,
    history: &[ChatMessage],
    user_text: &str,
    attachments: &[ChatAttachment],
    music_ctx: Option<&str>,
    audio_clip: Option<&[u8]>,
) -> Result<(String, Option<VoiceHeader>), String> {
    let dir = std::env::temp_dir();
    let req_path = dir.join(format!("asumi-chat-{}-{gen}.json", std::process::id()));

    let mut composed_user = user_text.trim().to_string();
    for att in attachments {
        if att.kind == "file" {
            composed_user.push_str(&format!(
                "\n\n[附加文件：{}（{}）]\n{}",
                att.name, att.path, att.text_preview
            ));
        } else if att.kind == "image" {
            if !att.frontmost_app.is_empty() {
                composed_user.push_str(&format!("\n\n[截图前台窗口：{}]", att.frontmost_app));
            }
            if !att.ocr_text.is_empty() && !llm.supports_vision {
                composed_user.push_str(&format!("\n[屏幕本地 OCR 识别文字]\n{}", att.ocr_text));
            } else if !att.ocr_text.is_empty() {
                composed_user.push_str(&format!("\n[辅助 OCR 文本]\n{}", att.ocr_text));
            }
        }
    }
    if let Some(ctx) = music_ctx.map(str::trim).filter(|s| !s.is_empty()) {
        composed_user.push_str("\n\n【系统实时采集的当前播放音乐与乐理上下文】\n");
        composed_user.push_str(ctx);
        if llm.kind == "gemini" && audio_clip.is_some() {
            composed_user.push_str(
                "\n（已附上当前曲目的真实音频采样片段，请结合听到的真实配器、旋律、人声质感与上方歌词，自然温柔地和先輩交流，切勿编造听不到的细节。）",
            );
        }
    }
    if composed_user.is_empty() {
        composed_user = "请看看我刚发给你的内容并告诉我你的想法。".to_string();
    }
    if !attachments.is_empty() || audio_clip.is_some() {
        composed_user.push_str(
            "\n\n（请按双轨协议回复：第一行输出 <asumi_voice .../>，随后的正文必须使用与先輩提问一致的语言自然作答。）",
        );
    }

    let (url, auth_header, body_json) = if llm.kind == "gemini" {
        let mut contents = Vec::new();
        for msg in history.iter().rev().take(16).rev() {
            let role = if msg.role == "assistant" { "model" } else { "user" };
            contents.push(json!({
                "role": role,
                "parts": [{ "text": msg.content }]
            }));
        }
        // Place multimodal media (images / audio) BEFORE the user text prompt (Gemini best practice
        // for stronger instruction & language adherence).
        let mut user_parts = Vec::new();
        for att in attachments {
            if att.kind == "image" && !att.data_url.is_empty() {
                if let Some((_, b64)) = att.data_url.split_once(",") {
                    let mime = if att.mime.is_empty() { "image/jpeg" } else { &att.mime };
                    user_parts.push(json!({
                        "inline_data": { "mime_type": mime, "data": b64 }
                    }));
                }
            }
        }
        if let Some(bytes) = audio_clip {
            if !bytes.is_empty() {
                user_parts.push(json!({
                    "inline_data": { "mime_type": "audio/mpeg", "data": encode_base64(bytes) }
                }));
            }
        }
        user_parts.push(json!({ "text": composed_user }));
        contents.push(json!({ "role": "user", "parts": user_parts }));

        let url = format!(
            "{}/v1beta/models/{}:streamGenerateContent?alt=sse&key={}",
            llm.base_url, llm.model, llm.api_key
        );
        let body = json!({
            "system_instruction": { "parts": [{ "text": system_prompt }] },
            "contents": contents,
            "generationConfig": { "temperature": 0.75, "maxOutputTokens": 2048 }
        });
        (url, None, body)
    } else {
        let mut messages = vec![json!({ "role": "system", "content": system_prompt })];
        for msg in history.iter().rev().take(16).rev() {
            messages.push(json!({
                "role": msg.role,
                "content": msg.content
            }));
        }
        let image_atts: Vec<&ChatAttachment> = attachments
            .iter()
            .filter(|a| a.kind == "image" && !a.data_url.is_empty())
            .collect();
        if llm.supports_vision && !image_atts.is_empty() {
            let mut parts = vec![json!({ "type": "text", "text": composed_user })];
            for att in image_atts {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": att.data_url }
                }));
            }
            messages.push(json!({ "role": "user", "content": parts }));
        } else {
            messages.push(json!({ "role": "user", "content": composed_user }));
        }

        let endpoint = if llm.base_url.ends_with("/chat/completions") {
            llm.base_url.clone()
        } else if llm.base_url.ends_with("/v1") {
            format!("{}/chat/completions", llm.base_url)
        } else {
            format!("{}/v1/chat/completions", llm.base_url)
        };
        let body = json!({
            "model": llm.model,
            "messages": messages,
            "stream": true,
            "temperature": 0.75,
            "max_tokens": 2048
        });
        (endpoint, Some(format!("Authorization: Bearer {}", llm.api_key)), body)
    };

    std::fs::write(&req_path, body_json.to_string())
        .map_err(|e| format!("无法写入请求缓冲：{e}"))?;

    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-sS",
        "-N",
        "--no-buffer",
        "--max-time",
        "120",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
    ]);
    if let Some(auth) = auth_header {
        cmd.arg("-H").arg(auth);
    }
    cmd.arg("--data-binary")
        .arg(format!("@{}", req_path.display()))
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 curl：{e}"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "无法读取模型流式输出".to_string())?;
    let stderr = child.stderr.take();

    if let Ok(mut guard) = ACTIVE_CURL.lock() {
        *guard = Some(child);
    }

    let mut filter = StreamTagFilter::new();
    let mut raw_error_buf = String::new();
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        if STREAM_GEN.load(Ordering::SeqCst) != gen {
            break;
        }
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(data) = trimmed.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" {
                break;
            }
            if let Ok(val) = serde_json::from_str::<Value>(data) {
                let delta = if llm.kind == "gemini" {
                    val.get("candidates")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("content"))
                        .and_then(|c| c.get("parts"))
                        .and_then(|p| p.as_array())
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                                .collect::<String>()
                        })
                        .unwrap_or_default()
                } else {
                    val.get("choices")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("delta"))
                        .and_then(|d| d.get("content"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                if !delta.is_empty() {
                    let vis = filter.push(app, &delta);
                    if !vis.is_empty() {
                        emit_chat_event(app, &json!({ "type": "delta", "text": vis }));
                    }
                }
            }
        } else if raw_error_buf.len() < 1200 {
            raw_error_buf.push_str(trimmed);
            raw_error_buf.push('\n');
        }
    }

    let tail = filter.finish();
    if !tail.is_empty() {
        emit_chat_event(app, &json!({ "type": "delta", "text": tail }));
    }

    let status = ACTIVE_CURL
        .lock()
        .ok()
        .and_then(|mut g| g.take())
        .and_then(|mut c| c.wait().ok());
    let _ = std::fs::remove_file(&req_path);

    if STREAM_GEN.load(Ordering::SeqCst) != gen {
        return Ok((filter.visible, filter.voice));
    }

    if filter.visible.trim().is_empty() && filter.voice.is_none() {
        let mut stderr_txt = String::new();
        if let Some(mut s) = stderr {
            let _ = std::io::Read::read_to_string(&mut s, &mut stderr_txt);
        }
        if !raw_error_buf.trim().is_empty() {
            return Err(format!("模型返回错误：{}", raw_error_buf.trim()));
        }
        if !stderr_txt.trim().is_empty() {
            return Err(format!("网络请求失败：{}", stderr_txt.trim()));
        }
        if let Some(st) = status {
            if !st.success() {
                return Err(format!("模型请求失败（退出码 {st}）"));
            }
        }
        return Err("模型未返回有效内容".to_string());
    }

    // Fallback: if model omitted `<asumi_voice>`, show a concise Chinese subtitle on the pet.
    if filter.voice.is_none() && !filter.visible.trim().is_empty() {
        let summary = first_spoken_sentence(&filter.visible);
        if !summary.is_empty() {
            let hold_ms = pet::speech_hold_ms(&summary, "");
            pet::set_emotion(app, "default");
            pet::say_pair(app, &summary, "");
            let handle = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(hold_ms));
                pet::speech_done(&handle);
                pet::restore_emotion(&handle);
            });
        }
    }

    Ok((filter.visible, filter.voice))
}

fn first_spoken_sentence(markdown: &str) -> String {
    let mut clean = String::new();
    let mut in_code = false;
    for line in markdown.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || t.is_empty() {
            continue;
        }
        let stripped = t.trim_start_matches(['#', '>', '-', '*', ' ']);
        if !stripped.is_empty() {
            clean.push_str(stripped);
            if clean.chars().count() >= 48 {
                break;
            }
            clean.push(' ');
        }
    }
    let out: String = clean.trim().chars().take(64).collect();
    out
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

// ── Tauri IPC commands for `ui/chat/index.html` ──────────────────────────────

#[tauri::command]
pub fn chat_bootstrap(app: AppHandle) -> Value {
    let _g = STORE_LOCK.lock();
    let store = load_store(&app);
    let current = settings::get();
    let provider_info = match resolve_llm_config(false) {
        Ok(llm) => json!({ "ready": true, "label": llm.provider_label, "vision": llm.supports_vision }),
        Err(msg) => json!({ "ready": false, "label": "未配置密钥", "error": msg, "vision": false }),
    };
    json!({
        "store": store,
        "layout": current.quick_chat_layout,
        "voice": current.quick_chat_voice,
        "quiet": companion::is_quiet(),
        "theme": current.settings_theme,
        "harness": current.dsh_app,
        "provider": provider_info,
    })
}

#[tauri::command]
pub fn chat_hide(app: AppHandle) {
    hide_window(&app);
}

#[tauri::command]
pub fn chat_toggle_layout(app: AppHandle) -> Value {
    let mut next = settings::get();
    next.quick_chat_layout = if next.quick_chat_layout == "spotlight" {
        "beside-pet".to_string()
    } else {
        "spotlight".to_string()
    };
    let saved = settings::put(&app, next);
    position_window(&app);
    json!({ "layout": saved.quick_chat_layout })
}

#[tauri::command]
pub fn chat_toggle_voice(app: AppHandle) -> Value {
    let mut next = settings::get();
    next.quick_chat_voice = !next.quick_chat_voice;
    let saved = settings::put(&app, next);
    json!({ "voice": saved.quick_chat_voice })
}

#[tauri::command]
pub fn chat_open_url(url: String) {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("/usr/bin/open").arg(trimmed).spawn();
        }
    }
}

#[tauri::command]
pub fn chat_new_session(app: AppHandle) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    let id = next_session_id();
    store.sessions.insert(
        0,
        ChatSession {
            id: id.clone(),
            title: "新对话".to_string(),
            updated_at: now_unix(),
            messages: Vec::new(),
        },
    );
    store.sessions.truncate(MAX_SESSIONS);
    store.active_id = id;
    save_store(&app, &store);
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_switch_session(app: AppHandle, session_id: String) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    if store.sessions.iter().any(|s| s.id == session_id) {
        store.active_id = session_id;
        save_store(&app, &store);
    }
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_clear_session(app: AppHandle) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == store.active_id) {
        sess.messages.clear();
        sess.title = "新对话".to_string();
        sess.updated_at = now_unix();
    }
    save_store(&app, &store);
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_capture_screen(app: AppHandle, interactive: bool) {
    capture_and_open(&app, interactive);
}

#[tauri::command]
pub fn chat_stop(app: AppHandle) {
    STREAM_GEN.fetch_add(1, Ordering::SeqCst);
    kill_active_curl();
    tts::stop(&app);
    emit_chat_event(&app, &json!({ "type": "stopped" }));
}

#[tauri::command]
pub fn chat_handoff_to_harness(app: AppHandle) -> Value {
    let text = {
        let _g = STORE_LOCK.lock();
        let store = load_store(&app);
        store
            .sessions
            .iter()
            .find(|s| s.id == store.active_id)
            .map(|sess| {
                let mut lines = vec!["【从 Asumi 快速对话转交的上下文】".to_string()];
                for msg in sess.messages.iter().rev().take(8).rev() {
                    let who = if msg.role == "user" { "先輩" } else { "あすみ" };
                    lines.push(format!("{who}：{}", msg.content.trim()));
                }
                lines.push("\n请基于以上上下文继续帮先輩处理接下来的任务。".to_string());
                lines.join("\n")
            })
            .unwrap_or_default()
    };
    let copied = inbox::copy_text_to_clipboard(&text);
    menu::open_dsh();
    json!({ "ok": true, "copied": copied })
}

#[tauri::command]
pub fn chat_send(app: AppHandle, text: String, attachments: Vec<ChatAttachment>) -> Value {
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() && attachments.is_empty() {
        return json!({ "ok": false, "error": "消息为空" });
    }
    let has_images = attachments.iter().any(|a| a.kind == "image");
    let llm = match resolve_llm_config(has_images) {
        Ok(cfg) => cfg,
        Err(err) => return json!({ "ok": false, "error": err }),
    };

    let gen = STREAM_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    kill_active_curl();

    let (session_id, history) = {
        let _g = STORE_LOCK.lock();
        let mut store = load_store(&app);
        let active_id = store.active_id.clone();
        let att_names: Vec<String> = attachments.iter().map(|a| a.name.clone()).collect();
        let mut hist = Vec::new();
        if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == active_id) {
            hist = sess.messages.clone();
            let user_display = if !trimmed.is_empty() {
                trimmed.clone()
            } else {
                format!("发送了：{}", att_names.join("、"))
            };
            if sess.messages.is_empty() {
                sess.title = user_display.chars().take(22).collect();
            }
            sess.messages.push(ChatMessage {
                role: "user".to_string(),
                content: user_display,
                emotion: String::new(),
                spoken_zh: String::new(),
                spoken_ja: String::new(),
                attachments: att_names,
                ts: now_unix(),
            });
            sess.updated_at = now_unix();
        }
        save_store(&app, &store);
        (active_id, hist)
    };

    let provider_label = llm.provider_label.clone();
    pet::set_emotion(&app, "serious");
    let handle = app.clone();
    std::thread::spawn(move || {
        let system_prompt = build_system_prompt(&handle);
        let (music_ctx, audio_clip) = if is_music_query(&trimmed, &history) {
            let direct_gemini = llm.kind == "gemini" && settings::get().gemini_enable_audio;
            let (ctx, clip) = crate::music::chat_music_context(&handle, direct_gemini);
            (if ctx.is_empty() { None } else { Some(ctx) }, clip)
        } else {
            (None, None)
        };
        match stream_llm(
            &handle,
            gen,
            &llm,
            &system_prompt,
            &history,
            &trimmed,
            &attachments,
            music_ctx.as_deref(),
            audio_clip.as_deref(),
        ) {
            Ok((reply_text, voice_opt)) => {
                if STREAM_GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                let final_text = if reply_text.trim().is_empty() {
                    voice_opt
                        .as_ref()
                        .map(|v| v.zh.clone())
                        .unwrap_or_default()
                } else {
                    reply_text.trim().to_string()
                };
                {
                    let _g = STORE_LOCK.lock();
                    let mut store = load_store(&handle);
                    if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == session_id) {
                        sess.messages.push(ChatMessage {
                            role: "assistant".to_string(),
                            content: final_text.clone(),
                            emotion: voice_opt
                                .as_ref()
                                .map(|v| v.emotion.clone())
                                .unwrap_or_default(),
                            spoken_zh: voice_opt
                                .as_ref()
                                .map(|v| v.zh.clone())
                                .unwrap_or_default(),
                            spoken_ja: voice_opt
                                .as_ref()
                                .map(|v| v.ja.clone())
                                .unwrap_or_default(),
                            attachments: Vec::new(),
                            ts: now_unix(),
                        });
                        if sess.messages.len() > MAX_MESSAGES_PER_SESSION {
                            let drop_n = sess.messages.len() - MAX_MESSAGES_PER_SESSION;
                            sess.messages.drain(0..drop_n);
                        }
                        sess.updated_at = now_unix();
                    }
                    save_store(&handle, &store);
                }
                emit_chat_event(
                    &handle,
                    &json!({ "type": "done", "content": final_text }),
                );
            }
            Err(err) => {
                pet::set_emotion(&handle, "helpless");
                emit_chat_event(&handle, &json!({ "type": "error", "message": err }));
                let restore_handle = handle.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(3500));
                    pet::restore_emotion(&restore_handle);
                });
            }
        }
    });

    json!({ "ok": true, "provider": provider_label })
}

/// Non-streaming one-shot LLM completion reusing Quick Chat's discovered provider
/// (DeepSeek / Gemini / OpenAI). Used by the browser crawler synthesizer.
pub fn complete_text_oneshot(
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
) -> Result<(String, String), String> {
    let llm = resolve_llm_config(false)?;
    let seq = STREAM_GEN.fetch_add(1, Ordering::Relaxed);
    let req_path = std::env::temp_dir().join(format!(
        "asumi-oneshot-{}-{seq}.json",
        std::process::id()
    ));

    let (url, auth_header, body_json) = if llm.kind == "gemini" {
        let url = format!(
            "{}/v1beta/models/{}:generateContent?key={}",
            llm.base_url, llm.model, llm.api_key
        );
        let body = json!({
            "system_instruction": { "parts": [{ "text": system_prompt }] },
            "contents": [{ "role": "user", "parts": [{ "text": user_prompt }] }],
            "generationConfig": {
                "temperature": 0.2,
                "maxOutputTokens": max_tokens.clamp(256, 8192)
            }
        });
        (url, None, body)
    } else {
        let endpoint = if llm.base_url.ends_with("/chat/completions") {
            llm.base_url.clone()
        } else if llm.base_url.ends_with("/v1") {
            format!("{}/chat/completions", llm.base_url)
        } else {
            format!("{}/v1/chat/completions", llm.base_url)
        };
        let body = json!({
            "model": llm.model,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ],
            "stream": false,
            "temperature": 0.2,
            "max_tokens": max_tokens.clamp(256, 8192)
        });
        (
            endpoint,
            Some(format!("Authorization: Bearer {}", llm.api_key)),
            body,
        )
    };

    std::fs::write(&req_path, body_json.to_string())
        .map_err(|e| format!("无法写入模型请求缓冲：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&req_path, std::fs::Permissions::from_mode(0o600));
    }

    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-sS",
        "--max-time",
        "90",
        "-X",
        "POST",
        "-H",
        "Content-Type: application/json",
    ]);
    if let Some(auth) = auth_header {
        cmd.arg("-H").arg(auth);
    }
    cmd.arg("--data-binary")
        .arg(format!("@{}", req_path.display()))
        .arg(&url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let out = cmd.output().map_err(|e| format!("无法启动 curl：{e}"));
    let _ = std::fs::remove_file(&req_path);
    let out = out?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("模型接口调用失败（退出码 {:?}）", out.status.code())
        } else {
            format!("模型接口调用失败：{err}")
        });
    }

    let raw = String::from_utf8_lossy(&out.stdout).to_string();
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("模型响应 JSON 解析失败：{e}"))?;
    if let Some(err_msg) = parsed
        .get("error")
        .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
    {
        return Err(format!("模型返回错误：{err_msg}"));
    }

    let text = if llm.kind == "gemini" {
        parsed
            .get("candidates")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(|p| p.as_array())
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<String>()
            })
            .unwrap_or_default()
    } else {
        parsed
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string()
    };

    if text.trim().is_empty() {
        return Err("模型返回了空内容".to_string());
    }
    Ok((text, llm.provider_label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_voice_header_attributes() {
        let tag = r#"<asumi_voice emotion="glad" blush="true" outfit="headphone" ja="はい、先輩！" zh="好的，先輩！" />"#;
        let vh = parse_voice_tag(tag);
        assert_eq!(vh.emotion, "glad");
        assert!(vh.blush);
        assert_eq!(vh.outfit, "headphone");
        assert_eq!(vh.ja, "はい、先輩！");
        assert_eq!(vh.zh, "好的，先輩！");
    }

    #[test]
    fn extracts_first_spoken_sentence_without_code_blocks() {
        let md = "```rust\nfn main() {}\n```\n# 标题\n先輩，这段代码我帮您整理好了哦。";
        assert_eq!(
            first_spoken_sentence(md),
            "标题 先輩，这段代码我帮您整理好了哦。"
        );
    }

    #[test]
    fn detects_music_queries_and_followups() {
        assert!(is_music_query("正在播放什么歌？陪我聊聊这首曲子吧", &[]));
        assert!(is_music_query("这首的编曲和旋律怎么样", &[]));
        assert!(!is_music_query("帮我看看这段 Rust 报错", &[]));
        let hist = vec![ChatMessage {
            role: "assistant".to_string(),
            content: "先輩正在听《奔流》呢！".to_string(),
            emotion: String::new(),
            spoken_zh: String::new(),
            spoken_ja: String::new(),
            attachments: Vec::new(),
            ts: 0,
        }];
        assert!(is_music_query("高潮部分好燃啊", &hist));
    }
}

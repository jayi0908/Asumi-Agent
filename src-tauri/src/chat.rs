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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{
    AppHandle, DragDropEvent, LogicalSize, Manager, PhysicalPosition, WebviewUrl,
    WebviewWindowBuilder, WindowEvent,
};

use crate::{audio, companion, file_inspect, inbox, menu, pet, settings, tts};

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

static STREAM_GEN: AtomicU64 = AtomicU64::new(0);
static SHOT_SEQ: AtomicU64 = AtomicU64::new(0);
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);
static BUILDING: AtomicBool = AtomicBool::new(false);
static HIDE_GEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_CURL: Mutex<Option<Child>> = Mutex::new(None);
static STORE_LOCK: Mutex<()> = Mutex::new(());
static NAMING_IN_FLIGHT: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

struct BuildGuard;
impl Drop for BuildGuard {
    fn drop(&mut self) {
        BUILDING.store(false, Ordering::SeqCst);
    }
}

/// Reclaim Quick Chat's hidden WebView memory after 90s of inactivity so
/// baseline RAM stays minimal during gaming or background work.
fn schedule_idle_reclaim(app: &AppHandle) {
    let gen = HIDE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(90));
        if HIDE_GEN.load(Ordering::SeqCst) != gen {
            return;
        }
        let streaming = ACTIVE_CURL.lock().map(|g| g.is_some()).unwrap_or(false);
        if streaming {
            return;
        }
        let h = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            if HIDE_GEN.load(Ordering::SeqCst) != gen {
                return;
            }
            if let Some(win) = h.get_webview_window(LABEL) {
                if !win.is_visible().unwrap_or(false) {
                    let _ = win.destroy();
                    eprintln!("[asumi] quick-chat webview reclaimed after idle");
                }
            }
        });
    });
}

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
    #[serde(default)]
    pub kind_label: String,
    #[serde(default)]
    pub key_facts: Vec<String>,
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
    #[serde(default)]
    pub auto_titled: bool,
    pub updated_at: u64,
    pub messages: Vec<ChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SessionStore {
    active_id: String,
    sessions: Vec<ChatSession>,
}

/// Which functional role is requesting an LLM from the unified model registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRole {
    Chat,
    Vision,
    Audio,
}

/// Polite in-character fallback replies when a backend model cannot see images or hear audio.
pub const VISION_FALLBACK_ZH: &str = "那个……我暂时看不见呢，麻烦先輩配置合适的后端模型哦。";
pub const VISION_FALLBACK_JA: &str =
    "あの……今は画面が見えないみたいです……先輩、適切なバックエンドモデルを設定していただけますか？";
pub const AUDIO_FALLBACK_ZH: &str = "那个……我暂时听不见呢，麻烦先輩配置合适的后端模型哦。";
pub const AUDIO_FALLBACK_JA: &str =
    "あの……今は音が聞こえないみたいです……先輩、適切なバックエンドモデルを設定していただけますか？";

#[derive(Debug, Clone)]
pub struct ResolvedLlm {
    kind: &'static str, // "openai" | "gemini"
    provider_label: String,
    base_url: String,
    api_key: String,
    model: String,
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

fn sessions_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| crate::paths::dev_repo_root().join(".asumi-cache"));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(SESSIONS_FILE)
}

fn make_empty_session() -> ChatSession {
    ChatSession {
        id: next_session_id(),
        title: "新对话".to_string(),
        auto_titled: false,
        updated_at: now_unix(),
        messages: Vec::new(),
    }
}

fn normalize_session_store(store: &mut SessionStore) -> bool {
    let mut changed = false;
    if store.sessions.is_empty() {
        let fresh = make_empty_session();
        store.active_id = fresh.id.clone();
        store.sessions.push(fresh);
        return true;
    }

    // Deduplicate any historical colliding session IDs so switching works cleanly.
    let mut seen = std::collections::HashSet::new();
    for sess in &mut store.sessions {
        if !seen.insert(sess.id.clone()) {
            sess.id = next_session_id();
            seen.insert(sess.id.clone());
            changed = true;
        }
    }

    if !store.sessions.iter().any(|s| s.id == store.active_id) {
        let next_active = store
            .sessions
            .iter()
            .find(|s| !s.messages.is_empty())
            .unwrap_or(&store.sessions[0])
            .id
            .clone();
        store.active_id = next_active;
        changed = true;
    }

    let before_len = store.sessions.len();
    let active_id = store.active_id.clone();
    store
        .sessions
        .retain(|s| s.id == active_id || !s.messages.is_empty());
    if store.sessions.len() != before_len {
        changed = true;
    }

    changed
}

fn new_session_in_store(store: &mut SessionStore) {
    normalize_session_store(store);
    if let Some(pos) = store.sessions.iter().position(|s| s.id == store.active_id) {
        if store.sessions[pos].messages.is_empty() {
            let mut active = store.sessions.remove(pos);
            active.title = "新对话".to_string();
            active.auto_titled = false;
            active.updated_at = now_unix();
            let active_id = active.id.clone();
            store.sessions.insert(0, active);
            store
                .sessions
                .retain(|s| s.id == active_id || !s.messages.is_empty());
            store.active_id = active_id;
            return;
        }
    }

    store.sessions.retain(|s| !s.messages.is_empty());
    let fresh = make_empty_session();
    let id = fresh.id.clone();
    store.sessions.insert(0, fresh);
    store.sessions.truncate(MAX_SESSIONS);
    store.active_id = id;
}

fn switch_session_in_store(store: &mut SessionStore, session_id: &str) -> bool {
    if !store.sessions.iter().any(|s| s.id == session_id) {
        return false;
    }
    store.active_id = session_id.to_string();
    let active_id = store.active_id.clone();
    store
        .sessions
        .retain(|s| s.id == active_id || !s.messages.is_empty());
    true
}

fn delete_session_in_store(store: &mut SessionStore, target_id: Option<&str>) {
    let id_to_remove = target_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&store.active_id)
        .to_string();
    store.sessions.retain(|s| s.id != id_to_remove);

    if store.sessions.is_empty() {
        let fresh = make_empty_session();
        store.active_id = fresh.id.clone();
        store.sessions.push(fresh);
        return;
    }

    if !store.sessions.iter().any(|s| s.id == store.active_id) {
        store.active_id = store
            .sessions
            .iter()
            .find(|s| !s.messages.is_empty())
            .unwrap_or(&store.sessions[0])
            .id
            .clone();
    }

    let active_id = store.active_id.clone();
    store
        .sessions
        .retain(|s| s.id == active_id || !s.messages.is_empty());
}

fn load_store(app: &AppHandle) -> SessionStore {
    let path = sessions_path(app);
    let existed = path.is_file();
    let mut store = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<SessionStore>(&s).ok())
        .unwrap_or_default();
    let changed = normalize_session_store(&mut store);
    if existed && changed {
        save_store(app, &store);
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
/// Must be called from a background thread (never inside `run_on_main_thread`)
/// so Windows WebView2 never re-enters its UI message pump.
pub fn ensure_window(app: &AppHandle) {
    if app.get_webview_window(LABEL).is_some() {
        return;
    }
    if BUILDING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let _build_guard = BuildGuard;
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
        Ok(win) => {
            let event_handle = app.clone();
            win.on_window_event(move |event| {
                if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                    inbox::handle_drop(&event_handle, paths.clone());
                }
            });
            eprintln!("[asumi] quick-chat window ready");
        }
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

fn show_existing_window_on_main(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        HIDE_GEN.fetch_add(1, Ordering::SeqCst);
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

/// Show and focus the Quick Chat window, creating it lazily on a background thread.
pub fn open_window(app: &AppHandle) {
    HIDE_GEN.fetch_add(1, Ordering::SeqCst);
    if app.get_webview_window(LABEL).is_some() {
        show_existing_window_on_main(app);
        return;
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        ensure_window(&handle);
        show_existing_window_on_main(&handle);
    });
}

/// Hide the Quick Chat window and schedule idle WebView reclamation.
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
    schedule_idle_reclaim(app);
}

/// Begin dragging the borderless Quick Chat window from its custom title bar.
#[tauri::command]
pub fn chat_start_drag(window: tauri::Window) {
    let _ = window.start_dragging();
}

/// Toggle Quick Chat visibility (`Cmd+E` / `Ctrl+E`).
pub fn toggle_window(app: &AppHandle) {
    if app.get_webview_window(LABEL).is_none() {
        open_window(app);
        return;
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = handle.get_webview_window(LABEL) {
            let visible = win.is_visible().unwrap_or(false);
            let focused = win.is_focused().unwrap_or(false);
            if visible && focused {
                let _ = win.eval(
                    "if (document.activeElement && document.activeElement.blur) document.activeElement.blur();",
                );
                let _ = win.hide();
                schedule_idle_reclaim(&handle);
                return;
            }
            HIDE_GEN.fetch_add(1, Ordering::SeqCst);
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

/// Open Quick Chat pre-loaded with files dragged onto the pet or chat window.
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

/// Open Quick Chat pre-loaded with already-inspected files (avoids re-running OCR/PDF extraction).
pub fn open_with_inspections(app: &AppHandle, items: Vec<file_inspect::FileInspection>) {
    let handle = app.clone();
    std::thread::spawn(move || {
        let attachments: Vec<ChatAttachment> = items
            .into_iter()
            .take(6)
            .map(attachment_from_inspection)
            .collect();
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

    // Fast best-effort native macOS Vision OCR so text-only models (e.g. DeepSeek) can also read the screenshot.
    let ocr_target = if jpg_path.is_file() { &jpg_path } else { &raw_path };
    let ocr_text = file_inspect::vision_ocr_image(ocr_target).unwrap_or_default();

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

    let kind_label = if ocr_text.trim().is_empty() {
        "截图".to_string()
    } else {
        "截图 · OCR".to_string()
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
        kind_label,
        key_facts: Vec::new(),
    })
}

#[cfg(target_os = "windows")]
fn capture_screen_attachment(interactive: bool) -> Result<ChatAttachment, String> {
    let raw_frontmost = crate::mcp::frontmost_context().unwrap_or_default();
    let frontmost = if raw_frontmost.to_ascii_lowercase().contains("asumi") {
        String::new()
    } else {
        raw_frontmost
    };
    let seq = SHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let raw_path =
        std::env::temp_dir().join(format!("asumi-qshot-{}-{seq}.png", std::process::id()));
    let jpg_path =
        std::env::temp_dir().join(format!("asumi-qshot-{}-{seq}.jpg", std::process::id()));

    crate::mcp::windows_capture_screen_to_png(&raw_path, None, interactive)?;

    let (bytes, mime) = if let Ok(img) = image::open(&raw_path) {
        let resized = if img.width() > 1440 || img.height() > 1440 {
            img.thumbnail(1440, 1440)
        } else {
            img
        };
        let mut buf = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut buf);
        if resized
            .to_rgb8()
            .write_to(&mut cursor, image::ImageFormat::Jpeg)
            .is_ok()
            && !buf.is_empty()
        {
            let _ = std::fs::write(&jpg_path, &buf);
            (buf, "image/jpeg")
        } else {
            (std::fs::read(&raw_path).unwrap_or_default(), "image/png")
        }
    } else {
        (std::fs::read(&raw_path).unwrap_or_default(), "image/png")
    };

    let ocr_target = if jpg_path.is_file() {
        &jpg_path
    } else {
        &raw_path
    };
    let ocr_text = file_inspect::vision_ocr_image(ocr_target).unwrap_or_default();

    let _ = std::fs::remove_file(&raw_path);
    let _ = std::fs::remove_file(&jpg_path);

    if bytes.len() < 32 {
        return Err("截图为空，请重试".to_string());
    }

    let b64 = encode_base64(&bytes);
    let label = if interactive {
        "框选截图".to_string()
    } else if !frontmost.is_empty() {
        format!("屏幕截图（{frontmost}）")
    } else {
        "当前屏幕截图".to_string()
    };
    let kind_label = if ocr_text.trim().is_empty() {
        "截图".to_string()
    } else {
        "截图 · OCR".to_string()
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
        kind_label,
        key_facts: Vec::new(),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn capture_screen_attachment(_interactive: bool) -> Result<ChatAttachment, String> {
    Err("屏幕截取目前仅支持 macOS 与 Windows".to_string())
}

fn attachment_from_inspection(info: file_inspect::FileInspection) -> ChatAttachment {
    if info.is_image {
        ChatAttachment {
            kind: "image".to_string(),
            name: info.name,
            path: info.path,
            mime: info.image_mime,
            data_url: info.image_data_url,
            text_preview: String::new(),
            ocr_text: info.extracted_text,
            frontmost_app: String::new(),
            kind_label: info.kind_label,
            key_facts: info.key_facts,
        }
    } else {
        ChatAttachment {
            kind: "file".to_string(),
            name: info.name,
            path: info.path,
            mime: String::new(),
            data_url: String::new(),
            text_preview: info.extracted_text,
            ocr_text: String::new(),
            frontmost_app: String::new(),
            kind_label: info.kind_label,
            key_facts: info.key_facts,
        }
    }
}

fn build_file_attachment(path: &Path) -> Option<ChatAttachment> {
    file_inspect::inspect_path(path).map(attachment_from_inspection)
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
    if let Some(h) = crate::paths::home_dir() {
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

fn resolve_provider_credentials(
    prov: &settings::ManagedProvider,
) -> Result<(String, String), String> {
    let preset = crate::providers::find(&prov.id);
    let key = if !prov.api_key.trim().is_empty() {
        prov.api_key.trim().to_string()
    } else if let Some(pr) = preset {
        if let Some(found) = discover_key(pr.env_keys) {
            found
        } else if pr.allow_empty_key {
            "local".to_string()
        } else {
            return Err(format!(
                "未找到「{}」的 API Key，请在「设置 → 模型服务」中填写。",
                prov.name
            ));
        }
    } else {
        return Err(format!(
            "未找到「{}」的 API Key，请在「设置 → 模型服务」中填写。",
            prov.name
        ));
    };

    let base_url = if !prov.base_url.trim().is_empty() {
        prov.base_url.trim().to_string()
    } else if let Some(pr) = preset {
        if !pr.default_base_url.is_empty() {
            pr.default_base_url.to_string()
        } else {
            return Err(format!(
                "请为「{}」填写 API 地址（设置 → 模型服务）。",
                prov.name
            ));
        }
    } else {
        return Err(format!(
            "请为「{}」填写 API 地址（设置 → 模型服务）。",
            prov.name
        ));
    };

    Ok((base_url, key))
}

fn resolve_specific_ref(s: &settings::ShellSettings, model_ref: &str) -> Result<ResolvedLlm, String> {
    let Some((pid, mid)) = model_ref.split_once("::") else {
        return Err("模型标识格式无效".to_string());
    };
    let Some(prov) = s.model_providers.iter().find(|p| p.id == pid) else {
        return Err(format!("未找到模型服务商「{pid}」，请在「设置 → 模型服务」中重新选择。"));
    };
    let (base_url, api_key) = resolve_provider_credentials(prov)?;
    let model_name = prov
        .models
        .iter()
        .find(|m| m.id == mid)
        .map(|m| if m.name.trim().is_empty() { mid } else { m.name.as_str() })
        .unwrap_or(mid);
    let kind = if prov.protocol.eq_ignore_ascii_case("gemini") {
        "gemini"
    } else {
        "openai"
    };
    Ok(ResolvedLlm {
        kind,
        provider_label: format!("{} · {model_name}", prov.name),
        base_url: if kind == "gemini" {
            base_url.trim_end_matches('/').to_string()
        } else {
            base_url
        },
        api_key,
        model: mid.to_string(),
    })
}

/// Resolve the configured backend LLM for `Chat`, `Vision`, or `Audio` from the unified model list.
pub fn resolve_model_for_role(role: ModelRole) -> Result<ResolvedLlm, String> {
    let s = settings::get();
    let chosen_ref = match role {
        ModelRole::Chat => s.active_chat_model.trim(),
        ModelRole::Vision => {
            let v = s.vision_model.trim();
            if !v.is_empty() && v != "follow_chat" {
                v
            } else {
                s.active_chat_model.trim()
            }
        }
        ModelRole::Audio => {
            let a = s.audio_model.trim();
            if !a.is_empty() && a != "follow_chat" {
                a
            } else {
                s.active_chat_model.trim()
            }
        }
    };

    if chosen_ref.contains("::") {
        return resolve_specific_ref(&s, chosen_ref);
    }

    // `"auto"`: 1) enabled providers with explicit API key; 2) enabled providers with discovered env/DSH key;
    // 3) enabled local providers (`allow_empty_key`); 4) any built-in provider with discovered env/DSH key.
    for prov in s.model_providers.iter().filter(|p| p.enabled && !p.api_key.trim().is_empty()) {
        if let Some(first_model) = prov.models.first() {
            if let Ok(resolved) =
                resolve_specific_ref(&s, &format!("{}::{}", prov.id, first_model.id))
            {
                return Ok(resolved);
            }
        }
    }
    for prov in s.model_providers.iter().filter(|p| p.enabled) {
        let Some(first_model) = prov.models.first() else {
            continue;
        };
        let preset = crate::providers::find(&prov.id);
        let has_env = preset
            .map(|pr| discover_key(pr.env_keys).is_some())
            .unwrap_or(false);
        if has_env {
            if let Ok(resolved) =
                resolve_specific_ref(&s, &format!("{}::{}", prov.id, first_model.id))
            {
                return Ok(resolved);
            }
        }
    }
    for prov in s.model_providers.iter().filter(|p| p.enabled) {
        let Some(first_model) = prov.models.first() else {
            continue;
        };
        let is_local = crate::providers::find(&prov.id)
            .map(|pr| pr.allow_empty_key)
            .unwrap_or(false);
        if is_local {
            if let Ok(resolved) =
                resolve_specific_ref(&s, &format!("{}::{}", prov.id, first_model.id))
            {
                return Ok(resolved);
            }
        }
    }
    for prov in &s.model_providers {
        let Some(first_model) = prov.models.first() else {
            continue;
        };
        if let Some(pr) = crate::providers::find(&prov.id) {
            if discover_key(pr.env_keys).is_some() {
                if let Ok(resolved) =
                    resolve_specific_ref(&s, &format!("{}::{}", prov.id, first_model.id))
                {
                    return Ok(resolved);
                }
            }
        }
    }

    Err("尚未检测到可用的后端模型。请在「设置 → 模型服务」中启用服务商并配置 API Key 与模型。".to_string())
}

/// Whether at least one usable backend model is configured for the given role.
pub fn has_available_model(role: ModelRole) -> bool {
    resolve_model_for_role(role).is_ok()
}

fn resolve_llm_config(has_images: bool) -> Result<ResolvedLlm, String> {
    resolve_model_for_role(if has_images {
        ModelRole::Vision
    } else {
        ModelRole::Chat
    })
}

fn strip_internal_tags(raw: &str) -> String {
    let mut s = raw.to_string();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            break;
        };
        if let Some(rel_end) = lower[start + 7..].find("</think>") {
            let end = start + 7 + rel_end + 8;
            s.replace_range(start..end, " ");
        } else {
            s.truncate(start);
            break;
        }
    }
    while let Some(start) = s.find("<asumi_") {
        if let Some(rel_end) = s[start..].find('>') {
            s.replace_range(start..start + rel_end + 1, " ");
        } else {
            s.truncate(start);
            break;
        }
    }
    s.trim().to_string()
}

/// Returns true when the backend returned empty or non-legal output (e.g. HTML error page).
pub fn is_non_legal_output(text: &str) -> bool {
    let clean = strip_internal_tags(text);
    if clean.is_empty() {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    if lower.starts_with("<!doctype html")
        || lower.starts_with("<html")
        || (clean.len() < 600
            && (lower.contains("502 bad gateway")
                || lower.contains("504 gateway time-out")
                || lower.contains("404 not found")
                || lower.contains("invalid content type")
                || lower.contains("unknown variant `image_url`")
                || lower.contains("unknown variant `input_audio`")))
    {
        return true;
    }
    false
}

/// Returns true when a model response indicates it cannot view/see images.
pub fn is_blind_refusal(text: &str) -> bool {
    let clean = strip_internal_tags(text);
    if clean.is_empty() {
        return false;
    }
    const ZH_PATTERNS: &[&str] = &[
        "无法查看图片",
        "无法看到图片",
        "无法直接查看图片",
        "无法直接看到图片",
        "无法识别图片",
        "无法读取图片",
        "无法处理图片",
        "无法解析图片",
        "看不见图片",
        "看不到图片",
        "看不见画面",
        "看不到画面",
        "看不到这张图",
        "看不见这张图",
        "无法查看图像",
        "无法看到图像",
        "不支持图片",
        "不支持图像",
        "不支持视觉",
        "纯文本模型",
        "没有视觉能力",
        "图片不可见",
        "图像不可见",
        "无法查看您发送的图片",
        "无法看到您提供的图片",
        "无法查看屏幕截图",
        "看不到你的屏幕",
        "看不见你的屏幕",
        "没有收到图片",
        "未收到图片",
        "没有附带图片",
    ];
    if ZH_PATTERNS.iter().any(|p| clean.contains(p)) {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    const EN_PATTERNS: &[&str] = &[
        "cannot see the image",
        "can't see the image",
        "cannot view the image",
        "can't view the image",
        "unable to view image",
        "unable to see image",
        "unable to see the image",
        "unable to view the image",
        "cannot view images",
        "can't view images",
        "cannot see images",
        "can't see images",
        "don't have the ability to view image",
        "don't have the ability to see image",
        "as a text-based",
        "as an ai text",
        "text-only model",
        "do not support image",
        "doesn't support image",
        "does not support image",
        "cannot process image",
        "can't process image",
        "image is not visible",
    ];
    EN_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Returns true when a model response indicates it cannot hear/process audio.
pub fn is_deaf_refusal(text: &str) -> bool {
    let clean = strip_internal_tags(text);
    if clean.is_empty() {
        return false;
    }
    const ZH_PATTERNS: &[&str] = &[
        "无法收听",
        "无法听取",
        "无法听到",
        "听不见声音",
        "听不到声音",
        "听不见音频",
        "听不到音频",
        "听不见这首歌",
        "听不到这首歌",
        "无法播放或收听",
        "无法处理音频",
        "无法解析音频",
        "无法识别音频",
        "无法读取音频",
        "不支持音频",
        "不支持语音输入",
        "没有听觉",
        "音频不可见",
        "无法直接听",
        "没有收到音频",
        "未收到音频",
        "纯文本模型",
    ];
    if ZH_PATTERNS.iter().any(|p| clean.contains(p)) {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    const EN_PATTERNS: &[&str] = &[
        "cannot listen to",
        "can't listen to",
        "unable to listen",
        "cannot hear",
        "can't hear",
        "unable to hear",
        "cannot process audio",
        "can't process audio",
        "do not support audio",
        "doesn't support audio",
        "does not support audio",
        "unable to access the audio",
        "text-only model",
        "as a text-based",
    ];
    EN_PATTERNS.iter().any(|p| lower.contains(p))
}

fn vision_fallback_voice() -> VoiceHeader {
    VoiceHeader {
        emotion: "helpless".to_string(),
        blush: true,
        outfit: String::new(),
        ja: VISION_FALLBACK_JA.to_string(),
        zh: VISION_FALLBACK_ZH.to_string(),
    }
}

fn audio_fallback_voice() -> VoiceHeader {
    VoiceHeader {
        emotion: "helpless".to_string(),
        blush: true,
        outfit: String::new(),
        ja: AUDIO_FALLBACK_JA.to_string(),
        zh: AUDIO_FALLBACK_ZH.to_string(),
    }
}

fn memory_file_path() -> Option<PathBuf> {
    let home = crate::paths::home_dir()?;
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
    let now_str = chrono::Local::now().format("%Y-%m-%d %H:%M (%A)").to_string();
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
        let line = (vh.ja.clone(), vh.zh.clone(), vh.emotion.clone(), Some(vh.blush));
        std::thread::spawn(move || tts::say_with_blush(&handle, &[line]));
    } else {
        let typing_ms = pet::speech_typing_ms(&vh.zh, &vh.ja);
        pet::say_pair(app, &vh.zh, &vh.ja);
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(typing_ms));
            pet::speech_done(&handle);
        });
    }
}

/// Incremental parser that strips leading `<asumi_voice .../>` and `<asumi_cmd .../>`
/// tags from the streamed model output and forwards visible Markdown deltas immediately
/// (or holds initial deltas on multimodal turns so blind/deaf refusals can be intercepted cleanly).
struct StreamTagFilter {
    pending: String,
    header_done: bool,
    voice: Option<VoiceHeader>,
    visible: String,
    defer_voice_and_deltas: bool,
    voice_dispatched: bool,
    held_deltas: String,
    pending_cmds: Vec<String>,
}

impl StreamTagFilter {
    fn new(defer_voice_and_deltas: bool) -> Self {
        Self {
            pending: String::new(),
            header_done: false,
            voice: None,
            visible: String::new(),
            defer_voice_and_deltas,
            voice_dispatched: false,
            held_deltas: String::new(),
            pending_cmds: Vec::new(),
        }
    }

    fn flush_deferred(&mut self, app: &AppHandle) {
        if !self.defer_voice_and_deltas {
            return;
        }
        self.defer_voice_and_deltas = false;
        if let Some(ref vh) = self.voice {
            if !self.voice_dispatched {
                self.voice_dispatched = true;
                trigger_voice_header(app, vh);
                emit_chat_event(
                    app,
                    &json!({
                        "type": "voice",
                        "emotion": vh.emotion,
                        "zh": vh.zh,
                        "ja": vh.ja,
                    }),
                );
            }
        }
        for cmd_tag in self.pending_cmds.drain(..) {
            execute_cmd_tag(app, &cmd_tag);
        }
        if !self.held_deltas.is_empty() {
            let chunk = std::mem::take(&mut self.held_deltas);
            emit_chat_event(app, &json!({ "type": "delta", "text": chunk }));
        }
    }

    fn push(&mut self, app: &AppHandle, chunk: &str) -> String {
        if self.header_done {
            self.visible.push_str(chunk);
            if self.defer_voice_and_deltas {
                self.held_deltas.push_str(chunk);
                return String::new();
            }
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
                        if !self.defer_voice_and_deltas {
                            self.voice_dispatched = true;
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
                        }
                        self.voice = Some(vh);
                    } else if tag.starts_with("<asumi_cmd") {
                        if self.defer_voice_and_deltas {
                            self.pending_cmds.push(tag);
                        } else {
                            execute_cmd_tag(app, &tag);
                        }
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
            self.visible.push_str(&self.pending);
            if self.defer_voice_and_deltas {
                self.held_deltas.push_str(&self.pending);
            } else {
                emitted.push_str(&self.pending);
            }
            self.pending.clear();
            break;
        }
        emitted
    }

    fn finish(&mut self) -> String {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            self.visible.push_str(&rest);
            if self.defer_voice_and_deltas {
                self.held_deltas.push_str(&rest);
                return String::new();
            }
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
            let kind_meta = if att.kind_label.is_empty() {
                String::new()
            } else {
                format!(" · {}", att.kind_label)
            };
            composed_user.push_str(&format!(
                "\n\n[附加文件：{}{kind_meta}（{}）]",
                att.name, att.path
            ));
            if !att.key_facts.is_empty() {
                composed_user.push_str(&format!("\n[本地提取的关键信息]\n- {}", att.key_facts.join("\n- ")));
            }
            if !att.text_preview.trim().is_empty() {
                composed_user.push_str(&format!("\n[提取文本内容]\n{}", att.text_preview));
            }
        } else if att.kind == "image" {
            if !att.frontmost_app.is_empty() {
                composed_user.push_str(&format!("\n\n[截图前台窗口：{}]", att.frontmost_app));
            } else if !att.name.is_empty() {
                let kind_meta = if att.kind_label.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", att.kind_label)
                };
                composed_user.push_str(&format!("\n\n[附加图片：{}{kind_meta}]", att.name));
            }
            if !att.key_facts.is_empty() {
                composed_user.push_str(&format!("\n[本地提取的关键信息]\n- {}", att.key_facts.join("\n- ")));
            }
        }
    }
    if let Some(ctx) = music_ctx.map(str::trim).filter(|s| !s.is_empty()) {
        composed_user.push_str("\n\n【系统实时采集的当前播放音乐与乐理上下文】\n");
        composed_user.push_str(ctx);
        if audio_clip.is_some() {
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
        if !image_atts.is_empty() || audio_clip.is_some() {
            let mut parts = vec![json!({ "type": "text", "text": composed_user })];
            for att in image_atts {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": att.data_url }
                }));
            }
            if let Some(bytes) = audio_clip {
                if !bytes.is_empty() {
                    parts.push(json!({
                        "type": "input_audio",
                        "input_audio": {
                            "data": encode_base64(bytes),
                            "format": "mp3"
                        }
                    }));
                }
            }
            messages.push(json!({ "role": "user", "content": parts }));
        } else {
            messages.push(json!({ "role": "user", "content": composed_user }));
        }

        let endpoint = crate::providers::openai_chat_completions_endpoint(&llm.base_url);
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

    let mut cmd = crate::paths::curl_command();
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

    let has_images = attachments.iter().any(|a| a.kind == "image" && !a.data_url.is_empty());
    let has_audio = audio_clip.map(|b| !b.is_empty()).unwrap_or(false);
    let mut filter = StreamTagFilter::new(has_images || has_audio);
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
                    // On multimodal turns, release held deltas once enough non-refusal text streams in.
                    if filter.defer_voice_and_deltas && filter.visible.chars().count() >= 180 {
                        let refuses_img = has_images && is_blind_refusal(&filter.visible);
                        let refuses_aud = has_audio && is_deaf_refusal(&filter.visible);
                        if !refuses_img && !refuses_aud {
                            filter.flush_deferred(app);
                        }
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

    // Check if the completed multimodal response is invalid or refuses image/audio input
    // BEFORE releasing deferred voice/deltas.
    let voice_text = filter
        .voice
        .as_ref()
        .map(|v| format!("{} {}", v.zh, v.ja))
        .unwrap_or_default();
    let combined_check = format!("{}\n{}", filter.visible, voice_text);
    if has_images && (is_non_legal_output(&filter.visible) || is_blind_refusal(&combined_check)) {
        return Err("INTERCEPT_BLIND".to_string());
    }
    if has_audio && (is_non_legal_output(&filter.visible) || is_deaf_refusal(&combined_check)) {
        return Err("INTERCEPT_DEAF".to_string());
    }

    // Valid response — flush any held multimodal voice header & deltas now.
    filter.flush_deferred(app);

    // Fallback: if model omitted `<asumi_voice>`, show a concise Chinese subtitle on the pet.
    if filter.voice.is_none() && !filter.visible.trim().is_empty() {
        let summary = first_spoken_sentence(&filter.visible);
        if !summary.is_empty() {
            let typing_ms = pet::speech_typing_ms(&summary, "");
            pet::set_emotion(app, "default");
            pet::say_pair(app, &summary, "");
            let handle = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(typing_ms));
                pet::speech_done(&handle);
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
    let provider_info = match resolve_model_for_role(ModelRole::Chat) {
        Ok(llm) => json!({ "ready": true, "label": llm.provider_label }),
        Err(msg) => json!({ "ready": false, "label": "未配置模型", "error": msg }),
    };
    json!({
        "store": store,
        "layout": current.quick_chat_layout,
        "voice": current.quick_chat_voice,
        "quiet": companion::is_quiet(),
        "theme": current.settings_theme,
        "harness": settings::effective_harness_label(),
        "provider": provider_info,
        "activeModelRef": current.active_chat_model,
        "models": settings::selectable_models(&current),
    })
}

/// Switch the active Quick Chat model from the unified model list and persist it.
#[tauri::command]
pub fn chat_set_model(app: AppHandle, model_ref: String) -> Value {
    let mut next = settings::get();
    let clean = model_ref.trim();
    next.active_chat_model = if clean.is_empty() {
        "auto".to_string()
    } else {
        clean.to_string()
    };
    let saved = settings::put(&app, next);
    crate::prefs::sync(&app);
    let provider_info = match resolve_model_for_role(ModelRole::Chat) {
        Ok(llm) => json!({ "ready": true, "label": llm.provider_label }),
        Err(msg) => json!({ "ready": false, "label": "未配置模型", "error": msg }),
    };
    json!({
        "ok": true,
        "activeModelRef": saved.active_chat_model,
        "provider": provider_info,
        "models": settings::selectable_models(&saved),
    })
}

/// Test connectivity of a provider + model from the Settings Unified Model Manager.
#[tauri::command]
pub async fn test_model_provider(
    provider_id: String,
    protocol: String,
    base_url: String,
    api_key: String,
    model: String,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let model_id = model.trim().to_string();
        if model_id.is_empty() {
            return Err("请先在模型列表中添加至少一个模型再测试连接".to_string());
        }
        let temp_prov = settings::ManagedProvider {
            id: provider_id.trim().to_string(),
            name: provider_id.trim().to_string(),
            protocol: protocol.trim().to_string(),
            base_url: base_url.trim().to_string(),
            api_key: api_key.trim().to_string(),
            enabled: true,
            is_builtin: crate::providers::find(provider_id.trim()).is_some(),
            models: vec![settings::ManagedModel {
                id: model_id.clone(),
                name: model_id.clone(),
            }],
        };
        let (resolved_base, resolved_key) = resolve_provider_credentials(&temp_prov)?;
        let kind = if temp_prov.protocol.eq_ignore_ascii_case("gemini") {
            "gemini"
        } else {
            "openai"
        };
        let llm = ResolvedLlm {
            kind,
            provider_label: format!("{} · {model_id}", temp_prov.id),
            base_url: if kind == "gemini" {
                resolved_base.trim_end_matches('/').to_string()
            } else {
                resolved_base
            },
            api_key: resolved_key,
            model: model_id,
        };
        let started = std::time::Instant::now();
        let reply = complete_with_llm(&llm, "Reply with OK.", "ping", 16, 20)?;
        let ms = started.elapsed().as_millis() as u64;
        Ok(json!({
            "ok": true,
            "latencyMs": ms,
            "reply": reply.trim().chars().take(60).collect::<String>(),
        }))
    })
    .await
    .map_err(|e| format!("测试任务异常：{e}"))?
}

/// Fetch remote model list from an OpenAI-compatible (`/v1/models`) or Gemini (`/v1beta/models`) endpoint.
#[tauri::command]
pub async fn fetch_provider_models(
    provider_id: String,
    protocol: String,
    base_url: String,
    api_key: String,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let temp_prov = settings::ManagedProvider {
            id: provider_id.trim().to_string(),
            name: provider_id.trim().to_string(),
            protocol: protocol.trim().to_string(),
            base_url: base_url.trim().to_string(),
            api_key: api_key.trim().to_string(),
            enabled: true,
            is_builtin: crate::providers::find(provider_id.trim()).is_some(),
            models: Vec::new(),
        };
        let (resolved_base, resolved_key) = resolve_provider_credentials(&temp_prov)?;
        let is_gemini = temp_prov.protocol.eq_ignore_ascii_case("gemini");
        let (url, auth_header) = if is_gemini {
            (
                format!(
                    "{}/v1beta/models?key={}",
                    resolved_base.trim_end_matches('/'),
                    resolved_key
                ),
                None,
            )
        } else {
            let trimmed = resolved_base.trim().trim_end_matches('#').trim_end_matches('/');
            let models_url = if let Some(prefix) = trimmed.strip_suffix("/chat/completions") {
                format!("{prefix}/models")
            } else if trimmed.ends_with("/v1")
                || trimmed.ends_with("/v2")
                || trimmed.ends_with("/v3")
                || trimmed.ends_with("/v4")
                || trimmed.contains("/compatible-mode/v1")
            {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            };
            (models_url, Some(format!("Authorization: Bearer {resolved_key}")))
        };

        let mut cmd = crate::paths::curl_command();
        cmd.args(["-sS", "--max-time", "15", "-H", "Accept: application/json"]);
        if let Some(auth) = auth_header {
            cmd.arg("-H").arg(auth);
        }
        let out = cmd
            .arg(&url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法启动 curl：{e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("获取模型列表失败：{err}"));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let val: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("解析模型列表响应失败：{e}"))?;
        if let Some(err_msg) = val
            .get("error")
            .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
        {
            return Err(format!("服务端返回错误：{err_msg}"));
        }

        let mut models: Vec<String> = Vec::new();
        if is_gemini {
            if let Some(arr) = val.get("models").and_then(|m| m.as_array()) {
                for item in arr {
                    if let Some(name) = item.get("name").and_then(|n| n.as_str()) {
                        let clean = name.strip_prefix("models/").unwrap_or(name).trim();
                        if !clean.is_empty() && !models.iter().any(|x| x == clean) {
                            models.push(clean.to_string());
                        }
                    }
                }
            }
        } else if let Some(arr) = val.get("data").and_then(|m| m.as_array()) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(|n| n.as_str()) {
                    let clean = id.trim();
                    if !clean.is_empty() && !models.iter().any(|x| x == clean) {
                        models.push(clean.to_string());
                    }
                }
            }
        }
        models.sort();
        Ok(json!({ "ok": true, "models": models }))
    })
    .await
    .map_err(|e| format!("获取模型列表异常：{e}"))?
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
        crate::paths::open_path_or_url(trimmed);
    }
}

#[tauri::command]
pub fn chat_new_session(app: AppHandle) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    new_session_in_store(&mut store);
    save_store(&app, &store);
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_switch_session(app: AppHandle, session_id: String) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    if switch_session_in_store(&mut store, &session_id) {
        save_store(&app, &store);
    }
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_clear_session(app: AppHandle, session_id: Option<String>) -> Value {
    let _g = STORE_LOCK.lock();
    let mut store = load_store(&app);
    delete_session_in_store(&mut store, session_id.as_deref());
    save_store(&app, &store);
    json!({ "store": store })
}

#[tauri::command]
pub fn chat_capture_screen(app: AppHandle, interactive: bool) {
    capture_and_open(&app, interactive);
}

/// Let the user pick one or more files via native OS file picker, inspect them
/// strictly read-only, and return them as Quick Chat attachments.
#[tauri::command]
pub async fn chat_pick_files(_app: AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let picked =
            crate::dialogs::pick_files("选择要让 Asumi 读取的文件（只读，不会修改原文件）")?;
        if picked.is_empty() {
            return Ok(json!({ "ok": true, "cancelled": true, "attachments": [] }));
        }
        let mut attachments = Vec::new();
        for path in picked.into_iter().take(6) {
            if let Some(info) = file_inspect::inspect_path(&path) {
                attachments.push(attachment_from_inspection(info));
            }
        }
        Ok(json!({ "ok": true, "cancelled": false, "attachments": attachments }))
    })
    .await
    .map_err(|e| format!("任务执行失败：{e}"))?
}

/// Instant 0-LLM local text & key-signal extraction for pending Quick Chat attachments.
/// Strictly read-only: formats already-extracted text and key facts directly into the conversation.
#[tauri::command]
pub fn chat_extract_local_only(app: AppHandle, attachments: Vec<ChatAttachment>) -> Value {
    if attachments.is_empty() {
        return json!({ "ok": false, "error": "没有待提取的附件" });
    }
    let att_names: Vec<String> = attachments.iter().map(|a| a.name.clone()).collect();
    let mut sections = Vec::with_capacity(attachments.len());
    for att in &attachments {
        let body = if att.kind == "image" {
            att.ocr_text.as_str()
        } else {
            att.text_preview.as_str()
        };
        sections.push(file_inspect::format_local_extract_markdown(
            &att.name,
            &att.kind_label,
            &att.key_facts,
            body,
        ));
    }
    let report = sections.join("\n\n---\n\n");
    let count = attachments.len();
    let first_name = att_names.first().cloned().unwrap_or_default();
    let spoken_zh = if count == 1 {
        format!("「{first_name}」的本地文本和关键信息已经提取好啦！")
    } else {
        format!("这 {count} 个文件的本地文本和关键信息都提取好啦！")
    };
    let spoken_ja = if count == 1 {
        format!("「{first_name}」のテキストと要点を抽出しましたよ、先輩！")
    } else {
        format!("{count}件のテキストと要点を抽出しましたよ、先輩！")
    };

    let store = {
        let _g = STORE_LOCK.lock();
        let mut store = load_store(&app);
        let active_id = store.active_id.clone();
        if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == active_id) {
            let user_display = format!("提取文本：{}", att_names.join("、"));
            if sess.messages.is_empty() {
                sess.title = user_display.chars().take(22).collect();
            }
            let now = now_unix();
            sess.messages.push(ChatMessage {
                role: "user".to_string(),
                content: user_display,
                emotion: String::new(),
                spoken_zh: String::new(),
                spoken_ja: String::new(),
                attachments: att_names,
                ts: now,
            });
            sess.messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: report,
                emotion: "glad".to_string(),
                spoken_zh: spoken_zh.clone(),
                spoken_ja: spoken_ja.clone(),
                attachments: Vec::new(),
                ts: now,
            });
            if sess.messages.len() > MAX_MESSAGES_PER_SESSION {
                let overflow = sess.messages.len() - MAX_MESSAGES_PER_SESSION;
                sess.messages.drain(0..overflow);
            }
            sess.updated_at = now;
        }
        save_store(&app, &store);
        store
    };

    pet::set_emotion(&app, "glad");
    let typing_ms = pet::speech_typing_ms(&spoken_zh, &spoken_ja);
    pet::say_pair(&app, &spoken_zh, &spoken_ja);
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(typing_ms));
        pet::speech_done(&handle);
    });

    json!({ "ok": true, "store": store })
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
    menu::open_dsh(&app);
    json!({ "ok": true, "copied": copied })
}

#[tauri::command]
pub fn chat_send(app: AppHandle, text: String, attachments: Vec<ChatAttachment>) -> Value {
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() && attachments.is_empty() {
        return json!({ "ok": false, "error": "消息为空" });
    }
    let has_images = attachments.iter().any(|a| a.kind == "image");
    let llm = match resolve_model_for_role(if has_images {
        ModelRole::Vision
    } else {
        ModelRole::Chat
    }) {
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
        let (music_ctx, audio_clip, audio_attempted, effective_llm) =
            if is_music_query(&trimmed, &history) {
                let mctx = crate::music::chat_music_context(&handle);
                let chosen = if mctx.audio_clip.is_some() {
                    resolve_model_for_role(ModelRole::Audio).unwrap_or_else(|_| llm.clone())
                } else {
                    llm.clone()
                };
                (
                    if mctx.text.is_empty() {
                        None
                    } else {
                        Some(mctx.text)
                    },
                    mctx.audio_clip,
                    mctx.audio_attempted,
                    chosen,
                )
            } else {
                (None, None, false, llm.clone())
            };

        let persist_assistant =
            |final_text: &str, voice_opt: &Option<VoiceHeader>| -> bool {
                let mut should_auto_title = false;
                let _g = STORE_LOCK.lock();
                let mut store = load_store(&handle);
                if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == session_id) {
                    sess.messages.push(ChatMessage {
                        role: "assistant".to_string(),
                        content: final_text.to_string(),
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
                    if !sess.auto_titled && sess.messages.len() >= 2 {
                        should_auto_title = true;
                    }
                    sess.updated_at = now_unix();
                }
                save_store(&handle, &store);
                should_auto_title
            };

        match stream_llm(
            &handle,
            gen,
            &effective_llm,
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
                let should_auto_title = persist_assistant(&final_text, &voice_opt);
                emit_chat_event(
                    &handle,
                    &json!({ "type": "done", "content": final_text }),
                );
                if should_auto_title && settings::get().chat_auto_title {
                    spawn_session_auto_title(
                        handle.clone(),
                        session_id.clone(),
                        effective_llm.clone(),
                        trimmed.clone(),
                        final_text.clone(),
                    );
                }
            }
            Err(err) => {
                if STREAM_GEN.load(Ordering::SeqCst) != gen {
                    return;
                }
                // Intercept invalid/unsupported/blind/deaf multimodal responses into Asumi's polite persona reply.
                if has_images || err == "INTERCEPT_BLIND" {
                    let vh = vision_fallback_voice();
                    let fallback = VISION_FALLBACK_ZH.to_string();
                    trigger_voice_header(&handle, &vh);
                    let _ = persist_assistant(&fallback, &Some(vh));
                    emit_chat_event(
                        &handle,
                        &json!({
                            "type": "replace",
                            "content": fallback,
                            "spokenZh": VISION_FALLBACK_ZH,
                        }),
                    );
                    emit_chat_event(&handle, &json!({ "type": "done", "content": fallback }));
                    return;
                }
                if audio_attempted || err == "INTERCEPT_DEAF" {
                    let vh = audio_fallback_voice();
                    let fallback = AUDIO_FALLBACK_ZH.to_string();
                    trigger_voice_header(&handle, &vh);
                    let _ = persist_assistant(&fallback, &Some(vh));
                    emit_chat_event(
                        &handle,
                        &json!({
                            "type": "replace",
                            "content": fallback,
                            "spokenZh": AUDIO_FALLBACK_ZH,
                        }),
                    );
                    emit_chat_event(&handle, &json!({ "type": "done", "content": fallback }));
                    return;
                }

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

fn complete_with_llm(
    llm: &ResolvedLlm,
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
    timeout_secs: u64,
) -> Result<String, String> {
    let seq = STREAM_GEN.fetch_add(1, Ordering::Relaxed);
    let req_path = std::env::temp_dir().join(format!(
        "asumi-oneshot-{}-{seq}.json",
        std::process::id()
    ));

    let (url, auth_header, body_json) = if llm.kind == "gemini" {
        let url = format!(
            "{}/v1beta/models/{}:generateContent?key={}",
            llm.base_url.trim_end_matches('/'),
            llm.model,
            llm.api_key
        );
        let body = json!({
            "system_instruction": { "parts": [{ "text": system_prompt }] },
            "contents": [{ "role": "user", "parts": [{ "text": user_prompt }] }],
            "generationConfig": {
                "temperature": 0.2,
                "maxOutputTokens": max_tokens.clamp(32, 8192)
            }
        });
        (url, None, body)
    } else {
        let endpoint = crate::providers::openai_chat_completions_endpoint(&llm.base_url);
        let body = json!({
            "model": llm.model,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ],
            "stream": false,
            "temperature": 0.2,
            "max_tokens": max_tokens.clamp(32, 8192)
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

    let timeout_str = timeout_secs.clamp(5, 120).to_string();
    let mut cmd = crate::paths::curl_command();
    cmd.args([
        "-sS",
        "--max-time",
        &timeout_str,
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
    Ok(text)
}

/// Non-streaming one-shot LLM completion reusing Quick Chat's discovered provider.
/// Used by the browser crawler synthesizer.
pub fn complete_text_oneshot(
    system_prompt: &str,
    user_prompt: &str,
    max_tokens: u32,
) -> Result<(String, String), String> {
    let llm = resolve_llm_config(false)?;
    let text = complete_with_llm(&llm, system_prompt, user_prompt, max_tokens.max(256), 90)?;
    Ok((text, llm.provider_label))
}

/// Non-streaming multimodal one-shot completion (supports images and/or MP3 audio clips
/// across both OpenAI-compatible and Gemini protocols).
fn complete_multimodal_oneshot(
    llm: &ResolvedLlm,
    system_prompt: &str,
    user_prompt: &str,
    images: &[ChatAttachment],
    audio_mp3: Option<&[u8]>,
    max_tokens: u32,
    timeout_secs: u64,
    temperature: f64,
) -> Result<String, String> {
    let seq = STREAM_GEN.fetch_add(1, Ordering::Relaxed);
    let req_path = std::env::temp_dir().join(format!(
        "asumi-mm-oneshot-{}-{seq}.json",
        std::process::id()
    ));

    let (url, auth_header, body_json) = if llm.kind == "gemini" {
        let mut user_parts = Vec::new();
        for att in images {
            if att.kind == "image" && !att.data_url.is_empty() {
                if let Some((_, b64)) = att.data_url.split_once(",") {
                    let mime = if att.mime.is_empty() { "image/jpeg" } else { &att.mime };
                    user_parts.push(json!({
                        "inline_data": { "mime_type": mime, "data": b64 }
                    }));
                }
            }
        }
        if let Some(bytes) = audio_mp3 {
            if !bytes.is_empty() {
                user_parts.push(json!({
                    "inline_data": { "mime_type": "audio/mpeg", "data": encode_base64(bytes) }
                }));
            }
        }
        user_parts.push(json!({ "text": user_prompt }));
        let url = format!(
            "{}/v1beta/models/{}:generateContent?key={}",
            llm.base_url.trim_end_matches('/'),
            llm.model,
            llm.api_key
        );
        let body = json!({
            "system_instruction": { "parts": [{ "text": system_prompt }] },
            "contents": [{ "role": "user", "parts": user_parts }],
            "generationConfig": {
                "temperature": temperature,
                "maxOutputTokens": max_tokens.clamp(64, 4096)
            }
        });
        (url, None, body)
    } else {
        let mut parts = vec![json!({ "type": "text", "text": user_prompt })];
        for att in images {
            if att.kind == "image" && !att.data_url.is_empty() {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": att.data_url }
                }));
            }
        }
        if let Some(bytes) = audio_mp3 {
            if !bytes.is_empty() {
                parts.push(json!({
                    "type": "input_audio",
                    "input_audio": { "data": encode_base64(bytes), "format": "mp3" }
                }));
            }
        }
        let endpoint = crate::providers::openai_chat_completions_endpoint(&llm.base_url);
        let body = json!({
            "model": llm.model,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": parts }
            ],
            "stream": false,
            "temperature": temperature,
            "max_tokens": max_tokens.clamp(64, 4096)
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

    let timeout_str = timeout_secs.clamp(5, 120).to_string();
    let mut cmd = crate::paths::curl_command();
    cmd.args([
        "-sS",
        "--max-time",
        &timeout_str,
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
    Ok(text)
}

/// Model-agnostic multimodal audio clip analysis for `music::analyze` (`asumi_music_analyze`).
pub fn analyze_audio_clip_oneshot(audio_mp3: &[u8], prompt: &str) -> Result<(Value, String), String> {
    let llm = resolve_model_for_role(ModelRole::Audio)?;
    let raw = complete_multimodal_oneshot(
        &llm,
        "你是一位对作曲、编曲、配器与人声非常敏感的音乐制作人。请严格按要求返回 JSON 对象，不要编造听不到的内容。",
        prompt,
        &[],
        Some(audio_mp3),
        1024,
        55,
        0.4,
    )?;
    if is_non_legal_output(&raw) || is_deaf_refusal(&raw) {
        return Err("INTERCEPT_DEAF".to_string());
    }
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim()
        .strip_suffix("```")
        .unwrap_or(trimmed)
        .trim();
    let parsed: Value = serde_json::from_str(stripped).map_err(|_| "INTERCEPT_DEAF".to_string())?;
    if !parsed.is_object() {
        return Err("INTERCEPT_DEAF".to_string());
    }
    Ok((parsed, llm.provider_label))
}

/// Extract leading `<asumi_voice .../>` and remaining visible text from a one-shot reply.
fn parse_oneshot_reply(raw: &str) -> (String, Option<VoiceHeader>) {
    let mut rest = raw.trim();
    let mut voice = None;
    loop {
        rest = rest.trim_start();
        if rest.starts_with("<asumi_voice") || rest.starts_with("<asumi_cmd") {
            if let Some(end_idx) = rest.find("/>") {
                let tag = &rest[..end_idx + 2];
                rest = &rest[end_idx + 2..];
                if tag.starts_with("<asumi_voice") {
                    voice = Some(parse_voice_tag(tag));
                }
                continue;
            }
        }
        break;
    }
    (rest.trim().to_string(), voice)
}

/// Scheduled `asumi_look` companion screen check: captures full screen (focusing primarily on
/// the topmost active application), interacts gently with `先輩`, applies blind interception on
/// failure/refusal, and logs the exchange quietly into Quick Chat history without stealing focus.
pub fn run_scheduled_screen_look(app: &AppHandle) {
    let Ok(llm) = resolve_model_for_role(ModelRole::Vision) else {
        return;
    };

    crate::agy_backdrop::set_capture_suppressed(true);
    std::thread::sleep(Duration::from_millis(80));
    let cap_res = capture_screen_attachment(false);
    crate::agy_backdrop::set_capture_suppressed(false);

    let Ok(att) = cap_res else {
        return;
    };
    let frontmost = att.frontmost_app.clone();
    let system_prompt = build_system_prompt(app);
    let user_prompt = if !frontmost.is_empty() {
        format!(
            "【定时屏幕陪伴 (asumi_look)】当前屏幕最顶部活动应用/窗口是：「{frontmost}」。\
             请结合全屏截图，重点观察并主要分析最顶部这个活动应用窗口里先輩正在做的事情，\
             用 1~2 句温柔、自然、有陪伴感、不打扰的口吻主动和先輩互动（如轻声关心进度、夸奖、聊一句画面里的有趣细节或提醒护眼），\
             不要生硬罗列桌面图标清单。第一行必须输出 <asumi_voice .../>，随后输出 1~2 句简短中文正文。"
        )
    } else {
        "【定时屏幕陪伴 (asumi_look)】请结合全屏截图，重点观察屏幕最前方活动应用窗口里先輩正在做的事情，\
         用 1~2 句温柔、自然、有陪伴感、不打扰的口吻主动和先輩互动（如轻声关心进度、夸奖、聊一句画面里的有趣细节或提醒护眼），\
         不要生硬罗列桌面图标清单。第一行必须输出 <asumi_voice .../>，随后输出 1~2 句简短中文正文。"
            .to_string()
    };

    let (final_text, vh) = match complete_multimodal_oneshot(
        &llm,
        &system_prompt,
        &user_prompt,
        &[att],
        None,
        512,
        60,
        0.7,
    ) {
        Ok(raw) => {
            let (visible, voice_opt) = parse_oneshot_reply(&raw);
            let voice_joined = voice_opt
                .as_ref()
                .map(|v| format!("{} {}", v.zh, v.ja))
                .unwrap_or_default();
            let check_str = format!("{visible}\n{voice_joined}");
            if is_non_legal_output(&visible) || is_blind_refusal(&check_str) {
                (VISION_FALLBACK_ZH.to_string(), vision_fallback_voice())
            } else {
                let text = if visible.is_empty() {
                    voice_opt
                        .as_ref()
                        .map(|v| v.zh.clone())
                        .unwrap_or_default()
                } else {
                    visible
                };
                let header = voice_opt.unwrap_or_else(|| VoiceHeader {
                    emotion: "default".to_string(),
                    blush: false,
                    outfit: String::new(),
                    ja: String::new(),
                    zh: first_spoken_sentence(&text),
                });
                (text, header)
            }
        }
        Err(_) => (VISION_FALLBACK_ZH.to_string(), vision_fallback_voice()),
    };

    trigger_voice_header(app, &vh);

    // Quietly record into the active Quick Chat session so the user can open Cmd+E and reply.
    {
        let _g = STORE_LOCK.lock();
        let mut store = load_store(app);
        let active_id = store.active_id.clone();
        if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == active_id) {
            let now = now_unix();
            let user_tag = if frontmost.is_empty() {
                "🖼️ [定时看看屏幕]".to_string()
            } else {
                format!("🖼️ [定时看看屏幕 · {frontmost}]")
            };
            sess.messages.push(ChatMessage {
                role: "user".to_string(),
                content: user_tag,
                emotion: String::new(),
                spoken_zh: String::new(),
                spoken_ja: String::new(),
                attachments: Vec::new(),
                ts: now,
            });
            sess.messages.push(ChatMessage {
                role: "assistant".to_string(),
                content: final_text,
                emotion: vh.emotion,
                spoken_zh: vh.zh,
                spoken_ja: vh.ja,
                attachments: Vec::new(),
                ts: now,
            });
            if sess.messages.len() > MAX_MESSAGES_PER_SESSION {
                let drop_n = sess.messages.len() - MAX_MESSAGES_PER_SESSION;
                sess.messages.drain(0..drop_n);
            }
            sess.updated_at = now;
        }
        save_store(app, &store);
    }
    eval_chat(
        app,
        "window.__asumiChatRefreshMeta && window.__asumiChatRefreshMeta();",
    );
}

/// Sanitize an LLM-generated session title (strips `<think>` blocks, XML tags,
/// markdown formatting, surrounding quotes/brackets, and trailing punctuation).
fn clean_generated_session_title(raw: &str) -> Option<String> {
    let mut s = raw.to_string();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(start) = lower.find("<think>") else {
            break;
        };
        if let Some(rel_end) = lower[start + 7..].find("</think>") {
            let end = start + 7 + rel_end + 8;
            s.replace_range(start..end, " ");
        } else {
            s.truncate(start);
            break;
        }
    }
    while let Some(start) = s.find("<asumi_") {
        if let Some(rel_end) = s[start..].find('>') {
            s.replace_range(start..start + rel_end + 1, " ");
        } else {
            s.truncate(start);
            break;
        }
    }
    let first_line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or("")
        .trim_start_matches(['#', '*', '-', ' ']);
    let stripped = first_line
        .strip_prefix("标题：")
        .or_else(|| first_line.strip_prefix("标题:"))
        .or_else(|| first_line.strip_prefix("Title:"))
        .or_else(|| first_line.strip_prefix("title:"))
        .unwrap_or(first_line)
        .trim();
    let trimmed = stripped
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '《' | '》' | '「' | '」' | '【' | '】'
            ) || c.is_whitespace()
        })
        .trim_end_matches(['.', '。', '!', '！', '?', '？', ':', '：', ';', '；'])
        .trim();
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let final_title: String = collapsed.chars().take(18).collect();
    if final_title.chars().count() < 2 {
        None
    } else {
        Some(final_title)
    }
}

/// Non-blocking background session auto-naming (inspired by Cherry Studio's TopicNamingService).
fn spawn_session_auto_title(
    app: AppHandle,
    session_id: String,
    llm: ResolvedLlm,
    user_msg: String,
    assistant_msg: String,
) {
    {
        let Ok(mut guard) = NAMING_IN_FLIGHT.lock() else {
            return;
        };
        let set = guard.get_or_insert_with(std::collections::HashSet::new);
        if !set.insert(session_id.clone()) {
            return;
        }
    }
    std::thread::spawn(move || {
        let user_snippet: String = user_msg.chars().take(240).collect();
        let reply_snippet: String = assistant_msg.chars().take(240).collect();
        let system = "Summarize the following conversation into a concise session title in the same language as the user's message (Chinese/Japanese: <= 14 characters; English: <= 6 words). Output ONLY the plain title string without quotes, markdown, emojis, or trailing punctuation.";
        let prompt = format!("User: {user_snippet}\nAssistant: {reply_snippet}");

        if let Ok(raw) = complete_with_llm(&llm, system, &prompt, 80, 15) {
            if let Some(new_title) = clean_generated_session_title(&raw) {
                let mut updated = false;
                {
                    let _g = STORE_LOCK.lock();
                    let mut store = load_store(&app);
                    if let Some(sess) = store.sessions.iter_mut().find(|s| s.id == session_id) {
                        if !sess.messages.is_empty() && !sess.auto_titled {
                            sess.title = new_title.clone();
                            sess.auto_titled = true;
                            updated = true;
                        }
                    }
                    if updated {
                        save_store(&app, &store);
                    }
                }
                if updated {
                    emit_chat_event(
                        &app,
                        &json!({
                            "type": "session-titled",
                            "sessionId": session_id,
                            "title": new_title,
                        }),
                    );
                }
            }
        }

        if let Ok(mut guard) = NAMING_IN_FLIGHT.lock() {
            if let Some(set) = guard.as_mut() {
                set.remove(&session_id);
            }
        }
    });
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

    #[test]
    fn cleans_generated_session_titles() {
        assert_eq!(
            clean_generated_session_title("<think>reasoning...</think>\n「Rust 异步架构讨论。」").as_deref(),
            Some("Rust 异步架构讨论")
        );
        assert_eq!(
            clean_generated_session_title("标题：《WebDAV 同步方案》").as_deref(),
            Some("WebDAV 同步方案")
        );
        assert_eq!(
            clean_generated_session_title("\"Mac Audio Sync\"").as_deref(),
            Some("Mac Audio Sync")
        );
    }

    #[test]
    fn detects_blind_and_deaf_refusals_without_false_positives() {
        assert!(is_blind_refusal("抱歉，我是一个纯文本模型，无法查看图片。"));
        assert!(is_blind_refusal("I'm sorry, I cannot see the image you uploaded."));
        assert!(!is_blind_refusal("先輩正在 VS Code 里写 Rust 的 Image 解析模块呢，加油哦！"));

        assert!(is_deaf_refusal("抱歉，我无法收听音频文件，请提供歌词。"));
        assert!(is_deaf_refusal("As a text-based model, I can't listen to audio clips."));
        assert!(!is_deaf_refusal("这首歌的副歌弦乐推进很细腻，人声气声很有画面感呢。"));

        assert!(is_non_legal_output("   "));
        assert!(is_non_legal_output("<html><body>502 Bad Gateway</body></html>"));
        assert!(!is_non_legal_output("先輩，这段代码看起来很整洁哦。"));
    }

    fn make_session(id: &str, title: &str, msg_count: usize) -> ChatSession {
        let messages = (0..msg_count)
            .map(|i| ChatMessage {
                role: "user".to_string(),
                content: format!("msg-{i}"),
                emotion: String::new(),
                spoken_zh: String::new(),
                spoken_ja: String::new(),
                attachments: Vec::new(),
                ts: i as u64,
            })
            .collect();
        ChatSession {
            id: id.to_string(),
            title: title.to_string(),
            auto_titled: msg_count > 0,
            updated_at: 100,
            messages,
        }
    }

    #[test]
    fn delete_session_removes_session_and_switches_or_recreates() {
        let mut store = SessionStore {
            active_id: "s1".to_string(),
            sessions: vec![
                make_session("s1", "对话一", 2),
                make_session("s2", "对话二", 1),
                make_session("s3", "对话三", 1),
            ],
        };

        // Delete active session -> removes s1 and switches active_id to remaining session.
        delete_session_in_store(&mut store, None);
        assert_eq!(store.sessions.len(), 2);
        assert!(!store.sessions.iter().any(|s| s.id == "s1"));
        assert_eq!(store.active_id, "s2");

        // Delete specific inactive session -> removes only s3, keeps s2 active.
        delete_session_in_store(&mut store, Some("s3"));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.active_id, "s2");

        // Delete last remaining session -> creates one fresh empty "新对话".
        delete_session_in_store(&mut store, None);
        assert_eq!(store.sessions.len(), 1);
        assert_ne!(store.active_id, "s2");
        assert_eq!(store.sessions[0].title, "新对话");
        assert!(store.sessions[0].messages.is_empty());
    }

    #[test]
    fn new_and_switch_session_do_not_accumulate_empty_ghosts() {
        let mut store = SessionStore {
            active_id: "music".to_string(),
            sessions: vec![
                make_session("ghost1", "新对话", 0),
                make_session("music", "分享音乐与闲聊", 3),
                make_session("ghost2", "新对话", 0),
                make_session("ghost3", "新对话", 0),
            ],
        };

        // Normalization prunes all inactive empty ghost sessions immediately.
        assert!(normalize_session_store(&mut store));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "music");

        // Clicking "new session" twice reuses the single active empty session.
        new_session_in_store(&mut store);
        let first_new_id = store.active_id.clone();
        assert_eq!(store.sessions.len(), 2);
        new_session_in_store(&mut store);
        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.active_id, first_new_id);

        // Switching back to a non-empty session prunes the abandoned empty draft.
        assert!(switch_session_in_store(&mut store, "music"));
        assert_eq!(store.active_id, "music");
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "music");
    }
}

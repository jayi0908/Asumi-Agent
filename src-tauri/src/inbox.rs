//! Secretary file inbox: files dragged & dropped onto the pet window.
//!
//! When the user drops files or folders onto Asumi on the desktop, she records
//! them here so any connected MCP agent (DeepSeek Harness) can inspect them via
//! `asumi_inbox` and classify, rename, summarize, or organize them.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::AppHandle;

use crate::{file_inspect, pet, settings};

const MAX_ITEMS: usize = 64;
const MAX_INBOX_PREVIEW_CHARS: usize = 3_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DroppedFile {
    pub path: String,
    pub name: String,
    pub extension: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub dropped_at: u64,
    pub kind_label: String,
    pub key_facts: Vec<String>,
    pub extracted_preview: String,
}

static INBOX: Mutex<Vec<DroppedFile>> = Mutex::new(Vec::new());

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn preview_snippet(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("…");
            break;
        }
        out.push(ch);
    }
    out
}

/// Record dropped paths, run read-only text/key-info extraction in the background,
/// and give immediate desktop feedback through the pet.
pub fn handle_drop(app: &AppHandle, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        let timestamp = now_unix();
        let mut inspections = Vec::with_capacity(paths.len());
        let mut added = Vec::with_capacity(paths.len());

        for path in paths.into_iter().take(12) {
            if let Some(info) = file_inspect::inspect_path(&path) {
                added.push(DroppedFile {
                    path: info.path.clone(),
                    name: info.name.clone(),
                    extension: info.extension.clone(),
                    is_dir: info.is_dir,
                    size_bytes: info.size_bytes,
                    dropped_at: timestamp,
                    kind_label: info.kind_label.clone(),
                    key_facts: info.key_facts.clone(),
                    extracted_preview: preview_snippet(
                        &info.extracted_text,
                        MAX_INBOX_PREVIEW_CHARS,
                    ),
                });
                inspections.push(info);
            }
        }

        if added.is_empty() {
            pet::restore_emotion(&handle);
            return;
        }

        let count = added.len();
        let first_name = added
            .first()
            .map(|f| f.name.clone())
            .unwrap_or_default();
        let first_kind = added
            .first()
            .map(|f| f.kind_label.clone())
            .unwrap_or_default();

        if let Ok(mut guard) = INBOX.lock() {
            for item in added {
                // Avoid duplicate entries for the same path; refresh timestamp instead.
                guard.retain(|existing| existing.path != item.path);
                guard.push(item);
            }
            if guard.len() > MAX_ITEMS {
                let overflow = guard.len() - MAX_ITEMS;
                guard.drain(0..overflow);
            }
        }

        eprintln!("[asumi] inbox <- {count} dropped item(s) inspected (read-only)");

        // Audio drop fast-path: open「あすみ翻唱台」pre-loaded with the dropped song.
        if settings::get().drop_audio_to_sing {
            if let Some(audio_path) = inspections
                .iter()
                .find(|info| !info.is_dir && crate::sing::is_audio_path(&info.path))
                .map(|info| info.path.clone())
            {
                let song_name = std::path::Path::new(&audio_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(crate::audio::normalize_nfc)
                    .unwrap_or_else(|| first_name.clone());
                crate::sing_win::open_with_file(&handle, Some(&audio_path));
                pet::set_emotion(&handle, "excited");
                pet::say_pair(
                    &handle,
                    &format!("收到歌曲「{song_name}」啦！已在翻唱台载入，先輩点一下开始就能听我唱哦……♪"),
                    &format!("「{song_name}」を受け取りました！カバー台にセットしたよ、先輩……♪"),
                );
                pet::speech_done(&handle);
                return;
            }
        }

        if settings::get().drop_to_chat {
            crate::chat::open_with_inspections(&handle, inspections);
        }

        // Optionally copy a ready-to-paste prompt to the macOS clipboard so the
        // user can immediately ⌘V in DeepSeek Harness.
        let copied = if settings::get().inbox_auto_copy {
            copy_to_clipboard("请用 asumi_inbox 查看我刚拖给你的文件并帮我提取文本与关键信息。")
        } else {
            false
        };

        // Give immediate visual feedback on the pet (bilingual zh + ja).
        pet::set_emotion(&handle, "glad");
        let (zh, ja) = if count == 1 && !first_name.is_empty() {
            let kind_suffix = if first_kind.is_empty() {
                String::new()
            } else {
                format!("（{first_kind}）")
            };
            let zh = if copied {
                format!("已读取「{first_name}」{kind_suffix}！指令已复制，去工作台粘贴吧。")
            } else {
                format!("已读取「{first_name}」{kind_suffix}，可以提取文本或关键信息哦。")
            };
            let ja = format!("「{first_name}」を読み取りました！　テキストや要点をまとめましょうか、先輩？");
            (zh, ja)
        } else {
            let zh = if copied {
                format!("已读取 {count} 个文件！指令已复制，去工作台粘贴吧。")
            } else {
                format!("已读取 {count} 个文件，可以一起提取文本或关键信息哦。")
            };
            let ja = format!("{count}件のファイルを読み取りました！　要点をまとめましょうか、先輩？");
            (zh, ja)
        };
        let typing_ms = pet::speech_typing_ms(&zh, &ja);
        pet::say_pair(&handle, &zh, &ja);

        std::thread::sleep(std::time::Duration::from_millis(typing_ms));
        pet::speech_done(&handle);
    });
}

/// Snapshot all pending dropped files.
pub fn list() -> Vec<DroppedFile> {
    INBOX.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Clear all pending dropped files and return how many were removed.
pub fn clear() -> usize {
    let Ok(mut guard) = INBOX.lock() else {
        return 0;
    };
    let n = guard.len();
    guard.clear();
    n
}

/// Copy arbitrary text to the macOS clipboard (shared with Quick Chat handoff).
pub fn copy_text_to_clipboard(text: &str) -> bool {
    copy_to_clipboard(text)
}

#[cfg(target_os = "macos")]
fn copy_to_clipboard(text: &str) -> bool {
    let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn copy_to_clipboard(text: &str) -> bool {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};

    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes_len = wide.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let dst = GlobalLock(hmem) as *mut u16;
        if dst.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = !SetClipboardData(CF_UNICODETEXT, hmem).is_null();
        let _ = CloseClipboard();
        ok
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn copy_to_clipboard(_text: &str) -> bool {
    false
}

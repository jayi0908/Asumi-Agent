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

use crate::{pet, settings};

const MAX_ITEMS: usize = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DroppedFile {
    pub path: String,
    pub name: String,
    pub extension: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub dropped_at: u64,
}

static INBOX: Mutex<Vec<DroppedFile>> = Mutex::new(Vec::new());

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Record dropped paths and give immediate desktop feedback through the pet.
pub fn handle_drop(app: &AppHandle, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let timestamp = now_unix();
    let mut added = Vec::with_capacity(paths.len());

    for path in paths {
        let meta = std::fs::metadata(&path).ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size_bytes = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let extension = if is_dir {
            String::new()
        } else {
            path.extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase()
        };
        added.push(DroppedFile {
            path: path.to_string_lossy().to_string(),
            name,
            extension,
            is_dir,
            size_bytes,
            dropped_at: timestamp,
        });
    }

    let count = added.len();
    let first_name = added
        .first()
        .map(|f| f.name.clone())
        .unwrap_or_default();

    let added_for_chat = added.clone();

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

    eprintln!("[asumi] inbox <- {count} dropped item(s)");

    if settings::get().drop_to_chat {
        crate::chat::open_with_files(app, added_for_chat);
    }

    // Optionally copy a ready-to-paste prompt to the macOS clipboard so the
    // user can immediately ⌘V in DeepSeek Harness.
    let copied = if settings::get().inbox_auto_copy {
        copy_to_clipboard("请用 asumi_inbox 查看我刚拖给你的文件并帮我整理。")
    } else {
        false
    };

    // Give immediate visual feedback on the pet (bilingual zh + ja).
    pet::set_emotion(app, "glad");
    let (zh, ja) = if count == 1 && !first_name.is_empty() {
        let zh = if copied {
            format!("收到「{first_name}」啦！指令已复制，去工作台粘贴吧。")
        } else {
            format!("收到「{first_name}」啦！告诉我怎么处理吧。")
        };
        let ja = format!("「{first_name}」を受け取りました！　どう整理しましょうか、先輩？");
        (zh, ja)
    } else {
        let zh = if copied {
            format!("收到 {count} 个文件啦！指令已复制，去工作台粘贴吧。")
        } else {
            format!("收到 {count} 个文件啦！告诉我怎么整理吧。")
        };
        let ja = format!("{count}件のファイルを受け取りました！　整理はお任せくださいね、先輩。");
        (zh, ja)
    };
    let hold_ms = pet::speech_hold_ms(&zh, &ja);
    pet::say_pair(app, &zh, &ja);

    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(hold_ms));
        pet::speech_done(&handle);
        pet::restore_emotion(&handle);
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

#[cfg(not(target_os = "macos"))]
fn copy_to_clipboard(_text: &str) -> bool {
    false
}

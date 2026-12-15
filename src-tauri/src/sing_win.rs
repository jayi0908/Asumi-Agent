//! Standalone「あすみ翻唱台」AI singing & cover studio window.
//!
//! Opened from the menu-bar tray, pet context menu, Settings → Music tab, or
//! by dragging an audio file onto Asumi when `drop_audio_to_sing` is enabled.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::webview::PageLoadEvent;
use tauri::window::Color;
use tauri::{AppHandle, DragDropEvent, Manager, Theme, WebviewUrl, WebviewWindowBuilder, WindowEvent};

use crate::settings;

/// Window label of the Singing Studio.
pub const LABEL: &str = "sing";

const WIDTH: f64 = 920.0;
const HEIGHT: f64 = 640.0;

static SHOW_WHEN_READY: AtomicBool = AtomicBool::new(false);
static BUILDING: AtomicBool = AtomicBool::new(false);

struct BuildGuard;

impl Drop for BuildGuard {
    fn drop(&mut self) {
        BUILDING.store(false, Ordering::SeqCst);
    }
}

fn theme_bg_and_mode() -> (Color, Theme) {
    if settings::get().settings_theme == "light" {
        (Color(255, 255, 255, 255), Theme::Light)
    } else {
        (Color(20, 25, 38, 255), Theme::Dark)
    }
}

fn ensure_window(app: &AppHandle, initial_file: Option<&str>, show_on_ready: bool) {
    if show_on_ready {
        SHOW_WHEN_READY.store(true, Ordering::SeqCst);
    }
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

    let encoded_file =
        serde_json::to_string(&initial_file.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    let init = format!(
        "window.asumi = {{ invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {{}}) }}; \
         window.__ASUMI_INITIAL_AUDIO = {encoded_file};"
    );
    let (bg_color, win_theme) = theme_bg_and_mode();

    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("sing/index.html".into()))
        .title("あすみ翻唱台 — Asumi")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(760.0, 500.0)
        .resizable(true)
        .center()
        .visible(false)
        .background_color(bg_color)
        .theme(Some(win_theme))
        .initialization_script(&init)
        .on_page_load(|window, payload| {
            if matches!(payload.event(), PageLoadEvent::Finished)
                && SHOW_WHEN_READY.swap(false, Ordering::SeqCst)
            {
                let _ = window.show();
                let _ = window.set_focus();
            }
        })
        .build()
    {
        Ok(win) => {
            let win_handle = app.clone();
            win.on_window_event(move |event| {
                if let WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) = event {
                    if let Some(audio) = paths
                        .iter()
                        .find(|p| p.is_file() && crate::sing::is_audio_path(&p.to_string_lossy()))
                    {
                        let path_str = audio.to_string_lossy().to_string();
                        if let Some(w) = win_handle.get_webview_window(LABEL) {
                            let enc = serde_json::to_string(&path_str)
                                .unwrap_or_else(|_| "\"\"".to_string());
                            let _ = w.eval(format!(
                                "window.__asumiSingLoadFile && window.__asumiSingLoadFile({enc})"
                            ));
                        }
                    }
                }
            });
            eprintln!("[asumi] sing studio window ready");
        }
        Err(error) => eprintln!("[asumi] sing studio window failed: {error}"),
    }
}

/// Open or focus the「あすみ翻唱台」window, optionally pre-loading an audio file path.
pub fn open_with_file(app: &AppHandle, initial_file: Option<&str>) {
    let encoded_file =
        serde_json::to_string(&initial_file.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    if let Some(window) = app.get_webview_window(LABEL) {
        SHOW_WHEN_READY.store(false, Ordering::SeqCst);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if initial_file.is_some() {
            let _ = window.eval(format!(
                "window.__asumiSingLoadFile && window.__asumiSingLoadFile({encoded_file})"
            ));
        } else {
            let _ = window.eval("window.__asumiSingRefresh && window.__asumiSingRefresh()");
        }
        return;
    }

    let handle = app.clone();
    let file_owned = initial_file.map(str::to_string);
    std::thread::spawn(move || {
        ensure_window(&handle, file_owned.as_deref(), true);
        std::thread::sleep(Duration::from_millis(380));
        if SHOW_WHEN_READY.swap(false, Ordering::SeqCst) {
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || {
                if let Some(win) = h.get_webview_window(LABEL) {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            });
        }
    });
}

/// Open the Singing Studio with no pre-loaded file.
pub fn open(app: &AppHandle) {
    open_with_file(app, None);
}

/// Ask the Singing Studio window (if open) to refresh its job/playback/library state.
pub fn notify_update(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.eval("window.__asumiSingRefresh && window.__asumiSingRefresh()");
    }
}

/// Synchronize light/dark theme with the Settings window.
pub fn apply_theme(app: &AppHandle, theme: &str) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let (bg, mode) = if theme == "light" {
            (Color(255, 255, 255, 255), Theme::Light)
        } else {
            (Color(20, 25, 38, 255), Theme::Dark)
        };
        let _ = window.set_background_color(Some(bg));
        let _ = window.set_theme(Some(mode));
        let encoded = serde_json::to_string(theme).unwrap_or_else(|_| "\"dark\"".to_string());
        let _ = window.eval(format!(
            "document.documentElement.dataset.theme = {encoded};"
        ));
    }
}

/// Tauri command to open the standalone「あすみ翻唱台」window.
#[tauri::command]
pub fn sing_open_studio(app: AppHandle, path: Option<String>) {
    open_with_file(&app, path.as_deref());
}

//! Standalone「通知动态」in-app notification & crawled feed reader window.
//!
//! Opened from the menu-bar tray, pet context menu, or the Crawler tab in
//! Settings. Displays crawled notification items across all targets with
//! unread filtering, live updates, search, and external URL opening.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::webview::PageLoadEvent;
use tauri::window::Color;
use tauri::{AppHandle, Manager, Theme, WebviewUrl, WebviewWindowBuilder};

use crate::settings;

/// Window label of the in-app notification reader.
pub const LABEL: &str = "feeds";

const WIDTH: f64 = 940.0;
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

fn ensure_window(app: &AppHandle, initial_target: Option<&str>, show_on_ready: bool) {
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

    let encoded_target =
        serde_json::to_string(&initial_target.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    let init = format!(
        "window.asumi = {{ invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {{}}) }}; \
         window.__ASUMI_INITIAL_TARGET = {encoded_target};"
    );
    let (bg_color, win_theme) = theme_bg_and_mode();

    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("feeds/index.html".into()))
        .title("通知动态 — Asumi")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(740.0, 480.0)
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
        Ok(_win) => {
            eprintln!("[asumi] feeds window ready");
        }
        Err(error) => eprintln!("[asumi] feeds window failed: {error}"),
    }
}

/// Open or focus the「通知动态」window, optionally filtering to `target_id`.
pub fn open(app: &AppHandle, target_id: Option<&str>) {
    let encoded_target =
        serde_json::to_string(&target_id.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    if let Some(window) = app.get_webview_window(LABEL) {
        SHOW_WHEN_READY.store(false, Ordering::SeqCst);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if target_id.is_some() {
            let _ = window.eval(&format!(
                "window.__asumiSelectFeedTarget && window.__asumiSelectFeedTarget({encoded_target})"
            ));
        } else {
            let _ = window.eval(
                "window.__asumiFeedsEvent && window.__asumiFeedsEvent({type:'focus'})",
            );
        }
        return;
    }

    // Build on a background thread so synchronous main-thread menu callbacks
    // never re-enter WebviewWindowBuilder::build() on the UI thread.
    let handle = app.clone();
    let target_owned = target_id.map(str::to_string);
    std::thread::spawn(move || {
        ensure_window(&handle, target_owned.as_deref(), true);
        // Safety fallback in case PageLoadEvent::Finished is delayed.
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

/// Tauri command to open the standalone「通知动态」window.
#[tauri::command]
pub fn crawler_open_feeds(app: AppHandle, target_id: Option<String>) {
    open(&app, target_id.as_deref());
}

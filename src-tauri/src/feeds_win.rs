//! Standalone「通知动态」in-app notification & crawled feed reader window.
//!
//! Opened from the menu-bar tray, pet context menu, or the Crawler tab in
//! Settings. Displays crawled notification items across all targets with
//! unread filtering, live updates, search, and external URL opening.

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// Window label of the in-app notification reader.
pub const LABEL: &str = "feeds";

const WIDTH: f64 = 940.0;
const HEIGHT: f64 = 640.0;

/// Open or focus the「通知动态」window, optionally filtering to `target_id`.
pub fn open(app: &AppHandle, target_id: Option<&str>) {
    let encoded_target = serde_json::to_string(&target_id.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        if target_id.is_some() {
            let _ = window.eval(&format!(
                "window.__asumiSelectFeedTarget && window.__asumiSelectFeedTarget({encoded_target})"
            ));
        } else {
            let _ = window.eval("window.__asumiFeedsEvent && window.__asumiFeedsEvent({type:'focus'})");
        }
        return;
    }

    let init = format!(
        "window.asumi = {{ invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {{}}) }}; \
         window.__ASUMI_INITIAL_TARGET = {encoded_target};"
    );

    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("feeds/index.html".into()))
        .title("通知动态 — Asumi")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(740.0, 480.0)
        .resizable(true)
        .center()
        .initialization_script(&init)
        .build()
    {
        Ok(_) => eprintln!("[asumi] feeds window opened"),
        Err(error) => eprintln!("[asumi] feeds window failed: {error}"),
    }
}

/// Tauri command to open the standalone「通知动态」window.
#[tauri::command]
pub fn crawler_open_feeds(app: AppHandle, target_id: Option<String>) {
    open(&app, target_id.as_deref());
}

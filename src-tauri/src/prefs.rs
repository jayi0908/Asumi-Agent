//! The settings window.
//!
//! A plain local page with no frontend build, like the pet and loading pages.
//! It edits only shell-side settings: anything about the model, the persona, or
//! skills belongs to the engine and stays in the engine's own UI.
//!
//! The page talks to the shell through the injected `window.asumi` bridge
//! rather than `withGlobalTauri`, so the API is not exposed to the engine's web
//! client, which is an ordinary web page from the shell's point of view.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};
use tauri::webview::PageLoadEvent;
use tauri::window::Color;
use tauri::{AppHandle, Manager, Theme, WebviewUrl, WebviewWindowBuilder};

use crate::settings::{
    self, ShellSettings, APPEARANCES, CHAT_PROVIDERS, PET_FORMS, PRESENCES, QUICK_CHAT_LAYOUTS,
    SETTINGS_THEMES, SPRITE_MODES, SPRITE_PACKS, VOICE_BACKENDS,
};
use crate::{audio, backgrounds, chat, hotkeys, mcp, pet, sprite, tray, voice};

/// Window label of the settings window.
pub const LABEL: &str = "settings";

const WIDTH: f64 = 820.0;
const HEIGHT: f64 = 600.0;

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

fn ensure_window(app: &AppHandle, tab: Option<&str>, show_on_ready: bool) {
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

    let encoded_tab =
        serde_json::to_string(&tab.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    let init = format!(
        "window.asumi = {{ invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {{}}), convertFileSrc: (path) => window.__TAURI_INTERNALS__.convertFileSrc(path) }}; \
         window.__ASUMI_INITIAL_TAB = {encoded_tab};"
    );
    let (bg_color, win_theme) = theme_bg_and_mode();

    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("settings/index.html".into()))
        .title("设置")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(700.0, 480.0)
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
            eprintln!("[asumi] settings window ready");
        }
        Err(error) => eprintln!("[asumi] settings window failed: {error}"),
    }
}

/// Open the settings window, creating it on first use.
pub fn open(app: &AppHandle) {
    open_tab(app, None);
}

/// Open the settings window and optionally switch to a specific tab (e.g. `"crawler"`).
pub fn open_tab(app: &AppHandle, tab: Option<&str>) {
    let encoded_tab =
        serde_json::to_string(&tab.unwrap_or("")).unwrap_or_else(|_| "\"\"".to_string());
    if let Some(window) = app.get_webview_window(LABEL) {
        SHOW_WHEN_READY.store(false, Ordering::SeqCst);
        sync(app);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if tab.is_some() {
            let _ = window.eval(&format!(
                "window.__asumiSelectTab && window.__asumiSelectTab({encoded_tab})"
            ));
        }
        return;
    }

    // Build on a background thread so synchronous main-thread menu callbacks
    // never re-enter WebviewWindowBuilder::build() on the UI thread.
    let handle = app.clone();
    let tab_owned = tab.map(str::to_string);
    std::thread::spawn(move || {
        ensure_window(&handle, tab_owned.as_deref(), true);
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

/// Open the settings window directly on a named tab (used by the Feeds reader window).
#[tauri::command]
pub fn open_settings_tab(app: AppHandle, tab: String) {
    open_tab(&app, Some(tab.as_str()));
}

/// Everything the settings page needs to render itself.
#[tauri::command]
pub fn shell_settings() -> Value {
    // Logged because this is the only signal that the settings page loaded and
    // its injected bridge reached the shell.
    eprintln!("[asumi] settings page asked for its configuration");
    let current = settings::get();
    let harnesses = settings::effective_harnesses(&current);
    let discovered_harnesses = settings::discovered_harnesses();
    let resolved_path = settings::resolve_active_harness()
        .map(|(_, p)| p.to_string_lossy().to_string())
        .unwrap_or_default();
    json!({
        "settings": current,
        "mcpUrl": mcp::endpoint_url(),
        "selectableModels": settings::selectable_models(&current),
        "options": {
            "presences": PRESENCES,
            "appearances": APPEARANCES,
            "voiceBackends": VOICE_BACKENDS,
            "petForms": PET_FORMS,
            "spritePacks": SPRITE_PACKS,
            "spriteModes": SPRITE_MODES,
            "settingsThemes": SETTINGS_THEMES,
            "quickChatLayouts": QUICK_CHAT_LAYOUTS,
            "chatProviders": CHAT_PROVIDERS,
            "providerPresets": crate::providers::catalog_json(),
            "harnesses": harnesses,
            "discoveredHarnesses": discovered_harnesses,
            "resolvedHarnessPath": resolved_path,
            "voices": voice::selectable(),
        },
    })
}

/// Let the user browse and add a custom workbench application (`.exe` / `.lnk` / `.app`)
/// to `custom_harnesses` without overwriting previously added workbenches.
#[tauri::command]
pub async fn browse_dsh_app(app: AppHandle) -> Result<Value, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        crate::dialogs::pick_workbench_app("选择要添加的工作台程序（如 DeepSeek Harness / Antigravity）")
    })
    .await
    .map_err(|e| e.to_string())??;

    let Some(path) = picked else {
        return Ok(json!({ "ok": true, "cancelled": true }));
    };

    let raw_stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let display_name = settings::canonical_harness_name(raw_stem);
    let path_str = path.to_string_lossy().to_string();

    let mut next = settings::get();
    if let Some(existing) = next
        .custom_harnesses
        .iter_mut()
        .find(|h| h.name.eq_ignore_ascii_case(&display_name))
    {
        existing.name = display_name.clone();
        existing.path = path_str.clone();
    } else {
        next.custom_harnesses.push(settings::DiscoveredHarness {
            name: display_name.clone(),
            path: path_str.clone(),
        });
    }

    // Set as default primary automatically only when no default is configured yet
    // or when updating the currently active default's path.
    if next.dsh_app.trim().is_empty() || next.dsh_app.eq_ignore_ascii_case(&display_name) {
        next.dsh_app = display_name.clone();
        next.dsh_app_path = path_str;
    }

    let saved = settings::put(&app, next);
    apply_runtime_settings(&app, &saved);

    let harnesses = settings::effective_harnesses(&saved);
    let discovered_harnesses = settings::discovered_harnesses();
    let resolved_path = settings::resolve_active_harness()
        .map(|(_, p)| p.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(json!({
        "ok": true,
        "cancelled": false,
        "addedName": display_name,
        "settings": saved,
        "harnesses": harnesses,
        "discoveredHarnesses": discovered_harnesses,
        "resolvedHarnessPath": resolved_path,
    }))
}

/// Launch a specific workbench by display name directly from the Settings UI.
#[tauri::command]
pub fn open_harness(app: AppHandle, name: String) {
    crate::menu::open_harness_by_name(&app, &name);
}

/// Open the persisted `shell-settings.json` file in the system default editor.
#[tauri::command]
pub fn open_settings_file(app: AppHandle) {
    let Some(path) = settings::config_file_path(&app) else {
        return;
    };
    if !path.is_file() {
        settings::put(&app, settings::get());
    }
    crate::paths::open_path_or_url(&path.to_string_lossy());
}

/// The layered sprite catalog: packs, bodies, and faces with their canvas
/// offsets. Empty when the art is not on this machine.
#[tauri::command]
pub fn sprite_catalog() -> Value {
    sprite::catalog()
}

/// Show a sprite in the pet right now (legacy alias for `refresh_pet_sprite`).
#[tauri::command]
pub fn test_pet_sprite(app: AppHandle) {
    pet::refresh_sprite(&app);
}

/// Push the latest `ShellSettings` snapshot to the settings window if it is
/// open, so toggles made from menus stay in sync with the in-page `state`.
pub fn sync(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Ok(payload) = serde_json::to_string(&settings::get()) {
            let _ = window.eval(&format!(
                "window.__asumiSyncSettings && window.__asumiSyncSettings({payload})"
            ));
        }
    }
}

/// Explicitly refresh the pet's layered sprite according to the active selection rule.
#[tauri::command]
pub fn refresh_pet_sprite(app: AppHandle) {
    pet::refresh_sprite(&app);
}

/// Clear manual differential locks and restore default automatic outfit/headphone rules.
#[tauri::command]
pub fn reset_pet_differentials(app: AppHandle) {
    pet::reset_differential_defaults(&app);
}

/// Return one sprite PNG layer as a `data:image/png;base64,...` URL for settings thumbnails.
#[tauri::command]
pub fn sprite_layer_data_url(pack: String, id: String) -> Result<String, String> {
    sprite::layer_data_url(&pack, &id)
}

/// List built-in and user-imported theme backgrounds plus active rotation state.
#[tauri::command]
pub fn theme_backgrounds(app: AppHandle) -> Value {
    backgrounds::snapshot(&app)
}

/// Return a cached compact thumbnail data URL for one theme background.
#[tauri::command]
pub fn theme_background_thumb(app: AppHandle, id: String) -> Result<String, String> {
    backgrounds::thumbnail_data_url(&app, &id)
}

/// Immediately switch to another random eligible theme background.
#[tauri::command]
pub fn next_theme_background(app: AppHandle) -> Value {
    backgrounds::next(&app)
}

/// Open the native file picker to import custom background images.
#[tauri::command]
pub async fn import_theme_backgrounds(app: AppHandle) -> Result<Value, String> {
    let handle = app.clone();
    let imported = tauri::async_runtime::spawn_blocking(move || backgrounds::import_via_picker(&handle))
        .await
        .map_err(|e| e.to_string())??;
    Ok(json!({
        "imported": imported,
        "backgrounds": backgrounds::snapshot(&app),
        "settings": settings::get(),
    }))
}

/// Delete a user-imported custom background image.
#[tauri::command]
pub fn remove_theme_background(app: AppHandle, id: String) -> Result<Value, String> {
    backgrounds::remove_custom(&app, &id)?;
    Ok(json!({
        "backgrounds": backgrounds::snapshot(&app),
        "settings": settings::get(),
    }))
}

/// Remember the pet's current position as the default (settings button).
#[tauri::command]
pub fn set_default_pet_position(app: AppHandle) {
    pet::set_default_position(&app);
}

/// Move the pet back to her saved default position (settings window button).
#[tauri::command]
pub fn return_default_position(app: AppHandle) {
    pet::return_default(&app);
}

/// Discovered local audio tracks for the settings window.
#[tauri::command]
pub fn audio_catalog() -> Value {
    json!({
        "dir": audio::dir().to_string_lossy(),
        "tracks": audio::list_tracks(),
    })
}

/// Play one audio track from the settings window.
#[tauri::command]
pub fn audio_play(name: String, looping: Option<bool>) -> Value {
    match audio::play(&name, None, looping.unwrap_or(false)) {
        Ok(track) => json!({ "ok": true, "track": track }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

/// Stop any active ambient audio from the settings window.
#[tauri::command]
pub fn audio_stop() {
    audio::stop();
}

/// Apply a freshly saved or restored `ShellSettings` across all runtime subsystems.
pub fn apply_runtime_settings(app: &AppHandle, saved: &ShellSettings) {
    pet::apply_presence(app, &saved.presence);
    pet::apply_appearance(app, &saved.appearance);
    pet::apply_click_through(app, saved.click_through);
    pet::apply_on_top(app, saved.on_top);
    pet::apply_all_spaces(app, saved.all_spaces);
    // The sprite root may have moved, so re-allow it before the page reloads a
    // layer, then hand over the new form and catalog.
    sprite::allow(app);
    pet::apply_form(app, &saved.pet_form);
    pet::apply_sprite(app);
    pet::apply_caption_style(app);
    pet::apply_window_style(app);
    backgrounds::on_settings_changed(app);
    hotkeys::reload(app);
    chat::apply_settings(app);
    crate::sing_win::apply_theme(app, &saved.settings_theme);
    crate::sing_win::notify_update(app);
    // Voice settings are read at each utterance, so nothing to apply here.
    let sync_port = saved.mcp_port;
    std::thread::spawn(move || {
        let _ = crate::skills::sync_workbenches(sync_port);
    });
    tray::refresh(app);
}

/// Persist a settings change and apply it everywhere it matters.
#[tauri::command]
pub fn save_shell_settings(app: AppHandle, mut settings: ShellSettings) -> Value {
    // The window position belongs to the shell (drag and "回到默认位置"), not to
    // the page. The page holds a snapshot from when it opened, so trusting its
    // copy would drag the pet back to a stale spot whenever any other setting
    // was saved.
    let live = crate::settings::get();
    settings.pet_x = live.pet_x;
    settings.pet_y = live.pet_y;

    // Keep `dsh_app_path` synced when switching between discovered/custom workbenches or clearing.
    let chosen_name = settings.dsh_app.trim().to_string();
    if chosen_name.is_empty() {
        settings.dsh_app_path.clear();
    } else {
        if let Some(hit) = settings::effective_harnesses(&settings)
            .into_iter()
            .find(|h| h.name.eq_ignore_ascii_case(&chosen_name))
        {
            settings.dsh_app = hit.name;
            settings.dsh_app_path = hit.path;
        }
    }

    let saved = settings::put(&app, settings);
    apply_runtime_settings(&app, &saved);

    let resolved_path = settings::resolve_active_harness()
        .map(|(_, p)| p.to_string_lossy().to_string())
        .unwrap_or_default();
    json!({
        "settings": saved,
        "selectableModels": settings::selectable_models(&saved),
        "harnesses": settings::effective_harnesses(&saved),
        "discoveredHarnesses": settings::discovered_harnesses(),
        "resolvedHarnessPath": resolved_path,
    })
}

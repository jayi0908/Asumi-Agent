//! The settings window.
//!
//! A plain local page with no frontend build, like the pet and loading pages.
//! It edits only shell-side settings: anything about the model, the persona, or
//! skills belongs to the engine and stays in the engine's own UI.
//!
//! The page talks to the shell through the injected `window.asumi` bridge
//! rather than `withGlobalTauri`, so the API is not exposed to the engine's web
//! client, which is an ordinary web page from the shell's point of view.

use serde_json::{json, Value};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::settings::{
    self, ShellSettings, APPEARANCES, PET_FORMS, PRESENCES, SETTINGS_THEMES, SPRITE_MODES,
    SPRITE_PACKS, VOICE_BACKENDS,
};
use crate::{audio, mcp, pet, sprite, tray, voice};

/// Window label of the settings window.
pub const LABEL: &str = "settings";

const WIDTH: f64 = 820.0;
const HEIGHT: f64 = 600.0;

/// Open the settings window, creating it on first use.
pub fn open(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.show();
        let _ = window.set_focus();
        return;
    }

    // The page calls commands through this shim; the invoke entry point is
    // always present in a Tauri webview even without the global API. The sprite
    // previews load the layered art through the asset protocol, so the page also
    // gets `convertFileSrc`.
    let init = "window.asumi = { invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {}), convertFileSrc: (path) => window.__TAURI_INTERNALS__.convertFileSrc(path) };";

    // Served from the app's own origin: a file:// page counts as a remote
    // origin, and the IPC layer refuses custom commands to remote content.
    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("settings/index.html".into()))
        .title("设置")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(700.0, 480.0)
        .resizable(true)
        .center()
        .initialization_script(init)
        .build()
    {
        Ok(_) => eprintln!("[asumi] settings window opened"),
        Err(error) => eprintln!("[asumi] settings window failed: {error}"),
    }
}

/// Everything the settings page needs to render itself.
#[tauri::command]
pub fn shell_settings() -> Value {
    // Logged because this is the only signal that the settings page loaded and
    // its injected bridge reached the shell.
    eprintln!("[asumi] settings page asked for its configuration");
    let current = settings::get();
    json!({
        "settings": current,
        "mcpUrl": mcp::endpoint_url(),
        "options": {
            "presences": PRESENCES,
            "appearances": APPEARANCES,
            "voiceBackends": VOICE_BACKENDS,
            "petForms": PET_FORMS,
            "spritePacks": SPRITE_PACKS,
            "spriteModes": SPRITE_MODES,
            "settingsThemes": SETTINGS_THEMES,
            "harnesses": settings::detected_harnesses(),
            "voices": voice::selectable(),
        },
    })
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
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/open").arg(&path).spawn();
    }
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

/// Explicitly refresh the pet's layered sprite according to the active selection rule.
#[tauri::command]
pub fn refresh_pet_sprite(app: AppHandle) {
    pet::refresh_sprite(&app);
}

/// Return one sprite PNG layer as a `data:image/png;base64,...` URL for settings thumbnails.
#[tauri::command]
pub fn sprite_layer_data_url(pack: String, id: String) -> Result<String, String> {
    sprite::layer_data_url(&pack, &id)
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

    let saved = settings::put(&app, settings);

    pet::apply_presence(&app, &saved.presence);
    pet::apply_appearance(&app, &saved.appearance);
    pet::apply_click_through(&app, saved.click_through);
    pet::apply_on_top(&app, saved.on_top);
    pet::apply_all_spaces(&app, saved.all_spaces);
    // The sprite root may have moved, so re-allow it before the page reloads a
    // layer, then hand over the new form and catalog.
    sprite::allow(&app);
    pet::apply_form(&app, &saved.pet_form);
    pet::apply_sprite(&app);
    pet::apply_caption_style(&app);
    // Voice settings are read at each utterance, so nothing to apply here.
    tray::refresh(&app);

    json!({ "settings": saved })
}

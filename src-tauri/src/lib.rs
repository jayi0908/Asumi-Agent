//! Asumi Desktop companion host.
//!
//! Asumi runs as a lightweight, standalone desktop companion (pet window,
//! layered sprite renderer, Style-Bert-VITS2 voice pipeline, ambient audio,
//! drag-and-drop secretary file inbox, screen capture, and allowlisted macOS
//! Shortcuts/scripts). Instead of embedding DeepSeek Harness or coupling to
//! its internal Cordis APIs, this process exposes a standard local Streamable
//! HTTP MCP server (`mcp.rs`) that official DeepSeek Harness Desktop (or any
//! other MCP-capable agent) connects to.

pub mod audio;
pub mod commands;
pub mod companion;
pub mod inbox;
pub mod mcp;
pub mod menu;
pub mod music;
pub mod pet;
pub mod prefs;
pub mod settings;
pub mod skills;
pub mod sprite;
pub mod tray;
pub mod tts;
pub mod voice;

use tauri::{DragDropEvent, Manager, RunEvent, WindowEvent};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .invoke_handler(tauri::generate_handler![
            prefs::shell_settings,
            prefs::save_shell_settings,
            prefs::open_settings_file,
            prefs::sprite_catalog,
            prefs::sprite_layer_data_url,
            prefs::test_pet_sprite,
            prefs::refresh_pet_sprite,
            prefs::return_default_position,
            prefs::set_default_pet_position,
            prefs::audio_catalog,
            prefs::audio_play,
            prefs::audio_stop,
            skills::skills_catalog,
            skills::open_skills_dir,
            companion::focus_state,
            companion::focus_begin,
            companion::focus_cancel,
            commands::shortcut_catalog,
            pet::pet_start_drag,
            pet::pet_double_click,
            pet::pet_set_hit_rect,
            pet::pet_set_sd_mask,
            pet::pet_set_sprite_mask,
            menu::pet_context_menu
        ])
        .setup(|app| {
            let handle = app.handle().clone();

            // Settings first: the pet, tray, and MCP server all read them.
            settings::load(&handle);

            // Allow webviews to read the user's layered sprite art directory.
            sprite::allow(&handle);

            // Create the transparent pet window, keep the tray icon synced with
            // system theme changes, and accept drag-and-drop files for Asumi.
            pet::ensure(&handle);
            if let Some(pet_window) = handle.get_webview_window(pet::LABEL) {
                let event_handle = handle.clone();
                pet_window.on_window_event(move |event| match event {
                    WindowEvent::ThemeChanged(_) => tray::refresh_icon(&event_handle),
                    WindowEvent::Focused(_) => pet::resync_click_through(&event_handle),
                    WindowEvent::DragDrop(DragDropEvent::Enter { .. }) => {
                        pet::set_emotion(&event_handle, "surprised");
                    }
                    WindowEvent::DragDrop(DragDropEvent::Leave) => {
                        pet::set_emotion(&event_handle, "default");
                    }
                    WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => {
                        inbox::handle_drop(&event_handle, paths.clone());
                    }
                    _ => {}
                });
            }

            tray::install(&handle);

            if std::env::var_os("ASUMI_OPEN_SETTINGS").is_some() {
                prefs::open(&handle);
            }

            // Start the local Streamable HTTP MCP server so external agents
            // (DeepSeek Harness Desktop, Claude Code, etc.) can reach Asumi.
            mcp::spawn_server(handle.clone());

            // Start the gentle companionship heartbeat (time-of-day greetings
            // and optional stretch / late-night reminders).
            companion::spawn_heartbeat(handle);

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while running Asumi Agent")
        .run(|_app, event| {
            if let RunEvent::Exit = event {
                audio::shutdown();
                tts::shutdown();
            }
        });
}

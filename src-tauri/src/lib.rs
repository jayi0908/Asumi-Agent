//! Asumi Desktop companion host.
//!
//! Asumi runs as a lightweight, standalone desktop companion (pet window,
//! layered sprite renderer, Style-Bert-VITS2 voice pipeline, ambient audio,
//! drag-and-drop secretary file inbox, screen capture, and allowlisted macOS
//! Shortcuts/scripts). Instead of embedding DeepSeek Harness or coupling to
//! its internal Cordis APIs, this process exposes a standard local Streamable
//! HTTP MCP server (`mcp.rs`) that official DeepSeek Harness Desktop (or any
//! other MCP-capable agent) connects to.

pub mod agy_backdrop;
pub mod audio;
pub mod backgrounds;
pub mod backup;
pub mod browser_recorder;
pub mod chat;
pub mod commands;
pub mod companion;
pub mod crawler;
pub mod dialogs;
pub mod feeds_win;
pub mod file_inspect;
pub mod hotkeys;
pub mod inbox;
pub mod keychain;
pub mod mcp;
pub mod menu;
pub mod music;
pub mod notify;
pub mod paths;
pub mod pet;
pub mod prefs;
pub mod providers;
pub mod settings;
pub mod sing;
pub mod sing_win;
pub mod skills;
pub mod sprite;
pub mod tray;
pub mod tts;
pub mod voice;

use tauri::{DragDropEvent, Manager, RunEvent, WindowEvent};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Apply lightweight WebView2 browser flags once before Tauri creates the
    // shared WebView2 environment so all windows inherit identical options
    // (avoiding ERROR_INVALID_STATE) while cutting renderer/utility RAM.
    #[cfg(target_os = "windows")]
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--renderer-process-limit=2 --disable-features=msSmartScreenProtection,Translate,BackForwardCache,MediaRouter,OptimizationHints,AudioServiceOutOfProcess --gpu-rasterization-msaa-sample-count=0 --js-flags=--max-old-space-size=64",
        );
    }

    tauri::Builder::default()
        .register_uri_scheme_protocol("asumirec", |ctx, req| {
            browser_recorder::handle_uri_scheme_request(ctx.app_handle(), ctx.webview_label(), req)
        })
        .plugin(tauri_plugin_notification::init())
        .plugin(hotkeys::plugin())
        .invoke_handler(tauri::generate_handler![
            prefs::shell_settings,
            prefs::save_shell_settings,
            prefs::open_settings_file,
            prefs::open_settings_tab,
            prefs::browse_dsh_app,
            prefs::open_harness,
            prefs::sprite_catalog,
            prefs::sprite_layer_data_url,
            prefs::theme_backgrounds,
            prefs::theme_background_thumb,
            prefs::next_theme_background,
            prefs::import_theme_backgrounds,
            prefs::remove_theme_background,
            prefs::test_pet_sprite,
            prefs::refresh_pet_sprite,
            prefs::reset_pet_differentials,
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
            skills::workbench_integration_status,
            skills::sync_workbench_integrations,
            chat::chat_bootstrap,
            chat::chat_hide,
            chat::chat_start_drag,
            chat::chat_open_url,
            chat::chat_toggle_layout,
            chat::chat_toggle_voice,
            chat::chat_set_model,
            chat::test_model_provider,
            chat::fetch_provider_models,
            chat::chat_new_session,
            chat::chat_switch_session,
            chat::chat_clear_session,
            chat::chat_capture_screen,
            chat::chat_pick_files,
            chat::chat_extract_local_only,
            chat::chat_stop,
            chat::chat_handoff_to_harness,
            chat::chat_send,
            pet::pet_start_drag,
            pet::pet_double_click,
            pet::pet_poke_speak,
            pet::pet_set_hit_rect,
            pet::pet_set_sd_mask,
            pet::pet_set_sprite_mask,
            pet::pet_set_scale,
            pet::pet_set_resizing,
            menu::pet_context_menu,
            sing_win::sing_open_studio,
            sing::sing_bootstrap,
            sing::sing_probe_backend,
            sing::sing_pick_audio,
            sing::sing_start_convert,
            sing::sing_cancel_job,
            sing::sing_play,
            sing::sing_stop,
            sing::sing_delete_cover,
            sing::sing_export_cover,
            sing::sing_compress_library,
            sing::sing_open_covers_dir,
            feeds_win::crawler_open_feeds,
            crawler::crawler_catalog,
            crawler::crawler_targets,
            crawler::crawler_save_target,
            crawler::crawler_delete_target,
            crawler::crawler_toggle_target,
            crawler::crawler_run_target,
            crawler::crawler_run_all,
            crawler::crawler_test_target,
            crawler::crawler_test_saved_target,
            crawler::crawler_reset_target_state,
            crawler::crawler_create_component,
            crawler::crawler_open_components_dir,
            crawler::feed_items_query,
            crawler::feed_item_set_read,
            crawler::feed_items_mark_all_read,
            crawler::feed_item_delete,
            crawler::feed_items_clear,
            browser_recorder::recorder_open_browser,
            browser_recorder::recorder_open_reauth,
            browser_recorder::recorder_finish_reauth,
            browser_recorder::recorder_status,
            browser_recorder::recorder_close_browser,
            browser_recorder::recorder_synthesize,
            browser_recorder::recorder_apply_and_save,
            backup::backup_status,
            backup::backup_set_password,
            backup::backup_webdav_test,
            backup::backup_webdav_list,
            backup::backup_webdav_now,
            backup::backup_webdav_restore,
            backup::backup_webdav_delete,
            backup::backup_export_local,
            backup::backup_import_local
        ])
        .setup(|app| {
            let handle = app.handle().clone();

            // Cache Tauri's runtime resource directory first so sprite, music,
            // wallpaper, and crawler modules resolve bundled `.app` assets.
            paths::init(&handle);

            // Settings first: the pet, tray, hotkeys, and MCP server all read them.
            settings::load(&handle);
            tts::init_cache(&handle);
            sing::init(&handle);
            crawler::init(&handle);
            notify::init(&handle);

            // Sync Asumi's theme/regenerate plugins, Skills, MCP config, and persistent
            // persona into detected workbenches (DSHU / DSH / Antigravity) automatically.
            let sync_port = settings::get().mcp_port;
            std::thread::spawn(move || {
                let _ = skills::sync_workbenches(sync_port);
            });

            // Allow webviews to read the user's layered sprite art directory.
            sprite::allow(&handle);

            // Create the transparent pet window, keep the tray icon synced with
            // system theme changes, and accept drag-and-drop files for Asumi.
            // Quick Chat, Settings, and Feeds are created lazily on first open
            // and destroyed on close/idle to keep baseline RAM minimal.
            pet::ensure(&handle);
            if let Some(pet_window) = handle.get_webview_window(pet::LABEL) {
                let event_handle = handle.clone();
                pet_window.on_window_event(move |event| match event {
                    WindowEvent::ThemeChanged(_) => tray::refresh_icon(&event_handle),
                    WindowEvent::Focused(_) => pet::resync_click_through(&event_handle),
                    WindowEvent::Moved(_) => {
                        pet::refresh_cached_geometry(&event_handle);
                        chat::sync_beside_pet(&event_handle);
                    }
                    WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                        pet::refresh_cached_geometry(&event_handle);
                    }
                    WindowEvent::DragDrop(DragDropEvent::Enter { .. }) => {
                        pet::set_emotion(&event_handle, "surprised");
                    }
                    WindowEvent::DragDrop(DragDropEvent::Leave) => {
                        pet::restore_emotion(&event_handle);
                    }
                    WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. }) => {
                        inbox::handle_drop(&event_handle, paths.clone());
                    }
                    _ => {}
                });
            }

            tray::install(&handle);
            hotkeys::reload(&handle);

            if std::env::var_os("ASUMI_OPEN_SETTINGS").is_some() {
                prefs::open(&handle);
            }

            // Start the local Streamable HTTP MCP server so external agents
            // (DeepSeek Harness Desktop, Claude Code, etc.) can reach Asumi.
            mcp::spawn_server(handle.clone());

            // Start the gentle companionship heartbeat (time-of-day greetings,
            // fullscreen quiet-mode check, and optional stretch/late-night reminders).
            companion::spawn_heartbeat(handle.clone());

            // Start the background music & synced-lyrics watcher (drives cat-ear
            // headphones differential + desktop lyrics capsule).
            music::spawn_watcher(handle.clone());

            // Start the modular notification crawler scheduler.
            crawler::spawn_scheduler(handle.clone());

            // Start the optional scheduled WebDAV auto-backup loop.
            backup::spawn_auto_backup(handle.clone());

            // Start the Antigravity working-window backdrop tracker.
            agy_backdrop::spawn(handle);

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while running Asumi Agent")
        .run(|_app, event| match event {
            RunEvent::ExitRequested { code, api, .. } if code.is_none() => {
                // Keep the background tray companion running when auxiliary windows close.
                api.prevent_exit();
            }
            RunEvent::Exit => {
                menu::APP_EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
                audio::shutdown();
                sing::shutdown();
                tts::shutdown();
            }
            _ => {}
        });
}

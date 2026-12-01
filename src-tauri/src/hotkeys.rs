//! Global desktop shortcuts (`Cmd+E` Quick Chat, `Cmd+Shift+E` Look at Screen).
//!
//! Powered by `tauri-plugin-global-shortcut`. Shortcuts can be changed live in
//! Settings and re-registered via [`reload`] without restarting the app.

use std::sync::Mutex;

use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Wry};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::{chat, settings};

#[derive(Default)]
struct RegisteredShortcuts {
    quick_chat: Option<Shortcut>,
    look_screen: Option<Shortcut>,
}

static REGISTERED: Mutex<RegisteredShortcuts> = Mutex::new(RegisteredShortcuts {
    quick_chat: None,
    look_screen: None,
});

/// Build the global-shortcut plugin with a dynamic dispatcher.
pub fn plugin() -> TauriPlugin<Wry> {
    tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, shortcut, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }
            let (is_chat, is_look) = REGISTERED
                .lock()
                .map(|reg| {
                    (
                        reg.quick_chat.as_ref() == Some(shortcut),
                        reg.look_screen.as_ref() == Some(shortcut),
                    )
                })
                .unwrap_or((false, false));

            if is_chat {
                chat::toggle_window(app);
            } else if is_look {
                chat::capture_and_open(app, false);
            }
        })
        .build()
}

/// Unregister previous shortcuts and bind the ones currently configured in `ShellSettings`.
pub fn reload(app: &AppHandle) {
    let mgr = app.global_shortcut();
    let _ = mgr.unregister_all();

    let current = settings::get();
    let mut next = RegisteredShortcuts::default();

    let chat_raw = current.hotkey_quick_chat.trim();
    if !chat_raw.is_empty() {
        match chat_raw.parse::<Shortcut>() {
            Ok(sc) => match mgr.register(sc) {
                Ok(()) => {
                    eprintln!("[asumi] hotkey registered: quick_chat = {chat_raw}");
                    next.quick_chat = Some(sc);
                }
                Err(err) => eprintln!("[asumi] hotkey quick_chat ({chat_raw}) register failed: {err}"),
            },
            Err(err) => eprintln!("[asumi] hotkey quick_chat ({chat_raw}) invalid: {err}"),
        }
    }

    let look_raw = current.hotkey_look_screen.trim();
    if !look_raw.is_empty() && look_raw != chat_raw {
        match look_raw.parse::<Shortcut>() {
            Ok(sc) => match mgr.register(sc) {
                Ok(()) => {
                    eprintln!("[asumi] hotkey registered: look_screen = {look_raw}");
                    next.look_screen = Some(sc);
                }
                Err(err) => eprintln!("[asumi] hotkey look_screen ({look_raw}) register failed: {err}"),
            },
            Err(err) => eprintln!("[asumi] hotkey look_screen ({look_raw}) invalid: {err}"),
        }
    }

    if let Ok(mut guard) = REGISTERED.lock() {
        *guard = next;
    }
}

//! Menu-bar presence and the application menu.
//!
//! The tray is the control surface that is always reachable: it shows the main
//! window, switches Asumi's presence and appearance, and opens the settings
//! window. It is built entirely in Rust — nothing about it comes from the
//! agent.
//!
//! The icon is the snowflake from the original app. On macOS it is drawn as a
//! native template image so the system tints it for the menu bar; on Windows
//! and Linux its RGB channels are recoloured to match the current theme.

use std::sync::Mutex;

use tauri::image::Image;
use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder, PredefinedMenuItem};
#[cfg(target_os = "macos")]
use tauri::menu::MenuItemKind;
use tauri::tray::{MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Theme, Wry};

use crate::menu::{self, ITEM_SETTINGS};
use crate::pet;

const TRAY_ID: &str = "asumi-tray";

/// Snowflake grey levels: ink for a light menu bar, white for a dark one.
const ICON_ON_LIGHT: u8 = 0;
const ICON_ON_DARK: u8 = 255;

/// The snowflake, decoded once at compile time.
const SNOWFLAKE_PNG: &[u8] = include_bytes!("../icons/menubar-22.png");

static TRAY: Mutex<Option<TrayIcon<Wry>>> = Mutex::new(None);

/// Build the tray icon and its menu, reporting rather than propagating failure.
pub fn install(app: &AppHandle) {
    if let Err(error) = build(app) {
        eprintln!("[asumi] tray failed: {error}");
    }
    #[cfg(target_os = "macos")]
    install_app_menu(app);
    // One global listener resolves every menu id. It must be registered here,
    // not on the tray icon: a context menu popped from the pet window fires the
    // same global event, and a tray that failed to build must not take the
    // context menu down with it. Registering it once avoids handling one click
    // from both the tray's listener and the app's.
    app.on_menu_event(|app, event| menu::dispatch(app, event.id().as_ref()));
}

fn build(app: &AppHandle) -> tauri::Result<()> {
    let menu = menu(app)?;

    let click_handle = app.clone();
    let tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Asumi Desktop (MCP)")
        // Left click opens the configured workbench (or Settings if unconfigured); right click opens menu.
        .show_menu_on_left_click(false)
        // macOS renders the alpha mask as a native template; Windows uses the recoloured RGBA icon.
        .icon_templated(snowflake(icon_color(app)))
        .menu(&menu)
        .on_tray_icon_event(move |_tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } = event
            {
                menu::open_dsh(&click_handle);
            }
        })
        .build(app)?;

    if let Ok(mut guard) = TRAY.lock() {
        *guard = Some(tray);
    }
    Ok(())
}

/// Rebuild the tray menu and icon from the current settings.
///
/// Rebuilding beats tracking each check item: the tray, the settings window,
/// and the agent's own tools all change these values, and one path that always
/// reflects the store cannot drift out of date.
pub fn refresh(app: &AppHandle) {
    let Ok(menu) = menu(app) else { return };
    let icon = snowflake(icon_color(app));
    let tray = TRAY.lock().ok().and_then(|guard| guard.clone());
    if let Some(tray) = tray {
        let _ = tray.set_menu(Some(menu));
        let _ = tray.set_icon_templated(Some(icon));
    }
}

/// Redraw the icon for the current theme; called when the theme changes.
pub fn refresh_icon(app: &AppHandle) {
    let icon = snowflake(icon_color(app));
    let tray = TRAY.lock().ok().and_then(|guard| guard.clone());
    if let Some(tray) = tray {
        let _ = tray.set_icon_templated(Some(icon));
    }
}

/// The snowflake colour that contrasts with the current menu bar.
fn icon_color(app: &AppHandle) -> u8 {
    if is_dark(app) {
        ICON_ON_DARK
    } else {
        ICON_ON_LIGHT
    }
}

/// Whether the system is in dark mode, judged by the pet window.
fn is_dark(app: &AppHandle) -> bool {
    app.get_webview_window(pet::LABEL)
        .and_then(|window| window.theme().ok())
        .map(|theme| theme == Theme::Dark)
        .unwrap_or(false)
}

/// The snowflake in one grey level, alpha preserved.
///
/// Only the colour channels are rewritten, so the anti-aliased edges keep
/// blending correctly against either menu bar.
fn snowflake(color: u8) -> Image<'static> {
    let decoded = Image::from_bytes(SNOWFLAKE_PNG).expect("bundled snowflake is a valid PNG");
    let mut rgba = decoded.rgba().to_vec();
    for pixel in rgba.chunks_mut(4) {
        pixel[0] = color;
        pixel[1] = color;
        pixel[2] = color;
    }
    Image::new_owned(rgba, decoded.width(), decoded.height())
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let quick_chat_label = if cfg!(target_os = "macos") {
        "快速对话 (⌘E)"
    } else {
        "快速对话 (Ctrl+E)"
    };
    let look_screen_label = if cfg!(target_os = "macos") {
        "让あすみ看看屏幕 (⌘⇧E)"
    } else {
        "让あすみ看看屏幕 (Ctrl+Shift+E)"
    };
    let quick_chat = MenuItemBuilder::with_id(menu::ITEM_QUICK_CHAT, quick_chat_label).build(app)?;
    let look_screen = MenuItemBuilder::with_id(menu::ITEM_LOOK_SCREEN, look_screen_label).build(app)?;
    let open_feeds = menu::open_feeds_item(app)?;
    let crawl_all = MenuItemBuilder::with_id(menu::ITEM_CRAWL_ALL, "立即检查新通知").build(app)?;
    let workbenches = menu::workbenches_submenu(app)?;
    let force_speak = menu::force_speak_item(app)?;
    let settings_item = MenuItemBuilder::with_id(ITEM_SETTINGS, "设置…")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;
    let quit = MenuItemBuilder::with_id(menu::ITEM_QUIT, "退出 Asumi").build(app)?;

    let differential = menu::differential_submenu(app)?;
    let presence = menu::presence_submenu(app)?;
    let appearance = menu::appearance_submenu(app)?;
    let refresh_sprite = menu::refresh_sprite_item(app)?;
    let controls = menu::pet_controls_submenu(app)?;
    let audio_menu = menu::audio_submenu(app)?;
    let (open_sing, stop_sing) = menu::sing_items(app)?;
    let focus_menu = menu::focus_submenu(app)?;

    MenuBuilder::new(app)
        .item(&quick_chat)
        .item(&look_screen)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&open_feeds)
        .item(&crawl_all)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&workbenches)
        .item(&force_speak)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&differential)
        .item(&refresh_sprite)
        .item(&presence)
        .item(&appearance)
        .item(&controls)
        .item(&audio_menu)
        .item(&open_sing)
        .item(&stop_sing)
        .item(&focus_menu)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&settings_item)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&quit)
        .build()
}

/// Add Preferences to the macOS application menu, so ⌘, works while the app is
/// focused without capturing the shortcut system-wide.
///
/// Strictly macOS-only: calling `app.set_menu` on Windows attaches a Win32
/// `File | Edit | Window | Help` menu bar to every window in the app.
#[cfg(target_os = "macos")]
fn install_app_menu(app: &AppHandle) {
    if let Err(error) = try_install_app_menu(app) {
        eprintln!("[asumi] application menu: {error}");
    }
}

#[cfg(target_os = "macos")]
fn try_install_app_menu(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::default(app)?;
    let items = menu.items()?;
    let Some(MenuItemKind::Submenu(app_menu)) = items.first() else {
        return Ok(());
    };
    let prefs = MenuItemBuilder::with_id(ITEM_SETTINGS, "设置…")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;
    app_menu.prepend(&prefs)?;
    app.set_menu(menu)?;
    Ok(())
}

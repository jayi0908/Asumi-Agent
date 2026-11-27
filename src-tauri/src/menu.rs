//! The shell's menu model: one action table shared by the tray menu, the
//! application menu, and the pet's right-click context menu.
//!
//! Menu ids are strings, and every surface resolves them through [`dispatch`],
//! so the tray and the context menu can never drift into two meanings for the
//! same command. The context menu itself is a native popup because the pet
//! window is a small transparent webview: an in-page menu would be clipped to
//! it, while a native menu may extend past the window and keeps the platform's
//! submenu, check, and keyboard behavior.

use std::process::Command;

use tauri::menu::{
    CheckMenuItem, CheckMenuItemBuilder, ContextMenu, IsMenuItem, Menu, MenuBuilder,
    MenuItemBuilder, PredefinedMenuItem, Submenu, SubmenuBuilder,
};
use tauri::{AppHandle, LogicalPosition, Manager, Wry};

use crate::settings::{self, APPEARANCES, PET_FORMS, PRESENCES};
use crate::{audio, companion, pet, prefs, tray};

/// Open or focus the external DeepSeek Harness desktop app.
pub const ITEM_OPEN_DSH: &str = "asumi.open-dsh";
/// Open the shell settings window.
pub const ITEM_SETTINGS: &str = "asumi.settings";
/// Quit the application.
pub const ITEM_QUIT: &str = "asumi.quit";
/// Toggle force-speak (speaks even long replies, replacing `/asumi`).
pub const ITEM_FORCE_SPEAK: &str = "asumi.force-speak";
/// Toggle Vtuber Yukigeshiki Shiki persona mode.
pub const ITEM_SHIKI_MODE: &str = "asumi.shiki-mode";
/// Stop any currently playing ambient audio.
pub const ITEM_AUDIO_STOP: &str = "asumi.audio.stop";
/// Start a 25-minute focus session.
pub const ITEM_FOCUS_25: &str = "asumi.focus.25";
/// Start a 45-minute focus session.
pub const ITEM_FOCUS_45: &str = "asumi.focus.45";
/// Stop an active focus session.
pub const ITEM_FOCUS_STOP: &str = "asumi.focus.stop";
/// Toggle the pet window's always-on-top state.
pub const ITEM_ON_TOP: &str = "asumi.on-top";
/// Toggle showing the pet on every virtual desktop / Space.
pub const ITEM_ALL_SPACES: &str = "asumi.all-spaces";
/// Toggle the pet's movement lock.
pub const ITEM_NO_MOVE: &str = "asumi.no-move";
/// Toggle whether the pet ignores the pointer.
pub const ITEM_CLICK_THROUGH: &str = "asumi.click-through";
/// Remember the current position as the default.
pub const ITEM_SET_DEFAULT_POS: &str = "asumi.set-default-position";
/// Move back to the saved default position.
pub const ITEM_RETURN_DEFAULT: &str = "asumi.return-default";

/// Id of one presence option.
pub fn presence_id(mode: &str) -> String {
    format!("asumi.presence.{mode}")
}

/// Id of one appearance option.
pub fn appearance_id(module: &str) -> String {
    format!("asumi.appearance.{module}")
}

/// Id of one pet-form option.
pub fn form_id(form: &str) -> String {
    format!("asumi.form.{form}")
}

/// Label of one presence option.
pub fn presence_label(mode: &str) -> &'static str {
    match mode {
        "ghost" => "透明",
        "hidden" => "隐藏",
        _ => "常驻",
    }
}

/// Label of one appearance option.
pub fn appearance_label(module: &str) -> &'static str {
    match module {
        "peek-bottom" => "右下角探头",
        _ => "淡入淡出",
    }
}

/// Label of one pet-form option.
pub fn form_label(form: &str) -> &'static str {
    match form {
        "tachie" => "游戏立绘",
        _ => "SD 贴纸",
    }
}

/// Resolve one menu id, applying it to the running app.
///
/// Every menu surface (tray, application menu, pet context menu) funnels here
/// so a command has exactly one implementation.
pub fn dispatch(app: &AppHandle, id: &str) {
    if id == ITEM_OPEN_DSH {
        open_dsh();
    } else if id == ITEM_FORCE_SPEAK {
        let mut next = settings::get();
        next.force_speak = !next.force_speak;
        settings::put(app, next);
        tray::refresh(app);
    } else if id == ITEM_SHIKI_MODE {
        let mut next = settings::get();
        next.persona_mode = if next.persona_mode == "shiki" {
            "asumi".to_string()
        } else {
            "shiki".to_string()
        };
        let is_shiki = next.persona_mode == "shiki";
        settings::put(app, next);
        tray::refresh(app);
        pet::set_emotion(app, if is_shiki { "excited" } else { "relieved" });
        if is_shiki {
            pet::say_pair(
                app,
                "哈喽！切换到雪景シキ模式啦！大家精神吗～",
                "はーい！　雪景シキモードに切り替えだよー！　みんな元気ー？",
            );
        } else {
            pet::say_pair(
                app,
                "呼……回到平时的我了呢。先輩，请多关照。",
                "あっ、ふぅ……いつもの私に戻りましたね。先輩、よろしくお願いします。",
            );
        }
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2400));
            pet::speech_done(&handle);
        });
    } else if id == ITEM_SETTINGS {
        prefs::open(app);
    } else if id == ITEM_QUIT {
        app.exit(0);
    } else if let Some(mode) = id.strip_prefix("asumi.presence.") {
        pet::set_presence(app, mode);
    } else if let Some(module) = id.strip_prefix("asumi.appearance.") {
        pet::set_appearance(app, module);
    } else if let Some(form) = id.strip_prefix("asumi.form.") {
        pet::set_form(app, form);
    } else if id == ITEM_ON_TOP {
        pet::set_on_top(app, !settings::get().on_top);
    } else if id == ITEM_NO_MOVE {
        pet::set_no_move(app, !settings::get().no_move);
    } else if id == ITEM_ALL_SPACES {
        pet::set_all_spaces(app, !settings::get().all_spaces);
    } else if id == ITEM_CLICK_THROUGH {
        pet::set_click_through(app, !settings::get().click_through);
    } else if id == ITEM_SET_DEFAULT_POS {
        pet::set_default_position(app);
    } else if id == ITEM_RETURN_DEFAULT {
        pet::return_default(app);
    } else if id == ITEM_AUDIO_STOP {
        audio::stop();
    } else if let Some(track) = id.strip_prefix("asumi.audio.play.") {
        if let Err(error) = audio::play(track, None, false) {
            eprintln!("[asumi] audio menu play failed: {error}");
        }
    } else if id == ITEM_FOCUS_25 {
        companion::start_focus(app, 25, Some("番茄钟"), None);
    } else if id == ITEM_FOCUS_45 {
        companion::start_focus(app, 45, Some("深度专注"), None);
    } else if id == ITEM_FOCUS_STOP {
        companion::stop_focus(app);
    }
}

/// Launch or focus the configured (or auto-detected) Harness desktop app.
pub fn open_dsh() {
    let configured = settings::get().dsh_app;
    let app_name = if settings::harness_installed(&configured) {
        configured
    } else {
        settings::detected_harnesses()
            .into_iter()
            .next()
            .unwrap_or(configured)
    };
    #[cfg(target_os = "macos")]
    {
        if let Err(error) = Command::new("/usr/bin/open").arg("-a").arg(&app_name).spawn() {
            eprintln!("[asumi] could not open {app_name}: {error}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("[asumi] open_dsh ({app_name}) is only implemented for macOS");
    }
}

/// Build the force-speak toggle item shared by tray and context menu.
pub fn force_speak_item(app: &AppHandle) -> tauri::Result<CheckMenuItem<Wry>> {
    CheckMenuItemBuilder::with_id(ITEM_FORCE_SPEAK, "强制出声")
        .checked(settings::get().force_speak)
        .build(app)
}

/// Build the Yukigeshiki Shiki persona toggle item shared by tray and context menu.
pub fn shiki_mode_item(app: &AppHandle) -> tauri::Result<CheckMenuItem<Wry>> {
    CheckMenuItemBuilder::with_id(ITEM_SHIKI_MODE, "雪景シキ模式（直播元气）")
        .checked(settings::get().persona_mode == "shiki")
        .build(app)
}

/// Build the audio playback submenu from discovered local tracks.
pub fn audio_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let tracks = audio::list_tracks();
    let stop = MenuItemBuilder::with_id(ITEM_AUDIO_STOP, "停止播放").build(app)?;
    let mut builder = SubmenuBuilder::new(app, "音频播放");
    if tracks.is_empty() {
        let empty = MenuItemBuilder::with_id("asumi.audio.empty", "（未发现音频素材）")
            .enabled(false)
            .build(app)?;
        builder = builder.item(&empty);
    } else {
        for track in tracks.iter().take(20) {
            let item = MenuItemBuilder::with_id(
                format!("asumi.audio.play.{}", track.name),
                &track.name,
            )
            .build(app)?;
            builder = builder.item(&item);
        }
    }
    builder
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&stop)
        .build()
}

/// Build the Pomodoro / focus companion submenu.
pub fn focus_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let status = companion::focus_status();
    let title = if status.active {
        format!("专注陪伴（剩 {} 分钟）", (status.remaining_secs + 59) / 60)
    } else {
        "专注陪伴".to_string()
    };
    let f25 = MenuItemBuilder::with_id(ITEM_FOCUS_25, "开始 25 分钟番茄钟").build(app)?;
    let f45 = MenuItemBuilder::with_id(ITEM_FOCUS_45, "开始 45 分钟深度专注").build(app)?;
    let stop = MenuItemBuilder::with_id(ITEM_FOCUS_STOP, "结束专注")
        .enabled(status.active)
        .build(app)?;
    SubmenuBuilder::new(app, title)
        .item(&f25)
        .item(&f45)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&stop)
        .build()
}

/// The presence picker, shared by the tray and the context menu.
pub fn presence_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let mut options: Vec<CheckMenuItem<Wry>> = Vec::new();
    for mode in PRESENCES {
        options.push(
            CheckMenuItemBuilder::with_id(presence_id(mode), presence_label(mode))
                .checked(current.presence == mode)
                .build(app)?,
        );
    }
    let refs: Vec<&dyn IsMenuItem<Wry>> = options
        .iter()
        .map(|item| item as &dyn IsMenuItem<Wry>)
        .collect();
    SubmenuBuilder::new(app, "出现方式").items(&refs).build()
}

/// The appearance picker, shared by the tray and the context menu.
pub fn appearance_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let mut options: Vec<CheckMenuItem<Wry>> = Vec::new();
    for module in APPEARANCES {
        options.push(
            CheckMenuItemBuilder::with_id(appearance_id(module), appearance_label(module))
                .checked(current.appearance == module)
                .build(app)?,
        );
    }
    let refs: Vec<&dyn IsMenuItem<Wry>> = options
        .iter()
        .map(|item| item as &dyn IsMenuItem<Wry>)
        .collect();
    SubmenuBuilder::new(app, "出现模组").items(&refs).build()
}

/// The pet-form picker, used by the context menu.
pub fn form_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let mut options: Vec<CheckMenuItem<Wry>> = Vec::new();
    for form in PET_FORMS {
        options.push(
            CheckMenuItemBuilder::with_id(form_id(form), form_label(form))
                .checked(current.pet_form == form)
                .build(app)?,
        );
    }
    let refs: Vec<&dyn IsMenuItem<Wry>> = options
        .iter()
        .map(|item| item as &dyn IsMenuItem<Wry>)
        .collect();
    SubmenuBuilder::new(app, "桌宠形态").items(&refs).build()
}

/// The pet-control group: position lock, floating, pointer behavior, and the
/// reset. Shared by the tray (always reachable) and the context menu.
pub fn pet_controls_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let on_top = CheckMenuItemBuilder::with_id(ITEM_ON_TOP, "窗口置顶")
        .checked(current.on_top)
        .build(app)?;
    let no_move = CheckMenuItemBuilder::with_id(ITEM_NO_MOVE, "不移动")
        .checked(current.no_move)
        .build(app)?;
    let click_through = CheckMenuItemBuilder::with_id(ITEM_CLICK_THROUGH, "点击穿透")
        .checked(current.click_through)
        .build(app)?;
    let all_spaces = CheckMenuItemBuilder::with_id(ITEM_ALL_SPACES, "跨桌面显示")
        .checked(current.all_spaces)
        .build(app)?;
    let set_default =
        MenuItemBuilder::with_id(ITEM_SET_DEFAULT_POS, "将当前位置设为默认").build(app)?;
    let return_default = MenuItemBuilder::with_id(ITEM_RETURN_DEFAULT, "回到默认位置").build(app)?;
    SubmenuBuilder::new(app, "桌宠控制")
        .item(&on_top)
        .item(&no_move)
        .item(&click_through)
        .item(&all_spaces)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&set_default)
        .item(&return_default)
        .build()
}

/// Pop the pet's right-click menu at `(x, y)`, in the window's logical pixels.
///
/// The menu is rebuilt from the current settings every time, so a change made
/// on any other surface (tray, settings window, an agent tool) is reflected the
/// next time it opens without any state to keep in sync.
#[tauri::command]
pub fn pet_context_menu(window: tauri::Window, x: f64, y: f64) {
    if let Err(error) = popup(window, x, y) {
        eprintln!("[asumi] pet context menu failed: {error}");
    }
}

fn popup(window: tauri::Window, x: f64, y: f64) -> tauri::Result<()> {
    let app = window.app_handle();
    let app_label = format!("打开 {}", settings::get().dsh_app);
    let chat = MenuItemBuilder::with_id(ITEM_OPEN_DSH, app_label).build(app)?;
    let force_speak = force_speak_item(app)?;
    let shiki_mode = shiki_mode_item(app)?;
    let presence = presence_submenu(app)?;
    let appearance = appearance_submenu(app)?;
    let form = form_submenu(app)?;
    let controls = pet_controls_submenu(app)?;
    let audio_menu = audio_submenu(app)?;
    let focus_menu = focus_submenu(app)?;
    let settings_item = MenuItemBuilder::with_id(ITEM_SETTINGS, "设置…").build(app)?;
    let quit = MenuItemBuilder::with_id(ITEM_QUIT, "退出 Asumi").build(app)?;
    let separator = || PredefinedMenuItem::separator(app);

    let menu: Menu<Wry> = MenuBuilder::new(app)
        .item(&chat)
        .item(&force_speak)
        .item(&shiki_mode)
        .item(&separator()?)
        .item(&presence)
        .item(&appearance)
        .item(&form)
        .item(&controls)
        .item(&audio_menu)
        .item(&focus_menu)
        .item(&separator()?)
        .item(&settings_item)
        .item(&separator()?)
        .item(&quit)
        .build()?;

    menu.popup_at(window, LogicalPosition::new(x, y))?;
    Ok(())
}

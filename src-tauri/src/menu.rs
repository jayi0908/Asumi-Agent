//! The shell's menu model: one action table shared by the tray menu, the
//! application menu, and the pet's right-click context menu.
//!
//! Menu ids are strings, and every surface resolves them through [`dispatch`],
//! so the tray and the context menu can never drift into two meanings for the
//! same command. The context menu itself is a native popup because the pet
//! window is a small transparent webview: an in-page menu would be clipped to
//! it, while a native menu may extend past the window and keeps the platform's
//! submenu, check, and keyboard behavior.

use std::fs::OpenOptions;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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
/// Explicitly refresh the pet's layered sprite according to the active rule.
pub const ITEM_REFRESH_SPRITE: &str = "asumi.refresh-sprite";
/// Quit the application.
pub const ITEM_QUIT: &str = "asumi.quit";
/// Toggle force-speak (speaks even long replies, replacing `/asumi`).
pub const ITEM_FORCE_SPEAK: &str = "asumi.force-speak";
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
    } else if id == ITEM_REFRESH_SPRITE {
        pet::refresh_sprite(app);
    } else if id == ITEM_FORCE_SPEAK {
        let mut next = settings::get();
        next.force_speak = !next.force_speak;
        settings::put(app, next);
        tray::refresh(app);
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
    let current = settings::get();
    let configured = current.dsh_app.clone();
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
        if app_name == "Antigravity" && current.agy_inject_proxy {
            let proxy_port = current.agy_proxy_port.clone();
            std::thread::spawn(move || launch_antigravity_with_proxy(&proxy_port));
            return;
        }
        if let Err(error) = Command::new("/usr/bin/open").arg("-a").arg(&app_name).spawn() {
            eprintln!("[asumi] could not open {app_name}: {error}");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("[asumi] open_dsh ({app_name}) is only implemented for macOS");
    }
}

#[cfg(target_os = "macos")]
const AGY_KNOWN_PROXY_PORTS: [u16; 5] = [10808, 10809, 7890, 7897, 7891];

#[cfg(target_os = "macos")]
fn notify_agy_error(message: &str) {
    eprintln!("[asumi] antigravity proxy launcher: {message}");
    let escaped = message.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{escaped}\" with title \"Asumi · Antigravity 代理启动失败\""
    );
    let _ = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(target_os = "macos")]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn find_antigravity_exe() -> Option<PathBuf> {
    if let Ok(ag_app) = std::env::var("AG_APP") {
        let raw = ag_app.trim();
        if !raw.is_empty() {
            let p = PathBuf::from(raw);
            if is_executable_file(&p) {
                return Some(p);
            }
            let inner = p.join("Contents/MacOS/Antigravity");
            if is_executable_file(&inner) {
                return Some(inner);
            }
            return None;
        }
    }

    let mut candidates = vec![PathBuf::from("/Applications/Antigravity.app")];
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(home).join("Applications/Antigravity.app"));
    }
    candidates.push(PathBuf::from("/Volumes/Antigravity/Antigravity.app"));

    for app in candidates {
        let exe = app.join("Contents/MacOS/Antigravity");
        if is_executable_file(&exe) {
            return Some(exe);
        }
    }

    if let Ok(out) = Command::new("/usr/bin/mdfind")
        .arg(r#"kMDItemFSName == "Antigravity.app""#)
        .output()
    {
        if out.status.success() {
            if let Some(first) = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
            {
                let exe = PathBuf::from(first).join("Contents/MacOS/Antigravity");
                if is_executable_file(&exe) {
                    return Some(exe);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn local_port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

#[cfg(target_os = "macos")]
fn http_proxy_works(port: u16) -> bool {
    Command::new("/usr/bin/curl")
        .args([
            "-fsS",
            "--proxy",
            &format!("http://127.0.0.1:{port}"),
            "--connect-timeout",
            "2",
            "--max-time",
            "4",
            "-o",
            "/dev/null",
            "https://www.gstatic.com/generate_204",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ScutilProxy {
    http_enable: bool,
    http_host: String,
    http_port: Option<u16>,
    https_enable: bool,
    https_host: String,
    https_port: Option<u16>,
    socks_enable: bool,
    socks_host: String,
    socks_port: Option<u16>,
}

fn parse_scutil_proxy(output: &str) -> ScutilProxy {
    let mut info = ScutilProxy::default();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        if parts.next() != Some(":") {
            continue;
        }
        let Some(val) = parts.next() else { continue };
        match key {
            "HTTPEnable" => info.http_enable = val == "1",
            "HTTPProxy" => info.http_host = val.to_string(),
            "HTTPPort" => info.http_port = val.parse().ok(),
            "HTTPSEnable" => info.https_enable = val == "1",
            "HTTPSProxy" => info.https_host = val.to_string(),
            "HTTPSPort" => info.https_port = val.parse().ok(),
            "SOCKSEnable" => info.socks_enable = val == "1",
            "SOCKSProxy" => info.socks_host = val.to_string(),
            "SOCKSPort" => info.socks_port = val.parse().ok(),
            _ => {}
        }
    }
    info
}

#[cfg(target_os = "macos")]
fn first_env(names: &[&str]) -> Option<String> {
    for name in names {
        if let Ok(val) = std::env::var(name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn is_loopback_host(host: &str) -> bool {
    host == "127.0.0.1" || host == "localhost"
}

/// Port of `antigravity-proxy-macos.command`: injects scoped local proxy env vars
/// only into Antigravity and its child processes without changing global macOS proxy settings.
#[cfg(target_os = "macos")]
fn launch_antigravity_with_proxy(configured_port: &str) {
    // If Antigravity is already running, focus it cleanly instead of failing.
    let running = Command::new("/usr/bin/pgrep")
        .args(["-x", "Antigravity"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if running {
        let _ = Command::new("/usr/bin/open")
            .args(["-a", "Antigravity"])
            .spawn();
        return;
    }

    let Some(ag_exe) = find_antigravity_exe() else {
        notify_agy_error("未找到 Antigravity.app，请确认已安装到 /Applications 或 ~/Applications。");
        return;
    };

    let mut http_url = first_env(&[
        "AG_HTTP_PROXY",
        "AG_PROXY_URL",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]);
    let mut socks_url = first_env(&["AG_SOCKS_PROXY", "ALL_PROXY", "all_proxy"]);
    let mut source = "environment/manual override".to_string();

    // Priority 1: explicit port from Asumi settings or AG_PROXY_PORT env
    let explicit_port = if !configured_port.trim().is_empty() {
        Some(configured_port.trim().to_string())
    } else {
        first_env(&["AG_PROXY_PORT"])
    };
    if let Some(raw_port) = explicit_port {
        match raw_port.parse::<u16>() {
            Ok(port) if port > 0 => {
                if !local_port_open(port) {
                    notify_agy_error(&format!(
                        "指定代理端口 {port} 未监听（127.0.0.1:{port}），请先开启代理软件。"
                    ));
                    return;
                }
                http_url = Some(format!("http://127.0.0.1:{port}"));
                socks_url = Some(format!("socks5://127.0.0.1:{port}"));
                source = format!("configured port {port}");
            }
            _ => {
                notify_agy_error(&format!("代理端口格式无效：{raw_port}"));
                return;
            }
        }
    }

    // Priority 3: macOS system proxy via `scutil --proxy`
    if http_url.is_none() && socks_url.is_none() {
        if let Ok(out) = Command::new("/usr/sbin/scutil").arg("--proxy").output() {
            if out.status.success() {
                let parsed = parse_scutil_proxy(&String::from_utf8_lossy(&out.stdout));
                if parsed.https_enable && is_loopback_host(&parsed.https_host) {
                    if let Some(port) = parsed.https_port {
                        if local_port_open(port) {
                            http_url = Some(format!("http://{}:{port}", parsed.https_host));
                            source = "macOS system HTTPS proxy".to_string();
                        }
                    }
                } else if parsed.http_enable && is_loopback_host(&parsed.http_host) {
                    if let Some(port) = parsed.http_port {
                        if local_port_open(port) {
                            http_url = Some(format!("http://{}:{port}", parsed.http_host));
                            source = "macOS system HTTP proxy".to_string();
                        }
                    }
                }
                if parsed.socks_enable && is_loopback_host(&parsed.socks_host) {
                    if let Some(port) = parsed.socks_port {
                        if local_port_open(port) {
                            socks_url = Some(format!("socks5://{}:{port}", parsed.socks_host));
                            if source == "environment/manual override" {
                                source = "macOS system SOCKS proxy".to_string();
                            }
                        }
                    }
                }
            }
        }
    }

    // Priority 4: scan common local proxy ports (10808, 10809, 7890, 7897, 7891)
    if http_url.is_none() && socks_url.is_none() {
        let open_ports: Vec<u16> = AGY_KNOWN_PROXY_PORTS
            .iter()
            .copied()
            .filter(|&p| local_port_open(p))
            .collect();
        if open_ports.is_empty() {
            notify_agy_error(
                "未检测到本地代理端口（10808/10809/7890/7897/7891），请先开启代理软件或在设置中指定端口。",
            );
            return;
        }
        let selected = open_ports
            .iter()
            .copied()
            .find(|&p| http_proxy_works(p))
            .unwrap_or(open_ports[0]);
        http_url = Some(format!("http://127.0.0.1:{selected}"));
        socks_url = Some(format!("socks5://127.0.0.1:{selected}"));
        source = format!("common local proxy port {selected}");
    }

    let no_proxy = first_env(&["NO_PROXY", "no_proxy"])
        .unwrap_or_else(|| "localhost,127.0.0.1,::1".to_string());

    let log_path = "/tmp/antigravity-proxy-launcher.log";
    let mut cmd = Command::new(&ag_exe);
    cmd.stdin(Stdio::null());
    if let Ok(mut log_file) = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path)
    {
        let _ = writeln!(log_file, "[OK] Antigravity: {}", ag_exe.display());
        let _ = writeln!(log_file, "[OK] Proxy source: {source}");
        if let Some(ref u) = http_url {
            let _ = writeln!(log_file, "[OK] HTTP/HTTPS: {u}");
        }
        if let Some(ref u) = socks_url {
            let _ = writeln!(log_file, "[OK] SOCKS/ALL:  {u}");
        }
        if let Ok(err_dup) = log_file.try_clone() {
            cmd.stdout(Stdio::from(log_file));
            cmd.stderr(Stdio::from(err_dup));
        }
    }

    if let Some(ref u) = http_url {
        cmd.env("HTTP_PROXY", u)
            .env("HTTPS_PROXY", u)
            .env("http_proxy", u)
            .env("https_proxy", u);
    }
    if let Some(ref u) = socks_url {
        cmd.env("ALL_PROXY", u).env("all_proxy", u);
    }
    cmd.env("NO_PROXY", &no_proxy).env("no_proxy", &no_proxy);

    match cmd.spawn() {
        Ok(child) => {
            eprintln!(
                "[asumi] antigravity started with proxy ({source}, pid {})",
                child.id()
            );
        }
        Err(error) => {
            notify_agy_error(&format!("启动 Antigravity 失败：{error}"));
        }
    }
}

/// Build the explicit「刷新立绘」action item shared by tray and pet context menu.
pub fn refresh_sprite_item(app: &AppHandle) -> tauri::Result<tauri::menu::MenuItem<Wry>> {
    MenuItemBuilder::with_id(ITEM_REFRESH_SPRITE, "刷新立绘")
        .enabled(settings::get().pet_form == "tachie")
        .build(app)
}

/// Build the force-speak toggle item shared by tray and context menu.
pub fn force_speak_item(app: &AppHandle) -> tauri::Result<CheckMenuItem<Wry>> {
    CheckMenuItemBuilder::with_id(ITEM_FORCE_SPEAK, "强制出声")
        .checked(settings::get().force_speak)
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
    let presence = presence_submenu(app)?;
    let appearance = appearance_submenu(app)?;
    let form = form_submenu(app)?;
    let refresh_sprite = refresh_sprite_item(app)?;
    let controls = pet_controls_submenu(app)?;
    let audio_menu = audio_submenu(app)?;
    let focus_menu = focus_submenu(app)?;
    let settings_item = MenuItemBuilder::with_id(ITEM_SETTINGS, "设置…").build(app)?;
    let quit = MenuItemBuilder::with_id(ITEM_QUIT, "退出 Asumi").build(app)?;
    let separator = || PredefinedMenuItem::separator(app);

    let menu: Menu<Wry> = MenuBuilder::new(app)
        .item(&chat)
        .item(&force_speak)
        .item(&separator()?)
        .item(&presence)
        .item(&appearance)
        .item(&form)
        .item(&refresh_sprite)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scutil_proxy_output() {
        let sample = r#"<dictionary> {
  ExceptionsList : <array> {
    0 : 127.0.0.1
  }
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7890
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : 7891
  SOCKSProxy : localhost
}"#;
        let parsed = parse_scutil_proxy(sample);
        assert!(parsed.http_enable);
        assert_eq!(parsed.http_host, "127.0.0.1");
        assert_eq!(parsed.http_port, Some(7890));
        assert!(parsed.https_enable);
        assert_eq!(parsed.https_port, Some(7890));
        assert!(parsed.socks_enable);
        assert_eq!(parsed.socks_host, "localhost");
        assert_eq!(parsed.socks_port, Some(7891));
    }
}

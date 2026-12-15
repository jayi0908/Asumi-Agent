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
use crate::{audio, companion, crawler, feeds_win, pet, prefs, sing, sing_win, tray};

/// Open or focus the default primary external agent workbench app.
pub const ITEM_OPEN_DSH: &str = "asumi.open-dsh";
/// Open Settings directly on the General workbench configuration tab.
pub const ITEM_MANAGE_HARNESSES: &str = "asumi.harness.manage";
/// Menu ID prefix for launching a specific workbench by display name.
pub const PREFIX_OPEN_HARNESS: &str = "asumi.open-harness.";
/// Open the standalone「通知动态」crawled notification reader window.
pub const ITEM_OPEN_FEEDS: &str = "asumi.open-feeds";
/// Open the standalone「あすみ翻唱台」AI singing studio window.
pub const ITEM_OPEN_SING: &str = "asumi.open-sing";
/// Stop active AI cover singing playback.
pub const ITEM_SING_STOP: &str = "asumi.sing.stop";
/// Trigger an immediate crawl across all enabled crawler targets.
pub const ITEM_CRAWL_ALL: &str = "asumi.crawl-all";
/// Toggle the standalone Quick Chat popup (`Cmd+E`).
pub const ITEM_QUICK_CHAT: &str = "asumi.quick-chat";
/// Capture the full screen and ask Asumi in Quick Chat.
pub const ITEM_LOOK_SCREEN: &str = "asumi.look-screen";
/// Interactively select a screen region and ask Asumi in Quick Chat.
pub const ITEM_LOOK_REGION: &str = "asumi.look-region";
/// Open the shell settings window.
pub const ITEM_SETTINGS: &str = "asumi.settings";
/// Explicitly refresh the pet's layered sprite according to the active rule.
pub const ITEM_REFRESH_SPRITE: &str = "asumi.refresh-sprite";
/// Quit the application.
pub const ITEM_QUIT: &str = "asumi.quit";

/// Set to `true` when the user explicitly quits the app so hidden-on-close
/// windows (`settings`, `feeds`) allow shutdown cleanly.
pub static APP_EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Toggle force-speak (speaks even long replies, replacing `/asumi`).
pub const ITEM_FORCE_SPEAK: &str = "asumi.force-speak";
/// Toggle manual Quiet Mode (mutes voice and proactive reminders).
pub const ITEM_QUIET_MODE: &str = "asumi.quiet-mode";
/// Toggle `Shift + Left Drag` move guard.
pub const ITEM_SHIFT_DRAG: &str = "asumi.shift-drag";
/// Toggle time-based outfit schedule (08-20 uniform, 20-08 casual).
pub const ITEM_OUTFIT_SCHEDULE: &str = "asumi.outfit-schedule";
/// Toggle automatic cat-ear headphones while music is playing.
pub const ITEM_MUSIC_HEADPHONES: &str = "asumi.music-headphones";
/// Toggle floating synced lyrics capsule above the pet while music is playing.
pub const ITEM_DESKTOP_LYRICS: &str = "asumi.desktop-lyrics";
/// Toggle blush differential on current expression.
pub const ITEM_BLUSH_TOGGLE: &str = "asumi.diff.blush";
/// Clear manual differential selections and restore default outfit/headphone rules.
pub const ITEM_DIFF_RESET: &str = "asumi.diff.reset";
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
        open_dsh(app);
    } else if id == ITEM_MANAGE_HARNESSES {
        prefs::open_tab(app, Some("general"));
    } else if let Some(target_name) = id.strip_prefix(PREFIX_OPEN_HARNESS) {
        open_harness_by_name(app, target_name);
    } else if id == ITEM_OPEN_FEEDS {
        feeds_win::open(app, None);
    } else if id == ITEM_OPEN_SING {
        sing_win::open(app);
    } else if id == ITEM_SING_STOP {
        sing::stop(app);
    } else if id == ITEM_CRAWL_ALL {
        let handle = app.clone();
        std::thread::spawn(move || {
            let _ = crawler::run_all_sync(&handle);
        });
    } else if id == ITEM_QUICK_CHAT {
        crate::chat::toggle_window(app);
    } else if id == ITEM_LOOK_SCREEN {
        crate::chat::capture_and_open(app, false);
    } else if id == ITEM_LOOK_REGION {
        crate::chat::capture_and_open(app, true);
    } else if id == ITEM_REFRESH_SPRITE {
        pet::refresh_sprite(app);
    } else if id == ITEM_FORCE_SPEAK {
        let mut next = settings::get();
        next.force_speak = !next.force_speak;
        settings::put(app, next);
        tray::refresh(app);
    } else if id == ITEM_QUIET_MODE {
        companion::set_quiet_mode(app, !settings::get().quiet_mode);
    } else if id == ITEM_SHIFT_DRAG {
        pet::set_shift_drag(app, !settings::get().shift_drag);
    } else if id == ITEM_OUTFIT_SCHEDULE {
        let mut next = settings::get();
        next.outfit_schedule = !next.outfit_schedule;
        settings::put(app, next);
        pet::apply_sprite(app);
        tray::refresh(app);
        prefs::sync(app);
    } else if id == ITEM_MUSIC_HEADPHONES {
        let mut next = settings::get();
        next.music_headphones = !next.music_headphones;
        settings::put(app, next);
        pet::apply_sprite(app);
        tray::refresh(app);
        prefs::sync(app);
    } else if id == ITEM_DESKTOP_LYRICS {
        let mut next = settings::get();
        next.desktop_lyrics = !next.desktop_lyrics;
        settings::put(app, next);
        pet::apply_window_style(app);
        tray::refresh(app);
        prefs::sync(app);
    } else if id == ITEM_BLUSH_TOGGLE {
        let next_blush = !pet::differential_state().blush;
        if next_blush {
            pet::set_differential_ex(app, None, None, None, Some("embarrassed"), Some(true), false);
        } else {
            pet::set_differential_ex(app, None, None, None, Some("default"), Some(false), false);
        }
    } else if id == ITEM_DIFF_RESET {
        pet::reset_differential_defaults(app);
    } else if let Some(outfit) = id.strip_prefix("asumi.outfit.") {
        let cur = pet::differential_state();
        if cur.outfit.as_deref() == Some(outfit) {
            pet::set_differential_ex(app, Some("auto"), None, None, None, None, false);
        } else {
            pet::set_differential_ex(app, Some(outfit), None, None, None, None, true);
        }
    } else if let Some(group) = id.strip_prefix("asumi.group.") {
        let cur = pet::differential_state();
        if cur.group.as_deref() == Some(group) {
            pet::set_differential_ex(app, None, Some("auto"), None, None, None, false);
        } else {
            pet::set_differential_ex(app, None, Some(group), None, None, None, true);
        }
    } else if id == ITEM_SETTINGS {
        prefs::open(app);
    } else if id == ITEM_QUIT {
        APP_EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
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
    } else if let Some(pct_str) = id.strip_prefix("asumi.scale.") {
        if let Ok(pct) = pct_str.parse::<u32>() {
            pet::set_scale(app, pct as f64 / 100.0, "bottom-center", true);
        }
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

fn launch_harness_target(app_name: &str, app_path: &Path, current: &settings::ShellSettings) {
    let _ = crate::skills::sync_workbenches(current.mcp_port);
    #[cfg(target_os = "macos")]
    {
        if app_name.eq_ignore_ascii_case("Antigravity") && current.agy_inject_proxy {
            let proxy_port = current.agy_proxy_port.clone();
            let preferred = app_path.to_path_buf();
            std::thread::spawn(move || launch_antigravity_with_proxy(Some(preferred), &proxy_port));
            return;
        }
        let mut cmd = Command::new("/usr/bin/open");
        if app_path.exists() {
            cmd.arg(app_path);
        } else {
            cmd.arg("-a").arg(app_name);
        }
        if let Err(error) = cmd.spawn() {
            eprintln!("[asumi] could not open {app_name}: {error}");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if app_name.eq_ignore_ascii_case("Antigravity") && current.agy_inject_proxy {
            let port = current.agy_proxy_port.clone();
            let exe = app_path.to_path_buf();
            std::thread::spawn(move || launch_antigravity_with_proxy_windows(&exe, &port));
            return;
        }
        let mut cmd = Command::new(app_path);
        if let Some(parent) = app_path.parent() {
            if parent.is_dir() {
                cmd.current_dir(parent);
            }
        }
        cmd.env("NO_PROXY", "127.0.0.1,localhost,::1")
            .env("no_proxy", "127.0.0.1,localhost,::1");
        if let Err(error) = cmd.spawn() {
            eprintln!("[asumi] could not launch {}: {error}", app_path.display());
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (current, app_name, app_path);
        eprintln!("[asumi] launch_harness_target is only implemented for macOS and Windows");
    }
}

/// Launch or focus the configured default primary Harness desktop app.
/// When no default workbench is configured yet, opens Settings on the General tab.
pub fn open_dsh(app: &AppHandle) {
    let current = settings::get();
    let Some((app_name, app_path)) = settings::resolve_active_harness() else {
        eprintln!("[asumi] no configured default workbench found; opening Settings");
        prefs::open_tab(app, Some("general"));
        return;
    };
    launch_harness_target(&app_name, &app_path, &current);
}

/// Launch or focus a specific workbench by display name from the「打开工作台」menu or Settings.
pub fn open_harness_by_name(app: &AppHandle, name: &str) {
    let current = settings::get();
    let Some((app_name, app_path)) = settings::resolve_harness_by_name(name) else {
        eprintln!("[asumi] workbench `{name}` not found; opening Settings");
        prefs::open_tab(app, Some("general"));
        return;
    };
    launch_harness_target(&app_name, &app_path, &current);
}

#[cfg(target_os = "windows")]
fn launch_antigravity_with_proxy_windows(exe: &std::path::Path, configured_port: &str) {
    if !exe.is_file() {
        eprintln!("[asumi] Antigravity.exe not found at {}", exe.display());
        return;
    }
    let mut http_proxy: Option<String> = None;
    let raw_port = configured_port.trim();
    if let Ok(port) = raw_port.parse::<u16>() {
        if port > 0
            && TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(200),
            )
            .is_ok()
        {
            http_proxy = Some(format!("http://127.0.0.1:{port}"));
        }
    }
    if http_proxy.is_none() {
        // Read Windows user proxy from HKCU Internet Settings if enabled.
        let ps = r#"
$p = Get-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings' -ErrorAction SilentlyContinue
if ($p -and $p.ProxyEnable -eq 1 -and $p.ProxyServer) { Write-Output $p.ProxyServer }
"#;
        if let Ok(out) = crate::paths::powershell_command()
            .args(["-Command", ps])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            let server = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !server.is_empty() {
                let normalized = if server.contains("://") {
                    server
                } else {
                    format!("http://{server}")
                };
                http_proxy = Some(normalized);
            }
        }
    }
    let mut cmd = Command::new(exe);
    if let Some(parent) = exe.parent() {
        if parent.is_dir() {
            cmd.current_dir(parent);
        }
    }
    if let Some(ref p) = http_proxy {
        cmd.env("HTTP_PROXY", p)
            .env("HTTPS_PROXY", p)
            .env("NO_PROXY", "127.0.0.1,localhost,::1")
            .env("no_proxy", "127.0.0.1,localhost,::1")
            .arg(format!("--proxy-server={p}"))
            .arg("--proxy-bypass-list=127.0.0.1;localhost;<local>");
    } else {
        cmd.env("NO_PROXY", "127.0.0.1,localhost,::1")
            .env("no_proxy", "127.0.0.1,localhost,::1");
    }
    let _ = cmd.spawn();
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
fn find_antigravity_exe(preferred: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = preferred {
        if is_executable_file(p) {
            return Some(p.to_path_buf());
        }
        let inner = p.join("Contents/MacOS/Antigravity");
        if is_executable_file(&inner) {
            return Some(inner);
        }
    }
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
fn launch_antigravity_with_proxy(preferred_path: Option<PathBuf>, configured_port: &str) {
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
        let mut focus_cmd = Command::new("/usr/bin/open");
        if let Some(ref p) = preferred_path {
            if p.exists() {
                focus_cmd.arg(p);
            } else {
                focus_cmd.args(["-a", "Antigravity"]);
            }
        } else {
            focus_cmd.args(["-a", "Antigravity"]);
        }
        let _ = focus_cmd.spawn();
        return;
    }

    let Some(ag_exe) = find_antigravity_exe(preferred_path.as_deref()) else {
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

/// Build the「打开工作台」submenu listing all discovered and user-added workbenches.
/// The configured default primary workbench is placed first and tagged with「（默认）」.
pub fn workbenches_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let mut harnesses = settings::effective_harnesses(&current);
    let active = settings::effective_harness_label();
    if !active.is_empty() {
        harnesses.sort_by_key(|h| !h.name.eq_ignore_ascii_case(&active));
    }

    let mut builder = SubmenuBuilder::new(app, "打开工作台");
    if harnesses.is_empty() {
        let empty = MenuItemBuilder::with_id("asumi.harness.empty", "（未检测到工作台）")
            .enabled(false)
            .build(app)?;
        builder = builder.item(&empty);
    } else {
        for h in &harnesses {
            let label = if !active.is_empty() && h.name.eq_ignore_ascii_case(&active) {
                format!("{}（默认）", h.name)
            } else {
                h.name.clone()
            };
            let item =
                MenuItemBuilder::with_id(format!("{PREFIX_OPEN_HARNESS}{}", h.name), label)
                    .build(app)?;
            builder = builder.item(&item);
        }
    }
    let manage_label = if harnesses.is_empty() {
        "添加工作台…"
    } else {
        "管理工作台…"
    };
    let manage = MenuItemBuilder::with_id(ITEM_MANAGE_HARNESSES, manage_label).build(app)?;
    builder
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&manage)
        .build()
}

/// Build the「通知动态」item with live unread count, shared by tray and pet context menu.
pub fn open_feeds_item(app: &AppHandle) -> tauri::Result<tauri::menu::MenuItem<Wry>> {
    let unread = crawler::unread_count(app);
    let label = if unread > 0 {
        format!("通知动态（{unread} 条未读）")
    } else {
        "通知动态".to_string()
    };
    MenuItemBuilder::with_id(ITEM_OPEN_FEEDS, label).build(app)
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

/// Build the AI singing submenu items (`AI 翻唱台…` + optional `停止演唱`).
pub fn sing_items(
    app: &AppHandle,
) -> tauri::Result<(tauri::menu::MenuItem<Wry>, tauri::menu::MenuItem<Wry>)> {
    let open = MenuItemBuilder::with_id(ITEM_OPEN_SING, "AI 翻唱台…").build(app)?;
    let stop = MenuItemBuilder::with_id(ITEM_SING_STOP, "停止演唱")
        .enabled(sing::is_singing())
        .build(app)?;
    Ok((open, stop))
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

/// Outfit, pose, and blush differential submenu.
pub fn differential_submenu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let current = settings::get();
    let diff = pet::differential_state();
    let schedule = CheckMenuItemBuilder::with_id(ITEM_OUTFIT_SCHEDULE, "按时段自动换装（08-20校服 / 20-08私服）")
        .checked(current.outfit_schedule)
        .build(app)?;
    let headphones = CheckMenuItemBuilder::with_id(ITEM_MUSIC_HEADPHONES, "听歌自动佩戴猫耳耳机")
        .checked(current.music_headphones)
        .build(app)?;
    let uniform = CheckMenuItemBuilder::with_id("asumi.outfit.uniform", "千玉学园校服")
        .checked(diff.outfit.as_deref() == Some("uniform"))
        .build(app)?;
    let hp_outfit = CheckMenuItemBuilder::with_id("asumi.outfit.headphone", "学园校服 · 猫耳耳机")
        .checked(diff.outfit.as_deref() == Some("headphone"))
        .build(app)?;
    let casual = CheckMenuItemBuilder::with_id("asumi.outfit.casual", "连帽休闲私服")
        .checked(diff.outfit.as_deref() == Some("casual"))
        .build(app)?;
    let hoodie = CheckMenuItemBuilder::with_id("asumi.outfit.hoodie", "猫耳兜帽私服")
        .checked(diff.outfit.as_deref() == Some("hoodie"))
        .build(app)?;
    let group_a = CheckMenuItemBuilder::with_id("asumi.group.a", "姿态 A · 正面")
        .checked(diff.group.as_deref() == Some("a"))
        .build(app)?;
    let group_b = CheckMenuItemBuilder::with_id("asumi.group.b", "姿态 B · 侧身")
        .checked(diff.group.as_deref() == Some("b"))
        .build(app)?;
    let blush = CheckMenuItemBuilder::with_id(ITEM_BLUSH_TOGGLE, "害羞脸红差分")
        .checked(diff.blush)
        .build(app)?;
    let reset = MenuItemBuilder::with_id(ITEM_DIFF_RESET, "恢复默认").build(app)?;
    SubmenuBuilder::new(app, "换装与差分")
        .item(&schedule)
        .item(&headphones)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&uniform)
        .item(&hp_outfit)
        .item(&casual)
        .item(&hoodie)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&group_a)
        .item(&group_b)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&blush)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&reset)
        .build()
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
    let shift_drag = CheckMenuItemBuilder::with_id(ITEM_SHIFT_DRAG, "Shift+左键拖动")
        .checked(current.shift_drag)
        .build(app)?;
    let click_through = CheckMenuItemBuilder::with_id(ITEM_CLICK_THROUGH, "点击穿透")
        .checked(current.click_through)
        .build(app)?;
    let all_spaces = CheckMenuItemBuilder::with_id(ITEM_ALL_SPACES, "跨桌面显示")
        .checked(current.all_spaces)
        .build(app)?;
    let desktop_lyrics = CheckMenuItemBuilder::with_id(ITEM_DESKTOP_LYRICS, "播放歌曲时显示悬浮歌词")
        .checked(current.desktop_lyrics)
        .build(app)?;
    let quiet_mode = CheckMenuItemBuilder::with_id(ITEM_QUIET_MODE, "免打扰静音")
        .checked(current.quiet_mode)
        .build(app)?;
    let set_default =
        MenuItemBuilder::with_id(ITEM_SET_DEFAULT_POS, "将当前位置设为默认").build(app)?;
    let return_default = MenuItemBuilder::with_id(ITEM_RETURN_DEFAULT, "回到默认位置").build(app)?;

    let cur_pct = (current.pet_scale * 100.0).round() as i32;
    let mut scale_builder = SubmenuBuilder::new(app, "桌宠大小");
    for (pct, label) in [
        (60, "60%"),
        (80, "80%"),
        (100, "100%（默认）"),
        (125, "125%"),
        (150, "150%"),
        (175, "175%"),
    ] {
        let item = CheckMenuItemBuilder::with_id(format!("asumi.scale.{pct}"), label)
            .checked((cur_pct - pct).abs() <= 2)
            .build(app)?;
        scale_builder = scale_builder.item(&item);
    }
    let scale_submenu = scale_builder.build()?;

    SubmenuBuilder::new(app, "桌宠控制")
        .item(&scale_submenu)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&on_top)
        .item(&no_move)
        .item(&shift_drag)
        .item(&click_through)
        .item(&all_spaces)
        .item(&desktop_lyrics)
        .item(&quiet_mode)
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
    let quick_chat = MenuItemBuilder::with_id(ITEM_QUICK_CHAT, "快速对话 (⌘E)").build(app)?;
    let look_screen = MenuItemBuilder::with_id(ITEM_LOOK_SCREEN, "让あすみ看看屏幕 (⌘⇧E)").build(app)?;
    let look_region = MenuItemBuilder::with_id(ITEM_LOOK_REGION, "框选截图提问…").build(app)?;
    let open_feeds = open_feeds_item(app)?;
    let crawl_all = MenuItemBuilder::with_id(ITEM_CRAWL_ALL, "立即检查新通知").build(app)?;
    let workbenches = workbenches_submenu(app)?;
    let force_speak = force_speak_item(app)?;
    let presence = presence_submenu(app)?;
    let appearance = appearance_submenu(app)?;
    let form = form_submenu(app)?;
    let differential = differential_submenu(app)?;
    let refresh_sprite = refresh_sprite_item(app)?;
    let controls = pet_controls_submenu(app)?;
    let audio_menu = audio_submenu(app)?;
    let (open_sing, stop_sing) = sing_items(app)?;
    let focus_menu = focus_submenu(app)?;
    let settings_item = MenuItemBuilder::with_id(ITEM_SETTINGS, "设置…").build(app)?;
    let quit = MenuItemBuilder::with_id(ITEM_QUIT, "退出 Asumi").build(app)?;
    let separator = || PredefinedMenuItem::separator(app);

    let menu: Menu<Wry> = MenuBuilder::new(app)
        .item(&quick_chat)
        .item(&look_screen)
        .item(&look_region)
        .item(&separator()?)
        .item(&open_feeds)
        .item(&crawl_all)
        .item(&separator()?)
        .item(&workbenches)
        .item(&force_speak)
        .item(&separator()?)
        .item(&differential)
        .item(&refresh_sprite)
        .item(&presence)
        .item(&appearance)
        .item(&form)
        .item(&controls)
        .item(&audio_menu)
        .item(&open_sing)
        .item(&stop_sing)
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

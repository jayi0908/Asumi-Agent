//! System notification delivery with Asumi Agent's native application icon.
//!
//! On macOS, `tauri-plugin-notification` sets `mac-notification-sys`'s one-shot
//! bundle identifier to `"com.apple.Terminal"` when running in `tauri dev`,
//! causing Notification Center to display the Terminal `>_` icon. Initializing
//! this module early registers `com.asumi.agent` (materializing a minimal
//! LaunchServices bundle stub if `/Applications/Asumi Agent.app` is absent) and
//! also passes Asumi's PNG icon as `_identityImage` (`app_icon`).

use std::path::PathBuf;
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};
use tauri_plugin_notification::NotificationExt;

const APP_ICON_PNG: &[u8] = include_bytes!("../icons/128x128@2x.png");
#[cfg(target_os = "macos")]
const APP_ICON_ICNS: &[u8] = include_bytes!("../icons/icon.icns");
#[cfg(target_os = "macos")]
const BUNDLE_IDENTIFIER: &str = "com.asumi.agent";

static ICON_PNG_PATH: OnceLock<PathBuf> = OnceLock::new();

fn assets_dir(app: &AppHandle) -> PathBuf {
    app.path()
        .app_config_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("asumi-agent"))
        .join("notification-assets")
}

fn ensure_icon_png(app: &AppHandle) -> Option<PathBuf> {
    if let Some(cached) = ICON_PNG_PATH.get() {
        if cached.is_file() {
            return Some(cached.clone());
        }
    }
    let dir = assets_dir(app);
    let _ = std::fs::create_dir_all(&dir);
    let png_path = dir.join("asumi-icon.png");
    if !png_path.is_file() || std::fs::metadata(&png_path).map(|m| m.len()).unwrap_or(0) == 0 {
        if std::fs::write(&png_path, APP_ICON_PNG).is_err() {
            return None;
        }
    }
    let _ = ICON_PNG_PATH.set(png_path.clone());
    Some(png_path)
}

#[cfg(target_os = "macos")]
fn ensure_macos_bundle_registered(app: &AppHandle) {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Stdio};

    let installed_app = Path::new("/Applications/Asumi Agent.app");
    if installed_app.exists() {
        return;
    }

    // In `pnpm dev` on a machine without `/Applications/Asumi Agent.app`, materialize
    // a tiny valid .app stub with our icon so LaunchServices recognizes `com.asumi.agent`
    // before `mac_notification_sys::set_application` locks its `Once` guard.
    let bundle_dir = assets_dir(app).join("Asumi Agent.app");
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");

    if std::fs::create_dir_all(&macos_dir).is_err() || std::fs::create_dir_all(&resources_dir).is_err() {
        return;
    }

    let info_plist = contents_dir.join("Info.plist");
    if !info_plist.is_file() {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>zh_CN</string>
    <key>CFBundleDisplayName</key>
    <string>Asumi Agent</string>
    <key>CFBundleExecutable</key>
    <string>Asumi Agent</string>
    <key>CFBundleIconFile</key>
    <string>icon.icns</string>
    <key>CFBundleIdentifier</key>
    <string>{BUNDLE_IDENTIFIER}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Asumi Agent</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
"#
        );
        let _ = std::fs::write(&info_plist, plist);
    }

    let icns_path = resources_dir.join("icon.icns");
    if !icns_path.is_file() {
        let _ = std::fs::write(&icns_path, APP_ICON_ICNS);
    }

    let stub_exec = macos_dir.join("Asumi Agent");
    if !stub_exec.is_file() && std::fs::copy("/usr/bin/true", &stub_exec).is_ok() {
        let _ = std::fs::set_permissions(&stub_exec, std::fs::Permissions::from_mode(0o755));
    }

    let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    if Path::new(lsregister).is_file() {
        let _ = Command::new(lsregister)
            .args(["-f", &bundle_dir.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Initialize notification icon assets and bind macOS notification identity to `com.asumi.agent`.
/// Must be called during app setup before any desktop notification is sent.
pub fn init(app: &AppHandle) {
    let _ = ensure_icon_png(app);
    #[cfg(target_os = "macos")]
    {
        ensure_macos_bundle_registered(app);
        let _ = mac_notification_sys::set_application(BUNDLE_IDENTIFIER);
    }
}

/// Send a desktop notification displaying Asumi Agent's application icon.
pub fn send(app: &AppHandle, title: &str, body: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let title_owned = title.to_string();
        let body_owned = body.to_string();
        let icon_path = ensure_icon_png(app);
        let app_fallback = app.clone();

        std::thread::spawn(move || {
            let icon_str = icon_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            let mut n = mac_notification_sys::Notification::new();
            n.title(&title_owned)
                .message(&body_owned)
                .asynchronous(true);
            if let Some(ref s) = icon_str {
                n.app_icon(s);
            }
            if n.send().is_err() {
                let _ = app_fallback
                    .notification()
                    .builder()
                    .title(&title_owned)
                    .body(&body_owned)
                    .show();
            }
        });
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        app.notification()
            .builder()
            .title(title)
            .body(body)
            .show()
            .map_err(|e| e.to_string())
    }
}

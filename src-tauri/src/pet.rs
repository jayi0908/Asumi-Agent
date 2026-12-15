//! The transparent pet window.
//!
//! Asumi's presence on the desktop: an undecorated, always-on-top window parked
//! in a corner of the primary monitor. Two orthogonal settings drive it:
//!
//! * **presence** (`always` / `ghost` / `hidden`) decides whether she is on
//!   screen at all, and whether she leaves between utterances;
//! * **appearance** (`fade` / `peek-bottom`) decides how she
//!   arrives and leaves, and which corner she lives in.
//!
//! The shell owns the window's position and visibility; the page owns the
//! animation, so a peek is a CSS transform rather than a window being moved
//! frame by frame.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauri::image::Image;
use tauri::{AppHandle, LogicalSize, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

use crate::{settings, sprite};

/// Window label of the pet.
pub const LABEL: &str = "pet";

/// Base window size (at `pet_scale = 1.0`). Wide enough that a bilingual line
/// wraps instead of being cut off, and tall enough that the caption has room.
const WIDTH: f64 = 360.0;
const HEIGHT: f64 = 420.0;
const MARGIN: f64 = 18.0;
const MIN_SCALE: f64 = 0.45;
const MAX_SCALE: f64 = 2.0;

/// Live in-memory scale during interactive drag/pinch resizing (avoids disk
/// write thrashing while dragging; cleared/synced on persist).
static LIVE_SCALE: Mutex<Option<f64>> = Mutex::new(None);
/// True while the user is actively dragging a corner resize grip.
static RESIZING: AtomicBool = AtomicBool::new(false);
/// True while the pointer has engaged Asumi's silhouette and remains inside
/// the pet window, allowing smooth travel to the corner resize grips even when
/// `click_through` is enabled.
static POINTER_ENGAGED: AtomicBool = AtomicBool::new(false);

/// Current active scale factor (`0.45..=2.0`).
pub fn active_scale() -> f64 {
    let raw = LIVE_SCALE
        .lock()
        .ok()
        .and_then(|g| *g)
        .unwrap_or_else(|| settings::get().pet_scale);
    if raw.is_finite() {
        raw.clamp(MIN_SCALE, MAX_SCALE)
    } else {
        1.0
    }
}

/// Effective logical window dimensions after applying `pet_scale` strictly at
/// the `360:420` (`6:7`) aspect ratio.
pub fn effective_size() -> (f64, f64) {
    let scale = active_scale();
    ((WIDTH * scale).round(), (HEIGHT * scale).round())
}

/// Compute how long to hold a caption-only utterance before `speech_done` +
/// `restore_emotion`, matching the JS typewriter speed (`80 ms/char`).
pub fn speech_hold_ms(zh: &str, ja: &str) -> u64 {
    let max_chars = zh.chars().count().max(ja.chars().count()) as u64;
    (max_chars.saturating_mul(80) + 700).clamp(2400, 6500)
}

/// Duration (ms) for the pet page's `80 ms/char` typewriter stream to finish
/// typing a silent/caption-only utterance, after which [`speech_done`] holds
/// the completed line on screen for the 5-second `DWELL_MS`.
pub fn speech_typing_ms(zh: &str, ja: &str) -> u64 {
    let max_chars = zh.chars().count().max(ja.chars().count()) as u64;
    max_chars.saturating_mul(80).clamp(800, 4800)
}

/// Downsampled alpha hit-mask resolution (1 cell = 4×4 logical pixels).
const MASK_W: usize = 90;
const MASK_H: usize = 105;

/// Bundled chibi sticker PNG, decoded on demand for pixel-accurate click-through.
const SD_PNG: &[u8] = include_bytes!("../ui/pet/asumi.png");

/// The presence mode last applied to the window.
static PRESENCE: Mutex<Option<String>> = Mutex::new(None);

/// Runtime manual differential selections (outfit, pose group, action, blush).
/// Mirrored here so native menus can render accurate checkmarks (`✓`).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct DifferentialState {
    pub outfit: Option<String>,
    pub group: Option<String>,
    pub action: Option<String>,
    pub blush: bool,
}

static DIFFERENTIAL: Mutex<DifferentialState> = Mutex::new(DifferentialState {
    outfit: None,
    group: None,
    action: None,
    blush: false,
});

/// Snapshot of the current manual differential selections.
pub fn differential_state() -> DifferentialState {
    DIFFERENTIAL
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// The click-through preference, cached for the hit-test loop.
static CLICK_THROUGH: AtomicBool = AtomicBool::new(false);

/// True while Asumi has smoothly faded transparent in click-through mode
/// after the user clicked inside her sprite area (restores on click elsewhere).
static CLICK_EVADE: AtomicBool = AtomicBool::new(false);

/// Timestamp (unix ms) when click-through was last enabled, used to ignore the
/// menu-selection click itself during a short grace window.
static CLICK_THROUGH_ENABLED_AT_MS: AtomicU64 = AtomicU64::new(0);

/// Approximate timestamp (unix ms) until which a `ghost`-mode reveal/utterance
/// keeps Asumi visibly on screen.
static GHOST_VISIBLE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// Whether the pet OS window is currently ordered on-screen while in `ghost` mode.
/// Unmapping (`orderOut:nil`) when faded out unlocks macOS App Nap (`App小憩 = 是`).
static GHOST_WINDOW_MAPPED: AtomicBool = AtomicBool::new(true);

/// True while a synced desktop lyrics pill is actively displayed above the pet.
static GHOST_PILL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Wakeup sender for `hit_test_loop` when presence or ghost visibility changes.
static HIT_WAKE_TX: Mutex<Option<mpsc::SyncSender<()>>> = Mutex::new(None);

fn wake_hit_test_loop() {
    if let Ok(guard) = HIT_WAKE_TX.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(());
        }
    }
}

fn show_non_activating_on_main(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(window) = handle.get_webview_window(LABEL) else {
            return;
        };
        #[cfg(target_os = "macos")]
        {
            use objc2::msg_send;
            use objc2::runtime::AnyObject;
            use std::ffi::c_void;
            if let Ok(ptr) = window.ns_window() {
                let ns_win = ptr as *mut c_void as *mut AnyObject;
                if !ns_win.is_null() {
                    unsafe {
                        let _: () = msg_send![ns_win, orderFrontRegardless];
                    }
                    return;
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
            };
            if let Ok(hwnd_wrap) = window.hwnd() {
                unsafe {
                    SetWindowPos(
                        hwnd_wrap.0 as _,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                    );
                }
                return;
            }
        }
        let _ = window.show();
    });
}

fn hide_non_activating_on_main(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(window) = handle.get_webview_window(LABEL) else {
            return;
        };
        #[cfg(target_os = "macos")]
        {
            use objc2::msg_send;
            use objc2::runtime::AnyObject;
            use std::ffi::c_void;
            if let Ok(ptr) = window.ns_window() {
                let ns_win = ptr as *mut c_void as *mut AnyObject;
                if !ns_win.is_null() {
                    unsafe {
                        let nil: *const AnyObject = std::ptr::null();
                        let _: () = msg_send![ns_win, orderOut: nil];
                    }
                    return;
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                SetWindowPos, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
            };
            if let Ok(hwnd_wrap) = window.hwnd() {
                unsafe {
                    SetWindowPos(
                        hwnd_wrap.0 as _,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                        0,
                        SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                    );
                }
                return;
            }
        }
        let _ = window.hide();
    });
}

fn ensure_ghost_shown(app: &AppHandle) {
    if presence() != "ghost" {
        return;
    }
    if !GHOST_WINDOW_MAPPED.swap(true, Ordering::SeqCst) {
        show_non_activating_on_main(app);
    }
    wake_hit_test_loop();
}

#[cfg(target_os = "macos")]
static MONITOR_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Cached physical top-left origin & scale factor (`scale * 1000`) of the pet
/// window so `hit_test_loop` never queries Win32/Cocoa window rects 50x/sec.
static CACHED_WIN_X: AtomicI32 = AtomicI32::new(0);
static CACHED_WIN_Y: AtomicI32 = AtomicI32::new(0);
static CACHED_WIN_SCALE_MILLE: AtomicI32 = AtomicI32::new(1000);
static CACHED_WIN_VALID: AtomicBool = AtomicBool::new(false);

/// True while a fullscreen app/game is frontmost and pet enters 0-FPS low-power mode.
static LOW_POWER: AtomicBool = AtomicBool::new(false);

/// Cached SD silhouette alpha mask (decoded at most once per process lifetime).
static SD_MASK_CACHE: OnceLock<Option<Vec<bool>>> = OnceLock::new();

/// Last `(pack, body_id)` decoded for `pet_set_sprite_mask` so expression/resize
/// updates on the same body never re-read or re-decode the body PNG.
static LAST_SPRITE_MASK_KEY: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));

/// Refresh cached physical window coordinates & scale factor after move/resize.
pub fn refresh_cached_geometry(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        if let (Ok(pos), Ok(scale)) = (window.outer_position(), window.scale_factor()) {
            CACHED_WIN_X.store(pos.x, Ordering::Relaxed);
            CACHED_WIN_Y.store(pos.y, Ordering::Relaxed);
            CACHED_WIN_SCALE_MILLE.store((scale * 1000.0).round() as i32, Ordering::Relaxed);
            CACHED_WIN_VALID.store(true, Ordering::Release);
        }
    }
}

fn cached_pet_geometry(window: &tauri::WebviewWindow) -> Option<(f64, f64, f64)> {
    if CACHED_WIN_VALID.load(Ordering::Acquire) {
        let x = CACHED_WIN_X.load(Ordering::Relaxed) as f64;
        let y = CACHED_WIN_Y.load(Ordering::Relaxed) as f64;
        let scale = (CACHED_WIN_SCALE_MILLE.load(Ordering::Relaxed) as f64 / 1000.0).max(0.5);
        return Some((x, y, scale));
    }
    let pos = window.outer_position().ok()?;
    let scale = window.scale_factor().ok()?;
    CACHED_WIN_X.store(pos.x, Ordering::Relaxed);
    CACHED_WIN_Y.store(pos.y, Ordering::Relaxed);
    CACHED_WIN_SCALE_MILLE.store((scale * 1000.0).round() as i32, Ordering::Relaxed);
    CACHED_WIN_VALID.store(true, Ordering::Release);
    Some((pos.x as f64, pos.y as f64, scale))
}

/// Toggle 0-FPS low-power mode on the pet webview (activated automatically
/// while a fullscreen game/app is in the foreground).
pub fn set_low_power(app: &AppHandle, active: bool) {
    if LOW_POWER.swap(active, Ordering::SeqCst) == active {
        return;
    }
    let js = if active {
        "window.__asumiSetLowPower && window.__asumiSetLowPower(true)"
    } else {
        "window.__asumiSetLowPower && window.__asumiSetLowPower(false)"
    };
    eval(app, js);
}

/// Last hover state pushed to the pet page (`body.asumi-hover`), used so the
/// corner resize grips appear ONLY while the cursor is actually over the pet
/// window (never getting stuck on WebKit `:hover` when `click_through` toggles).
static LAST_HOVER: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

const IGNORE_UNSET: u8 = 0;
const IGNORE_FALSE: u8 = 1;
const IGNORE_TRUE: u8 = 2;

/// Last applied `ignore_cursor_events` state (`0 = unset, 1 = false, 2 = true`).
/// Kept lock-free so `hit_test_loop` and main-thread `WindowEvent::Focused`
/// can never deadlock each other.
static LAST_IGNORE: AtomicU8 = AtomicU8::new(IGNORE_UNSET);

fn claim_ignore_transition(state: &AtomicU8, ignore: bool) -> bool {
    let next = if ignore { IGNORE_TRUE } else { IGNORE_FALSE };
    state.swap(next, Ordering::SeqCst) != next
}

/// Pixel-accurate opaque hit-mask (`MASK_W * MASK_H`) for the active pet image.
/// `true` cells belong to Asumi's visible silhouette; `false` cells are
/// transparent background that always passes clicks through.
static HIT_MASK: Mutex<Option<Vec<bool>>> = Mutex::new(None);

/// Fallback character rectangle in logical pixels `(x, y, width, height)`.
static HIT_RECT: Mutex<Option<(f64, f64, f64, f64)>> = Mutex::new(None);

/// How often the hit-test loop samples the pointer while click-through is on.
const HIT_TEST_INTERVAL: Duration = Duration::from_millis(20);

/// Slack around the character rectangle fallback.
const HIT_TEST_MARGIN: f64 = 4.0;

/// The presence mode in force, defaulting to 常駐.
pub fn presence() -> String {
    PRESENCE
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| settings::ShellSettings::default().presence)
}

/// Create the pet window if it does not exist yet.
pub fn ensure(app: &AppHandle) {
    if app.get_webview_window(LABEL).is_some() {
        return;
    }

    let current = settings::get();
    let (win_w, win_h) = effective_size();
    // Hand the page its initial state before it renders, so no setter can race
    // the page's own scripts. `convertFileSrc` lets the sprite form load the
    // layered art the shell allowed into the asset scope.
    let init = format!(
        "window.asumi = {{ \
             invoke: (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args ?? {{}}), \
             convertFileSrc: (path) => window.__TAURI_INTERNALS__.convertFileSrc(path) \
         }};\n\
         window.__ASUMI_INIT = {};",
        serde_json::json!({
            "presence": current.presence,
            "appearance": current.appearance,
            "sprite": sprite_config(),
            "caption": {
                "bgColor": current.caption_bg_color,
                "bgOpacity": current.caption_bg_opacity,
            },
            "windowStyle": {
                "opacity": current.pet_opacity,
                "shiftDrag": current.shift_drag,
                "noMove": current.no_move,
                "scale": active_scale(),
                "desktopLyrics": current.desktop_lyrics,
            },
        })
    );

    // Served from the app's own origin, so the page is "local" to the IPC
    // layer and can use the injected bridge without an ACL grant.
    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("pet/index.html".into()))
        .title("Asumi")
        .inner_size(win_w, win_h)
        .decorations(false)
        .transparent(true)
        .always_on_top(current.on_top)
        .visible_on_all_workspaces(current.all_spaces)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .initialization_script(&init)
        .build()
    {
        Ok(_) => {
            apply_click_through(app, current.click_through);
            apply_position(app);
            apply_presence(app, &current.presence);
            refresh_cached_geometry(app);
            // Sampler enforces pixel-accurate silhouette pass-through in normal
            // mode, 100% full click-through (including sprite area) when
            // click-through is enabled, and click-to-fade transparency on global
            // mouse-down events.
            // On Windows we intentionally avoid `WH_MOUSE_LL` (which would cause
            // kernel context-switches on every 1000Hz WM_MOUSEMOVE in 3D games)
            // and use lock-free `GetAsyncKeyState` polling inside `hit_test_loop`.
            let (click_tx, click_rx) = mpsc::sync_channel::<()>(16);
            if let Ok(mut guard) = HIT_WAKE_TX.lock() {
                *guard = Some(click_tx.clone());
            }
            // Brief startup grace window so initial page load & __ASUMI_INIT finish
            // before ghost mode unmaps the window for App Nap.
            if current.presence == "ghost" {
                GHOST_WINDOW_MAPPED.store(true, Ordering::SeqCst);
                GHOST_VISIBLE_UNTIL_MS.store(now_ms().saturating_add(2_500), Ordering::SeqCst);
            }
            #[cfg(target_os = "macos")]
            install_macos_mouse_monitors(app, click_tx);
            #[cfg(not(target_os = "macos"))]
            drop(click_tx);
            let sampling = app.clone();
            std::thread::spawn(move || hit_test_loop(sampling, click_rx));
            eprintln!("[asumi] pet window created");
        }
        Err(error) => eprintln!("[asumi] pet window failed: {error}"),
    }
}

/// The bottom-right parked position, in physical pixels.
///
/// The work area excludes the menu bar and the Dock, so a window placed at the
/// raw screen origin would sit under the menu bar.
fn parked_position(app: &AppHandle) -> Option<PhysicalPosition<i32>> {
    let monitor = app.primary_monitor().ok().flatten()?;
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let (win_w, win_h) = effective_size();
    let width = win_w * scale;
    let height = win_h * scale;
    let margin = MARGIN * scale;

    let x = area.position.x as f64 + area.size.width as f64 - width - margin;
    let y = area.position.y as f64 + area.size.height as f64 - height - margin;

    Some(PhysicalPosition::new(x.round() as i32, y.round() as i32))
}

/// Park the window in the bottom-right corner, the fallback home when no
/// default position has been saved.
fn park(app: &AppHandle) {
    if let (Some(window), Some(position)) = (app.get_webview_window(LABEL), parked_position(app)) {
        let _ = window.set_position(position);
    }
}

/// Move to the saved default position, or park in the corner when none is set.
pub fn apply_position(app: &AppHandle) {
    let current = settings::get();
    match (current.pet_x, current.pet_y) {
        (Some(x), Some(y)) => {
            if let Some(window) = app.get_webview_window(LABEL) {
                let _ = window.set_position(PhysicalPosition::new(x, y));
            }
        }
        _ => park(app),
    }
}

/// The sprite settings plus the layer catalog the page composites from.
/// Omits the Settings-only `fa` thumbnail pack to keep `window.__ASUMI_INIT` compact.
fn sprite_config() -> serde_json::Value {
    let current = settings::get();
    let mut catalog = crate::sprite::catalog();
    if let Some(packs) = catalog.get_mut("packs").and_then(|v| v.as_object_mut()) {
        packs.remove("fa");
    }
    serde_json::json!({
        "form": current.pet_form,
        "pack": current.sprite_pack,
        "mode": current.sprite_mode,
        "body": current.sprite_body,
        "bodies": current.sprite_bodies,
        "outfitSchedule": current.outfit_schedule,
        "musicHeadphones": current.music_headphones,
        "catalog": catalog,
    })
}

/// Apply window opacity, scale, shift-drag, no-move, and desktop lyrics settings.
pub fn apply_window_style(app: &AppHandle) {
    let current = settings::get();
    if let Ok(mut g) = LIVE_SCALE.lock() {
        *g = Some(current.pet_scale.clamp(MIN_SCALE, MAX_SCALE));
    }
    let (win_w, win_h) = effective_size();
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.set_size(LogicalSize::new(win_w, win_h));
        if current.pet_x.is_none() || current.pet_y.is_none() {
            park(app);
        }
    }
    crate::chat::sync_beside_pet(app);
    let payload = serde_json::json!({
        "opacity": current.pet_opacity,
        "shiftDrag": current.shift_drag,
        "noMove": current.no_move,
        "scale": active_scale(),
        "desktopLyrics": current.desktop_lyrics,
    });
    eval(
        app,
        &format!(
            "window.__asumiSetWindowStyle && window.__asumiSetWindowStyle({})",
            payload
        ),
    );
    resync_click_through(app);
}

/// Proportionally resize the pet window (`360:420`) with configurable anchor
/// (`"top-left"`, `"bottom-right"`, or `"bottom-center"`).
pub fn set_scale(app: &AppHandle, scale: f64, anchor: &str, persist: bool) -> f64 {
    let next_scale = if scale.is_finite() {
        (scale.clamp(MIN_SCALE, MAX_SCALE) * 100.0).round() / 100.0
    } else {
        1.0
    };
    let (old_w, old_h) = effective_size();
    if let Ok(mut g) = LIVE_SCALE.lock() {
        *g = Some(next_scale);
    }
    let (new_w, new_h) = effective_size();
    let current = settings::get();

    let mut updated_pos: Option<(i32, i32)> = None;
    if let Some(window) = app.get_webview_window(LABEL) {
        let sf = window.scale_factor().unwrap_or(1.0);
        if anchor == "bottom-center" && (current.pet_x.is_none() || current.pet_y.is_none()) {
            let _ = window.set_size(LogicalSize::new(new_w, new_h));
            park(app);
        } else if let Ok(pos) = window.outer_position() {
            let dx = match anchor {
                "top-left" => 0.0,
                "bottom-right" => (old_w - new_w) * sf,
                _ => (old_w - new_w) * 0.5 * sf,
            };
            let dy = match anchor {
                "top-left" => 0.0,
                _ => (old_h - new_h) * sf,
            };
            let nx = (pos.x as f64 + dx).round() as i32;
            let ny = (pos.y as f64 + dy).round() as i32;
            let _ = window.set_size(LogicalSize::new(new_w, new_h));
            if dx.abs() >= 0.5 || dy.abs() >= 0.5 {
                let _ = window.set_position(PhysicalPosition::new(nx, ny));
            }
            updated_pos = Some((nx, ny));
        } else {
            let _ = window.set_size(LogicalSize::new(new_w, new_h));
        }
    }
    crate::chat::sync_beside_pet(app);

    if persist {
        let mut next = settings::get();
        next.pet_scale = next_scale;
        if let Some((nx, ny)) = updated_pos {
            if next.pet_x.is_some() && next.pet_y.is_some() {
                next.pet_x = Some(nx);
                next.pet_y = Some(ny);
            }
        }
        settings::put(app, next);
        crate::prefs::sync(app);
        crate::tray::refresh(app);
    }
    next_scale
}

#[tauri::command]
pub fn pet_set_scale(
    app: AppHandle,
    scale: f64,
    anchor: Option<String>,
    persist: Option<bool>,
) -> f64 {
    set_scale(
        &app,
        scale,
        anchor.as_deref().unwrap_or("bottom-center"),
        persist.unwrap_or(true),
    )
}

#[tauri::command]
pub fn pet_set_resizing(active: bool) {
    RESIZING.store(active, Ordering::SeqCst);
    if active {
        POINTER_ENGAGED.store(true, Ordering::SeqCst);
    }
}

/// Manually control outfit, pose group, emotion, and blush differentials.
pub fn set_differential(
    app: &AppHandle,
    outfit: Option<&str>,
    group: Option<&str>,
    action: Option<&str>,
    emotion: Option<&str>,
    blush: Option<bool>,
) {
    set_differential_ex(app, outfit, group, action, emotion, blush, true);
}

/// Like [`set_differential`], with control over whether clearing a manual lock
/// immediately re-picks the body or keeps the current sprite until refreshed.
pub fn set_differential_ex(
    app: &AppHandle,
    outfit: Option<&str>,
    group: Option<&str>,
    action: Option<&str>,
    emotion: Option<&str>,
    blush: Option<bool>,
    apply_immediately: bool,
) {
    if let Ok(mut guard) = DIFFERENTIAL.lock() {
        if let Some(o) = outfit {
            let v = o.trim();
            guard.outfit = if v.is_empty() || v == "auto" {
                None
            } else {
                Some(v.to_string())
            };
        }
        if let Some(g) = group {
            let v = g.trim();
            guard.group = if v == "a" || v == "b" {
                Some(v.to_string())
            } else {
                None
            };
        }
        if let Some(a) = action {
            let v = a.trim();
            guard.action = if v == "action1" || v == "action2" {
                Some(v.to_string())
            } else {
                None
            };
        }
        if let Some(b) = blush {
            guard.blush = b;
        }
    }
    let payload = serde_json::json!({
        "outfit": outfit,
        "group": group,
        "action": action,
        "emotion": emotion,
        "blush": blush,
        "applyImmediately": apply_immediately,
    });
    eval(
        app,
        &format!(
            "window.__asumiSetDifferential && window.__asumiSetDifferential({})",
            payload
        ),
    );
    crate::tray::refresh(app);
}

/// Clear all manual differential locks and restore default automatic rules
/// (`outfit_schedule = true`, `music_headphones = true`), then refresh sprite.
pub fn reset_differential_defaults(app: &AppHandle) {
    if let Ok(mut guard) = DIFFERENTIAL.lock() {
        *guard = DifferentialState::default();
    }
    let mut next = settings::get();
    next.outfit_schedule = true;
    next.music_headphones = true;
    settings::put(app, next);
    apply_sprite(app);
    eval(
        app,
        "window.__asumiResetDifferentials && window.__asumiResetDifferentials()",
    );
    crate::tray::refresh(app);
    crate::prefs::sync(app);
}

/// Notify the pet whether music is currently playing (drives cat-ear headphones).
pub fn set_music_playing(app: &AppHandle, playing: bool) {
    eval(
        app,
        &format!(
            "window.__asumiSetMusicPlaying && window.__asumiSetMusicPlaying({})",
            playing
        ),
    );
}

/// Toggle AI singing mode on the pet (cat-ear headphones, gentle sway, and
/// transition-only vocal-RMS lip-sync).
pub fn set_singing(app: &AppHandle, singing: bool, title: &str) {
    if singing {
        GHOST_PILL_ACTIVE.store(true, Ordering::SeqCst);
        ensure_ghost_shown(app);
    } else {
        GHOST_PILL_ACTIVE.store(false, Ordering::SeqCst);
        wake_hit_test_loop();
    }
    eval(
        app,
        &format!(
            "window.__asumiSetSinging && window.__asumiSetSinging({}, {})",
            singing,
            literal(title)
        ),
    );
}

/// Update vocal-RMS singing mouth level (`0` closed/idle, `1` open singing,
/// `2` sustained high note) — only called on state transitions.
pub fn set_sing_mouth(app: &AppHandle, level: u8) {
    eval(
        app,
        &format!(
            "window.__asumiSetSingMouth && window.__asumiSetSingMouth({})",
            level.min(2)
        ),
    );
}

/// Update the synced desktop lyrics capsule above the pet.
pub fn set_lyrics(app: &AppHandle, payload: &serde_json::Value) {
    let playing = payload
        .get("playing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let has_line = payload
        .get("line")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let active = playing && has_line;
    GHOST_PILL_ACTIVE.store(active, Ordering::SeqCst);
    if active {
        ensure_ghost_shown(app);
    } else {
        wake_hit_test_loop();
    }
    eval(
        app,
        &format!(
            "window.__asumiSetLyrics && window.__asumiSetLyrics({})",
            payload
        ),
    );
}

/// Update the subtle DSH/DSHU Agent status pill above the pet.
pub fn set_agent_status(app: &AppHandle, payload: &serde_json::Value) {
    let has_text = payload
        .get("text")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if has_text && presence() == "ghost" {
        let ttl = payload
            .get("ttlMs")
            .and_then(|v| v.as_u64())
            .unwrap_or(3200)
            .clamp(1000, 15_000);
        let until = now_ms().saturating_add(ttl + 800);
        GHOST_VISIBLE_UNTIL_MS.fetch_max(until, Ordering::SeqCst);
        ensure_ghost_shown(app);
    }
    eval(
        app,
        &format!(
            "window.__asumiSetAgentStatus && window.__asumiSetAgentStatus({})",
            payload
        ),
    );
}

/// Toggle `Shift + Left Drag` and persist it.
pub fn set_shift_drag(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.shift_drag = enabled;
    settings::put(app, next);
    apply_window_style(app);
    crate::tray::refresh(app);
}

/// Switch the pet form and remember it.
pub fn set_form(app: &AppHandle, form: &str) {
    let mut next = settings::get();
    next.pet_form = form.to_string();
    let saved = settings::put(app, next);
    apply_form(app, &saved.pet_form);
    apply_sprite(app);
}

/// Tell the pet which form to wear (SD sticker or layered sprite).
pub fn apply_form(app: &AppHandle, form: &str) {
    eval(
        app,
        &format!("window.__asumiSetForm && window.__asumiSetForm({})", literal(form)),
    );
}

/// Push the sprite settings and catalog to the pet.
pub fn apply_sprite(app: &AppHandle) {
    let config = sprite_config();
    eval(
        app,
        &format!(
            "window.__asumiSetSpriteConfig && window.__asumiSetSpriteConfig({})",
            config
        ),
    );
}

/// Push the user's subtitle background color and opacity to the pet.
pub fn apply_caption_style(app: &AppHandle) {
    let current = settings::get();
    let payload = serde_json::json!({
        "bgColor": current.caption_bg_color,
        "bgOpacity": current.caption_bg_opacity,
    });
    eval(
        app,
        &format!(
            "window.__asumiSetCaptionStyle && window.__asumiSetCaptionStyle({})",
            payload
        ),
    );
}

/// Load a sprite now and show it, whatever the presence mode is — the settings
/// window's test button, so a chosen body can be seen without waiting for a line.
pub fn preview_sprite(app: &AppHandle) {
    if presence() == "ghost" {
        GHOST_VISIBLE_UNTIL_MS.fetch_max(now_ms().saturating_add(5_500), Ordering::SeqCst);
        ensure_ghost_shown(app);
    }
    eval(app, "window.__asumiPreviewSprite && window.__asumiPreviewSprite()");
}

/// Let the sprite form pick a body for this appearance. Random modes change
/// body per utterance, so the shell calls this just before she speaks.
pub fn refresh_sprite(app: &AppHandle) {
    if presence() == "ghost" {
        GHOST_VISIBLE_UNTIL_MS.fetch_max(now_ms().saturating_add(5_500), Ordering::SeqCst);
        ensure_ghost_shown(app);
    }
    eval(app, "window.__asumiRefreshSprite && window.__asumiRefreshSprite()");
}

/// Call a JS hook on the pet page, ignoring an absent window.
fn eval(app: &AppHandle, script: &str) {
    if let Some(pet) = app.get_webview_window(LABEL) {
        let _ = pet.eval(script);
    }
}

/// JSON-encode `value` for interpolation into an eval'd call.
fn literal(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Apply the presence mode to the window.
pub fn apply_presence(app: &AppHandle, mode: &str) {
    let mode = match mode {
        "ghost" => "ghost",
        "hidden" => "hidden",
        _ => "always",
    };
    if let Ok(mut guard) = PRESENCE.lock() {
        *guard = Some(mode.to_string());
    }

    eval(
        app,
        &format!(
            "window.__asumiSetPresence && window.__asumiSetPresence({})",
            literal(mode)
        ),
    );

    if matches!(mode, "hidden" | "ghost") {
        LAST_HOVER.store(false, Ordering::SeqCst);
        GHOST_VISIBLE_UNTIL_MS.store(0, Ordering::SeqCst);
        set_click_evade(app, false);
        eval(app, "window.__asumiSetHover && window.__asumiSetHover(false)");
    }

    if let Some(pet) = app.get_webview_window(LABEL) {
        match mode {
            "hidden" => {
                GHOST_WINDOW_MAPPED.store(false, Ordering::SeqCst);
                let _ = pet.hide();
            }
            "ghost" => {
                // Keep mapped briefly for initial JS sync, then `hit_test_loop`
                // unmaps via `orderOut:nil` once idle so macOS enables App Nap.
                GHOST_WINDOW_MAPPED.store(true, Ordering::SeqCst);
                GHOST_VISIBLE_UNTIL_MS.store(now_ms().saturating_add(600), Ordering::SeqCst);
                show_non_activating_on_main(app);
            }
            _ => {
                GHOST_WINDOW_MAPPED.store(true, Ordering::SeqCst);
                show_non_activating_on_main(app);
            }
        }
    }
    wake_hit_test_loop();
    resync_click_through(app);
    eprintln!("[asumi] presence -> {mode}");
}

/// Switch presence mode and remember it.
pub fn set_presence(app: &AppHandle, mode: &str) {
    let mut next = settings::get();
    next.presence = mode.to_string();
    let saved = settings::put(app, next);
    apply_presence(app, &saved.presence);
    crate::tray::refresh(app);
}

/// Apply the appearance module: tell the page how to animate.
///
/// The window is deliberately left where it is: a dragged position should not
/// snap back just because the arrival animation changed.
pub fn apply_appearance(app: &AppHandle, module: &str) {
    eval(
        app,
        &format!(
            "window.__asumiSetAppearance && window.__asumiSetAppearance({})",
            literal(module)
        ),
    );
}

/// Switch appearance module and remember it.
pub fn set_appearance(app: &AppHandle, module: &str) {
    let mut next = settings::get();
    next.appearance = module.to_string();
    let saved = settings::put(app, next);
    apply_appearance(app, &saved.appearance);
    crate::tray::refresh(app);
}

/// Update the click-to-fade transparency state (`body.asumi-click-evade`) on
/// the pet webview when it changes.
fn set_click_evade(app: &AppHandle, evade: bool) {
    if CLICK_EVADE.swap(evade, Ordering::SeqCst) != evade {
        let js = if evade {
            "window.__asumiSetClickEvade && window.__asumiSetClickEvade(true)"
        } else {
            "window.__asumiSetClickEvade && window.__asumiSetClickEvade(false)"
        };
        eval(app, js);
    }
}

/// Apply the click-through preference.
///
/// * When `enabled` is `true` (**点击穿透模式**): 100% of the pet window
///   (including the sprite area) passes every mouse event straight through to
///   underlying windows. Clicking inside the sprite area smoothly fades Asumi
///   transparent so the user can see and click behind her; clicking elsewhere
///   restores her opacity.
/// * When `enabled` is `false` (**普通交互模式**): transparent empty margins
///   still pass clicks through, while Asumi's silhouette and corner resize
///   grips remain interactive.
pub fn apply_click_through(app: &AppHandle, enabled: bool) {
    CLICK_THROUGH.store(enabled, Ordering::SeqCst);
    POINTER_ENGAGED.store(false, Ordering::SeqCst);
    set_click_evade(app, false);
    LAST_IGNORE.store(IGNORE_UNSET, Ordering::SeqCst);
    if enabled {
        CLICK_THROUGH_ENABLED_AT_MS.store(now_ms(), Ordering::SeqCst);
        LAST_HOVER.store(false, Ordering::SeqCst);
        eval(app, "window.__asumiSetHover && window.__asumiSetHover(false)");
        set_ignore_on_main(app, true);
    } else {
        let ignore = app
            .get_webview_window(LABEL)
            .map(|w| !pointer_over_character(app, &w))
            .unwrap_or(false);
        set_ignore_on_main(app, ignore);
    }
}

/// Re-assert click-through state after macOS focus or window-level changes so
/// AppKit never leaves the transparent pet window swallowing clicks.
pub fn resync_click_through(app: &AppHandle) {
    LAST_IGNORE.store(IGNORE_UNSET, Ordering::SeqCst);
    let ignore = if CLICK_THROUGH.load(Ordering::SeqCst) {
        true
    } else {
        app.get_webview_window(LABEL)
            .map(|w| !pointer_over_character(app, &w))
            .unwrap_or(false)
    };
    set_ignore_on_main(app, ignore);
}

#[cfg(target_os = "macos")]
fn os_pressed_mouse_buttons() -> usize {
    use objc2::msg_send;
    use objc2::runtime::AnyClass;

    let Some(cls) = AnyClass::get(c"NSEvent") else {
        return 0;
    };
    unsafe { msg_send![cls, pressedMouseButtons] }
}

#[cfg(target_os = "windows")]
fn os_pressed_mouse_buttons() -> usize {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };

    let mut mask = 0usize;
    unsafe {
        if (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) != 0 {
            mask |= 1;
        }
        if (GetAsyncKeyState(VK_RBUTTON as i32) as u16 & 0x8000) != 0 {
            mask |= 2;
        }
        if (GetAsyncKeyState(VK_MBUTTON as i32) as u16 & 0x8000) != 0 {
            mask |= 4;
        }
    }
    mask
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn os_pressed_mouse_buttons() -> usize {
    0
}

#[cfg(target_os = "macos")]
fn install_macos_mouse_monitors(app: &AppHandle, tx: mpsc::SyncSender<()>) {
    if MONITOR_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = app.run_on_main_thread(move || {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};

        let Some(ns_event_cls) = AnyClass::get(c"NSEvent") else {
            return;
        };
        // NSEventMaskLeftMouseDown (1<<1) | RightMouseDown (1<<3) | OtherMouseDown (1<<25).
        // Mouse monitors require zero Accessibility / Input Monitoring permissions on macOS.
        let mask: u64 = (1u64 << 1) | (1u64 << 3) | (1u64 << 25);

        let tx_global = tx.clone();
        let global_block = block2::RcBlock::new(move |_ev: *mut AnyObject| {
            let _ = tx_global.try_send(());
        });
        let tx_local = tx;
        let local_block = block2::RcBlock::new(move |ev: *mut AnyObject| -> *mut AnyObject {
            let _ = tx_local.try_send(());
            ev
        });

        unsafe {
            let global_token: *mut AnyObject = msg_send![
                ns_event_cls,
                addGlobalMonitorForEventsMatchingMask: mask,
                handler: &*global_block
            ];
            if !global_token.is_null() {
                let _: *mut AnyObject = msg_send![global_token, retain];
            }
            let local_token: *mut AnyObject = msg_send![
                ns_event_cls,
                addLocalMonitorForEventsMatchingMask: mask,
                handler: &*local_block
            ];
            if !local_token.is_null() {
                let _: *mut AnyObject = msg_send![local_token, retain];
            }
        }
        // Keep blocks alive for the process lifetime.
        std::mem::forget(global_block);
        std::mem::forget(local_block);
    });
}

fn set_ignore_on_main(app: &AppHandle, ignore: bool) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window(LABEL) {
            let _ = window.set_ignore_cursor_events(ignore);
            #[cfg(target_os = "macos")]
            {
                use objc2::msg_send;
                use objc2::runtime::AnyObject;
                use std::ffi::c_void;

                if let Ok(ptr) = window.ns_window() {
                    let ns_win = ptr as *mut c_void as *mut AnyObject;
                    if !ns_win.is_null() {
                        unsafe {
                            let _: () = msg_send![ns_win, setIgnoresMouseEvents: ignore];
                            if ignore {
                                let is_key: bool = msg_send![ns_win, isKeyWindow];
                                if is_key {
                                    let _: () = msg_send![ns_win, resignKeyWindow];
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(target_os = "windows")]
            {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED,
                    WS_EX_TRANSPARENT,
                };

                if let Ok(hwnd_wrap) = window.hwnd() {
                    let hwnd = hwnd_wrap.0;
                    unsafe {
                        let ex = GetWindowLongPtrW(hwnd as _, GWL_EXSTYLE);
                        let next = if ignore {
                            ex | (WS_EX_LAYERED as isize) | (WS_EX_TRANSPARENT as isize)
                        } else {
                            ex & !(WS_EX_TRANSPARENT as isize)
                        };
                        if next != ex {
                            SetWindowLongPtrW(hwnd as _, GWL_EXSTYLE, next);
                        }
                    }
                }
            }
        }
    });
}

/// Sample the pointer and global clicks:
/// * In normal mode (`click_through == false`), transparent margins pass
///   clicks through while Asumi's silhouette + corner resize grips remain
///   interactive.
/// * In click-through mode (`click_through == true`), 100% of the window
///   ignores cursor events (including the sprite area). Clicking inside the
///   sprite area smoothly fades Asumi transparent; clicking elsewhere restores
///   her opacity.
/// Lock-free native OS cursor position in logical pet-window coordinates `(x, y)`,
/// avoiding Tauri's `app.cursor_position()` which dispatches to the main Cocoa RunLoop
/// via `CFRunLoopWakeUp` on every sample tick.
fn os_cursor_in_window_logical(app: &AppHandle, window: &tauri::WebviewWindow) -> Option<(f64, f64)> {
    let (ox, oy, scale) = cached_pet_geometry(window)?;
    #[cfg(target_os = "macos")]
    {
        use core_foundation::base::{CFRelease, CFTypeRef};
        use core_graphics::geometry::CGPoint;

        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventCreate(source: *const std::ffi::c_void) -> CFTypeRef;
            fn CGEventGetLocation(event: CFTypeRef) -> CGPoint;
        }

        let _ = app;
        let pt = unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let loc = CGEventGetLocation(ev);
            CFRelease(ev);
            loc
        };
        return Some((pt.x - ox / scale, pt.y - oy / scale));
    }
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let _ = app;
        let mut pt = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            return Some(((pt.x as f64 - ox) / scale, (pt.y as f64 - oy) / scale));
        }
        return None;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let cursor = app.cursor_position().ok()?;
        Some(((cursor.x - ox) / scale, (cursor.y - oy) / scale))
    }
}

fn hit_test_loop(app: AppHandle, click_rx: mpsc::Receiver<()>) {
    let mut prev_buttons: usize = 0;
    let mut last_click_ms: u64 = 0;
    let mut next_interval = HIT_TEST_INTERVAL;

    loop {
        let monitor_clicked = click_rx.recv_timeout(next_interval).is_ok();
        while click_rx.try_recv().is_ok() {}

        if crate::companion::is_display_asleep() {
            next_interval = Duration::from_millis(1500);
            continue;
        }

        let mode = presence();
        if mode == "hidden" {
            next_interval = Duration::from_millis(1000);
            continue;
        }

        let now = now_ms();
        if mode == "ghost"
            && now >= GHOST_VISIBLE_UNTIL_MS.load(Ordering::SeqCst)
            && !GHOST_PILL_ACTIVE.load(Ordering::SeqCst)
        {
            if claim_ignore_transition(&LAST_IGNORE, true) {
                set_ignore_on_main(&app, true);
            }
            if LAST_HOVER.swap(false, Ordering::SeqCst) {
                eval(&app, "window.__asumiSetHover && window.__asumiSetHover(false)");
            }
            if GHOST_WINDOW_MAPPED.swap(false, Ordering::SeqCst) {
                hide_non_activating_on_main(&app);
            }
            next_interval = Duration::from_millis(800);
            continue;
        }

        let fullscreen = crate::companion::is_fullscreen_active();
        let click_through = CLICK_THROUGH.load(Ordering::SeqCst);

        let cur_buttons = if click_through {
            os_pressed_mouse_buttons()
        } else {
            0
        };
        let button_rising = prev_buttons == 0 && cur_buttons != 0;
        prev_buttons = cur_buttons;

        let clicked_now = monitor_clicked
            || (button_rising && now.saturating_sub(last_click_ms) > 35);
        if clicked_now {
            last_click_ms = now;
        }

        let Some(window) = app.get_webview_window(LABEL) else {
            next_interval = Duration::from_millis(400);
            continue;
        };
        let (ignore, near_window) = if click_through {
            (true, false)
        } else {
            let (over, near) = pointer_over_or_near_character(&app, &window);
            (!over, near)
        };
        if claim_ignore_transition(&LAST_IGNORE, ignore) {
            set_ignore_on_main(&app, ignore);
        }

        let hovered = if click_through {
            false
        } else {
            !ignore
        };
        if LAST_HOVER.swap(hovered, Ordering::SeqCst) != hovered {
            let js = if hovered {
                "window.__asumiSetHover && window.__asumiSetHover(true)"
            } else {
                "window.__asumiSetHover && window.__asumiSetHover(false)"
            };
            eval(&app, js);
        }

        if click_through && clicked_now {
            // Short grace period right after enabling click-through so clicking
            // the menu item itself does not immediately fade Asumi.
            if now.saturating_sub(CLICK_THROUGH_ENABLED_AT_MS.load(Ordering::SeqCst)) >= 180 {
                let visually_shown = window.is_visible().unwrap_or(false)
                    && (mode == "always"
                        || (mode == "ghost"
                            && now < GHOST_VISIBLE_UNTIL_MS.load(Ordering::SeqCst)));
                if !visually_shown {
                    set_click_evade(&app, false);
                } else if cursor_hits_sprite(&app, &window) {
                    set_click_evade(&app, true);
                } else {
                    set_click_evade(&app, false);
                }
            }
        }

        next_interval = if fullscreen {
            if click_through {
                Duration::from_millis(120)
            } else if near_window {
                Duration::from_millis(45)
            } else {
                Duration::from_millis(250)
            }
        } else if click_through {
            // Global mouse-down monitor wakes `click_rx` immediately on macOS.
            #[cfg(target_os = "macos")]
            {
                Duration::from_millis(250)
            }
            #[cfg(not(target_os = "macos"))]
            {
                Duration::from_millis(55)
            }
        } else if near_window {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(110)
        };
    }
}

/// Fill interior horizontal gaps `[first_opaque..=last_opaque]` on each scanline
/// of a silhouette hit-mask so narrow transparent gaps between hair strands and
/// collar still register as inside the sprite area (`立绘区域`), while exterior
/// transparent margins remain `false`.
fn fill_mask_interior_spans(mask: &mut [bool], w: usize, h: usize) {
    if mask.len() < w * h {
        return;
    }
    for y in 0..h {
        let row = y * w;
        let mut first = None;
        let mut last = None;
        for x in 0..w {
            if mask[row + x] {
                if first.is_none() {
                    first = Some(x);
                }
                last = Some(x);
            }
        }
        if let (Some(l), Some(r)) = (first, last) {
            for x in l..=r {
                mask[row + x] = true;
            }
        }
    }
}

/// Pure hit-test: returns `true` iff logical window point `(x, y)` lands inside
/// the character's sprite silhouette mask (or fallback `rect`).
fn point_hits_mask_or_rect(
    x: f64,
    y: f64,
    win_w: f64,
    win_h: f64,
    mask: Option<&[bool]>,
    rect: Option<(f64, f64, f64, f64)>,
) -> bool {
    if win_w <= 0.0 || win_h <= 0.0 || x < 0.0 || y < 0.0 || x >= win_w || y >= win_h {
        return false;
    }
    if let Some(mask) = mask {
        if mask.len() == MASK_W * MASK_H {
            let cx = ((x / win_w) * MASK_W as f64).floor() as isize;
            let cy = ((y / win_h) * MASK_H as f64).floor() as isize;
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if nx >= 0
                        && ny >= 0
                        && (nx as usize) < MASK_W
                        && (ny as usize) < MASK_H
                        && mask[(ny as usize) * MASK_W + (nx as usize)]
                    {
                        return true;
                    }
                }
            }
            return false;
        }
    }
    let (rx, ry, rw, rh) = rect.unwrap_or((0.0, 0.0, win_w, win_h));
    x >= rx - HIT_TEST_MARGIN
        && y >= ry - HIT_TEST_MARGIN
        && x < rx + rw + HIT_TEST_MARGIN
        && y < ry + rh + HIT_TEST_MARGIN
}

/// Strict silhouette check (never expanded by `POINTER_ENGAGED`), used in
/// click-through mode to decide whether a global click landed on the sprite
/// area (`立绘区域`) or outside it.
fn cursor_hits_sprite(app: &AppHandle, window: &tauri::WebviewWindow) -> bool {
    let Some((x, y)) = os_cursor_in_window_logical(app, window) else {
        return false;
    };
    let (win_w, win_h) = effective_size();
    let mask_guard = HIT_MASK.lock().ok();
    let mask = mask_guard.as_deref().and_then(|o| o.as_deref());
    let rect = HIT_RECT.lock().ok().and_then(|g| *g);
    point_hits_mask_or_rect(x, y, win_w, win_h, mask, rect)
}

/// Returns `(over_character, near_window)` using cached window bounds.
fn pointer_over_or_near_character(app: &AppHandle, window: &tauri::WebviewWindow) -> (bool, bool) {
    if RESIZING.load(Ordering::SeqCst) {
        return (true, true);
    }
    let Some((x, y)) = os_cursor_in_window_logical(app, window) else {
        POINTER_ENGAGED.store(false, Ordering::SeqCst);
        return (false, false);
    };

    let (win_w, win_h) = effective_size();
    let near = x >= -160.0 && y >= -160.0 && x < win_w + 160.0 && y < win_h + 160.0;
    if x < 0.0 || y < 0.0 || x >= win_w || y >= win_h {
        POINTER_ENGAGED.store(false, Ordering::SeqCst);
        return (false, near);
    }

    let mask_guard = HIT_MASK.lock().ok();
    let mask = mask_guard.as_deref().and_then(|o| o.as_deref());
    let rect = HIT_RECT.lock().ok().and_then(|g| *g);
    let hit = point_hits_mask_or_rect(x, y, win_w, win_h, mask, rect);

    if hit {
        POINTER_ENGAGED.store(true, Ordering::SeqCst);
        return (true, true);
    }
    // Once engaged on Asumi, allow moving to the subtle corner resize grips
    // inside the window without losing hover (unless movement is locked).
    if POINTER_ENGAGED.load(Ordering::SeqCst) && !settings::get().no_move {
        return (true, true);
    }
    (false, true)
}

/// Whether the pointer is over an opaque pixel of the character (or actively
/// resizing / traveling to a corner resize grip after engaging the character).
/// Used only in normal interactive mode (`click_through == false`).
fn pointer_over_character(app: &AppHandle, window: &tauri::WebviewWindow) -> bool {
    pointer_over_or_near_character(app, window).0
}

/// Build an alpha mask for the bundled SD chibi sticker (matching CSS `.asumi`).
fn build_sd_mask() -> Option<Vec<bool>> {
    let decoded = Image::from_bytes(SD_PNG).ok()?;
    let iw = decoded.width() as f64;
    let ih = decoded.height() as f64;
    if iw <= 0.0 || ih <= 0.0 {
        return None;
    }
    let rgba = decoded.rgba();
    let max_h = 340.0_f64;
    let scale = (WIDTH / iw).min(max_h / ih);
    let draw_w = iw * scale;
    let draw_h = ih * scale;
    let left = (WIDTH - draw_w) / 2.0;
    let top = HEIGHT - draw_h;

    let mut mask = vec![false; MASK_W * MASK_H];
    for my in 0..MASK_H {
        let ly = (my as f64 + 0.5) * (HEIGHT / MASK_H as f64);
        if ly < top || ly >= top + draw_h {
            continue;
        }
        let sy = (((ly - top) / draw_h) * ih) as usize;
        if sy >= decoded.height() as usize {
            continue;
        }
        for mx in 0..MASK_W {
            let lx = (mx as f64 + 0.5) * (WIDTH / MASK_W as f64);
            if lx < left || lx >= left + draw_w {
                continue;
            }
            let sx = (((lx - left) / draw_w) * iw) as usize;
            if sx >= decoded.width() as usize {
                continue;
            }
            let idx = (sy * decoded.width() as usize + sx) * 4 + 3;
            if rgba.get(idx).copied().unwrap_or(0) >= 32 {
                mask[my * MASK_W + mx] = true;
            }
        }
    }
    fill_mask_interior_spans(&mut mask, MASK_W, MASK_H);
    Some(mask)
}

/// Build an alpha mask for a layered tachie body PNG (matching JS `drawBust`).
fn build_sprite_mask(pack: &str, body_id: &str) -> Option<Vec<bool>> {
    if pack.contains("..") || body_id.contains("..") || pack.contains('/') || body_id.contains('/') {
        return None;
    }
    let path = sprite::root().join(pack).join(format!("{body_id}.png"));
    let bytes = std::fs::read(path).ok()?;
    let decoded = Image::from_bytes(&bytes).ok()?;
    let iw = decoded.width() as f64;
    let ih = decoded.height() as f64;
    if iw <= 0.0 || ih <= 0.0 {
        return None;
    }
    let rgba = decoded.rgba();
    let crop_h = (ih / 2.0).max(1.0);
    let scale = (WIDTH / iw).max(HEIGHT / crop_h);
    let draw_w = iw * scale;
    let draw_h = crop_h * scale;
    let left = (WIDTH - draw_w) / 2.0;

    let mut mask = vec![false; MASK_W * MASK_H];
    for my in 0..MASK_H {
        let ly = (my as f64 + 0.5) * (HEIGHT / MASK_H as f64);
        if ly < 0.0 || ly >= draw_h {
            continue;
        }
        let sy = ((ly / draw_h) * crop_h) as usize;
        if sy >= decoded.height() as usize {
            continue;
        }
        for mx in 0..MASK_W {
            let lx = (mx as f64 + 0.5) * (WIDTH / MASK_W as f64);
            if lx < left || lx >= left + draw_w {
                continue;
            }
            let sx = (((lx - left) / draw_w) * iw) as usize;
            if sx >= decoded.width() as usize {
                continue;
            }
            let idx = (sy * decoded.width() as usize + sx) * 4 + 3;
            if rgba.get(idx).copied().unwrap_or(0) >= 32 {
                mask[my * MASK_W + mx] = true;
            }
        }
    }
    fill_mask_interior_spans(&mut mask, MASK_W, MASK_H);
    Some(mask)
}

/// Activate the pixel-accurate alpha hit-mask for the SD sticker form.
#[tauri::command]
pub fn pet_set_sd_mask() {
    if let Ok(mut key) = LAST_SPRITE_MASK_KEY.lock() {
        key.0.clear();
        key.1.clear();
    }
    if let Some(cached) = SD_MASK_CACHE.get() {
        if let Some(mask) = cached {
            if let Ok(mut guard) = HIT_MASK.lock() {
                *guard = Some(mask.clone());
            }
        }
        return;
    }
    std::thread::spawn(|| {
        if let Some(mask) = SD_MASK_CACHE.get_or_init(build_sd_mask) {
            if let Ok(mut guard) = HIT_MASK.lock() {
                *guard = Some(mask.clone());
            }
        }
    });
}

/// Activate the pixel-accurate alpha hit-mask for the active tachie body PNG.
#[tauri::command]
pub fn pet_set_sprite_mask(pack: String, body_id: String) {
    if let Ok(mut key) = LAST_SPRITE_MASK_KEY.lock() {
        if key.0 == pack && key.1 == body_id {
            return;
        }
        key.0 = pack.clone();
        key.1 = body_id.clone();
    }
    std::thread::spawn(move || {
        if let Some(mask) = build_sprite_mask(&pack, &body_id) {
            if let Ok(mut guard) = HIT_MASK.lock() {
                *guard = Some(mask);
            }
        }
    });
}

/// The pet page reports the character's on-screen rectangle, in logical pixels.
#[tauri::command]
pub fn pet_set_hit_rect(x: f64, y: f64, width: f64, height: f64) {
    if let Ok(mut guard) = HIT_RECT.lock() {
        *guard = Some((x, y, width, height));
    }
}

/// Toggle click-through and remember it.
pub fn set_click_through(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.click_through = enabled;
    settings::put(app, next);
    apply_click_through(app, enabled);
    crate::tray::refresh(app);
}

/// Apply the always-on-top preference.
pub fn apply_on_top(app: &AppHandle, enabled: bool) {
    if let Some(pet) = app.get_webview_window(LABEL) {
        let _ = pet.set_always_on_top(enabled);
    }
    resync_click_through(app);
}

/// Toggle always-on-top and remember it.
pub fn set_on_top(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.on_top = enabled;
    settings::put(app, next);
    apply_on_top(app, enabled);
    crate::tray::refresh(app);
}

/// Apply the follow-across-desktops preference.
pub fn apply_all_spaces(app: &AppHandle, enabled: bool) {
    if let Some(pet) = app.get_webview_window(LABEL) {
        let _ = pet.set_visible_on_all_workspaces(enabled);
    }
    resync_click_through(app);
}

/// Toggle follow-across-desktops and remember it.
pub fn set_all_spaces(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.all_spaces = enabled;
    settings::put(app, next);
    apply_all_spaces(app, enabled);
    crate::tray::refresh(app);
}

/// Toggle the movement lock and remember it.
pub fn set_no_move(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.no_move = enabled;
    settings::put(app, next);
    apply_window_style(app);
    crate::tray::refresh(app);
}

/// Remember where she is now as the default (startup) position.
pub fn set_default_position(app: &AppHandle) {
    let Some(window) = app.get_webview_window(LABEL) else {
        return;
    };
    let Ok(position) = window.outer_position() else {
        return;
    };
    let mut next = settings::get();
    next.pet_x = Some(position.x);
    next.pet_y = Some(position.y);
    settings::put(app, next);
}

/// Move back to the saved default position, falling back to the bottom-right
/// corner while no default has been set.
pub fn return_default(app: &AppHandle) {
    apply_position(app);
}

/// Begin an OS window drag; the pet page calls this on a left press.
///
/// Kept as a command instead of a `data-tauri-drag-region` attribute so the
/// movement lock is enforced in the shell, and no window permission has to be
/// granted to the page.
#[tauri::command]
pub fn pet_start_drag(window: tauri::Window) {
    if settings::get().no_move {
        return;
    }
    if let Err(error) = window.start_dragging() {
        eprintln!("[asumi] start_dragging failed: {error}");
    }
}

/// Legacy double-click command kept as a no-op: double-clicking the pet no
/// longer launches a workbench or interrupts active speech.
#[tauri::command]
pub fn pet_double_click(app: AppHandle) {
    let _ = app;
}

/// Generation counter for silent poke caption fallback so rapid clicks never
/// cut off the newest caption prematurely.
static POKE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Handle a single-click poke on the pet: show bilingual caption, apply
/// transient emotion + blush, and voice the Japanese line via `tts::say_with_blush`
/// (leveraging persistent `voice-cache`) when not in quiet mode.
#[tauri::command]
pub fn pet_poke_speak(app: AppHandle, emotion: String, blush: bool, zh: String, ja: String) {
    let seq = POKE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    if crate::companion::is_quiet() || ja.trim().is_empty() {
        set_speech_differential(&app, None, &emotion, blush);
        say_pair(&app, &zh, &ja);
        let typing_ms = speech_typing_ms(&zh, &ja);
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(typing_ms));
            if POKE_SEQ.load(Ordering::SeqCst) == seq {
                speech_done(&handle);
            }
        });
        return;
    }
    let handle = app.clone();
    std::thread::spawn(move || {
        crate::tts::say_with_blush(&handle, &[(ja, zh, emotion, Some(blush))]);
    });
}

/// Update the pet's mood.
pub fn set_state(app: &AppHandle, state: &str) {
    reveal(app);
    eval(
        app,
        &format!(
            "window.__asumiSetState && window.__asumiSetState({})",
            literal(state)
        ),
    );
}

/// Set a transient mood for an utterance or notification without revealing her.
///
/// Automatically snapshots the pre-notification expression on the pet page so
/// [`restore_emotion`] (or caption withdrawal) restores it once she finishes
/// speaking all lines.
pub fn set_emotion(app: &AppHandle, state: &str) {
    eval(
        app,
        &format!(
            "window.__asumiSetTransientEmotion && window.__asumiSetTransientEmotion({})",
            literal(state)
        ),
    );
}

/// Apply an optional persistent outfit alongside a transient speech emotion &
/// blush (used by Quick Chat `<asumi_voice>` headers so her expression still
/// returns to its pre-utterance state once she finishes speaking).
pub fn set_speech_differential(app: &AppHandle, outfit: Option<&str>, emotion: &str, blush: bool) {
    if let Some(o) = outfit {
        set_differential_ex(app, Some(o), None, None, None, None, true);
    }
    eval(
        app,
        &format!(
            "window.__asumiSetTransientEmotion && window.__asumiSetTransientEmotion({}, {})",
            literal(emotion),
            blush
        ),
    );
}

/// Restore the expression and blush Asumi wore before the current notification
/// or speech session started.
pub fn restore_emotion(app: &AppHandle) {
    eval(
        app,
        "window.__asumiRestoreEmotion && window.__asumiRestoreEmotion()",
    );
}

/// Show a caption with one bilingual line, revealing the pet in ghost mode.
///
/// `zh` is the subtitle and `ja` is what the voice reads; both are shown, in
/// that order, the way the character's lines are presented in the source
/// material. An empty half is simply omitted.
pub fn say_pair(app: &AppHandle, zh: &str, ja: &str) {
    let mut lines: Vec<String> = Vec::new();
    if !zh.trim().is_empty() {
        lines.push(format!("「{}」", zh.trim()));
    }
    if !ja.trim().is_empty() {
        lines.push(format!("「{}」", ja.trim()));
    }
    if lines.is_empty() {
        return;
    }
    say(app, &lines.join("\n"));
}

/// Show a caption, revealing the pet when she is in ghost mode.
pub fn say(app: &AppHandle, text: &str) {
    GHOST_VISIBLE_UNTIL_MS.store(now_ms().saturating_add(15_000), Ordering::SeqCst);
    reveal(app);
    eval(
        app,
        &format!("window.__asumiSay && window.__asumiSay({})", literal(text)),
    );
}

/// Tell the pet the voice has stopped, so the caption can run its dwell and go.
///
/// The caption is shown with the line, but it holds until this arrives: the
/// agent hands the spoken half to the voice service, and synthesis can take
/// seconds, so "she said it" is only true once the player has stopped.
pub fn speech_done(app: &AppHandle) {
    // Allow full JS DWELL_MS (5000ms) + 0.45s CSS fade-out before unmapping in ghost mode.
    GHOST_VISIBLE_UNTIL_MS.store(now_ms().saturating_add(5_800), Ordering::SeqCst);
    eval(app, "window.__asumiSpeechDone && window.__asumiSpeechDone()");
}

/// Immediately withdraw any active caption and restore pre-utterance emotion.
pub fn withdraw(app: &AppHandle) {
    eval(app, "window.__asumiWithdraw && window.__asumiWithdraw()");
}

/// Bring the pet on screen for one utterance (non-activating, never steals focus).
pub fn reveal(app: &AppHandle) {
    if presence() != "ghost" {
        return;
    }
    GHOST_VISIBLE_UNTIL_MS.fetch_max(now_ms().saturating_add(10_000), Ordering::SeqCst);
    ensure_ghost_shown(app);
    resync_click_through(app);
    eval(app, "window.__asumiReveal && window.__asumiReveal()");
}

/// Whether the pet window is currently mapped.
pub fn visible(app: &AppHandle) -> bool {
    app.get_webview_window(LABEL)
        .and_then(|pet| pet.is_visible().ok())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_hold_ms_scales_with_text_and_clamps() {
        assert_eq!(speech_hold_ms("好", "はい"), 2400);
        let medium = speech_hold_ms("先輩，「学在浙大通知动态」有 3 条新通知哦，可在通知动态里查看！", "");
        assert!(medium >= 2600 && medium <= 6500);
        let very_long = "あ".repeat(200);
        assert_eq!(speech_hold_ms(&very_long, ""), 6500);
    }

    #[test]
    fn effective_size_preserves_6_to_7_aspect_ratio() {
        for s in [0.45, 0.75, 1.0, 1.5, 2.0] {
            let w = (WIDTH * s).round();
            let h = (HEIGHT * s).round();
            assert!((w / h - (6.0 / 7.0)).abs() < 0.01);
        }
    }

    #[test]
    fn fills_interior_horizontal_spans_without_bleeding_outside() {
        let mut mask = vec![false; 10 * 3];
        // Row 1: opaque hair at x=2 and x=7 with interior gap at x=3..=6
        mask[10 + 2] = true;
        mask[10 + 7] = true;
        fill_mask_interior_spans(&mut mask, 10, 3);
        // Row 0 & Row 2 stay empty
        assert!(mask[0..10].iter().all(|&v| !v));
        assert!(mask[20..30].iter().all(|&v| !v));
        // Row 1: exterior x=0,1,8,9 remain false; interior x=2..=7 become true
        assert!(!mask[10 + 0] && !mask[10 + 1] && !mask[10 + 8] && !mask[10 + 9]);
        for x in 2..=7 {
            assert!(mask[10 + x], "expected x={x} to be filled");
        }
    }

    #[test]
    fn point_hits_mask_or_rect_distinguishes_sprite_from_outside() {
        let mut mask = vec![false; MASK_W * MASK_H];
        // Put an opaque torso block in the center-bottom of the mask.
        for y in 40..MASK_H {
            for x in 30..60 {
                mask[y * MASK_W + x] = true;
            }
        }
        // Inside sprite torso
        assert!(point_hits_mask_or_rect(180.0, 300.0, 360.0, 420.0, Some(&mask), None));
        // Transparent top-left corner inside window
        assert!(!point_hits_mask_or_rect(10.0, 10.0, 360.0, 420.0, Some(&mask), None));
        // Completely outside window
        assert!(!point_hits_mask_or_rect(-5.0, 200.0, 360.0, 420.0, Some(&mask), None));
        assert!(!point_hits_mask_or_rect(400.0, 200.0, 360.0, 420.0, Some(&mask), None));
    }

    #[test]
    fn ignore_transition_state_machine_is_lock_free_and_idempotent() {
        let state = AtomicU8::new(IGNORE_UNSET);
        // Initial transition from UNSET always triggers sync.
        assert!(claim_ignore_transition(&state, false));
        // Repeated identical state does not re-dispatch.
        assert!(!claim_ignore_transition(&state, false));
        // Toggling to true triggers sync once.
        assert!(claim_ignore_transition(&state, true));
        assert!(!claim_ignore_transition(&state, true));
        // Resetting to UNSET (as resync_click_through does) forces next tick to re-sync.
        state.store(IGNORE_UNSET, Ordering::SeqCst);
        assert!(claim_ignore_transition(&state, true));
        assert!(!claim_ignore_transition(&state, true));
    }
}

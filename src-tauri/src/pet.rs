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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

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

/// Last applied `ignore_cursor_events` state; reset when preference toggles.
static LAST_IGNORE: Mutex<Option<bool>> = Mutex::new(None);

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
            // One sampler lets the pointer through everywhere except the
            // character while click-through is on, which is what keeps
            // right-click and drag available in that mode.
            let sampling = app.clone();
            std::thread::spawn(move || hit_test_loop(sampling));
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
fn sprite_config() -> serde_json::Value {
    let current = settings::get();
    serde_json::json!({
        "form": current.pet_form,
        "pack": current.sprite_pack,
        "mode": current.sprite_mode,
        "body": current.sprite_body,
        "bodies": current.sprite_bodies,
        "outfitSchedule": current.outfit_schedule,
        "musicHeadphones": current.music_headphones,
        "catalog": crate::sprite::catalog(),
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

/// Update the synced desktop lyrics capsule above the pet.
pub fn set_lyrics(app: &AppHandle, payload: &serde_json::Value) {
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
    eval(app, "window.__asumiPreviewSprite && window.__asumiPreviewSprite()");
}

/// Let the sprite form pick a body for this appearance. Random modes change
/// body per utterance, so the shell calls this just before she speaks.
pub fn refresh_sprite(app: &AppHandle) {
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

    if let Some(pet) = app.get_webview_window(LABEL) {
        match mode {
            "hidden" => {
                let _ = pet.hide();
            }
            // Ghost stays mapped but invisible: the page keeps it that way and
            // reveals it on speech, which cannot happen while hidden.
            _ => {
                let _ = pet.show();
            }
        }
    }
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

/// Apply the click-through preference.
///
/// The cached flag is what the hit-test loop reads; when click-through is off
/// the whole window is interactive, and when it is on the loop only makes
/// opaque pixels of the character interactive while transparent areas pass
/// every click straight through.
pub fn apply_click_through(app: &AppHandle, enabled: bool) {
    CLICK_THROUGH.store(enabled, Ordering::SeqCst);
    if let Ok(mut guard) = LAST_IGNORE.lock() {
        *guard = None;
    }
    set_ignore_on_main(app, enabled);
}

/// Re-assert click-through state after macOS focus changes so AppKit never
/// leaves the transparent pet window swallowing clicks.
pub fn resync_click_through(app: &AppHandle) {
    if !CLICK_THROUGH.load(Ordering::SeqCst) {
        return;
    }
    if let Ok(mut guard) = LAST_IGNORE.lock() {
        *guard = None;
    }
    let ignore = app
        .get_webview_window(LABEL)
        .map(|w| !pointer_over_character(app, &w))
        .unwrap_or(true);
    set_ignore_on_main(app, ignore);
}

fn set_ignore_on_main(app: &AppHandle, ignore: bool) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window(LABEL) {
            let _ = window.set_ignore_cursor_events(ignore);
        }
    });
}

/// Sample the pointer and keep the window interactive only over Asumi's
/// opaque pixels while click-through is on.
fn hit_test_loop(app: AppHandle) {
    loop {
        std::thread::sleep(HIT_TEST_INTERVAL);
        let Some(window) = app.get_webview_window(LABEL) else {
            continue;
        };
        let ignore = if CLICK_THROUGH.load(Ordering::SeqCst) {
            !pointer_over_character(&app, &window)
        } else {
            false
        };
        let changed = {
            let Ok(mut guard) = LAST_IGNORE.lock() else {
                continue;
            };
            if *guard != Some(ignore) {
                *guard = Some(ignore);
                true
            } else {
                false
            }
        };
        if changed {
            set_ignore_on_main(&app, ignore);
        }
    }
}

/// Whether the pointer is over an opaque pixel of the character (or actively
/// resizing / traveling to a corner resize grip after engaging the character).
fn pointer_over_character(app: &AppHandle, window: &tauri::WebviewWindow) -> bool {
    if RESIZING.load(Ordering::SeqCst) {
        return true;
    }
    let (Ok(cursor), Ok(origin), Ok(scale)) =
        (app.cursor_position(), window.outer_position(), window.scale_factor())
    else {
        POINTER_ENGAGED.store(false, Ordering::SeqCst);
        return false;
    };
    let x = (cursor.x - origin.x as f64) / scale;
    let y = (cursor.y - origin.y as f64) / scale;

    let (win_w, win_h) = effective_size();
    if x < 0.0 || y < 0.0 || x >= win_w || y >= win_h {
        POINTER_ENGAGED.store(false, Ordering::SeqCst);
        return false;
    }

    let mut hit = false;
    // Prefer pixel-accurate alpha mask when available (covers both SD & tachie).
    if let Ok(guard) = HIT_MASK.lock() {
        if let Some(mask) = guard.as_ref() {
            let cx = ((x / win_w) * MASK_W as f64).floor() as isize;
            let cy = ((y / win_h) * MASK_H as f64).floor() as isize;
            // Small 1-cell neighborhood smooths thin hair edges without leaking
            // into the transparent margins.
            'mask_loop: for dy in -1..=1 {
                for dx in -1..=1 {
                    let nx = cx + dx;
                    let ny = cy + dy;
                    if nx >= 0 && ny >= 0 && (nx as usize) < MASK_W && (ny as usize) < MASK_H {
                        if mask[(ny as usize) * MASK_W + (nx as usize)] {
                            hit = true;
                            break 'mask_loop;
                        }
                    }
                }
            }
        }
    }

    if !hit && HIT_MASK.lock().ok().and_then(|g| g.as_ref().map(|_| ())).is_none() {
        let reported = HIT_RECT.lock().ok().and_then(|guard| *guard);
        let (rx, ry, rw, rh) = match reported {
            Some(rect) => rect,
            None => (0.0, 0.0, win_w, win_h),
        };
        hit = x >= rx - HIT_TEST_MARGIN
            && y >= ry - HIT_TEST_MARGIN
            && x < rx + rw + HIT_TEST_MARGIN
            && y < ry + rh + HIT_TEST_MARGIN;
    }

    if hit {
        POINTER_ENGAGED.store(true, Ordering::SeqCst);
        return true;
    }
    // Once engaged on Asumi, allow moving to the subtle corner resize grips
    // inside the window without losing hover (unless movement is locked).
    if POINTER_ENGAGED.load(Ordering::SeqCst) && !settings::get().no_move {
        return true;
    }
    false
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
    Some(mask)
}

/// Activate the pixel-accurate alpha hit-mask for the SD sticker form.
#[tauri::command]
pub fn pet_set_sd_mask() {
    std::thread::spawn(|| {
        if let Some(mask) = build_sd_mask() {
            if let Ok(mut guard) = HIT_MASK.lock() {
                *guard = Some(mask);
            }
        }
    });
}

/// Activate the pixel-accurate alpha hit-mask for the active tachie body PNG.
#[tauri::command]
pub fn pet_set_sprite_mask(pack: String, body_id: String) {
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

/// Handle a double-click on the pet: interrupt active speech if speaking,
/// otherwise summon DeepSeek Harness Desktop.
#[tauri::command]
pub fn pet_double_click(app: AppHandle) {
    if crate::tts::is_speaking() {
        crate::tts::stop(&app);
    } else {
        crate::menu::open_dsh();
    }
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
    eval(app, "window.__asumiSpeechDone && window.__asumiSpeechDone()");
}

/// Bring the pet on screen for one utterance.
pub fn reveal(app: &AppHandle) {
    if presence() != "ghost" {
        return;
    }
    if let Some(pet) = app.get_webview_window(LABEL) {
        let _ = pet.show();
    }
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
}

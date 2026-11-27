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

use tauri::{AppHandle, Manager, PhysicalPosition, WebviewUrl, WebviewWindowBuilder};

use crate::settings;

/// Window label of the pet.
pub const LABEL: &str = "pet";

/// Window size. Wide enough that a bilingual line wraps instead of being cut
/// off, and tall enough that the caption has room to itself.
const WIDTH: f64 = 360.0;
const HEIGHT: f64 = 420.0;
const MARGIN: f64 = 18.0;

/// The presence mode last applied to the window.
static PRESENCE: Mutex<Option<String>> = Mutex::new(None);

/// The click-through preference, cached for the hit-test loop.
static CLICK_THROUGH: AtomicBool = AtomicBool::new(false);

/// The character's interactive rectangle inside the window, in logical pixels
/// `(x, y, width, height)`, as reported by the pet page. While click-through is
/// on, the pointer only reaches the window inside this rectangle, so she can be
/// right-clicked and dragged without blocking the transparent area around her.
static HIT_RECT: Mutex<Option<(f64, f64, f64, f64)>> = Mutex::new(None);

/// How often the hit-test loop samples the pointer while click-through is on.
const HIT_TEST_INTERVAL: Duration = Duration::from_millis(24);

/// Slack around the character rectangle, so jitter at the edge does not make
/// the window flip state on every sample.
const HIT_TEST_MARGIN: f64 = 6.0;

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
        })
    );

    // Served from the app's own origin, so the page is "local" to the IPC
    // layer and can use the injected bridge without an ACL grant.
    match WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("pet/index.html".into()))
        .title("Asumi")
        .inner_size(WIDTH, HEIGHT)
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
    let width = WIDTH * scale;
    let height = HEIGHT * scale;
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
        "catalog": crate::sprite::catalog(),
    })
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
/// the whole window is interactive, and when it is on the loop only makes the
/// character rectangle interactive.
pub fn apply_click_through(app: &AppHandle, enabled: bool) {
    CLICK_THROUGH.store(enabled, Ordering::SeqCst);
    if let Some(pet) = app.get_webview_window(LABEL) {
        let _ = pet.set_ignore_cursor_events(enabled);
    }
}

/// Sample the pointer and keep the window interactive only over the character
/// while click-through is on.
fn hit_test_loop(app: AppHandle) {
    let mut last_ignore: Option<bool> = None;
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
        if last_ignore != Some(ignore) {
            let _ = window.set_ignore_cursor_events(ignore);
            last_ignore = Some(ignore);
        }
    }
}

/// Whether the pointer is over the character rectangle reported by the page.
fn pointer_over_character(app: &AppHandle, window: &tauri::WebviewWindow) -> bool {
    let (Ok(cursor), Ok(origin), Ok(scale)) =
        (app.cursor_position(), window.outer_position(), window.scale_factor())
    else {
        return false;
    };
    let x = (cursor.x - origin.x as f64) / scale;
    let y = (cursor.y - origin.y as f64) / scale;

    let reported = HIT_RECT.lock().ok().and_then(|guard| *guard);
    let (rx, ry, rw, rh) = match reported {
        Some(rect) => rect,
        // No character rect yet: treat the whole window as hers.
        None => match window.inner_size() {
            Ok(size) => (
                0.0,
                0.0,
                size.width as f64 / scale,
                size.height as f64 / scale,
            ),
            Err(_) => (0.0, 0.0, WIDTH, HEIGHT),
        },
    };
    x >= rx - HIT_TEST_MARGIN
        && y >= ry - HIT_TEST_MARGIN
        && x < rx + rw + HIT_TEST_MARGIN
        && y < ry + rh + HIT_TEST_MARGIN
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
///
/// Nothing has to be applied: the pet page asks before starting a drag, so the
/// lock is read at the moment of the gesture.
pub fn set_no_move(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.no_move = enabled;
    settings::put(app, next);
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

/// Set the pet's mood without revealing her.
///
/// A spoken reply carries its emotion on the same frame as its lines, and the
/// pet should already wear it when the first line brings her on screen — the
/// mood itself must not be what reveals her.
pub fn set_emotion(app: &AppHandle, state: &str) {
    eval(
        app,
        &format!(
            "window.__asumiSetState && window.__asumiSetState({})",
            literal(state)
        ),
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

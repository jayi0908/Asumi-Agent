//! Click-through, focus-safe hardware backdrop overlay for Antigravity's
//! actual working window on macOS.
//!
//! Instead of modifying `/Applications/Antigravity.app` (which is code-signed
//! and protected by Electron ASAR integrity) or confining Asumi's theme to an
//! isolated sidebar view, Asumi-Agent owns a transparent borderless overlay
//! window (`agy-backdrop`) at Cocoa window level `1` (strictly above normal
//! application windows at level `0`, strictly below Asumi's pet and Quick Chat
//! at level `3` and macOS menus/modals at `>= 8`).
//!
//! A lightweight background tracker polls `CGWindowListCopyWindowInfo` (~50µs,
//! zero subprocesses, zero TCC prompts):
//! * When Antigravity's main working window is visible and not occluded by any
//!   other normal window in front of it, the backdrop snaps to its exact
//!   `(x, y, w, h)` bounds and displays the active Asumi CG wallpaper + subtle
//!   snowfall with `setIgnoresMouseEvents(true)` (100% click-through).
//! * When another window covers Antigravity, or Antigravity is minimized /
//!   closed, or screen capture is in progress, the overlay immediately hides
//!   via `orderOut:nil`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::{backgrounds, settings};

/// Tauri window label for the Antigravity working-window backdrop overlay.
pub const LABEL: &str = "agy-backdrop";

static SUPPRESS_FOR_CAPTURE: AtomicBool = AtomicBool::new(false);
static LAST_PUSHED_JSON: Mutex<String> = Mutex::new(String::new());

/// Temporarily hide the Antigravity backdrop during screen capture so OCR and
/// vision models see crisp, un-tinted pixels.
pub fn set_capture_suppressed(suppressed: bool) {
    SUPPRESS_FOR_CAPTURE.store(suppressed, Ordering::SeqCst);
}

/// Returns `true` when two axis-aligned rectangles overlap by more than `margin`
/// points on both axes.
pub fn rects_intersect(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64), margin: f64) -> bool {
    let (ax, ay, aw, ah) = a;
    let (bx, by, bw, bh) = b;
    if aw <= 0.0 || ah <= 0.0 || bw <= 0.0 || bh <= 0.0 {
        return false;
    }
    let ax2 = ax + aw;
    let ay2 = ay + ah;
    let bx2 = bx + bw;
    let by2 = by + bh;

    let overlap_x = ax2.min(bx2) - ax.max(bx);
    let overlap_y = ay2.min(by2) - ay.max(by);
    overlap_x > margin && overlap_y > margin
}

/// Convert a top-left CoreGraphics Y coordinate (`+Y` down) into a Cocoa
/// `NSWindow` bottom-left Y coordinate (`+Y` up) given the primary screen's
/// logical height in points.
pub fn cg_to_cocoa_y(primary_screen_h: f64, cg_y: f64, cg_h: f64) -> f64 {
    primary_screen_h - cg_y - cg_h
}

/// Create the hidden, borderless, transparent `agy-backdrop` window if it does
/// not already exist.
#[cfg(target_os = "macos")]
pub fn ensure_window(app: &AppHandle) {
    if app.get_webview_window(LABEL).is_some() {
        return;
    }
    let builder = WebviewWindowBuilder::new(
        app,
        LABEL,
        WebviewUrl::App("agy-backdrop/index.html".into()),
    )
    .title("Asumi Antigravity Backdrop")
    .inner_size(640.0, 480.0)
    .decorations(false)
    .transparent(true)
    .shadow(false)
    .resizable(false)
    .focused(false)
    .visible(false)
    .skip_taskbar(true);

    if let Ok(win) = builder.build() {
        let _ = win.set_ignore_cursor_events(true);
        configure_ns_window(&win);
    }
}

#[cfg(not(target_os = "macos"))]
pub fn ensure_window(_app: &AppHandle) {}

#[cfg(target_os = "macos")]
fn compact_payload_json(app: &AppHandle) -> Option<String> {
    let snap = backgrounds::snapshot(app);
    serde_json::to_string(&serde_json::json!({
        "enabled": snap.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        "activeUrl": snap.get("activeUrl").and_then(|v| v.as_str()).unwrap_or(""),
        "opacity": snap.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.36),
        "blur": snap.get("blur").and_then(|v| v.as_f64()).unwrap_or(1.5),
    }))
    .ok()
}

#[cfg(target_os = "macos")]
fn clear_last_pushed() {
    if let Ok(mut guard) = LAST_PUSHED_JSON.lock() {
        guard.clear();
    }
}

#[cfg(target_os = "macos")]
fn push_snapshot_inner(app: &AppHandle, force: bool) {
    let Some(win) = app.get_webview_window(LABEL) else {
        return;
    };
    let Some(payload) = compact_payload_json(app) else {
        return;
    };
    if let Ok(mut guard) = LAST_PUSHED_JSON.lock() {
        if !force && *guard == payload {
            return;
        }
        *guard = payload.clone();
    }
    let js = format!(
        "window.__asumiPendingBackdrop = {payload}; if (window.__asumiSetBackdrop) window.__asumiSetBackdrop(window.__asumiPendingBackdrop);"
    );
    let _ = win.eval(&js);
}

/// Push the latest background wallpaper snapshot to the backdrop WebView.
#[cfg(target_os = "macos")]
pub fn push_snapshot(app: &AppHandle) {
    push_snapshot_inner(app, true);
}

#[cfg(not(target_os = "macos"))]
pub fn push_snapshot(_app: &AppHandle) {}

/// Start the background tracker thread that keeps `agy-backdrop` aligned with
/// Antigravity's uncovered working window.
#[cfg(target_os = "macos")]
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let mut visible = false;
        let mut last_bounds: Option<(f64, f64, f64, f64)> = None;
        let mut last_snap_push = Instant::now() - Duration::from_secs(10);
        let mut hidden_since: Option<Instant> = None;

        loop {
            let cfg = settings::get();
            let enabled = cfg.bg_enabled
                && cfg.agy_bg_overlay
                && !SUPPRESS_FOR_CAPTURE.load(Ordering::Relaxed);

            let target = if enabled {
                find_uncovered_antigravity_bounds()
            } else {
                None
            };

            match target {
                Some(bounds) => {
                    hidden_since = None;
                    let window_missing = app.get_webview_window(LABEL).is_none();
                    let bounds_changed = match last_bounds {
                        Some(prev) => {
                            (prev.0 - bounds.0).abs() > 0.5
                                || (prev.1 - bounds.1).abs() > 0.5
                                || (prev.2 - bounds.2).abs() > 0.5
                                || (prev.3 - bounds.3).abs() > 0.5
                        }
                        None => true,
                    };

                    if !visible || bounds_changed || window_missing {
                        let app_handle = app.clone();
                        let was_visible = visible;
                        let _ = app.run_on_main_thread(move || {
                            ensure_window(&app_handle);
                            if let Some(win) = app_handle.get_webview_window(LABEL) {
                                apply_bounds_and_show(&win, bounds, was_visible && !window_missing);
                                if !was_visible || window_missing {
                                    let _ = win.eval(
                                        "window.__asumiPendingVisible = true; if (window.__asumiSetBackdropVisible) window.__asumiSetBackdropVisible(true);",
                                    );
                                }
                            }
                        });
                        if !visible || window_missing {
                            clear_last_pushed();
                            push_snapshot_inner(&app, true);
                            if window_missing {
                                std::thread::sleep(Duration::from_millis(120));
                                push_snapshot_inner(&app, true);
                            }
                            last_snap_push = Instant::now();
                        }
                        visible = true;
                        last_bounds = Some(bounds);
                    } else if last_snap_push.elapsed() >= Duration::from_secs(3) {
                        push_snapshot_inner(&app, false);
                        last_snap_push = Instant::now();
                    }

                    std::thread::sleep(Duration::from_millis(65));
                }
                None => {
                    if visible {
                        let app_handle = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if let Some(win) = app_handle.get_webview_window(LABEL) {
                                hide_non_activating(&win);
                                let _ = win.eval(
                                    "window.__asumiPendingVisible = false; if (window.__asumiSetBackdropVisible) window.__asumiSetBackdropVisible(false);",
                                );
                            }
                        });
                        visible = false;
                        last_bounds = None;
                        hidden_since = Some(Instant::now());
                    }

                    let should_teardown = app.get_webview_window(LABEL).is_some()
                        && (!cfg.bg_enabled
                            || !cfg.agy_bg_overlay
                            || hidden_since
                                .map(|t| t.elapsed() >= Duration::from_secs(45))
                                .unwrap_or(false));
                    if should_teardown {
                        clear_last_pushed();
                        hidden_since = None;
                        let app_handle = app.clone();
                        let _ = app.run_on_main_thread(move || {
                            if let Some(win) = app_handle.get_webview_window(LABEL) {
                                let _ = win.destroy();
                            }
                        });
                    }

                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn spawn(_app: AppHandle) {}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;

    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_graphics::display::CGDisplay;
    use core_graphics::geometry::CGRect;
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
        kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowOwnerName,
    };
    use objc2::runtime::AnyObject;
    use objc2::{msg_send, Encode, Encoding};
    use tauri::WebviewWindow;

    use super::{cg_to_cocoa_y, rects_intersect};

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGRectMakeWithDictionaryRepresentation(
            dict: CFDictionaryRef,
            rect: *mut CGRect,
        ) -> bool;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CocoaPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CocoaSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CocoaRect {
        origin: CocoaPoint,
        size: CocoaSize,
    }

    unsafe impl Encode for CocoaPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }

    unsafe impl Encode for CocoaSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }

    unsafe impl Encode for CocoaRect {
        const ENCODING: Encoding =
            Encoding::Struct("CGRect", &[CocoaPoint::ENCODING, CocoaSize::ENCODING]);
    }

    /// Locate Antigravity's main normal-layer (`layer == 0`) window bounds in
    /// CoreGraphics global screen points, returning `None` if it is closed,
    /// minimized, or overlapped by any normal window in front of it.
    pub fn find_uncovered_antigravity_bounds() -> Option<(f64, f64, f64, f64)> {
        let array = copy_window_info(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            kCGNullWindowID,
        )?;

        let key_layer = unsafe { CFString::wrap_under_get_rule(kCGWindowLayer) };
        let key_alpha = unsafe { CFString::wrap_under_get_rule(kCGWindowAlpha) };
        let key_owner = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerName) };
        let key_bounds = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };

        let mut front_rects: Vec<(f64, f64, f64, f64)> = Vec::new();
        let len = array.len();

        for idx in 0..len {
            let Some(raw_item) = array.get(idx) else {
                continue;
            };
            let dict_ptr = *raw_item as CFDictionaryRef;
            if dict_ptr.is_null() {
                continue;
            }
            let dict: CFDictionary<CFString, CFType> =
                unsafe { CFDictionary::wrap_under_get_rule(dict_ptr) };

            let layer = dict
                .find(&key_layer)
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|n| n.to_i32())
                .unwrap_or(-1);
            if layer != 0 {
                continue;
            }

            let alpha = dict
                .find(&key_alpha)
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|n| n.to_f64())
                .unwrap_or(1.0);
            if alpha < 0.05 {
                continue;
            }

            let Some(bounds_val) = dict.find(&key_bounds) else {
                continue;
            };
            let bounds_dict_ptr = bounds_val.as_CFTypeRef() as CFDictionaryRef;
            let mut cg_rect = CGRect::default();
            let ok = unsafe { CGRectMakeWithDictionaryRepresentation(bounds_dict_ptr, &mut cg_rect) };
            if !ok {
                continue;
            }
            let rect = (
                cg_rect.origin.x,
                cg_rect.origin.y,
                cg_rect.size.width,
                cg_rect.size.height,
            );
            if rect.2 < 120.0 || rect.3 < 80.0 {
                continue;
            }

            let owner = dict
                .find(&key_owner)
                .and_then(|v| v.downcast::<CFString>())
                .map(|s| s.to_string())
                .unwrap_or_default();

            if owner == "Antigravity" {
                if rect.2 < 320.0 || rect.3 < 240.0 {
                    continue;
                }
                let occluded = front_rects
                    .iter()
                    .any(|front| rects_intersect(*front, rect, 4.0));
                if occluded {
                    return None;
                }
                return Some(rect);
            }

            // Ignore our own overlay / helper windows if any happen to sit at layer 0.
            if owner != "Asumi Agent" && owner != "asumi-agent" {
                front_rects.push(rect);
            }
        }

        None
    }

    pub fn configure_ns_window(win: &WebviewWindow) {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        let ns_win = ptr as *mut c_void as *mut AnyObject;
        if ns_win.is_null() {
            return;
        }
        unsafe {
            let _: () = msg_send![ns_win, setIgnoresMouseEvents: true];
            // Level 1: strictly above normal apps (0), strictly below floating
            // pet/quick-chat (3) and system menus/modals (>= 8).
            let _: () = msg_send![ns_win, setLevel: 1_isize];
            // CanJoinAllSpaces (1<<0) | Stationary (1<<4) | IgnoresCycle (1<<6) | FullScreenAuxiliary (1<<8)
            let behavior: usize = (1usize << 0) | (1usize << 4) | (1usize << 6) | (1usize << 8);
            let _: () = msg_send![ns_win, setCollectionBehavior: behavior];
            let _: () = msg_send![ns_win, setHasShadow: false];
            let _: () = msg_send![ns_win, setOpaque: false];
        }
    }

    pub fn apply_bounds_and_show(
        win: &WebviewWindow,
        cg_bounds: (f64, f64, f64, f64),
        was_visible: bool,
    ) {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        let ns_win = ptr as *mut c_void as *mut AnyObject;
        if ns_win.is_null() {
            return;
        }
        let primary_h = CGDisplay::main().bounds().size.height;
        let cocoa_y = cg_to_cocoa_y(primary_h, cg_bounds.1, cg_bounds.3);
        let frame = CocoaRect {
            origin: CocoaPoint {
                x: cg_bounds.0,
                y: cocoa_y,
            },
            size: CocoaSize {
                width: cg_bounds.2,
                height: cg_bounds.3,
            },
        };
        unsafe {
            let _: () = msg_send![ns_win, setIgnoresMouseEvents: true];
            let _: () = msg_send![ns_win, setLevel: 1_isize];
            let _: () = msg_send![ns_win, setFrame: frame, display: true];
            if !was_visible {
                let _: () = msg_send![ns_win, orderFrontRegardless];
            }
        }
    }

    pub fn hide_non_activating(win: &WebviewWindow) {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        let ns_win = ptr as *mut c_void as *mut AnyObject;
        if ns_win.is_null() {
            return;
        }
        unsafe {
            let nil: *const AnyObject = std::ptr::null();
            let _: () = msg_send![ns_win, orderOut: nil];
        }
    }
}

#[cfg(target_os = "macos")]
use macos::{apply_bounds_and_show, configure_ns_window, find_uncovered_antigravity_bounds, hide_non_activating};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_intersect_respects_margin() {
        let agy = (100.0, 100.0, 1000.0, 700.0);
        // Side-by-side touching edge (0px overlap) -> not occluded
        assert!(!rects_intersect((1100.0, 100.0, 400.0, 700.0), agy, 4.0));
        // 3px grazing overlap -> below 4px margin -> not occluded
        assert!(!rects_intersect((1097.0, 100.0, 400.0, 700.0), agy, 4.0));
        // Clear overlap -> occluded
        assert!(rects_intersect((500.0, 200.0, 400.0, 400.0), agy, 4.0));
    }

    #[test]
    fn cg_to_cocoa_y_flips_origin_accurately() {
        // Primary display 900pt tall; window at CG y=100, h=600 -> Cocoa y=200
        assert!((cg_to_cocoa_y(900.0, 100.0, 600.0) - 200.0).abs() < 1e-6);
        // Full-height window at y=0, h=900 -> Cocoa y=0
        assert!((cg_to_cocoa_y(900.0, 0.0, 900.0) - 0.0).abs() < 1e-6);
    }
}

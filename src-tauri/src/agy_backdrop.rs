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
/// not already exist. Must be called from a background thread (or setup) on
/// Windows so `WebviewWindowBuilder::build()` never re-enters WebView2's UI loop.
#[cfg(any(target_os = "macos", target_os = "windows"))]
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
        let h = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = h.get_webview_window(LABEL) {
                configure_platform_window(&w);
            }
        });
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn ensure_window(_app: &AppHandle) {}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn compact_payload_json(app: &AppHandle) -> Option<String> {
    let snap = backgrounds::snapshot(app);
    serde_json::to_string(&serde_json::json!({
        "enabled": snap.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false),
        "activeUrl": snap.get("activeUrl").and_then(|v| v.as_str()).unwrap_or(""),
        "opacity": snap.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.36),
        "blur": snap.get("blur").and_then(|v| v.as_f64()).unwrap_or(1.5),
        "onBattery": crate::companion::is_on_battery(),
    }))
    .ok()
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn clear_last_pushed() {
    if let Ok(mut guard) = LAST_PUSHED_JSON.lock() {
        guard.clear();
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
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
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn push_snapshot(app: &AppHandle) {
    push_snapshot_inner(app, true);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn push_snapshot(_app: &AppHandle) {}

/// Start the background tracker thread that keeps `agy-backdrop` aligned with
/// Antigravity's uncovered working window.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let mut visible = false;
        let mut last_bounds: Option<(f64, f64, f64, f64)> = None;
        let mut last_snap_push = Instant::now() - Duration::from_secs(20);
        let mut last_motion_at = Instant::now() - Duration::from_secs(5);
        let mut hidden_since: Option<Instant> = None;

        loop {
            let cfg = settings::get();
            let display_asleep = crate::companion::is_display_asleep();
            let fullscreen = crate::companion::is_fullscreen_active();
            let enabled = cfg.bg_enabled
                && cfg.agy_bg_overlay
                && !fullscreen
                && !display_asleep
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
                        last_motion_at = Instant::now();
                        if window_missing {
                            // Build on this background thread so Windows WebView2 never
                            // re-enters its message pump inside `run_on_main_thread`.
                            ensure_window(&app);
                        }
                        let app_handle = app.clone();
                        let was_visible = visible;
                        let _ = app.run_on_main_thread(move || {
                            if let Some(win) = app_handle.get_webview_window(LABEL) {
                                apply_bounds_and_show(
                                    &app_handle,
                                    &win,
                                    bounds,
                                    was_visible && !window_missing,
                                );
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
                    } else if last_snap_push.elapsed() >= Duration::from_secs(10) {
                        push_snapshot_inner(&app, false);
                        last_snap_push = Instant::now();
                    }

                    // Fast 65ms tracking during active drag/resize, relaxing to 280ms once stationary.
                    let poll_ms = if last_motion_at.elapsed() < Duration::from_millis(1500) {
                        65
                    } else {
                        280
                    };
                    std::thread::sleep(Duration::from_millis(poll_ms));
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

                    let teardown_after = if fullscreen || display_asleep {
                        Duration::from_secs(3)
                    } else {
                        Duration::from_secs(10)
                    };
                    let should_teardown = app.get_webview_window(LABEL).is_some()
                        && (!cfg.bg_enabled
                            || !cfg.agy_bg_overlay
                            || hidden_since
                                .map(|t| t.elapsed() >= teardown_after)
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

                    std::thread::sleep(Duration::from_millis(if display_asleep {
                        2500
                    } else if fullscreen || !enabled {
                        1000
                    } else {
                        450
                    }));
                }
            }
        }
    });
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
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

    pub fn configure_platform_window(win: &WebviewWindow) {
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
        _app: &tauri::AppHandle,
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
use macos::{
    apply_bounds_and_show, configure_platform_window, find_uncovered_antigravity_bounds,
    hide_non_activating,
};

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;
    use std::path::Path;

    use tauri::{AppHandle, Manager, WebviewWindow};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
    use windows_sys::Win32::Graphics::Dwm::{
        DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, HWND_TOPMOST,
        SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
        WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT,
    };

    use super::rects_intersect;

    struct EnumState {
        self_pid: u32,
        front_rects: Vec<(f64, f64, f64, f64)>,
        found: Option<(f64, f64, f64, f64)>,
    }

    fn exe_name_for_pid(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(proc);
            if !ok || len == 0 {
                return None;
            }
            let full = String::from_utf16_lossy(&buf[..len as usize]);
            Path::new(&full)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        }
    }

    fn window_frame_rect(hwnd: HWND) -> Option<(f64, f64, f64, f64)> {
        unsafe {
            let mut rect: RECT = std::mem::zeroed();
            let hr = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                (&mut rect as *mut RECT).cast::<c_void>(),
                std::mem::size_of::<RECT>() as u32,
            );
            if hr != 0 && GetWindowRect(hwnd, &mut rect) == 0 {
                return None;
            }
            let w = (rect.right - rect.left) as f64;
            let h = (rect.bottom - rect.top) as f64;
            if w < 120.0 || h < 80.0 {
                return None;
            }
            Some((rect.left as f64, rect.top as f64, w, h))
        }
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let state = &mut *(lparam as *mut EnumState);
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        if hr == 0 && cloaked != 0 {
            return 1;
        }

        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let is_click_through_or_tool = (ex & (WS_EX_TRANSPARENT as isize)) != 0
            || (ex & (WS_EX_TOOLWINDOW as isize)) != 0;
        if is_click_through_or_tool {
            return 1;
        }

        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == state.self_pid {
            return 1;
        }

        let Some(rect) = window_frame_rect(hwnd) else {
            return 1;
        };

        let exe = exe_name_for_pid(pid).unwrap_or_default();
        if exe.eq_ignore_ascii_case("Antigravity.exe") {
            if rect.2 < 320.0 || rect.3 < 240.0 {
                return 1;
            }
            let occluded = state
                .front_rects
                .iter()
                .any(|front| rects_intersect(*front, rect, 4.0));
            if !occluded {
                state.found = Some(rect);
            }
            return 0;
        }

        state.front_rects.push(rect);
        1
    }

    pub fn find_uncovered_antigravity_bounds() -> Option<(f64, f64, f64, f64)> {
        let mut state = EnumState {
            self_pid: std::process::id(),
            front_rects: Vec::new(),
            found: None,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_proc), (&mut state as *mut EnumState) as LPARAM);
        }
        state.found
    }

    pub fn configure_platform_window(win: &WebviewWindow) {
        let Ok(hwnd_wrap) = win.hwnd() else {
            return;
        };
        let hwnd = hwnd_wrap.0 as HWND;
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let next = (ex
                | (WS_EX_LAYERED as isize)
                | (WS_EX_TRANSPARENT as isize)
                | (WS_EX_TOOLWINDOW as isize)
                | (WS_EX_NOACTIVATE as isize))
                & !(WS_EX_APPWINDOW as isize);
            if next != ex {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
            }
        }
    }

    fn topmost_hwnd(app: &AppHandle, label: &str) -> Option<HWND> {
        let win = app.get_webview_window(label)?;
        if !win.is_visible().unwrap_or(false) {
            return None;
        }
        let hwnd = win.hwnd().ok()?.0 as HWND;
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
        if (ex & (WS_EX_TOPMOST as isize)) != 0 {
            Some(hwnd)
        } else {
            None
        }
    }

    pub fn apply_bounds_and_show(
        app: &AppHandle,
        win: &WebviewWindow,
        bounds: (f64, f64, f64, f64),
        was_visible: bool,
    ) {
        configure_platform_window(win);
        let Ok(hwnd_wrap) = win.hwnd() else {
            return;
        };
        let hwnd = hwnd_wrap.0 as HWND;
        // Keep `agy-backdrop` below our own topmost Pet / Quick Chat windows
        // while staying above Antigravity's normal-band working window.
        let insert_after = topmost_hwnd(app, crate::pet::LABEL)
            .or_else(|| topmost_hwnd(app, crate::chat::LABEL))
            .unwrap_or(HWND_TOPMOST);
        let flags = SWP_NOACTIVATE | if was_visible { 0 } else { SWP_SHOWWINDOW };
        unsafe {
            // Ensure the backdrop itself enters the topmost band first when newly shown.
            if !was_visible && insert_after != HWND_TOPMOST {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    bounds.0.round() as i32,
                    bounds.1.round() as i32,
                    bounds.2.round() as i32,
                    bounds.3.round() as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            let _ = SetWindowPos(
                hwnd,
                insert_after,
                bounds.0.round() as i32,
                bounds.1.round() as i32,
                bounds.2.round() as i32,
                bounds.3.round() as i32,
                flags,
            );
        }
    }

    pub fn hide_non_activating(win: &WebviewWindow) {
        let Ok(hwnd_wrap) = win.hwnd() else {
            return;
        };
        let hwnd = hwnd_wrap.0 as HWND;
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
    }
}

#[cfg(target_os = "windows")]
use windows::{
    apply_bounds_and_show, configure_platform_window, find_uncovered_antigravity_bounds,
    hide_non_activating,
};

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

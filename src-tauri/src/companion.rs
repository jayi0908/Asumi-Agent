//! Companionship heartbeat & Pomodoro focus timer.
//!
//! Runs lightweight, zero-token local companionship behaviors:
//! * **Focus / Pomodoro mode**: counts down a focus session (default 25 min),
//!   optionally loops an ambient audio track, switches Asumi to a focused mood,
//!   and celebrates with a desktop notification + caption when time is up.
//! * **Gentle reminders**: optional late-night rest & hourly hydration/stretch
//!   reminders so Asumi feels present even when no LLM turn is running.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tauri::AppHandle;

use crate::{audio, pet, settings, tray};

#[derive(Debug, Clone)]
struct FocusSession {
    id: u64,
    label: String,
    duration_secs: u64,
    started_at: Instant,
    audio_started: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusStatus {
    pub active: bool,
    pub label: String,
    pub total_secs: u64,
    pub remaining_secs: u64,
}

static FOCUS: Mutex<Option<FocusSession>> = Mutex::new(None);
static FOCUS_SEQ: AtomicU64 = AtomicU64::new(0);
static FULLSCREEN_ACTIVE: AtomicBool = AtomicBool::new(false);
static ON_BATTERY: AtomicBool = AtomicBool::new(false);
static DISPLAY_ASLEEP: AtomicBool = AtomicBool::new(false);

/// Whether the machine is currently running on battery power (cached, zero subprocesses).
pub fn is_on_battery() -> bool {
    ON_BATTERY.load(Ordering::Relaxed)
}

/// Whether the primary display is currently asleep/off (cached, zero subprocesses).
pub fn is_display_asleep() -> bool {
    DISPLAY_ASLEEP.load(Ordering::Relaxed)
}

/// Refresh cached battery & display-sleep flags using fast native OS APIs.
pub fn refresh_power_state() {
    ON_BATTERY.store(query_on_battery(), Ordering::Relaxed);
    DISPLAY_ASLEEP.store(query_display_asleep(), Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
fn query_display_asleep() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
    }
    unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
}

#[cfg(not(target_os = "macos"))]
fn query_display_asleep() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn query_on_battery() -> bool {
    use core_foundation::base::{CFRelease, CFTypeRef, TCFType};
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
        fn IOPSGetProvidingPowerSourceType(blob: CFTypeRef) -> CFStringRef;
    }

    unsafe {
        let blob = IOPSCopyPowerSourcesInfo();
        if blob.is_null() {
            return false;
        }
        let ps_ref = IOPSGetProvidingPowerSourceType(blob);
        let on_batt = if ps_ref.is_null() {
            false
        } else {
            let s = CFString::wrap_under_get_rule(ps_ref);
            s.to_string() == "Battery Power"
        };
        CFRelease(blob);
        on_batt
    }
}

#[cfg(target_os = "windows")]
fn query_on_battery() -> bool {
    #[repr(C)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_lifetime: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemPowerStatus(lp_system_power_status: *mut SystemPowerStatus) -> i32;
    }
    let mut st = SystemPowerStatus {
        ac_line_status: 255,
        battery_flag: 0,
        battery_life_percent: 255,
        system_status_flag: 0,
        battery_life_time: u32::MAX,
        battery_full_lifetime: u32::MAX,
    };
    unsafe { GetSystemPowerStatus(&mut st) != 0 && st.ac_line_status == 0 }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn query_on_battery() -> bool {
    false
}

/// Whether a fullscreen app or game is currently in the foreground.
pub fn is_fullscreen_active() -> bool {
    FULLSCREEN_ACTIVE.load(Ordering::Relaxed)
}

/// Whether Asumi is currently in Quiet Mode (manual toggle or frontmost fullscreen app).
pub fn is_quiet() -> bool {
    let s = settings::get();
    s.quiet_mode || (s.auto_quiet_fullscreen && is_fullscreen_active())
}

/// Toggle manual quiet mode and persist it.
pub fn set_quiet_mode(app: &AppHandle, enabled: bool) {
    let mut next = settings::get();
    next.quiet_mode = enabled;
    settings::put(app, next);
    if enabled {
        crate::tts::stop(app);
    }
    tray::refresh(app);
}

#[cfg(target_os = "macos")]
fn probe_frontmost_fullscreen() -> bool {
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

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGRectMakeWithDictionaryRepresentation(
            dict: CFDictionaryRef,
            rect: *mut CGRect,
        ) -> bool;
    }

    let screen = CGDisplay::main().bounds();
    let sw = screen.size.width;
    let sh = screen.size.height;
    if sw <= 0.0 || sh <= 0.0 {
        return false;
    }

    let Some(array) = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID,
    ) else {
        return false;
    };

    let key_layer = unsafe { CFString::wrap_under_get_rule(kCGWindowLayer) };
    let key_alpha = unsafe { CFString::wrap_under_get_rule(kCGWindowAlpha) };
    let key_owner = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerName) };
    let key_bounds = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };

    for idx in 0..array.len() {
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

        let owner = dict
            .find(&key_owner)
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default();
        if matches!(
            owner.as_str(),
            "Window Server" | "Dock" | "Asumi Agent" | "asumi-agent"
        ) {
            continue;
        }

        let Some(bounds_val) = dict.find(&key_bounds) else {
            continue;
        };
        let mut rect = CGRect::default();
        let ok = unsafe {
            CGRectMakeWithDictionaryRepresentation(
                bounds_val.as_CFTypeRef() as CFDictionaryRef,
                &mut rect,
            )
        };
        if !ok || rect.size.width < 320.0 || rect.size.height < 240.0 {
            continue;
        }

        // First (frontmost) normal window: fullscreen if it covers the primary screen
        // including the menu-bar area (`origin.y <= 1.0`).
        return rect.origin.x <= 1.0
            && rect.origin.y <= 1.0
            && rect.size.width >= sw - 2.0
            && rect.size.height >= sh - 2.0;
    }

    false
}

#[cfg(target_os = "windows")]
fn probe_frontmost_fullscreen() -> bool {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowRect,
    };

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return false;
        }
        let mut cls_buf = [0u16; 64];
        let cls_len = GetClassNameW(hwnd, cls_buf.as_mut_ptr(), cls_buf.len() as i32);
        if cls_len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
            if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
                return false;
            }
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return false;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }
        let m = info.rcMonitor;
        rect.left <= m.left
            && rect.top <= m.top
            && rect.right >= m.right
            && rect.bottom >= m.bottom
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn probe_frontmost_fullscreen() -> bool {
    false
}

/// Return current Pomodoro / focus state.
pub fn focus_status() -> FocusStatus {
    let Ok(guard) = FOCUS.lock() else {
        return FocusStatus {
            active: false,
            label: String::new(),
            total_secs: 0,
            remaining_secs: 0,
        };
    };
    match guard.as_ref() {
        Some(session) => {
            let elapsed = session.started_at.elapsed().as_secs();
            let remaining = session.duration_secs.saturating_sub(elapsed);
            FocusStatus {
                active: remaining > 0,
                label: session.label.clone(),
                total_secs: session.duration_secs,
                remaining_secs: remaining,
            }
        }
        None => FocusStatus {
            active: false,
            label: String::new(),
            total_secs: 0,
            remaining_secs: 0,
        },
    }
}

/// Start a focus session for `minutes` (clamped 1..=180), optionally looping an audio track.
pub fn start_focus(
    app: &AppHandle,
    minutes: u64,
    label: Option<&str>,
    bgm: Option<&str>,
) -> FocusStatus {
    let mins = minutes.clamp(1, 180);
    let duration_secs = mins * 60;
    let label = label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("专注时间")
        .to_string();
    let id = FOCUS_SEQ.fetch_add(1, Ordering::SeqCst) + 1;

    let mut audio_started = false;
    if let Some(track) = bgm.map(str::trim).filter(|s| !s.is_empty()) {
        if audio::play(track, None, true).is_ok() {
            audio_started = true;
        }
    }

    let session = FocusSession {
        id,
        label: label.clone(),
        duration_secs,
        started_at: Instant::now(),
        audio_started,
    };
    if let Ok(mut guard) = FOCUS.lock() {
        *guard = Some(session);
    }

    let zh = format!("好的，{label}开始！接下来的 {mins} 分钟，我会安静陪先輩一起专注的。");
    let ja = format!("はい、{label}ですね。これからの{mins}分間、静かに先輩のそばで見守っていますね。");
    let done_handle = app.clone();
    std::thread::spawn(move || {
        crate::tts::say(&done_handle, &[(ja, zh, "serious".to_string())]);
    });

    tray::refresh(app);

    let handle = app.clone();
    std::thread::spawn(move || {
        // Sleep in 1s ticks so cancellation exits promptly.
        let deadline = Instant::now() + Duration::from_secs(duration_secs);
        while Instant::now() < deadline {
            if FOCUS_SEQ.load(Ordering::SeqCst) != id {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if FOCUS_SEQ.load(Ordering::SeqCst) != id {
            return;
        }

        let stop_audio = {
            let Ok(mut guard) = FOCUS.lock() else {
                return;
            };
            match guard.as_ref() {
                Some(s) if s.id == id => {
                    let flag = s.audio_started;
                    *guard = None;
                    flag
                }
                _ => return,
            }
        };

        if stop_audio {
            audio::stop();
        }

        let zh = format!("先輩辛苦啦！{mins} 分钟的{label}完成了，起来活动一下肩膀休息会吧。");
        let ja = format!("先輩、お疲れ様でした！　{mins}分間の{label}が終わりましたね、少し休憩しましょう。");
        let _ = crate::notify::send(
            &handle,
            "专注完成",
            &format!("先輩辛苦啦！{mins} 分钟的「{label}」已经结束，喝口水活动一下肩膀吧。"),
        );
        tray::refresh(&handle);

        crate::tts::say(&handle, &[(ja, zh, "glad".to_string())]);
    });

    focus_status()
}

/// Stop any active focus session.
pub fn stop_focus(app: &AppHandle) -> bool {
    FOCUS_SEQ.fetch_add(1, Ordering::SeqCst);
    let stopped = {
        let Ok(mut guard) = FOCUS.lock() else {
            return false;
        };
        guard.take()
    };
    if let Some(session) = stopped {
        if session.audio_started {
            audio::stop();
        }
        let zh = "好～先休息一下吧，先輩。";
        let ja = "はい、少し休憩しましょうね、先輩。";
        let handle = app.clone();
        std::thread::spawn(move || {
            crate::tts::say(&handle, &[(ja.to_string(), zh.to_string(), "relieved".to_string())]);
        });
        tray::refresh(app);
        true
    } else {
        false
    }
}

static AUTO_LOOK_BUSY: AtomicBool = AtomicBool::new(false);
static JITTER_RNG_SEQ: AtomicU64 = AtomicU64::new(1);

struct AutoLookBusyGuard;
impl Drop for AutoLookBusyGuard {
    fn drop(&mut self) {
        AUTO_LOOK_BUSY.store(false, Ordering::SeqCst);
    }
}

/// Deterministic pure helper for testing uniform random jitter `[max(60, base - delta), base + delta]`.
pub fn compute_jittered_delay_secs_with_ratio(
    interval_mins: u64,
    jitter_enabled: bool,
    jitter_mins: u64,
    ratio_mille: u64,
) -> u64 {
    let base = interval_mins.max(1).saturating_mul(60);
    if !jitter_enabled || jitter_mins == 0 {
        return base;
    }
    let delta = jitter_mins.saturating_mul(60);
    let min_s = base.saturating_sub(delta).max(60);
    let max_s = base.saturating_add(delta).max(min_s);
    let span = max_s - min_s;
    min_s + (span.saturating_mul(ratio_mille.min(1000)) / 1000)
}

/// Sample the next scheduled `asumi_look` delay in seconds (`interval ± jitter`).
pub fn compute_next_auto_look_delay_secs(
    interval_mins: u64,
    jitter_enabled: bool,
    jitter_mins: u64,
) -> u64 {
    if !jitter_enabled || jitter_mins == 0 {
        return interval_mins.max(1).saturating_mul(60);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    let seq = JITTER_RNG_SEQ.fetch_add(1, Ordering::Relaxed);
    // SplitMix64 mixing for well-distributed uniform sample in 0..=1000.
    let mut z = nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let ratio_mille = z % 1001;
    compute_jittered_delay_secs_with_ratio(interval_mins, jitter_enabled, jitter_mins, ratio_mille)
}

fn format_stretch_lines(mins: u64) -> (String, String) {
    let (zh_dur, ja_dur) = match mins {
        60 => ("一个小时".to_string(), "一時間".to_string()),
        90 => ("一个半小时".to_string(), "一時間半".to_string()),
        120 => ("两个小时".to_string(), "二時間".to_string()),
        m if m % 60 == 0 => {
            let h = m / 60;
            (format!("{h} 个小时"), format!("{h}時間"))
        }
        m => (format!("{m} 分钟"), format!("{m}分")),
    };
    let zh = format!("先輩已经忙了{zh_dur}呢……肩膀僵硬了吧？起来活动一下、喝口水吧。");
    let ja = format!("先輩、もう{ja_dur}経ちましたよ……肩が凝っていませんか？　少し体を伸ばしてお水を飲んでくださいね。");
    (zh, ja)
}

/// Start the gentle local companionship heartbeat (startup greeting, late-night rest
/// reminder, independent stretch timer, and independent scheduled `asumi_look` with ±jitter).
pub fn spawn_heartbeat(app: AppHandle) {
    // Record the first day we met if unset.
    let today = unix_day();
    let current = settings::get();
    if current.first_met_day == 0 && today > 0 {
        let mut next = current;
        next.first_met_day = today;
        settings::put(&app, next);
    }

    std::thread::spawn(move || {
        refresh_power_state();
        // Brief startup greeting after the pet window settles.
        std::thread::sleep(Duration::from_secs(4));
        if settings::get().companion_reminders && !is_quiet() && !crate::tts::is_speaking() {
            if let Some((emotion, zh, ja)) = startup_greeting() {
                let handle = app.clone();
                std::thread::spawn(move || {
                    crate::tts::say(
                        &handle,
                        &[(ja.to_string(), zh.to_string(), emotion.to_string())],
                    );
                });
            }
        }

        let init_s = settings::get();
        let mut last_stretch = Instant::now();
        let mut prev_stretch_cfg = (init_s.stretch_reminder_enabled, init_s.stretch_interval_mins);
        let mut prev_look_cfg = (
            init_s.auto_look_enabled,
            init_s.auto_look_interval_mins,
            init_s.auto_look_jitter_enabled,
            init_s.auto_look_jitter_mins,
        );
        let mut next_auto_look_at: Option<Instant> = if init_s.auto_look_enabled {
            let d = compute_next_auto_look_delay_secs(
                init_s.auto_look_interval_mins,
                init_s.auto_look_jitter_enabled,
                init_s.auto_look_jitter_mins,
            );
            Some(Instant::now() + Duration::from_secs(d))
        } else {
            None
        };
        let mut last_late_night_day: u64 = 0;
        let mut ticks: u64 = 0;

        #[cfg(target_os = "windows")]
        let (tick_secs, reminder_mod) = (3u64, 20u64);
        #[cfg(not(target_os = "windows"))]
        let (tick_secs, reminder_mod) = (10u64, 6u64);

        loop {
            let sleep_secs = if is_display_asleep() { 25 } else { tick_secs };
            std::thread::sleep(Duration::from_secs(sleep_secs));
            ticks += 1;

            refresh_power_state();
            if is_display_asleep() {
                pet::set_low_power(&app, true);
                continue;
            }

            let cur_s = settings::get();

            // Sample frontmost fullscreen state (in-process CoreGraphics / Win32,
            // zero subprocesses, zero System Events wakeups).
            #[cfg(target_os = "windows")]
            let next_fs = probe_frontmost_fullscreen();
            #[cfg(not(target_os = "windows"))]
            let next_fs = if cur_s.auto_quiet_fullscreen {
                probe_frontmost_fullscreen()
            } else {
                false
            };

            if FULLSCREEN_ACTIVE.swap(next_fs, Ordering::Relaxed) != next_fs {
                pet::set_low_power(&app, next_fs);
            } else if !next_fs {
                pet::set_low_power(&app, false);
            }

            // Re-sync stretch timer when toggled on or interval changed.
            let cur_stretch_cfg = (cur_s.stretch_reminder_enabled, cur_s.stretch_interval_mins);
            if cur_stretch_cfg != prev_stretch_cfg {
                if !prev_stretch_cfg.0 && cur_stretch_cfg.0 {
                    last_stretch = Instant::now();
                }
                prev_stretch_cfg = cur_stretch_cfg;
            }

            // Re-sync scheduled `asumi_look` deadline when toggled or interval/jitter edited.
            let cur_look_cfg = (
                cur_s.auto_look_enabled,
                cur_s.auto_look_interval_mins,
                cur_s.auto_look_jitter_enabled,
                cur_s.auto_look_jitter_mins,
            );
            if !cur_s.auto_look_enabled {
                next_auto_look_at = None;
                prev_look_cfg = cur_look_cfg;
            } else if next_auto_look_at.is_none() || cur_look_cfg != prev_look_cfg {
                let d = compute_next_auto_look_delay_secs(
                    cur_s.auto_look_interval_mins,
                    cur_s.auto_look_jitter_enabled,
                    cur_s.auto_look_jitter_mins,
                );
                next_auto_look_at = Some(Instant::now() + Duration::from_secs(d));
                prev_look_cfg = cur_look_cfg;
            }

            // 1. Independent scheduled fullscreen `asumi_look` check (second-level accuracy).
            if let Some(deadline) = next_auto_look_at {
                if Instant::now() >= deadline {
                    if is_quiet()
                        || focus_status().active
                        || crate::tts::is_speaking()
                        || AUTO_LOOK_BUSY.load(Ordering::SeqCst)
                        || !crate::chat::has_available_model(crate::chat::ModelRole::Vision)
                    {
                        // Quiet / busy / model not configured yet: re-check after 60s.
                        next_auto_look_at = Some(Instant::now() + Duration::from_secs(60));
                    } else {
                        AUTO_LOOK_BUSY.store(true, Ordering::SeqCst);
                        let next_delay = compute_next_auto_look_delay_secs(
                            cur_s.auto_look_interval_mins,
                            cur_s.auto_look_jitter_enabled,
                            cur_s.auto_look_jitter_mins,
                        );
                        next_auto_look_at = Some(Instant::now() + Duration::from_secs(next_delay));
                        let handle = app.clone();
                        std::thread::spawn(move || {
                            let _guard = AutoLookBusyGuard;
                            crate::chat::run_scheduled_screen_look(&handle);
                        });
                    }
                }
            }

            // 2. Independent stretch reminder check.
            if !cur_s.stretch_reminder_enabled || is_quiet() {
                last_stretch = Instant::now();
            } else if !focus_status().active
                && last_stretch.elapsed() >= Duration::from_secs(cur_s.stretch_interval_mins.max(5) * 60)
            {
                last_stretch = Instant::now();
                let (zh, ja) = format_stretch_lines(cur_s.stretch_interval_mins);
                let handle = app.clone();
                std::thread::spawn(move || {
                    crate::tts::say(&handle, &[(ja, zh, "relieved".to_string())]);
                });
            }

            // 3. Gentle late-night rest reminder once per night (00:00..03:59), checked once per minute.
            if ticks % reminder_mod != 0 {
                continue;
            }
            if !cur_s.companion_reminders || is_quiet() || focus_status().active {
                continue;
            }

            let hour = local_hour();
            let day = unix_day();
            if hour < 4 && last_late_night_day != day {
                last_late_night_day = day;
                let zh = "那个，先輩……已经很晚了，请不要硬撑，早点休息吧。晚安！";
                let ja = "あの、先輩……もう遅いですよ。無理はしないで、早く休んでくださいね。おやすみなしゃい！";
                let handle = app.clone();
                std::thread::spawn(move || {
                    crate::tts::say(&handle, &[(ja.to_string(), zh.to_string(), "helpless".to_string())]);
                });
            }
        }
    });
}

/// How many days since Asumi first met the user (minimum 1).
pub fn companionship_days() -> u64 {
    let first = settings::get().first_met_day;
    let today = unix_day();
    if first == 0 || today < first {
        1
    } else {
        today - first + 1
    }
}

/// Special note when today is or is right before Asumi's birthday (Dec 1).
pub fn birthday_note() -> Option<String> {
    let (month, day) = local_month_day();
    if month == 12 && day == 1 {
        Some("今天是 12 月 1 日，錦 あすみ 的生日！".to_string())
    } else if month == 11 && day >= 24 {
        let left = 31 - day;
        Some(format!("距离 12 月 1 日錦 あすみ 的生日还有 {left} 天。"))
    } else {
        None
    }
}

fn startup_greeting() -> Option<(&'static str, &'static str, &'static str)> {
    let (month, day) = local_month_day();
    if month == 12 && day == 1 {
        return Some((
            "glad",
            "那个，先輩……今天是 12 月 1 日，我的生日呢。能和先輩一起度过真的很开心。",
            "あの、先輩……今日は12月1日、私の誕生日なんです。先輩と過ごせて本当に嬉しいです……えへ。",
        ));
    }
    let hour = local_hour();
    let triple = match hour {
        5..=10 => (
            "glad",
            "啊、早上好先輩……今天也请多关照了呢。",
            "あっ、おはようございます先輩……今日もよろしくお願いしますね。",
        ),
        11..=13 => (
            "default",
            "先輩，中午好……午饭吃了吗？便利店的肉包这个时间也热乎乎的呢。",
            "先輩、こんにちは……お昼は食べましたか？　コンビニの肉まん、この時間もほかほかですね。",
        ),
        14..=17 => (
            "relieved",
            "那个，下午好先輩……有什么需要书記帮忙整理的，随时叫我就好哦。",
            "あの、こんにちは先輩……書記としてお手伝いできることがあれば、いつでも呼んでくださいね。",
        ),
        18..=22 => (
            "relieved",
            "先輩，今天也辛苦了……有先輩在旁边，感觉很安心呢。",
            "先輩、今日もお疲れ様でした……先輩がいてくれて、すごく安心できます。",
        ),
        _ => (
            "helpless",
            "先輩，这么晚还在忙呀……请千万不要太勉强自己哦。",
            "先輩、こんな遅くまで大変ですね……どうかあまり無理はしないでくださいね。",
        ),
    };
    Some(triple)
}

fn unix_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or(0)
}

/// Cross-platform local hour (0..23) via `chrono::Local` with zero subprocesses.
fn local_hour() -> u32 {
    use chrono::Timelike;
    chrono::Local::now().hour()
}

fn local_month_day() -> (u32, u32) {
    use chrono::Datelike;
    let now = chrono::Local::now();
    (now.month(), now.day())
}

#[tauri::command]
pub fn focus_state() -> Value {
    json!(focus_status())
}

#[tauri::command]
pub fn focus_begin(app: AppHandle, minutes: u64, label: Option<String>, bgm: Option<String>) -> Value {
    json!(start_focus(&app, minutes, label.as_deref(), bgm.as_deref()))
}

#[tauri::command]
pub fn focus_cancel(app: AppHandle) -> Value {
    json!({ "stopped": stop_focus(&app), "status": focus_status() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_auto_look_jitter_bounds_correctly() {
        // 2h ± 10min => [110 min, 130 min] = [6600s, 7800s]
        assert_eq!(compute_jittered_delay_secs_with_ratio(120, true, 10, 0), 110 * 60);
        assert_eq!(compute_jittered_delay_secs_with_ratio(120, true, 10, 500), 120 * 60);
        assert_eq!(compute_jittered_delay_secs_with_ratio(120, true, 10, 1000), 130 * 60);

        // Disabled jitter returns exact base interval.
        assert_eq!(compute_jittered_delay_secs_with_ratio(120, false, 10, 0), 120 * 60);
        assert_eq!(compute_jittered_delay_secs_with_ratio(120, false, 10, 1000), 120 * 60);

        // Large jitter clamps lower bound safely to >= 60s.
        assert_eq!(compute_jittered_delay_secs_with_ratio(5, true, 30, 0), 60);

        // Random samples always stay within [110min, 130min].
        for _ in 0..32 {
            let d = compute_next_auto_look_delay_secs(120, true, 10);
            assert!((110 * 60..=130 * 60).contains(&d), "unexpected delay {d}");
        }
    }
}

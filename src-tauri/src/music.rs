//! Local & streaming music awareness:
//!
//! * Streaming playback state (Apple Music / Spotify): title, artist, album,
//!   genre, elapsed position, and synced / plain lyrics via LRCLIB + local cache.
//! * Local audio analysis (`analyze_music.py`): pure-local MIR features (BPM,
//!   key/mode, harmonic vs percussive ratio, timbre & frequency bands, 6-segment
//!   energy timeline), optional audio-fingerprint identification (`shazamio`),
//!   and persistent listening-memory cache (`music-memory.json`).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::{audio, settings};

const FIELD_SEP: &str = "<<<ASUMI_F>>>";
const SILENT_FOOTER: &str = "【静默提示：分析音乐、查看歌词或陪先輩静静听歌时，请保持安静、不要调用 asumi_say，仅用文字和先輩交流（除非先輩明确要求念出来）。】";

#[derive(Clone, Debug)]
struct LiveTrackSnapshot {
    player: String,
    title: String,
    artist: String,
    album: String,
    duration: f64,
    position: f64,
    active_lyric: String,
}

static LIVE_SNAPSHOT: Mutex<Option<LiveTrackSnapshot>> = Mutex::new(None);

fn script_path() -> PathBuf {
    crate::paths::resolve_resource("scripts/analyze_music.py")
}

fn cache_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| crate::paths::dev_repo_root().join(".asumi-cache"));
    dir.join("music-memory.json")
}

fn resolve_python() -> String {
    crate::paths::resolve_python_bin(&settings::get().tts_python)
}

fn run_python_script(
    args: &[String],
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<Value, String> {
    let script = script_path();
    if !script.is_file() {
        return Err(format!("找不到音乐分析脚本：{}", script.display()));
    }
    let python = resolve_python();
    let mut cmd = Command::new(&python);
    crate::paths::apply_gui_safe_env(&mut cmd);
    cmd.arg(&script)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 Python（{python}）：{e}"))?;

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("音乐分析超时，请稍后再试".to_string());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(format!("等待分析进程失败：{e}")),
        }
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut stdout);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut stderr);
    }

    if !status.success() {
        let err = stderr.trim();
        return Err(if err.is_empty() {
            format!("分析脚本退出失败（{status}）")
        } else {
            format!("分析脚本失败：{err}")
        });
    }

    serde_json::from_str::<Value>(stdout.trim())
        .map_err(|e| format!("解析音乐分析输出失败：{e}（raw={}）", stdout.trim()))
}

fn fmt_mmss(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs.round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(target_os = "macos")]
fn is_process_running(proc_name: &str) -> bool {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2_foundation::NSString;

    let target_bundle = match proc_name {
        "Music" => Some("com.apple.Music"),
        "Spotify" => Some("com.spotify.client"),
        _ => None,
    };

    objc2::rc::autoreleasepool(|_| unsafe {
        let Some(ws_cls) = AnyClass::get(c"NSWorkspace") else {
            return false;
        };
        let ws: *mut AnyObject = msg_send![ws_cls, sharedWorkspace];
        if ws.is_null() {
            return false;
        }
        let apps: *mut AnyObject = msg_send![ws, runningApplications];
        if apps.is_null() {
            return false;
        }
        let count: usize = msg_send![apps, count];
        for i in 0..count {
            let app: *mut AnyObject = msg_send![apps, objectAtIndex: i];
            if app.is_null() {
                continue;
            }
            if let Some(tb) = target_bundle {
                let bid: *mut AnyObject = msg_send![app, bundleIdentifier];
                if !bid.is_null() {
                    let s: &NSString = &*(bid.cast::<NSString>());
                    if s.to_string() == tb {
                        return true;
                    }
                }
            }
            let name: *mut AnyObject = msg_send![app, localizedName];
            if !name.is_null() {
                let s: &NSString = &*(name.cast::<NSString>());
                if s.to_string() == proc_name {
                    return true;
                }
            }
        }
        false
    })
}

#[cfg(target_os = "macos")]
static MUSIC_OBSERVER_INSTALLED: AtomicBool = AtomicBool::new(false);
static MUSIC_EVENT_DIRTY: AtomicBool = AtomicBool::new(true);

#[cfg(target_os = "macos")]
fn install_macos_music_observer(app: &AppHandle, tx: mpsc::SyncSender<()>) {
    if MUSIC_OBSERVER_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = app.run_on_main_thread(move || {
        use objc2::msg_send;
        use objc2::runtime::{AnyClass, AnyObject};
        use objc2_foundation::NSString;

        let Some(center_cls) = AnyClass::get(c"NSDistributedNotificationCenter") else {
            return;
        };
        unsafe {
            let center: *mut AnyObject = msg_send![center_cls, defaultCenter];
            if center.is_null() {
                return;
            }
            let nil: *const AnyObject = std::ptr::null();
            for notif_name in [
                "com.apple.Music.playerInfo",
                "com.spotify.client.PlaybackStateChanged",
            ] {
                let tx_clone = tx.clone();
                let block = block2::RcBlock::new(move |_notif: *mut AnyObject| {
                    MUSIC_EVENT_DIRTY.store(true, Ordering::SeqCst);
                    let _ = tx_clone.try_send(());
                });
                let ns_name = NSString::from_str(notif_name);
                let token: *mut AnyObject = msg_send![
                    center,
                    addObserverForName: &*ns_name,
                    object: nil,
                    queue: nil,
                    usingBlock: &*block
                ];
                if !token.is_null() {
                    let _: *mut AnyObject = msg_send![token, retain];
                }
                std::mem::forget(block);
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn query_apple_music_ext(include_paused: bool) -> Option<(String, Vec<String>)> {
    if !is_process_running("Music") {
        return None;
    }
    let cond = if include_paused {
        "player state is playing or player state is paused"
    } else {
        "player state is playing"
    };
    let script = format!(
        r#"tell application "Music"
            if {cond} then
                set sep to "{FIELD_SEP}"
                set pState to (player state as text)
                set tName to ""
                set tArtist to ""
                set tAlbum to ""
                set tGenre to ""
                set tDur to "0"
                set tPos to "0"
                set tLyrics to ""
                set tPath to ""
                try
                    set tName to (name of current track) as text
                end try
                try
                    set tArtist to (artist of current track) as text
                end try
                try
                    set tAlbum to (album of current track) as text
                end try
                try
                    set tGenre to (genre of current track) as text
                end try
                try
                    set tDur to (duration of current track) as text
                end try
                try
                    set tPos to (player position) as text
                end try
                try
                    set tLyrics to (lyrics of current track) as text
                end try
                try
                    set tPath to POSIX path of (get location of current track)
                end try
                return pState & sep & tName & sep & tArtist & sep & tAlbum & sep & tGenre & sep & tDur & sep & tPos & sep & tLyrics & sep & tPath
            end if
        end tell"#
    );
    let raw = crate::mcp::run_osascript(&script, Duration::from_secs(2)).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let mut parts: Vec<String> = raw.split(FIELD_SEP).map(|s| s.trim().to_string()).collect();
    if parts.len() < 2 {
        return None;
    }
    let state = parts.remove(0);
    Some((state, parts))
}

#[cfg(target_os = "macos")]
fn query_apple_music() -> Option<Vec<String>> {
    query_apple_music_ext(false).map(|(_, fields)| fields)
}

#[cfg(target_os = "macos")]
fn query_spotify_ext(include_paused: bool) -> Option<(String, Vec<String>)> {
    if !is_process_running("Spotify") {
        return None;
    }
    let cond = if include_paused {
        "player state is playing or player state is paused"
    } else {
        "player state is playing"
    };
    let script = format!(
        r#"tell application "Spotify"
            if {cond} then
                set sep to "{FIELD_SEP}"
                set pState to (player state as text)
                set tName to ""
                set tArtist to ""
                set tAlbum to ""
                set tDur to "0"
                set tPos to "0"
                try
                    set tName to (name of current track) as text
                end try
                try
                    set tArtist to (artist of current track) as text
                end try
                try
                    set tAlbum to (album of current track) as text
                end try
                try
                    set tDur to (((duration of current track) as number) / 1000.0) as text
                end try
                try
                    set tPos to (player position) as text
                end try
                return pState & sep & tName & sep & tArtist & sep & tAlbum & sep & "" & sep & tDur & sep & tPos & sep & "" & sep & ""
            end if
        end tell"#
    );
    let raw = crate::mcp::run_osascript(&script, Duration::from_secs(2)).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let mut parts: Vec<String> = raw.split(FIELD_SEP).map(|s| s.trim().to_string()).collect();
    if parts.len() < 2 {
        return None;
    }
    let state = parts.remove(0);
    Some((state, parts))
}

#[cfg(target_os = "macos")]
fn query_spotify() -> Option<Vec<String>> {
    query_spotify_ext(false).map(|(_, fields)| fields)
}

fn is_analyzable_audio_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "mp3" | "m4a" | "flac" | "wav" | "aac" | "ogg" | "opus" | "alac" | "aiff" | "caf"
    )
}

fn resolve_ffmpeg() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        for cand in [
            r"D:\ffmpeg\bin\ffmpeg.exe",
            r"C:\ffmpeg\bin\ffmpeg.exe",
            r"C:\ProgramData\chocolatey\bin\ffmpeg.exe",
        ] {
            let p = PathBuf::from(cand);
            if p.is_file() {
                return Some(p);
            }
        }
        Some(PathBuf::from("ffmpeg.exe"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        for cand in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"] {
            let p = PathBuf::from(cand);
            if p.is_file() {
                return Some(p);
            }
        }
        Some(PathBuf::from("ffmpeg"))
    }
}

/// Encode a compact mono 16kHz 48kbps MP3 highlight clip (~350–550 KB) for direct
/// Gemini multimodal audio listening in Quick Chat.
pub fn build_compact_audio_clip(path: &Path, pos_sec: f64, dur_sec: f64) -> Option<Vec<u8>> {
    if !is_analyzable_audio_file(path) {
        return None;
    }
    let ffmpeg = resolve_ffmpeg()?;
    let mut cmd = Command::new(ffmpeg);
    crate::paths::apply_gui_safe_env(&mut cmd);
    cmd.args(["-v", "error", "-i"]).arg(path);
    if dur_sec <= 95.0 || dur_sec <= 0.0 {
        cmd.args(["-t", "90"]);
    } else {
        let mid_start = if pos_sec > 32.0 && pos_sec < dur_sec - 20.0 {
            (pos_sec - 10.0).max(31.0).min(dur_sec - 45.0)
        } else {
            (dur_sec * 0.40).max(31.0).min(dur_sec - 45.0)
        };
        let mid_end = (mid_start + 45.0).min(dur_sec);
        let af = format!(
            "aselect='between(t,4,29)+between(t,{mid_start:.1},{mid_end:.1})',asetpts=N/SR/TB"
        );
        cmd.args(["-af", &af]);
    }
    cmd.args([
        "-ac", "1", "-ar", "16000", "-b:a", "48k", "-f", "mp3", "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let out = cmd.output().ok()?;
    if out.status.success() && out.stdout.len() > 1024 {
        Some(out.stdout)
    } else {
        None
    }
}

/// Fast, zero-latency summary of currently playing (or paused) music for Quick Chat's system prompt.
pub fn brief_now_playing_hint() -> String {
    if let Some(singing) = crate::sing::current_playback_state() {
        return format!(
            "当前音乐状态：あすみ正在桌面为先輩 AI 翻唱《{}》（进度 {} / {}）",
            singing.title,
            fmt_mmss(singing.elapsed_secs),
            fmt_mmss(singing.duration_secs)
        );
    }
    if let Ok(guard) = LIVE_SNAPSHOT.lock() {
        if let Some(ref snap) = *guard {
            let mut s = format!(
                "当前音乐状态：先輩正在用 {} 听《{}》",
                snap.player, snap.title
            );
            if !snap.artist.is_empty() {
                s.push_str(&format!("— {}", snap.artist));
            }
            if !snap.album.is_empty() {
                s.push_str(&format!("（专辑：{}）", snap.album));
            }
            if snap.duration > 0.0 {
                s.push_str(&format!(
                    "，进度 {} / {}",
                    fmt_mmss(snap.position),
                    fmt_mmss(snap.duration)
                ));
            }
            if !snap.active_lyric.is_empty() {
                s.push_str(&format!("，当前唱到：「{}」", snap.active_lyric));
            }
            return s;
        }
    }
    #[cfg(target_os = "macos")]
    {
        for (label, res) in [
            ("Apple Music", query_apple_music_ext(true)),
            ("Spotify", query_spotify_ext(true)),
        ] {
            if let Some((state, fields)) = res {
                let title = fields.first().map(String::as_str).unwrap_or("");
                if !title.is_empty() {
                    let artist = fields.get(1).map(String::as_str).unwrap_or("");
                    let verb = if state == "paused" {
                        format!("当前在 {label} 暂停于")
                    } else {
                        format!("正在用 {label} 听")
                    };
                    return if artist.is_empty() {
                        format!("当前音乐状态：先輩{verb}《{title}》")
                    } else {
                        format!("当前音乐状态：先輩{verb}《{title}》— {artist}")
                    };
                }
            }
        }
    }
    if let Some((track, elapsed, _)) = audio::current_track() {
        return format!(
            "当前音乐状态：正在播放 Asumi 本地音频「{}」（已播放 {}）",
            track.name,
            fmt_mmss(elapsed as f64)
        );
    }
    String::new()
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn format_stream_track(
    app: &AppHandle,
    player_label: &str,
    state: &str,
    fields: &[String],
    include_silent_footer: bool,
) -> String {
    let title = fields.first().map(String::as_str).unwrap_or("");
    let artist = fields.get(1).map(String::as_str).unwrap_or("");
    let album = fields.get(2).map(String::as_str).unwrap_or("");
    let genre = fields.get(3).map(String::as_str).unwrap_or("");
    let dur: f64 = fields.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let pos: f64 = fields.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let embedded_lyrics = fields.get(6).map(String::as_str).unwrap_or("");
    let track_path = fields.get(7).map(String::as_str).unwrap_or("");

    let verb = if state == "paused" {
        format!("刚才在 {player_label} 播放（当前已暂停）")
    } else {
        format!("正在用 {player_label} 听")
    };
    let mut out = vec![if artist.is_empty() {
        format!("先輩{verb}：{title}")
    } else {
        format!("先輩{verb}：{title} — {artist}")
    }];
    let mut meta_parts = Vec::new();
    if !album.is_empty() {
        meta_parts.push(format!("专辑：{album}"));
    }
    if !genre.is_empty() {
        meta_parts.push(format!("流派：{genre}"));
    }
    if dur > 0.0 {
        meta_parts.push(format!("进度：{} / {}", fmt_mmss(pos), fmt_mmss(dur)));
    }
    if !meta_parts.is_empty() {
        out.push(meta_parts.join(" ｜ "));
    }

    let cache = cache_path(app);
    let mut args = vec![
        "--mode".to_string(),
        "lyrics".to_string(),
        "--title".to_string(),
        title.to_string(),
        "--artist".to_string(),
        artist.to_string(),
        "--album".to_string(),
        album.to_string(),
        "--duration".to_string(),
        format!("{dur:.2}"),
        "--position".to_string(),
        format!("{pos:.2}"),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];
    if !embedded_lyrics.is_empty() {
        args.push("--embedded-lyrics".to_string());
        args.push(embedded_lyrics.to_string());
    }
    if !track_path.is_empty() {
        args.push("--track-path".to_string());
        args.push(track_path.to_string());
    }

    if let Ok(res) = run_python_script(&args, &[], Duration::from_secs(8)) {
        if let Some(win) = res.get("synced_window").and_then(|v| v.as_str()) {
            if !win.trim().is_empty() {
                out.push(format!("\n【当前播放歌词进度】\n{win}"));
            }
        }
        if let Some(excerpt) = res.get("lyrics_excerpt").and_then(|v| v.as_str()) {
            if !excerpt.trim().is_empty() {
                let src = res.get("source").and_then(|v| v.as_str()).unwrap_or("lyrics");
                out.push(format!("\n【歌词节选（来源：{src}）】\n{excerpt}"));
            }
        }
        if let Some(notes) = res.get("notes").and_then(|v| v.as_array()) {
            let items: Vec<&str> = notes.iter().filter_map(|n| n.as_str()).collect();
            if !items.is_empty() {
                out.push(format!("\n【过去的听歌记忆】\n- {}", items.join("\n- ")));
            }
        }
    } else if let Some((_path, raw_lrc, src_label)) =
        find_local_lrc_native(title, artist, track_path)
    {
        let (lines, instrumental) = parse_lrcx_native(&raw_lrc);
        if !instrumental && !lines.is_empty() {
            let win = format_synced_window_native(&lines, pos);
            if !win.is_empty() {
                out.push(format!("\n【当前播放歌词进度】\n{win}"));
            }
            let excerpt = build_lyrics_excerpt_native(&lines, 26);
            if !excerpt.is_empty() {
                out.push(format!("\n【歌词节选（来源：{src_label}）】\n{excerpt}"));
            }
        }
    }

    if include_silent_footer {
        out.push(format!("\n{SILENT_FOOTER}"));
    }
    out.join("\n")
}

fn now_playing_core(app: &AppHandle, include_silent_footer: bool) -> (String, Option<(PathBuf, f64, f64)>) {
    #[cfg(target_os = "macos")]
    {
        if let Some((state, fields)) = query_apple_music_ext(true) {
            if !fields.first().map(|s| s.is_empty()).unwrap_or(true) {
                let dur: f64 = fields.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let pos: f64 = fields.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                let track_path = fields.get(7).map(String::as_str).unwrap_or("");
                let local = if !track_path.is_empty() {
                    let p = PathBuf::from(track_path);
                    if is_analyzable_audio_file(&p) {
                        Some((p, pos, dur))
                    } else {
                        None
                    }
                } else {
                    None
                };
                return (
                    format_stream_track(app, "Apple Music", &state, &fields, include_silent_footer),
                    local,
                );
            }
        }
        if let Some((state, fields)) = query_spotify_ext(true) {
            if !fields.first().map(|s| s.is_empty()).unwrap_or(true) {
                return (
                    format_stream_track(app, "Spotify", &state, &fields, include_silent_footer),
                    None,
                );
            }
        }
    }

    if let Some((track, elapsed_secs, looping)) = audio::current_track() {
        let loop_tag = if looping { "（循环中）" } else { "" };
        let mut msg = format!(
            "先輩正在通过 Asumi 本地音频播放：「{}」（{}）{}，已播放 {}。",
            track.name,
            track.file,
            loop_tag,
            fmt_mmss(elapsed_secs as f64),
        );
        if include_silent_footer {
            msg.push_str(&format!(
                "\n若想深入了解这首曲子的 BPM、调性、配器质感、高潮段落或尝试识曲，请调用 `asumi_music_analyze`。\n\n{SILENT_FOOTER}"
            ));
        }
        let p = PathBuf::from(&track.path);
        let local = if is_analyzable_audio_file(&p) {
            Some((p, elapsed_secs as f64, 0.0))
        } else {
            None
        };
        return (msg, local);
    }

    let empty = if include_silent_footer {
        "先輩目前没有在 Apple Music、Spotify 或 Asumi 本地播放器中播放音乐。如果想一起听本地素材，可以先用 `asumi_audio_list` 查看曲目。".to_string()
    } else {
        String::new()
    };
    (empty, None)
}

/// Inspect what the user is listening to (Apple Music, Spotify, or local audio playback).
pub fn now_playing(app: &AppHandle) -> String {
    now_playing_core(app, true).0
}

/// Rich music context + optional compact MP3 audio clip for Quick Chat music turns.
pub struct MusicChatContext {
    pub text: String,
    pub audio_clip: Option<Vec<u8>>,
    pub audio_attempted: bool,
}

/// Build rich music context (+ optional compact MP3 audio clip when multimodal audio listening
/// is enabled) for Quick Chat (`Cmd+E`) music conversations.
pub fn chat_music_context(app: &AppHandle) -> MusicChatContext {
    let (mut text, local_audio) = now_playing_core(app, false);
    if text.is_empty() {
        return MusicChatContext {
            text: String::new(),
            audio_clip: None,
            audio_attempted: false,
        };
    }
    let Some((audio_path, pos, dur)) = local_audio else {
        return MusicChatContext {
            text,
            audio_clip: None,
            audio_attempted: false,
        };
    };

    let shell = settings::get();
    let cache = cache_path(app);
    let args = vec![
        "--mode".to_string(),
        "analyze".to_string(),
        "--path".to_string(),
        audio_path.to_string_lossy().to_string(),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];

    if let Ok(data) = run_python_script(&args, &[], Duration::from_secs(12)) {
        if data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            text.push_str("\n\n");
            text.push_str(&format_analysis_report(&data));
        }
    }

    if shell.enable_audio_model {
        let clip = build_compact_audio_clip(&audio_path, pos, dur);
        let attempted = clip.is_some();
        return MusicChatContext {
            text,
            audio_clip: clip,
            audio_attempted: attempted,
        };
    }

    MusicChatContext {
        text,
        audio_clip: None,
        audio_attempted: false,
    }
}

/// Run local MIR + optional fingerprint + lyrics + memory analysis + model-agnostic multimodal
/// audio listening on a local audio file.
pub fn analyze(
    app: &AppHandle,
    target: Option<&str>,
    save_note: Option<&str>,
    refresh: bool,
) -> Result<String, String> {
    let resolved_path: PathBuf = match target.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let direct = Path::new(raw);
            if direct.is_file() {
                direct.to_path_buf()
            } else {
                let track = audio::resolve_track(raw).ok_or_else(|| {
                    format!(
                        "找不到音频「{raw}」（目录：{}）。请先用 `asumi_audio_list` 查看可用音频，或传完整文件路径。",
                        audio::dir().display()
                    )
                })?;
                PathBuf::from(track.path)
            }
        }
        None => {
            if let Some((track, _, _)) = audio::current_track() {
                PathBuf::from(track.path)
            } else {
                let (info, local) = now_playing_core(app, true);
                if let Some((local_path, _, _)) = local {
                    local_path
                } else if !info.is_empty() && !info.contains("没有在 Apple Music") {
                    return Ok(format!(
                        "{info}\n\n【说明】当前曲目为云端流媒体音源（无未加密本地音频文件可供 ffmpeg / 多模态模型音频采样），已为你返回实时曲目信息与同步歌词。"
                    ));
                } else {
                    return Err("当前没有正在播放的音频，请传入 `name`（来自 `asumi_audio_list`）或音频文件绝对路径。".to_string());
                }
            }
        }
    };

    let shell = settings::get();
    let cache = cache_path(app);
    let mut args = vec![
        "--mode".to_string(),
        "analyze".to_string(),
        "--path".to_string(),
        resolved_path.to_string_lossy().to_string(),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];
    if refresh {
        args.push("--refresh".to_string());
    }
    if let Some(note) = save_note.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--note".to_string());
        args.push(note.to_string());
    }

    let mut data = run_python_script(&args, &[], Duration::from_secs(45))?;
    if !data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = data
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("音乐分析失败");
        return Err(err.to_string());
    }

    if shell.enable_audio_model {
        let total_dur = data
            .get("metadata")
            .and_then(|m| m.get("duration_sec"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if let Some(clip) = build_compact_audio_clip(&resolved_path, 0.0, total_dur) {
            let title = data.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let artist = data.get("artist").and_then(|v| v.as_str()).unwrap_or("");
            let mir_bpm = data
                .get("mir")
                .and_then(|m| m.get("bpm"))
                .and_then(|v| v.as_f64());
            let mir_key = data
                .get("mir")
                .and_then(|m| m.get("key"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut hints = Vec::new();
            if !title.is_empty() {
                hints.push(format!("曲名：{title}"));
            }
            if !artist.is_empty() {
                hints.push(format!("艺人：{artist}"));
            }
            if let Some(bpm) = mir_bpm {
                hints.push(format!("估测 BPM：{bpm:.1}"));
            }
            if !mir_key.is_empty() {
                hints.push(format!("估测调性：{mir_key}"));
            }
            let hint_line = if hints.is_empty() {
                String::new()
            } else {
                format!("已知参考信息：{}\n", hints.join("；"))
            };
            let prompt = format!(
                "请认真聆听这段音频片段，并结合听到的真实声音给出准确、细腻、具体、不编造的中文听感分析。\n\
                 {hint_line}\
                 请严格输出一个 JSON 对象，包含以下 5 个字符串字段（每项 1–3 句简洁中文）：\n\
                 1. mood_atmosphere：整体情绪氛围、画面感与听感基调\n\
                 2. instrumentation：实际听到的主奏与伴奏乐器、音色质感与空间混响特点\n\
                 3. melody_and_vocal：旋律线条特点；若有人声请描述声线、唱腔与情绪表达，若为纯音乐则说明器乐表现力\n\
                 4. arrangement_progression：从前奏、主歌、副歌到尾奏的编曲层次变化与最抓耳的亮点\n\
                 5. lyrics_heard：若有人声且能听清代表性词句，摘录 1–3 句原词；若为纯音乐或听不清请返回空字符串 \"\"，绝不编造。"
            );
            match crate::chat::analyze_audio_clip_oneshot(&clip, &prompt) {
                Ok((parsed_audio, model_label)) => {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert(
                            "multimodal_audio".to_string(),
                            json!({
                                "available": true,
                                "model": model_label,
                                "mood_atmosphere": parsed_audio.get("mood_atmosphere").and_then(|v| v.as_str()).unwrap_or(""),
                                "instrumentation": parsed_audio.get("instrumentation").and_then(|v| v.as_str()).unwrap_or(""),
                                "melody_and_vocal": parsed_audio.get("melody_and_vocal").and_then(|v| v.as_str()).unwrap_or(""),
                                "arrangement_progression": parsed_audio.get("arrangement_progression").and_then(|v| v.as_str()).unwrap_or(""),
                                "lyrics_heard": parsed_audio.get("lyrics_heard").and_then(|v| v.as_str()).unwrap_or(""),
                            }),
                        );
                    }
                }
                Err(_) => {
                    if let Some(obj) = data.as_object_mut() {
                        obj.insert(
                            "multimodal_audio".to_string(),
                            json!({
                                "available": false,
                                "intercepted": crate::chat::AUDIO_FALLBACK_ZH,
                            }),
                        );
                    }
                }
            }
        }
    }

    Ok(format_analysis_report(&data))
}

fn format_analysis_report(data: &Value) -> String {
    let file = data.get("file").and_then(|v| v.as_str()).unwrap_or("");
    let title = data.get("title").and_then(|v| v.as_str()).unwrap_or(file);
    let artist = data.get("artist").and_then(|v| v.as_str()).unwrap_or("");
    let album = data.get("album").and_then(|v| v.as_str()).unwrap_or("");
    let genre = data.get("genre").and_then(|v| v.as_str()).unwrap_or("");
    let cached = data.get("cached").and_then(|v| v.as_bool()).unwrap_or(false);

    let mut lines = Vec::new();
    let header_title = if artist.is_empty() {
        format!("《{title}》（文件：{file}）")
    } else {
        format!("《{title}》— {artist}（文件：{file}）")
    };
    lines.push(format!(
        "【本地音乐听感与乐理分析】{header_title}{}",
        if cached { " [已命中听感缓存]" } else { "" }
    ));

    if let Some(mm) = data
        .get("multimodal_audio")
        .or_else(|| data.get("gemini"))
        .and_then(|v| v.as_object())
    {
        if mm.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
            let model = mm.get("model").and_then(|v| v.as_str()).unwrap_or("多模态模型");
            lines.push(format!("\n【多模态音频听感分析（{model}）】"));
            for (field, label) in [
                ("mood_atmosphere", "曲风与画面氛围"),
                ("instrumentation", "配器与音色细节"),
                ("melody_and_vocal", "旋律与人声唱腔"),
                ("arrangement_progression", "编曲推进与高潮亮点"),
                ("lyrics_heard", "听辨词句线索"),
            ] {
                if let Some(text) = mm.get(field).and_then(|v| v.as_str()) {
                    let clean = text.trim();
                    if !clean.is_empty() {
                        lines.push(format!("- {label}：{clean}"));
                    }
                }
            }
            lines.push(String::new());
        } else if let Some(msg) = mm.get("intercepted").and_then(|v| v.as_str()) {
            let clean = msg.trim();
            if !clean.is_empty() {
                lines.push(format!("\n【多模态音频听感】{clean}\n"));
            }
        }
    }

    if let Some(fp) = data.get("fingerprint").and_then(|v| v.as_object()) {
        let ft = fp.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let fa = fp.get("artist").and_then(|v| v.as_str()).unwrap_or("");
        if !ft.is_empty() {
            lines.push(format!("- 声纹识别结果：{ft} — {fa}"));
        }
    }

    if let Some(meta) = data.get("metadata").and_then(|v| v.as_object()) {
        let mut mparts = Vec::new();
        if let Some(dur) = meta.get("duration_label").and_then(|v| v.as_str()) {
            mparts.push(format!("时长 {dur}"));
        }
        if let Some(codec) = meta.get("codec").and_then(|v| v.as_str()) {
            mparts.push(codec.to_uppercase());
        }
        if let Some(br) = meta.get("bit_rate_kbps").and_then(|v| v.as_i64()) {
            mparts.push(format!("{br} kbps"));
        }
        if !album.is_empty() {
            mparts.push(format!("专辑：{album}"));
        }
        if !genre.is_empty() {
            mparts.push(format!("流派：{genre}"));
        }
        if !mparts.is_empty() {
            lines.push(format!("- 基础信息：{}", mparts.join(" ｜ ")));
        }
    }

    if let Some(mir) = data.get("mir").and_then(|v| v.as_object()) {
        if mir.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
            let bpm = mir.get("bpm").and_then(|v| v.as_i64()).unwrap_or(0);
            let feel = mir.get("tempo_feel").and_then(|v| v.as_str()).unwrap_or("");
            let key = mir.get("key").and_then(|v| v.as_str()).unwrap_or("未知");
            let conf = mir.get("key_confidence").and_then(|v| v.as_f64()).unwrap_or(0.0);
            lines.push(format!(
                "- 速度与调性：约 {bpm} BPM（{feel}）｜ 估测调性：{key}（相关度 {conf:.2}）"
            ));

            let harm = mir.get("harmonic_ratio").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let perc = mir.get("percussive_ratio").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let rtex = mir.get("rhythm_texture").and_then(|v| v.as_str()).unwrap_or("");
            lines.push(format!(
                "- 织体与节奏：{rtex}（和声成分 {:.0}% / 打击乐成分 {:.0}%）",
                harm * 100.0,
                perc * 100.0
            ));

            if let Some(bands) = mir.get("bands").and_then(|v| v.as_object()) {
                let b1 = bands.get("bass_lt250").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let b2 = bands.get("low_mid_250_1k").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let b3 = bands.get("vocal_mid_1k_4k").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let b4 = bands.get("high_gt4k").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let cent = mir.get("spectral_centroid_hz").and_then(|v| v.as_i64()).unwrap_or(0);
                lines.push(format!(
                    "- 频段分布：低频(<250Hz) {b1:.1}% ｜ 中低(250-1k) {b2:.1}% ｜ 人声/主奏频段(1k-4k) {b3:.1}% ｜ 高频亮部(>4k) {b4:.1}% ｜ 频谱重心 {cent} Hz"
                ));
            }

            if let Some(timbre) = mir.get("timbre_summary").and_then(|v| v.as_str()) {
                lines.push(format!("- 音色与编曲听感：{timbre}"));
            }
            if let Some(vocal) = mir.get("vocal_hint").and_then(|v| v.as_str()) {
                lines.push(format!("- 人声判断：{vocal}"));
            }
            if let Some(climax) = mir.get("climax_range").and_then(|v| v.as_str()) {
                if !climax.is_empty() {
                    lines.push(format!("- 情绪高潮段：{climax}"));
                }
            }
            if let Some(sections) = mir.get("sections").and_then(|v| v.as_array()) {
                let mut seg_strs = Vec::new();
                for seg in sections {
                    let r = seg.get("range").and_then(|v| v.as_str()).unwrap_or("");
                    let e = seg.get("relative_energy").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let m = seg.get("mood").and_then(|v| v.as_str()).unwrap_or("");
                    seg_strs.push(format!("{r} [{m} · 能量 {:.0}%]", e * 100.0));
                }
                if !seg_strs.is_empty() {
                    lines.push(format!("- 段落能量走向：\n  {}", seg_strs.join("\n  ")));
                }
            }
        } else if let Some(err) = mir.get("error").and_then(|v| v.as_str()) {
            lines.push(format!("- MIR 分析未启用：{err}"));
        }
    }

    if let Some(lyrics) = data.get("lyrics").and_then(|v| v.as_object()) {
        if let Some(excerpt) = lyrics.get("lyrics_excerpt").and_then(|v| v.as_str()) {
            if !excerpt.trim().is_empty() {
                let src = lyrics.get("source").and_then(|v| v.as_str()).unwrap_or("lyrics");
                lines.push(format!("\n【歌词节选（{src}）】\n{excerpt}"));
            }
        }
    }

    if let Some(notes) = data.get("notes").and_then(|v| v.as_array()) {
        let items: Vec<&str> = notes.iter().filter_map(|n| n.as_str()).collect();
        if !items.is_empty() {
            lines.push(format!("\n【听歌记忆笔记】\n- {}", items.join("\n- ")));
        }
    }

    lines.push(format!("\n{SILENT_FOOTER}"));
    lines.join("\n")
}

/// Save a listening note / user preference into `music-memory.json`.
pub fn remember_note(app: &AppHandle, target: &str, note: &str) -> Result<String, String> {
    let raw_target = target.trim();
    if raw_target.is_empty() {
        return Err("请提供 `track`（本地曲名、绝对路径，或「歌名 — 歌手」）。".to_string());
    }
    let clean_note = note.trim();
    if clean_note.is_empty() {
        return Err("请提供要记住的听歌感想或偏好 `note`。".to_string());
    }

    let key_arg = if Path::new(raw_target).is_file() {
        raw_target.to_string()
    } else if let Some(local) = audio::resolve_track(raw_target) {
        local.path
    } else {
        raw_target.to_string()
    };

    let cache = cache_path(app);
    let args = vec![
        "--mode".to_string(),
        "note".to_string(),
        "--key".to_string(),
        key_arg,
        "--note".to_string(),
        clean_note.to_string(),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];
    let res = run_python_script(&args, &[], Duration::from_secs(10))?;
    if !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = res.get("error").and_then(|v| v.as_str()).unwrap_or("保存失败");
        return Err(err.to_string());
    }
    let title = res.get("title").and_then(|v| v.as_str()).unwrap_or(raw_target);
    Ok(format!("已记下关于《{title}》的听歌笔记：{clean_note}"))
}

#[derive(Debug, Clone)]
pub(crate) struct LrcLine {
    sec: f64,
    text: String,
}

fn parse_lrc_lines(raw: &str) -> Vec<LrcLine> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut rest = line.trim().trim_start_matches('▶').trim_start();
        let mut stamps = Vec::new();
        while rest.starts_with('[') {
            let Some(end) = rest.find(']') else {
                break;
            };
            let tag = &rest[1..end];
            if let Some((mm, ss)) = tag.split_once(':') {
                if let (Ok(m), Ok(s)) = (mm.trim().parse::<f64>(), ss.trim().parse::<f64>()) {
                    stamps.push(m * 60.0 + s);
                }
            }
            rest = rest[end + 1..].trim_start();
        }
        if stamps.is_empty() {
            continue;
        }
        let text = rest.trim();
        let display = if text.is_empty() { "・・・" } else { text };
        for sec in stamps {
            out.push(LrcLine {
                sec,
                text: display.to_string(),
            });
        }
    }
    out.sort_by(|a, b| a.sec.partial_cmp(&b.sec).unwrap_or(std::cmp::Ordering::Equal));
    out
}

fn active_lrc_line(lines: &[LrcLine], pos_sec: f64) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut chosen: Option<&str> = None;
    for item in lines {
        if item.sec <= pos_sec + 0.35 {
            chosen = Some(item.text.as_str());
        } else {
            break;
        }
    }
    chosen.map(str::to_string)
}

pub(crate) fn resolve_ffmpeg_bin() -> Option<PathBuf> {
    resolve_ffmpeg()
}

pub(crate) fn lookup_synced_lyrics_for_sing(
    app: &AppHandle,
    title: &str,
    source_path: &str,
    dur: f64,
) -> Vec<LrcLine> {
    fetch_synced_lrc(app, title, "", "", dur, "", source_path, false).lines
}

pub(crate) fn active_lyric_at(lines: &[LrcLine], pos_sec: f64) -> Option<String> {
    active_lrc_line(lines, pos_sec)
}

#[derive(Clone, Debug, Default)]
struct FetchedLyrics {
    lines: Vec<LrcLine>,
    instrumental: bool,
    local_path: Option<PathBuf>,
}

fn dynamic_lyrics_dirs_with_meta() -> Vec<(PathBuf, &'static str, i32)> {
    let Some(home) = crate::paths::home_dir() else {
        return Vec::new();
    };
    vec![
        (
            home.join("Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/lyrics"),
            "dynamic-lyrics",
            30,
        ),
        (
            home.join("Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/Documents"),
            "dynamic-lyrics-doc",
            20,
        ),
        (
            home.join("Library/Containers/com.bing.lyrics/Data/Documents"),
            "dynamic-lyrics-sandbox",
            10,
        ),
        (home.join("Music/LyricsX"), "lyricsx-local", 5),
    ]
}

fn unescape_basic_html(input: &str) -> String {
    input
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn compact_music_text(text: &str) -> String {
    let nfc = audio::normalize_nfc(text);
    let mut out = String::with_capacity(nfc.len());
    for ch in nfc.chars() {
        // Strip Unicode combining diacritical marks (e.g. NFD accents on macOS APFS)
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        if ch.is_whitespace()
            || matches!(
                ch,
                '-' | '–'
                    | '—'
                    | '|'
                    | '·'
                    | '_'
                    | '/'
                    | '、'
                    | ','
                    | '，'
                    | ';'
                    | '；'
                    | ':'
                    | '：'
                    | '\''
                    | '"'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '（'
                    | '）'
                    | '('
                    | ')'
                    | '【'
                    | '】'
                    | '['
                    | ']'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '《'
                    | '》'
                    | '.'
                    | '!'
                    | '?'
                    | '！'
                    | '？'
            )
        {
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    out
}

fn split_artist_parts(raw: &str) -> Vec<String> {
    let normalized = audio::normalize_nfc(raw).to_lowercase();
    let replaced = normalized
        .replace("feat.", ",")
        .replace("feat ", ",")
        .replace("ft.", ",")
        .replace("ft ", ",");
    replaced
        .split(|c: char| matches!(c, '、' | '/' | '／' | '&' | '×' | ',' | '，' | ';' | '；' | '-'))
        .map(|s| s.chars().filter(|c| !c.is_whitespace()).collect::<String>())
        .filter(|s| !s.is_empty())
        .collect()
}

fn artist_name_matches(candidate: &str, wanted: &str) -> bool {
    let a: String = audio::normalize_nfc(candidate)
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let b: String = audio::normalize_nfc(wanted)
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.contains(&b) || b.contains(&a) {
        return true;
    }
    let parts_a = split_artist_parts(candidate);
    let parts_b = split_artist_parts(wanted);
    for pa in &parts_a {
        for pb in &parts_b {
            if pa == pb
                || (pa.chars().count() >= 2
                    && pb.chars().count() >= 2
                    && (pa.contains(pb.as_str()) || pb.contains(pa.as_str())))
            {
                return true;
            }
        }
    }
    false
}

fn strip_audio_ext(s: &str) -> &str {
    let lower = s.to_ascii_lowercase();
    for ext in [".mp3", ".flac", ".wav", ".m4a", ".aac", ".ogg", ".ape", ".alac"] {
        if lower.ends_with(ext) && s.len() > ext.len() {
            return &s[..s.len() - ext.len()];
        }
    }
    s
}

fn strip_track_num_prefix(s: &str) -> &str {
    let trimmed = s.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("track") {
        let rest = trimmed[5..].trim_start();
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if (1..=2).contains(&digits) {
            let after = rest[digits..].trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '-' | '.' | '_')
            });
            if !after.is_empty() {
                return after;
            }
        }
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=2).contains(&digits) {
        let after = &trimmed[digits..];
        let sep_len = after
            .chars()
            .take_while(|c| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
            .map(char::len_utf8)
            .sum::<usize>();
        if sep_len > 0 && sep_len < after.len() {
            return after[sep_len..].trim_start();
        }
    }
    trimmed
}

fn strip_trailing_paren(s: &str) -> &str {
    let trimmed = s.trim_end();
    for (open, close) in [('(', ')'), ('（', '）')] {
        if trimmed.ends_with(close) {
            if let Some(idx) = trimmed.rfind(open) {
                let inside_chars = trimmed[idx + open.len_utf8()..trimmed.len() - close.len_utf8()]
                    .chars()
                    .count();
                if (1..=30).contains(&inside_chars) {
                    let prefix = trimmed[..idx].trim_end();
                    if compact_music_text(prefix).chars().count() >= 2 {
                        return prefix;
                    }
                }
            }
        }
    }
    trimmed
}

fn clean_music_title_artist_native(raw_title: &str, raw_artist: &str) -> (String, String) {
    let rt = audio::normalize_nfc(raw_title).trim().to_string();
    let mut ra = audio::normalize_nfc(raw_artist).trim().to_string();
    let ra_lower = ra.to_lowercase();
    if matches!(
        ra_lower.as_str(),
        "unknown" | "unknown artist" | "未知艺人" | "未知歌手" | "群星" | "various artists" | "va"
    ) {
        ra.clear();
    }
    let mut cleaned = strip_audio_ext(&rt).trim();
    cleaned = strip_track_num_prefix(cleaned).trim();
    let cleaned_owned = if compact_music_text(cleaned).chars().count() < 2 {
        rt
    } else {
        cleaned.to_string()
    };
    (cleaned_owned, ra)
}

fn is_lrcx_meta_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_end) = line[i + 1..].find(']') {
                let tag = &line[i + 1..i + 1 + rel_end];
                let head = tag.split(':').next().unwrap_or(tag).trim();
                if head.eq_ignore_ascii_case("tt")
                    || head.eq_ignore_ascii_case("tr")
                    || head.eq_ignore_ascii_case("tl")
                    || head.eq_ignore_ascii_case("romaji")
                    || head.eq_ignore_ascii_case("furigana")
                    || head.eq_ignore_ascii_case("kana")
                    || head.eq_ignore_ascii_case("bg")
                {
                    return true;
                }
                i += rel_end + 2;
                continue;
            }
        }
        i += 1;
    }
    false
}

fn parse_lrc_offset_ms(text: &str) -> Option<i64> {
    for line in text.lines() {
        let s = line.trim();
        let lower = s.to_ascii_lowercase();
        if let Some(start) = lower.find("[offset:") {
            let after = &s[start + 8..];
            if let Some(end) = after.find(']') {
                if let Ok(ms) = after[..end].trim().parse::<i64>() {
                    return Some(ms);
                }
            }
        }
    }
    None
}

fn strip_inline_timing_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('>') {
            let inside = &after_open[..close];
            let is_timing = !inside.is_empty()
                && inside.bytes().all(|b| b.is_ascii_digit() || matches!(b, b',' | b':' | b'.'))
                && (inside.contains(',') || inside.contains(':'));
            if is_timing {
                rest = &after_open[close + 1..];
                continue;
            }
        }
        out.push('<');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn is_lrc_credit_line(body: &str) -> bool {
    let trimmed = body.trim();
    let Some((prefix, _)) = trimmed
        .split_once(':')
        .or_else(|| trimmed.split_once('：'))
    else {
        return false;
    };
    let key = prefix.trim();
    if key.is_empty() {
        return false;
    }
    let key_lower = key.to_ascii_lowercase();
    matches!(
        key,
        "作词"
            | "作曲"
            | "编曲"
            | "填词"
            | "原唱"
            | "翻唱"
            | "制作人"
            | "音乐制作"
            | "制作"
            | "监制"
            | "出品人"
            | "出品"
            | "录音"
            | "混音"
            | "母带"
            | "和声"
            | "吉他"
            | "贝斯"
            | "鼓"
            | "键盘"
            | "企划"
            | "统筹"
            | "视觉"
            | "封面"
            | "视频"
            | "推广"
            | "发行"
            | "鸣谢"
            | "词"
            | "曲"
    ) || matches!(key_lower.as_str(), "op" | "sp")
        || (key.ends_with("实录") && key.chars().count() <= 6)
}

fn parse_lrc_stamp(tag: &str) -> Option<f64> {
    let (mm_str, rest) = tag.split_once(':')?;
    if mm_str.is_empty() || mm_str.len() > 3 || !mm_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mm: f64 = mm_str.parse().ok()?;
    let (ss_str, frac_opt) = if let Some((s, f)) = rest.split_once('.') {
        (s, Some(f))
    } else if let Some((s, f)) = rest.split_once(':') {
        (s, Some(f))
    } else {
        (rest, None)
    };
    if ss_str.is_empty() || ss_str.len() > 2 || !ss_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ss: f64 = ss_str.parse().ok()?;
    let frac = if let Some(f) = frac_opt {
        if f.is_empty() || f.len() > 3 || !f.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let val: f64 = f.parse().ok()?;
        val / 10_f64.powi(f.len() as i32)
    } else {
        0.0
    };
    Some(mm * 60.0 + ss + frac)
}

fn is_instrumental_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    const PATTERNS: [&str; 9] = [
        "纯音乐，请欣赏",
        "纯音乐,请欣赏",
        "没有填词的纯音乐",
        "此歌曲为没有填词",
        "该歌曲为纯音乐",
        "暂无歌词",
        "无歌词",
        "instrumental",
        "no lyrics",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// Pure-Rust `.lrcx` / `.lrc` parser matching `scripts/analyze_music.py::sanitize_and_parse_lrc`:
/// applies `[offset:±ms]`, strips Dynamic Lyrics `[tr]`/`[tt]`/`[romaji]`/`<karaoke>` tags and
/// credit lines, deduplicates identical timestamps for bilingual sub-lines, and detects instrumentals.
fn parse_lrcx_native(raw_text: &str) -> (Vec<LrcLine>, bool) {
    if raw_text.trim().is_empty() {
        return (Vec::new(), false);
    }
    let text = unescape_basic_html(raw_text)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let offset_sec = parse_lrc_offset_ms(&text).unwrap_or(0) as f64 / 1000.0;

    let mut rows: Vec<(f64, String)> = Vec::new();
    let mut seen_ts: std::collections::HashSet<i64> = std::collections::HashSet::new();

    for raw_line in text.lines() {
        let s = raw_line.trim();
        if s.is_empty() || is_lrcx_meta_line(s) {
            continue;
        }
        let mut stamps: Vec<f64> = Vec::new();
        let mut last_stamp_end = 0usize;
        let bytes = s.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                if let Some(rel_end) = s[i + 1..].find(']') {
                    let tag = &s[i + 1..i + 1 + rel_end];
                    if let Some(sec) = parse_lrc_stamp(tag) {
                        stamps.push(sec);
                        last_stamp_end = i + 1 + rel_end + 1;
                    }
                    i += rel_end + 2;
                    continue;
                }
            }
            i += 1;
        }
        if stamps.is_empty() {
            continue;
        }
        let raw_body = s[last_stamp_end..].trim();
        let body = strip_inline_timing_tags(raw_body).trim().to_string();
        if !body.is_empty() && is_lrc_credit_line(&body) {
            continue;
        }
        for raw_sec in stamps {
            // LyricsKit (灵动歌词 / LyricsX): delayedPosition = position + offset_ms / 1000.0
            let sec = (raw_sec - offset_sec).max(0.0);
            let ts_ms = (sec * 1000.0).round() as i64;
            if !body.is_empty() && seen_ts.contains(&ts_ms) {
                continue;
            }
            seen_ts.insert(ts_ms);
            rows.push((sec, body.clone()));
        }
    }

    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let non_empty: Vec<&str> = rows
        .iter()
        .map(|(_, t)| t.as_str())
        .filter(|t| !t.is_empty())
        .collect();
    if !non_empty.is_empty()
        && non_empty.len() <= 3
        && non_empty.iter().all(|t| is_instrumental_text(t))
    {
        return (Vec::new(), true);
    }

    let lines = rows
        .into_iter()
        .map(|(sec, body)| LrcLine {
            sec,
            text: if body.is_empty() {
                "・・・".to_string()
            } else {
                body
            },
        })
        .collect();
    (lines, false)
}

fn find_local_lrc_in_dirs(
    raw_title: &str,
    raw_artist: &str,
    track_path: &str,
    dirs: &[(PathBuf, &'static str, i32)],
) -> Option<(PathBuf, String, &'static str)> {
    if !track_path.is_empty() {
        let p = Path::new(track_path);
        for ext in ["lrcx", "lrc"] {
            let sidecar = p.with_extension(ext);
            if sidecar.is_file() {
                if let Ok(content) = std::fs::read_to_string(&sidecar) {
                    if !content.trim().is_empty() {
                        return Some((sidecar, content, "local-sidecar"));
                    }
                }
            }
        }
    }

    let rt = audio::normalize_nfc(raw_title).trim().to_string();
    let ra = audio::normalize_nfc(raw_artist).trim().to_string();
    let (ct_raw, ca_raw) = clean_music_title_artist_native(&rt, &ra);
    let no_paren = strip_trailing_paren(&ct_raw).to_string();

    let c_title = {
        let c = compact_music_text(&ct_raw);
        if c.is_empty() {
            compact_music_text(&rt)
        } else {
            c
        }
    };
    let c_raw_title = compact_music_text(&rt);
    let c_no_paren = compact_music_text(&no_paren);
    let c_artist = {
        let c = compact_music_text(&ca_raw);
        if c.is_empty() {
            compact_music_text(&ra)
        } else {
            c
        }
    };
    if c_title.chars().count() < 2 {
        return None;
    }

    let mut exact_stems: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (t_cand, a_cand) in [(&rt, &ra), (&ct_raw, &ca_raw), (&no_paren, &ca_raw)] {
        if t_cand.is_empty() {
            continue;
        }
        let t_colon = t_cand.replace('/', ":");
        let a_colon = a_cand.replace('/', ":");
        exact_stems.insert(format!("{t_cand} - {a_cand}").to_lowercase());
        exact_stems.insert(format!("{t_colon} - {a_colon}").to_lowercase());
        if a_cand.is_empty() {
            exact_stems.insert(t_cand.to_lowercase());
            exact_stems.insert(t_colon.to_lowercase());
        }
    }

    let mut best_rank: (i32, u128) = (-1, 0);
    let mut best: Option<(PathBuf, String, &'static str)> = None;

    for (dir, src_label, dir_bonus) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext_lower = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext_lower != "lrcx" && ext_lower != "lrc" {
                continue;
            }
            let Some(stem_raw) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let stem_nfc = audio::normalize_nfc(stem_raw);
            let stem_lower = stem_nfc.to_lowercase();

            let score: i32 = if exact_stems.contains(&stem_lower) {
                220 + *dir_bonus
            } else {
                let (f_title, f_artist) = match stem_nfc.split_once(" - ") {
                    Some((ft, fa)) => (ft.trim(), fa.trim()),
                    None => (stem_nfc.as_str().trim(), ""),
                };
                let c_ft = compact_music_text(f_title);
                if c_ft.is_empty() {
                    continue;
                }
                let title_matches = c_ft == c_title
                    || c_ft == c_raw_title
                    || (!c_no_paren.is_empty() && c_ft == c_no_paren);
                if title_matches {
                    if !c_artist.is_empty() {
                        let artist_ref = if !ra.is_empty() {
                            ra.as_str()
                        } else {
                            ca_raw.as_str()
                        };
                        if !f_artist.is_empty()
                            && artist_name_matches(&f_artist.replace(':', "/"), artist_ref)
                        {
                            180 + *dir_bonus
                        } else if f_artist.is_empty() {
                            140 + *dir_bonus
                        } else {
                            // Different artist with same title — skip so we don't pick a wrong cover.
                            continue;
                        }
                    } else if f_artist.is_empty() {
                        175 + *dir_bonus
                    } else {
                        150 + *dir_bonus
                    }
                } else if f_artist.is_empty()
                    && c_title.chars().count() >= 3
                    && c_ft.contains(&c_title)
                {
                    100 + *dir_bonus
                } else {
                    continue;
                }
            };

            let mtime_ns = std::fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let rank = (score, mtime_ns);
            if rank > best_rank {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    if !content.trim().is_empty() {
                        best_rank = rank;
                        best = Some((path, content, *src_label));
                    }
                }
            }
        }
    }

    best
}

fn find_local_lrc_native(
    raw_title: &str,
    raw_artist: &str,
    track_path: &str,
) -> Option<(PathBuf, String, &'static str)> {
    let dirs = dynamic_lyrics_dirs_with_meta();
    find_local_lrc_in_dirs(raw_title, raw_artist, track_path, &dirs)
}

fn format_synced_window_native(lines: &[LrcLine], pos_sec: f64) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut active_idx = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if line.sec <= pos_sec + 0.35 {
            active_idx = idx;
        } else {
            break;
        }
    }
    let start = active_idx.saturating_sub(2);
    let end = (active_idx + 4).min(lines.len());
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| {
            let idx = start + offset;
            let mins = (line.sec / 60.0).floor() as u64;
            let rem = line.sec - (mins as f64) * 60.0;
            let marker = if idx == active_idx { "▶ " } else { "  " };
            format!("{marker}[{mins:02}:{rem:05.2}] {}", line.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_lyrics_excerpt_native(lines: &[LrcLine], limit: usize) -> String {
    let cleaned: Vec<&str> = lines
        .iter()
        .map(|l| l.text.trim())
        .filter(|t| !t.is_empty() && *t != "・・・")
        .collect();
    if cleaned.len() <= limit {
        return cleaned.join("\n");
    }
    let head = &cleaned[..limit.saturating_sub(4)];
    let tail = &cleaned[cleaned.len().saturating_sub(4)..];
    let mut out: Vec<String> = head.iter().map(|s| (*s).to_string()).collect();
    out.push(format!("……（中间省略 {} 行）……", cleaned.len() - limit));
    out.extend(tail.iter().map(|s| (*s).to_string()));
    out.join("\n")
}

fn has_any_local_lrc_candidate(title: &str, artist: &str, track_path: &str) -> bool {
    find_local_lrc_native(title, artist, track_path).is_some()
}

/// Fast 1–2 `stat()` fingerprint of the active local `.lrcx` file and 灵动歌词's
/// App Group `lyrics/` folder, used to hot-reload user lyric/offset changes within 2s.
fn local_lyrics_fingerprint(local_path: Option<&Path>) -> (Option<SystemTime>, Option<SystemTime>) {
    let file_mtime = local_path.and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
    let dir_mtime = crate::paths::home_dir()
        .map(|h| h.join("Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/lyrics"))
        .and_then(|d| std::fs::metadata(d).ok()?.modified().ok());
    (file_mtime, dir_mtime)
}

fn fetch_synced_lrc(
    app: &AppHandle,
    title: &str,
    artist: &str,
    album: &str,
    dur: f64,
    embedded: &str,
    track_path: &str,
    force_refresh: bool,
) -> FetchedLyrics {
    // 1. Native zero-Python fast path for local 灵动歌词 / LyricsX / sidecar `.lrcx` & `.lrc`.
    //    Runs in <1 ms and works reliably inside packaged macOS `.app` bundles without Python.
    if let Some((path, raw_lrc, _src)) = find_local_lrc_native(title, artist, track_path) {
        let (lines, instrumental) = parse_lrcx_native(&raw_lrc);
        if instrumental {
            return FetchedLyrics {
                lines: Vec::new(),
                instrumental: true,
                local_path: Some(path),
            };
        }
        if !lines.is_empty() {
            return FetchedLyrics {
                lines,
                instrumental: false,
                local_path: Some(path),
            };
        }
    }

    // 2. Embedded synced LRC inside the audio tag when no local `.lrcx`/`.lrc` matched.
    if !force_refresh && !has_any_local_lrc_candidate(title, artist, track_path) {
        let (embedded_lines, instrumental) = parse_lrcx_native(embedded);
        if instrumental {
            return FetchedLyrics {
                lines: Vec::new(),
                instrumental: true,
                local_path: None,
            };
        }
        if !embedded_lines.is_empty() {
            return FetchedLyrics {
                lines: embedded_lines,
                instrumental: false,
                local_path: None,
            };
        }
    }
    let cache = cache_path(app);
    let mut args = vec![
        "--mode".to_string(),
        "lyrics".to_string(),
        "--title".to_string(),
        title.to_string(),
        "--artist".to_string(),
        artist.to_string(),
        "--album".to_string(),
        album.to_string(),
        "--position".to_string(),
        "0".to_string(),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];
    if dur > 0.0 {
        args.push("--duration".to_string());
        args.push(format!("{dur:.2}"));
    }
    if !track_path.is_empty() {
        args.push("--track-path".to_string());
        args.push(track_path.to_string());
    }
    if !embedded.is_empty() {
        args.push("--embedded-lyrics".to_string());
        args.push(embedded.to_string());
    }
    if force_refresh {
        args.push("--refresh".to_string());
    }
    let Ok(res) = run_python_script(&args, &[], Duration::from_secs(9)) else {
        return FetchedLyrics::default();
    };
    let local_path = res
        .get("local_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let instrumental = res
        .get("instrumental")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if instrumental {
        return FetchedLyrics {
            lines: Vec::new(),
            instrumental: true,
            local_path,
        };
    }
    if let Some(synced) = res.get("synced_lyrics").and_then(|v| v.as_str()) {
        let lines = parse_lrc_lines(synced);
        if !lines.is_empty() {
            return FetchedLyrics {
                lines,
                instrumental: false,
                local_path,
            };
        }
    }
    if let Some(win) = res.get("synced_window").and_then(|v| v.as_str()) {
        return FetchedLyrics {
            lines: parse_lrc_lines(win),
            instrumental: false,
            local_path,
        };
    }
    FetchedLyrics {
        lines: Vec::new(),
        instrumental: false,
        local_path,
    }
}

/// Lightweight background music & synced-lyrics watcher:
/// * Event-driven on macOS via `NSDistributedNotificationCenter` (`com.apple.Music.playerInfo`
///   and `com.spotify.client.PlaybackStateChanged`) + in-process `NSWorkspace` checks,
///   avoiding idle `pgrep` / `osascript` subprocess churn.
/// * Drives cat-ear headphone differential (`pet::set_music_playing`) when music starts/stops.
/// * Drives the pet's synced desktop lyrics capsule (`pet::set_lyrics`) with zero subprocess
///   overhead between track changes, and hot-reloads when 灵动歌词 updates `.lrcx`.
pub fn spawn_watcher(app: AppHandle) {
    let (tx, rx) = mpsc::sync_channel::<()>(8);
    #[cfg(target_os = "macos")]
    install_macos_music_observer(&app, tx);
    #[cfg(not(target_os = "macos"))]
    drop(tx);

    std::thread::spawn(move || {
        let mut last_playing = false;
        let mut last_desktop_lyrics = settings::get().desktop_lyrics;
        let mut pending_lyrics_enable = false;
        let mut current_key = String::new();
        let mut cached_lrc: Vec<LrcLine> = Vec::new();
        let mut current_local_path: Option<PathBuf> = None;
        let mut last_local_fp: (Option<SystemTime>, Option<SystemTime>) = (None, None);
        let mut mem_lrc_cache: Option<(String, FetchedLyrics, (Option<SystemTime>, Option<SystemTime>))> = None;
        let mut last_emitted_line = String::new();
        let mut anchor_pos = 0.0_f64;
        let mut anchor_at = Instant::now();
        let mut last_poll_at = Instant::now() - Duration::from_secs(120);
        let mut first_run = true;

        loop {
            let shell = settings::get();
            let display_asleep = crate::companion::is_display_asleep();

            if !first_run {
                let wait_dur = if !shell.music_headphones && !shell.desktop_lyrics {
                    Duration::from_secs(10)
                } else if display_asleep && !last_playing {
                    Duration::from_secs(15)
                } else if last_playing {
                    if shell.desktop_lyrics {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_secs(10)
                    }
                } else {
                    Duration::from_secs(10)
                };
                let _ = rx.recv_timeout(wait_dur);
                while rx.try_recv().is_ok() {}
            }
            first_run = false;

            let shell = settings::get();
            // When Asumi is actively singing an AI cover, `sing.rs` owns the pet
            // headphones, mouth lip-sync, and desktop lyrics capsule.
            if crate::sing::is_singing() {
                continue;
            }
            let display_asleep = crate::companion::is_display_asleep();
            let lyrics_toggled_on = shell.desktop_lyrics && !last_desktop_lyrics;
            let lyrics_toggled_off = !shell.desktop_lyrics && last_desktop_lyrics;
            last_desktop_lyrics = shell.desktop_lyrics;

            if lyrics_toggled_off {
                last_emitted_line.clear();
                pending_lyrics_enable = false;
                crate::pet::set_lyrics(&app, &serde_json::json!({ "playing": false }));
            } else if lyrics_toggled_on {
                last_emitted_line.clear();
                pending_lyrics_enable = true;
            }

            if !shell.music_headphones && !shell.desktop_lyrics {
                if last_playing {
                    last_playing = false;
                    crate::pet::set_music_playing(&app, false);
                }
                if !last_emitted_line.is_empty() {
                    last_emitted_line.clear();
                    crate::pet::set_lyrics(&app, &serde_json::json!({ "playing": false }));
                }
                continue;
            }

            if display_asleep && !last_playing {
                continue;
            }

            let event_dirty = MUSIC_EVENT_DIRTY.swap(false, Ordering::SeqCst);
            let poll_interval = if last_playing {
                if shell.desktop_lyrics {
                    Duration::from_secs(5)
                } else {
                    Duration::from_secs(12)
                }
            } else {
                // Idle fallback only once per 60s when not playing; playback changes
                // wake immediately via NSDistributedNotificationCenter.
                Duration::from_secs(60)
            };
            let should_poll =
                event_dirty || pending_lyrics_enable || last_poll_at.elapsed() >= poll_interval;
            if should_poll {
                last_poll_at = Instant::now();
                let just_enabled_lyrics = pending_lyrics_enable;
                pending_lyrics_enable = false;
                let mut stream_info: Option<(String, String, String, String, f64, f64, String, String)> = None;
                #[cfg(target_os = "macos")]
                {
                    let queried = query_apple_music()
                        .map(|f| ("Apple Music".to_string(), f))
                        .or_else(|| query_spotify().map(|f| ("Spotify".to_string(), f)));
                    if let Some((player_name, fields)) = queried {
                        let title = fields.first().cloned().unwrap_or_default();
                        if !title.is_empty() {
                            let artist = fields.get(1).cloned().unwrap_or_default();
                            let album = fields.get(2).cloned().unwrap_or_default();
                            let dur: f64 = fields.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                            let pos: f64 = fields.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
                            let embedded = fields.get(6).cloned().unwrap_or_default();
                            let track_path = fields.get(7).cloned().unwrap_or_default();
                            stream_info = Some((player_name, title, artist, album, dur, pos, embedded, track_path));
                        }
                    }
                }
                let local_playing = audio::current_track();
                let is_playing = stream_info.is_some() || local_playing.is_some();

                if is_playing != last_playing {
                    last_playing = is_playing;
                    crate::pet::set_music_playing(&app, is_playing);
                }

                if let Some((player_name, title, artist, album, dur, pos, embedded, track_path)) = stream_info {
                    if let Ok(mut guard) = LIVE_SNAPSHOT.lock() {
                        let prev_lyric = guard
                            .as_ref()
                            .filter(|s| s.title == title && s.artist == artist)
                            .map(|s| s.active_lyric.clone())
                            .unwrap_or_default();
                        *guard = Some(LiveTrackSnapshot {
                            player: player_name,
                            title: title.clone(),
                            artist: artist.clone(),
                            album: album.clone(),
                            duration: dur,
                            position: pos,
                            active_lyric: prev_lyric,
                        });
                    }
                    let key = format!("{title}|{artist}");
                    anchor_pos = pos;
                    anchor_at = Instant::now();
                    let track_changed = key != current_key;
                    let live_fp = if !track_changed && shell.desktop_lyrics {
                        local_lyrics_fingerprint(current_local_path.as_deref())
                    } else {
                        last_local_fp
                    };
                    let local_changed = !track_changed && shell.desktop_lyrics && live_fp != last_local_fp;
                    let need_fetch = track_changed || local_changed || (just_enabled_lyrics && cached_lrc.is_empty());

                    if need_fetch {
                        current_key = key.clone();
                        last_emitted_line.clear();
                        let fetched = if shell.desktop_lyrics {
                            let mem_hit = if !local_changed {
                                mem_lrc_cache.as_ref().and_then(|(mem_k, mem_val, mem_fp)| {
                                    if mem_k == &key
                                        && local_lyrics_fingerprint(mem_val.local_path.as_deref()) == *mem_fp
                                    {
                                        Some(mem_val.clone())
                                    } else {
                                        None
                                    }
                                })
                            } else {
                                None
                            };
                            if let Some(hit) = mem_hit {
                                hit
                            } else {
                                let res = fetch_synced_lrc(
                                    &app,
                                    &title,
                                    &artist,
                                    &album,
                                    dur,
                                    &embedded,
                                    &track_path,
                                    local_changed,
                                );
                                let fp_after = local_lyrics_fingerprint(res.local_path.as_deref());
                                if !res.lines.is_empty() || res.instrumental {
                                    mem_lrc_cache = Some((key.clone(), res.clone(), fp_after));
                                }
                                res
                            }
                        } else {
                            FetchedLyrics::default()
                        };
                        current_local_path = fetched.local_path;
                        last_local_fp = local_lyrics_fingerprint(current_local_path.as_deref());
                        cached_lrc = fetched.lines;
                        if shell.desktop_lyrics && fetched.instrumental {
                            crate::pet::set_lyrics(&app, &serde_json::json!({ "playing": false }));
                        } else if shell.desktop_lyrics && cached_lrc.is_empty() {
                            let fallback = if artist.is_empty() {
                                title.clone()
                            } else {
                                format!("{title} — {artist}")
                            };
                            last_emitted_line = fallback.clone();
                            crate::pet::set_lyrics(
                                &app,
                                &serde_json::json!({ "playing": true, "line": fallback }),
                            );
                        }
                    }
                } else if let Some((track, _, _)) = local_playing {
                    let key = format!("local|{}", track.name);
                    if key != current_key {
                        current_key = key;
                        current_local_path = None;
                        last_local_fp = (None, None);
                        cached_lrc.clear();
                        if shell.desktop_lyrics {
                            last_emitted_line = track.name.clone();
                            crate::pet::set_lyrics(
                                &app,
                                &serde_json::json!({ "playing": true, "line": track.name }),
                            );
                        }
                    }
                } else {
                    current_key.clear();
                    current_local_path = None;
                    last_local_fp = (None, None);
                    cached_lrc.clear();
                    if let Ok(mut guard) = LIVE_SNAPSHOT.lock() {
                        *guard = None;
                    }
                    if !last_emitted_line.is_empty() {
                        last_emitted_line.clear();
                        crate::pet::set_lyrics(&app, &serde_json::json!({ "playing": false }));
                    }
                }
            }

            if last_playing && !cached_lrc.is_empty() {
                let est = anchor_pos + anchor_at.elapsed().as_secs_f64();
                if let Some(line) = active_lrc_line(&cached_lrc, est) {
                    if let Ok(mut guard) = LIVE_SNAPSHOT.lock() {
                        if let Some(ref mut snap) = *guard {
                            snap.position = est;
                            snap.active_lyric = line.clone();
                        }
                    }
                    if shell.desktop_lyrics && line != last_emitted_line {
                        last_emitted_line = line.clone();
                        crate::pet::set_lyrics(
                            &app,
                            &serde_json::json!({ "playing": true, "line": line }),
                        );
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_lrc_and_advances_past_fourth_line() {
        let lrc = "\
[00:31.20] まだこの世界は
[00:34.20] 僕を飼いならしていたいみたいな
[00:39.20] 望み通リいいだろう?美しくもがくよ
[00:47.20] 互いの砂時計
[00:51.20] 眺めながらキスをしようよ
[01:18.20] 辞書にある言葉で
";
        let lines = parse_lrc_lines(lrc);
        assert_eq!(lines.len(), 6);
        assert_eq!(active_lrc_line(&lines, 48.0).as_deref(), Some("互いの砂時計"));
        assert_eq!(active_lrc_line(&lines, 52.0).as_deref(), Some("眺めながらキスをしようよ"));
        assert_eq!(active_lrc_line(&lines, 79.0).as_deref(), Some("辞書にある言葉で"));
    }

    #[test]
    fn parses_lrcx_with_offset_meta_inline_tags_credits_and_bilingual_dedup() {
        let sample = "\
[offset:500]
[00:01.00] 作词：テスト
[00:10.50] <0,240>まだ<240,360>この世界は
[00:10.50][tr:zh-Hans] 这个世界仍然
[00:10.50][romaji] mada kono sekai wa
[00:10.50] 重复毫秒翻译行
[00:15.00] <00:15.00>星が降る夜に &amp; 君と
[00:20.00][tt] 20000
";
        let (lines, instrumental) = parse_lrcx_native(sample);
        assert!(!instrumental);
        assert_eq!(lines.len(), 2);
        assert!((lines[0].sec - 10.0).abs() < 0.01);
        assert_eq!(lines[0].text, "まだこの世界は");
        assert!((lines[1].sec - 14.5).abs() < 0.01);
        assert_eq!(lines[1].text, "星が降る夜に & 君と");
    }

    #[test]
    fn finds_dynamic_lyrics_with_nfd_japanese_and_colon_escaped_filenames() {
        let dir = std::env::temp_dir().join(format!("asumi-lrcx-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // NFD dakuten filename (`ハ` + `\u{3099}` = `バ`) as stored on macOS APFS
        let nfd_file = dir.join("ハ\u{3099}ケモノ - テスト歌手.lrcx");
        std::fs::write(&nfd_file, "[00:05.00] テスト歌詞\n").unwrap();

        let dirs = vec![(dir.clone(), "dynamic-lyrics", 30)];

        let found_nfd = find_local_lrc_in_dirs("バケモノ", "テスト歌手", "", &dirs);
        assert!(found_nfd.is_some());
        assert_eq!(found_nfd.unwrap().0, nfd_file);

        // `/` escaped to `:` as Dynamic Lyrics does on macOS (NTFS forbids `:` in filenames)
        #[cfg(not(windows))]
        {
            let colon_file = dir.join("A:B Song - Artist:One.lrcx");
            std::fs::write(&colon_file, "[00:08.00] Colon Lyric\n").unwrap();
            let found_colon = find_local_lrc_in_dirs("A/B Song", "Artist/One", "", &dirs);
            assert!(found_colon.is_some());
            assert_eq!(found_colon.unwrap().0, colon_file);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

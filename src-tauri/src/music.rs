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
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn script_path() -> PathBuf {
    repo_root().join("scripts").join("analyze_music.py")
}

fn cache_path(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| repo_root().join(".asumi-cache"));
    dir.join("music-memory.json")
}

fn resolve_python() -> String {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        candidates.push(h.join("miniconda3/envs/sbv2/bin/python"));
        candidates.push(h.join("anaconda3/envs/sbv2/bin/python"));
    }
    let tts_py = settings::get().tts_python.trim().to_string();
    if !tts_py.is_empty() {
        candidates.push(PathBuf::from(tts_py));
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        candidates.push(h.join("miniconda3/envs/research/bin/python"));
        candidates.push(h.join("miniconda3/bin/python"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/python3"));
    candidates.push(PathBuf::from("/usr/bin/python3"));

    for path in candidates {
        if path.is_file() {
            return path.to_string_lossy().to_string();
        }
    }
    "python3".to_string()
}

fn parse_gemini_key_from_credentials_yaml(content: &str) -> Option<String> {
    let mut in_refs = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_refs = trimmed == "refs:" || trimmed.starts_with("refs:");
            continue;
        }
        if !in_refs {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once(':') {
            let k = key.trim();
            if k == "GEMINI_API_KEY" || k == "GOOGLE_API_KEY" {
                let v = val
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn parse_gemini_key_from_dotenv(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let stripped = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((key, val)) = stripped.split_once('=') {
            let k = key.trim();
            if k == "GEMINI_API_KEY" || k == "GOOGLE_API_KEY" {
                let v = val
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !v.is_empty() {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Resolve an official Google Gemini API key (never reads Antigravity OAuth tokens).
fn resolve_gemini_api_key(shell: &settings::ShellSettings) -> Option<String> {
    let direct = shell.gemini_api_key.trim();
    if !direct.is_empty() {
        return Some(direct.to_string());
    }
    if shell.chat_provider == "gemini" {
        let chat_key = shell.chat_api_key.trim();
        if !chat_key.is_empty() {
            return Some(chat_key.to_string());
        }
    }
    for env_name in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
        if let Ok(val) = std::env::var(env_name) {
            let clean = val.trim();
            if !clean.is_empty() {
                return Some(clean.to_string());
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        for rel in [".dsh-uncensored/.credentials.yaml", ".dsh/.credentials.yaml"] {
            if let Ok(text) = std::fs::read_to_string(h.join(rel)) {
                if let Some(key) = parse_gemini_key_from_credentials_yaml(&text) {
                    return Some(key);
                }
            }
        }
        for rel in [".dsh-uncensored/.env", ".dsh/.env"] {
            if let Ok(text) = std::fs::read_to_string(h.join(rel)) {
                if let Some(key) = parse_gemini_key_from_dotenv(&text) {
                    return Some(key);
                }
            }
        }
    }
    None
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
    Command::new("/usr/bin/pgrep")
        .arg("-qx")
        .arg(proc_name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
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
    for cand in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"] {
        let p = PathBuf::from(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    Some(PathBuf::from("ffmpeg"))
}

/// Encode a compact mono 16kHz 48kbps MP3 highlight clip (~350–550 KB) for direct
/// Gemini multimodal audio listening in Quick Chat.
pub fn build_compact_audio_clip(path: &Path, pos_sec: f64, dur_sec: f64) -> Option<Vec<u8>> {
    if !is_analyzable_audio_file(path) {
        return None;
    }
    let ffmpeg = resolve_ffmpeg()?;
    let mut cmd = Command::new(ffmpeg);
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

/// Build rich music context (+ optional compact MP3 audio clip when streaming directly to Gemini)
/// for Quick Chat (`Cmd+E`) music conversations.
pub fn chat_music_context(app: &AppHandle, direct_gemini_audio: bool) -> (String, Option<Vec<u8>>) {
    let (mut text, local_audio) = now_playing_core(app, false);
    if text.is_empty() {
        return (String::new(), None);
    }
    let Some((audio_path, pos, dur)) = local_audio else {
        return (text, None);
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
        "--gemini-model".to_string(),
        shell.gemini_audio_model.clone(),
    ];

    if direct_gemini_audio && shell.gemini_enable_audio {
        // Fast local MIR (or instant cache hit) + direct MP3 audio clip into Gemini's streaming turn.
        if let Ok(data) = run_python_script(&args, &[], Duration::from_secs(12)) {
            if data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                text.push_str("\n\n");
                text.push_str(&format_analysis_report(&data));
            }
        }
        let clip = build_compact_audio_clip(&audio_path, pos, dur);
        return (text, clip);
    }

    // Non-Gemini chat backend (e.g. DeepSeek): run MIR + optional Gemini Audio analysis report.
    let gemini_key = if shell.gemini_enable_audio {
        resolve_gemini_api_key(&shell)
    } else {
        None
    };
    let timeout = if gemini_key.is_some() {
        Duration::from_secs(35)
    } else {
        Duration::from_secs(15)
    };
    let res = if let Some(ref key) = gemini_key {
        run_python_script(&args, &[("ASUMI_GEMINI_API_KEY", key.as_str())], timeout)
    } else {
        run_python_script(&args, &[], timeout)
    };
    if let Ok(data) = res {
        if data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            text.push_str("\n\n");
            text.push_str(&format_analysis_report(&data));
        }
    }
    (text, None)
}

/// Run local MIR + optional fingerprint + lyrics + memory analysis on a local audio file.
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
                        "{info}\n\n【说明】当前曲目为云端流媒体音源（无未加密本地音频文件可供 ffmpeg / Gemini 音频采样），已为你返回实时曲目信息与同步歌词。"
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
        "--gemini-model".to_string(),
        shell.gemini_audio_model.clone(),
    ];
    if refresh {
        args.push("--refresh".to_string());
    }
    if let Some(note) = save_note.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--note".to_string());
        args.push(note.to_string());
    }

    let gemini_key = if shell.gemini_enable_audio {
        resolve_gemini_api_key(&shell)
    } else {
        None
    };
    let timeout = if gemini_key.is_some() {
        Duration::from_secs(75)
    } else {
        Duration::from_secs(45)
    };
    let data = if let Some(ref key) = gemini_key {
        run_python_script(&args, &[("ASUMI_GEMINI_API_KEY", key.as_str())], timeout)?
    } else {
        run_python_script(&args, &[], timeout)?
    };
    if !data.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = data
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("音乐分析失败");
        return Err(err.to_string());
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

    if let Some(gem) = data.get("gemini").and_then(|v| v.as_object()) {
        if gem.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
            let model = gem.get("model").and_then(|v| v.as_str()).unwrap_or("gemini");
            lines.push(format!("\n【Gemini 原生多模态听感（{model}）】"));
            for (field, label) in [
                ("mood_atmosphere", "曲风与画面氛围"),
                ("instrumentation", "配器与音色细节"),
                ("melody_and_vocal", "旋律与人声唱腔"),
                ("arrangement_progression", "编曲推进与高潮亮点"),
                ("lyrics_heard", "听辨词句线索"),
            ] {
                if let Some(text) = gem.get(field).and_then(|v| v.as_str()) {
                    let clean = text.trim();
                    if !clean.is_empty() {
                        lines.push(format!("- {label}：{clean}"));
                    }
                }
            }
            lines.push(String::new());
        } else if let Some(err) = gem.get("error").and_then(|v| v.as_str()) {
            let clean = err.trim();
            if !clean.is_empty() {
                lines.push(format!("- Gemini 多模态听感暂不可用（已回退本地 MIR）：{clean}"));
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
struct LrcLine {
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

#[derive(Clone, Debug, Default)]
struct FetchedLyrics {
    lines: Vec<LrcLine>,
    instrumental: bool,
    local_path: Option<PathBuf>,
}

fn dynamic_lyrics_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    vec![
        home.join("Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/lyrics"),
        home.join("Library/Group Containers/NAC5X5LCW4.com.bing.lyrics/Documents"),
        home.join("Library/Containers/com.bing.lyrics/Data/Documents"),
        home.join("Music/LyricsX"),
    ]
}

fn has_any_local_lrc_candidate(title: &str, artist: &str, track_path: &str) -> bool {
    if !track_path.is_empty() {
        let p = Path::new(track_path);
        if p.with_extension("lrcx").is_file() || p.with_extension("lrc").is_file() {
            return true;
        }
    }
    let t = title.trim();
    if t.is_empty() {
        return false;
    }
    let a = artist.trim();
    let t_colon = t.replace('/', ":");
    let a_colon = a.replace('/', ":");
    let mut stems = vec![format!("{t} - {a}")];
    if t_colon != t || a_colon != a {
        stems.push(format!("{t_colon} - {a_colon}"));
    }
    if a.is_empty() {
        stems.push(t.to_string());
        if t_colon != t {
            stems.push(t_colon);
        }
    }
    for dir in dynamic_lyrics_dirs() {
        if !dir.is_dir() {
            continue;
        }
        for stem in &stems {
            for ext in ["lrcx", "lrc"] {
                if dir.join(format!("{stem}.{ext}")).is_file() {
                    return true;
                }
            }
        }
    }
    false
}

/// Fast 1–2 `stat()` fingerprint of the active local `.lrcx` file and 灵动歌词's
/// App Group `lyrics/` folder, used to hot-reload user lyric/offset changes within 2s.
fn local_lyrics_fingerprint(local_path: Option<&Path>) -> (Option<SystemTime>, Option<SystemTime>) {
    let file_mtime = local_path.and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
    let dir_mtime = std::env::var_os("HOME")
        .map(PathBuf::from)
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
    // Only short-circuit on embedded MP3 lyrics when the user has NOT customized
    // a local `.lrcx`/`.lrc` file in 灵动歌词 / LyricsX / audio sidecar.
    if !force_refresh && !has_any_local_lrc_candidate(title, artist, track_path) {
        let embedded_lines = parse_lrc_lines(embedded);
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
/// * Drives cat-ear headphone differential (`pet::set_music_playing`) when music starts/stops.
/// * Drives the pet's synced desktop lyrics capsule (`pet::set_lyrics`) with zero subprocess
///   overhead between track changes, and hot-reloads within 2s when 灵动歌词 updates `.lrcx`.
pub fn spawn_watcher(app: AppHandle) {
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
        let mut tick: u64 = 0;

        loop {
            std::thread::sleep(Duration::from_millis(500));
            tick += 1;

            let shell = settings::get();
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

            // Re-poll external players every 2s (every 4 ticks), or immediately when floating lyrics are enabled.
            let should_poll = tick % 4 == 1 || pending_lyrics_enable;
            if should_poll {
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
    fn parses_gemini_key_from_dsh_credentials_yaml() {
        let sample = r#"version: 1
refs:
  DEEPSEEK_API_KEY: "sk-ds-123"
  GEMINI_API_KEY: "AIzaTestKey12345"
records:
  client-connection/browser-session:
    kind: token
"#;
        assert_eq!(
            parse_gemini_key_from_credentials_yaml(sample).as_deref(),
            Some("AIzaTestKey12345")
        );
    }

    #[test]
    fn parses_gemini_key_from_dotenv() {
        let sample = "# comment\nexport GEMINI_API_KEY='AIzaEnvKey999'\n";
        assert_eq!(
            parse_gemini_key_from_dotenv(sample).as_deref(),
            Some("AIzaEnvKey999")
        );
    }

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
}

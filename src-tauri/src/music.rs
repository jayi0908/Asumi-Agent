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
use std::time::{Duration, Instant};

use serde_json::Value;
use tauri::{AppHandle, Manager};

use crate::{audio, settings};

const FIELD_SEP: &str = "<<<ASUMI_F>>>";
const SILENT_FOOTER: &str = "【静默提示：分析音乐、查看歌词或陪先輩静静听歌时，请保持安静、不要调用 asumi_say，仅用文字和先輩交流（除非先輩明确要求念出来）。】";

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
        .arg("-x")
        .arg(proc_name)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn query_apple_music() -> Option<Vec<String>> {
    if !is_process_running("Music") {
        return None;
    }
    let script = format!(
        r#"tell application "Music"
            if player state is playing then
                set sep to "{FIELD_SEP}"
                set tName to ""
                set tArtist to ""
                set tAlbum to ""
                set tGenre to ""
                set tDur to "0"
                set tPos to "0"
                set tLyrics to ""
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
                return tName & sep & tArtist & sep & tAlbum & sep & tGenre & sep & tDur & sep & tPos & sep & tLyrics
            end if
        end tell"#
    );
    let raw = crate::mcp::run_osascript(&script, Duration::from_secs(2)).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    Some(raw.split(FIELD_SEP).map(|s| s.trim().to_string()).collect())
}

#[cfg(target_os = "macos")]
fn query_spotify() -> Option<Vec<String>> {
    if !is_process_running("Spotify") {
        return None;
    }
    let script = format!(
        r#"tell application "Spotify"
            if player state is playing then
                set sep to "{FIELD_SEP}"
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
                return tName & sep & tArtist & sep & tAlbum & sep & "" & sep & tDur & sep & tPos & sep & ""
            end if
        end tell"#
    );
    let raw = crate::mcp::run_osascript(&script, Duration::from_secs(2)).ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    Some(raw.split(FIELD_SEP).map(|s| s.trim().to_string()).collect())
}

fn format_stream_track(app: &AppHandle, player_label: &str, fields: &[String]) -> String {
    let title = fields.first().map(String::as_str).unwrap_or("");
    let artist = fields.get(1).map(String::as_str).unwrap_or("");
    let album = fields.get(2).map(String::as_str).unwrap_or("");
    let genre = fields.get(3).map(String::as_str).unwrap_or("");
    let dur: f64 = fields.get(4).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let pos: f64 = fields.get(5).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let embedded_lyrics = fields.get(6).map(String::as_str).unwrap_or("");

    let mut out = vec![format!("先輩正在用 {player_label} 听：{title} — {artist}")];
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
        "--position".to_string(),
        format!("{pos:.2}"),
        "--cache".to_string(),
        cache.to_string_lossy().to_string(),
    ];
    if !embedded_lyrics.is_empty() {
        args.push("--embedded-lyrics".to_string());
        args.push(embedded_lyrics.to_string());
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

    out.push(format!("\n{SILENT_FOOTER}"));
    out.join("\n")
}

/// Inspect what the user is listening to (Apple Music, Spotify, or local audio playback).
pub fn now_playing(app: &AppHandle) -> String {
    #[cfg(target_os = "macos")]
    {
        if let Some(fields) = query_apple_music() {
            if !fields.first().map(|s| s.is_empty()).unwrap_or(true) {
                return format_stream_track(app, "Apple Music", &fields);
            }
        }
        if let Some(fields) = query_spotify() {
            if !fields.first().map(|s| s.is_empty()).unwrap_or(true) {
                return format_stream_track(app, "Spotify", &fields);
            }
        }
    }

    if let Some((track, elapsed_secs, looping)) = audio::current_track() {
        let loop_tag = if looping { "（循环中）" } else { "" };
        return format!(
            "先輩正在通过 Asumi 本地音频播放：「{}」（{}）{}，已播放 {}。\n\
             若想深入了解这首曲子的 BPM、调性、配器质感、高潮段落或尝试识曲，请调用 `asumi_music_analyze`。\n\n{SILENT_FOOTER}",
            track.name,
            track.file,
            loop_tag,
            fmt_mmss(elapsed_secs as f64),
        );
    }

    "先輩目前没有在 Apple Music、Spotify 或 Asumi 本地播放器中播放音乐。如果想一起听本地素材，可以先用 `asumi_audio_list` 查看曲目。".to_string()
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
                return Err("当前没有正在播放的本地音频，请传入 `name`（来自 `asumi_audio_list`）或音频文件绝对路径。".to_string());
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
}

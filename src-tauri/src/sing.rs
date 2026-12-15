//! AI singing & cover engine backed by the local/LAN `Asumi-RVC` service.
//!
//! Responsibilities:
//! * Persistent cover library under `<app_config_dir>/covers/` (`library.json` +
//!   cached `<id>_final.wav` & `<id>_vocal.wav`).
//! * Local pre-decode of compressed audio (`.m4a`/`.mp3`/`.flac`/`.ogg`/`.aac`)
//!   when `ffmpeg` or macOS `afconvert` is available (and `Asumi-RVC` also
//!   auto-decodes non-WAV uploads as a fallback).
//! * Async conversion worker (`POST /convert` -> poll `/status/<task_id>` ->
//!   download `/result/<file>`) via `curl --noproxy "*"` with live progress
//!   updates to the Singing Studio window and pet status capsule.
//! * Pure-Rust 20 Hz WAV vocal-RMS envelope extraction for transition-only pet
//!   lip-sync during playback (`0` silent, `1` singing, `2` sustained high note).
//! * Cross-platform playback (`afplay` on macOS, `MediaPlayer` on Windows)
//!   mutually exclusive with `audio.rs` and driving pet headphones + synced lyrics.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use crate::{audio, dialogs, music, pet, settings, sing_win, tts};

/// Supported audio extensions for drag-and-drop & file picker.
pub const AUDIO_EXTENSIONS: [&str; 7] = ["mp3", "m4a", "flac", "wav", "ogg", "aac", "aiff"];

const LIBRARY_FILE: &str = "library.json";
const ENVELOPE_HZ: f64 = 20.0;
const SING_PLAYBACK_TICK_MS: u64 = 250;

/// One persisted AI cover entry in `<app_config_dir>/covers/library.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverEntry {
    pub id: String,
    pub title: String,
    pub source_path: String,
    pub cache_key: String,
    pub model: String,
    pub pitch: i32,
    #[serde(default)]
    pub pitch_offset: f32,
    #[serde(default)]
    pub pitch_info: Option<String>,
    pub auto_pitch: bool,
    pub index_rate: f32,
    pub separate: bool,
    pub quality: String,
    /// Filename relative to `<covers_dir>`, e.g. `<id>_final.m4a` or `<id>_final.wav`.
    pub final_wav: String,
    /// Optional separated converted vocal filename relative to `<covers_dir>`.
    #[serde(default)]
    pub vocal_wav: Option<String>,
    pub duration_secs: f64,
    /// Legacy 20 Hz vocal-RMS envelope; skipped when empty to keep `library.json` compact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vocal_envelope: Vec<u8>,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RvcBackendHealth {
    pub ok: bool,
    pub url: String,
    pub models: Vec<String>,
    pub default_model: String,
    pub providers: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveJobState {
    pub running: bool,
    pub job_id: u64,
    pub title: String,
    pub stage: String,
    pub progress: u8,
    pub error: Option<String>,
    pub quality: String,
    pub pitch_info: Option<String>,
}

impl Default for ActiveJobState {
    fn default() -> Self {
        Self {
            running: false,
            job_id: 0,
            title: String::new(),
            stage: String::new(),
            progress: 0,
            error: None,
            quality: "fast".to_string(),
            pitch_info: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivePlaybackState {
    pub playing: bool,
    pub cover_id: String,
    pub title: String,
    pub vocal_only: bool,
    pub elapsed_secs: f64,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SingBootstrapPayload {
    pub theme: String,
    pub covers_dir: String,
    pub rvc_url: String,
    pub rvc_model: String,
    pub rvc_index_rate: f32,
    pub rvc_auto_pitch: bool,
    pub rvc_pitch: i32,
    pub rvc_separate: bool,
    pub rvc_quality: String,
    pub rvc_audio_format: String,
    pub drop_audio_to_sing: bool,
    pub library: Vec<CoverEntry>,
    pub job: ActiveJobState,
    pub playback: Option<ActivePlaybackState>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertRequest {
    pub source_path: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub pitch: Option<f32>,
    pub auto_pitch: Option<bool>,
    pub sync_bgm_pitch: Option<bool>,
    pub max_f0_hz: Option<f32>,
    pub protect: Option<f32>,
    pub index_rate: Option<f32>,
    pub separate: Option<bool>,
    pub quality: Option<String>,
    #[serde(default)]
    pub auto_play: bool,
    #[serde(default)]
    pub force: bool,
}

struct ActivePlayback {
    generation: u64,
    cover_id: String,
    title: String,
    vocal_only: bool,
    duration_secs: f64,
    started_at: Instant,
}

static COVERS_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static LIBRARY: Mutex<Vec<CoverEntry>> = Mutex::new(Vec::new());
static JOB_STATE: Mutex<Option<ActiveJobState>> = Mutex::new(None);
static JOB_SEQ: AtomicU64 = AtomicU64::new(0);
static JOB_CANCEL: AtomicBool = AtomicBool::new(false);
static LIBRARY_COMPRESSING: AtomicBool = AtomicBool::new(false);

static PLAYER: Mutex<Option<(u64, Child)>> = Mutex::new(None);
static PLAYBACK: Mutex<Option<ActivePlayback>> = Mutex::new(None);
static PLAY_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether a path has a supported audio extension for AI singing.
pub fn is_audio_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(|ext| AUDIO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Initialize the persistent covers directory and load `library.json`.
pub fn init(app: &AppHandle) {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| crate::paths::dev_repo_root().join(".asumi-cache"))
        .join("covers");
    let _ = std::fs::create_dir_all(&dir);
    let _ = app.asset_protocol_scope().allow_directory(&dir, true);

    if let Ok(mut guard) = COVERS_DIR.lock() {
        *guard = Some(dir.clone());
    }
    let loaded = load_library_from(&dir);
    let needs_migrate = loaded.iter().any(|e| {
        !e.vocal_envelope.is_empty()
            || e.final_wav.to_ascii_lowercase().ends_with(".wav")
            || e.vocal_wav
                .as_deref()
                .map(|v| v.to_ascii_lowercase().ends_with(".wav"))
                .unwrap_or(false)
    });
    if let Ok(mut guard) = LIBRARY.lock() {
        *guard = loaded;
    }

    if needs_migrate {
        let fmt = settings::get().rvc_audio_format;
        let app_handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            let _ = compress_existing_covers(Some(&app_handle), &fmt);
        });
    }
}

/// Clean up any active singing process and conversion job on exit.
pub fn shutdown() {
    JOB_CANCEL.store(true, Ordering::SeqCst);
    stop_quiet();
}

/// Resolved covers directory path.
pub fn covers_dir() -> PathBuf {
    if let Ok(guard) = COVERS_DIR.lock() {
        if let Some(dir) = guard.as_ref() {
            return dir.clone();
        }
    }
    crate::paths::dev_repo_root()
        .join(".asumi-cache")
        .join("covers")
}

fn load_library_from(dir: &Path) -> Vec<CoverEntry> {
    let path = dir.join(LIBRARY_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut entries = serde_json::from_str::<Vec<CoverEntry>>(&raw).unwrap_or_default();
    // Drop entries whose final WAV file was deleted externally.
    entries.retain(|e| dir.join(&e.final_wav).is_file());
    entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    entries
}

fn persist_library(dir: &Path, entries: &[CoverEntry]) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(LIBRARY_FILE);
    if let Ok(json_text) = serde_json::to_string_pretty(entries) {
        let tmp = dir.join(format!("{LIBRARY_FILE}.tmp"));
        if std::fs::write(&tmp, json_text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Snapshot of all persisted covers (newest first).
pub fn list_covers() -> Vec<CoverEntry> {
    LIBRARY
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Find a cover by exact id or case-insensitive title / substring.
pub fn find_cover(query: &str) -> Option<CoverEntry> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let list = list_covers();
    if let Some(exact) = list.iter().find(|c| c.id == q || c.title == q) {
        return Some(exact.clone());
    }
    let lower = q.to_lowercase();
    if let Some(ci) = list.iter().find(|c| c.title.to_lowercase() == lower) {
        return Some(ci.clone());
    }
    list.into_iter()
        .find(|c| c.title.to_lowercase().contains(&lower))
}

/// Whether Asumi is currently singing a cover track.
pub fn is_singing() -> bool {
    current_playback_state().is_some()
}

/// Active singing track state, if playing.
pub fn current_playback_state() -> Option<ActivePlaybackState> {
    let guard = PLAYBACK.lock().ok()?;
    let active = guard.as_ref()?;
    if PLAY_SEQ.load(Ordering::SeqCst) != active.generation {
        return None;
    }
    let elapsed = active.started_at.elapsed().as_secs_f64();
    Some(ActivePlaybackState {
        playing: true,
        cover_id: active.cover_id.clone(),
        title: active.title.clone(),
        vocal_only: active.vocal_only,
        elapsed_secs: elapsed.min(active.duration_secs.max(elapsed)),
        duration_secs: active.duration_secs,
    })
}

/// Current conversion job status.
pub fn current_job_state() -> ActiveJobState {
    JOB_STATE
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default()
}

fn set_job_state(app: &AppHandle, next: ActiveJobState) {
    if let Ok(mut guard) = JOB_STATE.lock() {
        *guard = Some(next.clone());
    }
    if next.running {
        pet::set_agent_status(
            app,
            &json!({
                "text": format!("翻唱制作中 · {} ({}%)", next.stage, next.progress),
                "ttlMs": 12_000,
            }),
        );
    } else {
        pet::set_agent_status(app, &json!({ "text": "" }));
    }
    sing_win::notify_update(app);
}

/// Deterministic cache key from source file metadata + conversion parameters.
#[allow(clippy::too_many_arguments)]
pub fn compute_cache_key(
    source_path: &Path,
    model: &str,
    pitch: f32,
    auto_pitch: bool,
    sync_bgm_pitch: bool,
    max_f0_hz: f32,
    protect: f32,
    index_rate: f32,
    separate: bool,
    quality: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_path.to_string_lossy().as_bytes());
    if let Ok(meta) = std::fs::metadata(source_path) {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified() {
            if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                hasher.update(dur.as_secs().to_le_bytes());
            }
        }
    }
    hasher.update(model.trim().as_bytes());
    hasher.update(((pitch * 10.0).round() as i32).to_le_bytes());
    hasher.update([u8::from(auto_pitch), u8::from(sync_bgm_pitch), u8::from(separate)]);
    hasher.update((max_f0_hz.round() as i32).to_le_bytes());
    hasher.update(((protect * 100.0).round() as i32).to_le_bytes());
    hasher.update(((index_rate * 100.0).round() as i32).to_le_bytes());
    hasher.update(quality.trim().as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..12])
}

/// Probe `GET <base_url>/health` on the configured Asumi-RVC backend.
pub fn rvc_health(base_url: &str) -> RvcBackendHealth {
    let clean_url = base_url.trim().trim_end_matches('/').to_string();
    if clean_url.is_empty() {
        return RvcBackendHealth {
            ok: false,
            url: clean_url,
            models: Vec::new(),
            default_model: String::new(),
            providers: Vec::new(),
            message: "未配置 Asumi-RVC 服务地址".to_string(),
        };
    }

    let endpoint = format!("{clean_url}/health");
    let output = crate::paths::curl_command()
        .args([
            "-sS",
            "--noproxy",
            "*",
            "--connect-timeout",
            "3",
            "--max-time",
            "5",
            &endpoint,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    let Ok(out) = output else {
        return RvcBackendHealth {
            ok: false,
            url: clean_url,
            models: Vec::new(),
            default_model: String::new(),
            providers: Vec::new(),
            message: "无法执行 curl 请求".to_string(),
        };
    };

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let message = if err.is_empty() {
            format!("无法连接到 {clean_url}")
        } else {
            format!("连接失败：{err}")
        };
        return RvcBackendHealth {
            ok: false,
            url: clean_url,
            models: Vec::new(),
            default_model: String::new(),
            providers: Vec::new(),
            message,
        };
    }

    let body = String::from_utf8_lossy(&out.stdout);
    let Ok(json_val) = serde_json::from_str::<Value>(&body) else {
        return RvcBackendHealth {
            ok: false,
            url: clean_url,
            models: Vec::new(),
            default_model: String::new(),
            providers: Vec::new(),
            message: "后端返回了非 JSON 响应".to_string(),
        };
    };

    let ok = json_val
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| json_val.get("status").and_then(Value::as_str) == Some("ok"));
    let models = json_val
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let default_model = json_val
        .get("default_model")
        .and_then(Value::as_str)
        .unwrap_or("asumi.pth")
        .to_string();
    let providers = json_val
        .get("ort_providers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let message = if ok {
        let accel = if providers.iter().any(|p| p.contains("Dml") || p.contains("CUDA")) {
            "GPU 加速在线"
        } else {
            "服务在线"
        };
        format!("{accel}（{} 个声模）", models.len())
    } else {
        "Asumi-RVC 服务状态异常".to_string()
    };

    RvcBackendHealth {
        ok,
        url: clean_url,
        models,
        default_model,
        providers,
        message,
    }
}

/// Pure-Rust RIFF/WAV parser that computes duration and a 20 Hz RMS envelope (`0..=255`).
///
/// Supports 16-bit PCM (`audio_format = 1` or `65534` with 16 bits) and
/// 32-bit IEEE float (`audio_format = 3` or `65534` with 32 bits), mono or multi-channel.
pub fn compute_wav_vocal_envelope(path: &Path) -> Result<(f64, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取 WAV 失败：{e}"))?;
    compute_wav_vocal_envelope_bytes(&bytes)
}

pub fn compute_wav_vocal_envelope_bytes(bytes: &[u8]) -> Result<(f64, Vec<u8>), String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("无效的 WAV 文件头".to_string());
    }

    let mut pos = 12usize;
    let mut audio_format: u16 = 0;
    let mut num_channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        let end = pos.saturating_add(chunk_size).min(bytes.len());
        let payload = &bytes[pos..end];

        if chunk_id == b"fmt " && payload.len() >= 16 {
            audio_format = u16::from_le_bytes([payload[0], payload[1]]);
            num_channels = u16::from_le_bytes([payload[2], payload[3]]);
            sample_rate = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            bits_per_sample = u16::from_le_bytes([payload[14], payload[15]]);
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
            break;
        }

        // RIFF chunks are word-aligned (padded to even byte boundary).
        let padded = chunk_size + (chunk_size & 1);
        pos = pos.saturating_add(padded);
    }

    let data = data_slice.ok_or_else(|| "WAV 文件缺少 data 块".to_string())?;
    if num_channels == 0 || sample_rate == 0 {
        return Err("WAV 文件缺少有效的 fmt 块".to_string());
    }

    let bytes_per_sample = (bits_per_sample / 8) as usize;
    let frame_bytes = bytes_per_sample.saturating_mul(num_channels as usize);
    if frame_bytes == 0 {
        return Err("不支持的 WAV 位深".to_string());
    }

    let is_pcm16 = (audio_format == 1 || audio_format == 65534) && bits_per_sample == 16;
    let is_float32 = (audio_format == 3 || audio_format == 65534) && bits_per_sample == 32;
    if !is_pcm16 && !is_float32 {
        return Err(format!(
            "暂不支持的 WAV 编码（format={audio_format}, bits={bits_per_sample}）"
        ));
    }

    let total_frames = data.len() / frame_bytes;
    let duration_secs = total_frames as f64 / sample_rate as f64;
    if total_frames == 0 {
        return Ok((0.0, Vec::new()));
    }

    let win_frames = ((sample_rate as f64 / ENVELOPE_HZ).round() as usize).max(1);
    let num_windows = (total_frames + win_frames - 1) / win_frames;
    let mut rms_values = Vec::with_capacity(num_windows);

    let ch = num_channels as usize;
    for w in 0..num_windows {
        let start_frame = w * win_frames;
        let end_frame = ((w + 1) * win_frames).min(total_frames);
        let mut sum_sq = 0.0_f64;
        let mut count = 0usize;

        for f in start_frame..end_frame {
            let base = f * frame_bytes;
            let mut mono = 0.0_f64;
            if is_pcm16 {
                for c in 0..ch {
                    let off = base + c * 2;
                    let s = i16::from_le_bytes([data[off], data[off + 1]]) as f64 / 32768.0;
                    mono += s;
                }
            } else {
                for c in 0..ch {
                    let off = base + c * 4;
                    let s = f32::from_le_bytes([
                        data[off],
                        data[off + 1],
                        data[off + 2],
                        data[off + 3],
                    ]) as f64;
                    if s.is_finite() {
                        mono += s.clamp(-1.0, 1.0);
                    }
                }
            }
            mono /= ch as f64;
            sum_sq += mono * mono;
            count += 1;
        }
        let rms = if count > 0 {
            (sum_sq / count as f64).sqrt()
        } else {
            0.0
        };
        rms_values.push(rms);
    }

    // Normalize against 95th-percentile RMS so quiet/loud masters animate consistently.
    let mut sorted = rms_values.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let p95_idx = ((sorted.len() as f64 * 0.95) as usize).min(sorted.len().saturating_sub(1));
    let ref_rms = sorted[p95_idx].max(0.02);

    let envelope: Vec<u8> = rms_values
        .into_iter()
        .map(|v| ((v / ref_rms).clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect();

    Ok((duration_secs, envelope))
}

/// Optional local pre-decode of non-WAV audio to 44.1kHz PCM16 WAV to minimize
/// remote decode overhead. Returns `(upload_path, optional_temp_file_to_delete)`.
fn maybe_predecode_to_wav(source: &Path) -> (PathBuf, Option<PathBuf>) {
    let is_wav = source
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false);
    if is_wav {
        return (source.to_path_buf(), None);
    }

    let tmp_wav = std::env::temp_dir().join(format!(
        "asumi-rvc-upload-{}.wav",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));

    // Prefer `ffmpeg` if available on PATH / standard locations.
    if let Some(ffmpeg) = music::resolve_ffmpeg_bin() {
        let ok = Command::new(ffmpeg)
            .args([
                "-y",
                "-i",
                &source.to_string_lossy(),
                "-ar",
                "44100",
                "-ac",
                "2",
                "-c:a",
                "pcm_s16le",
                &tmp_wav.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && tts::is_valid_wav_file(&tmp_wav) {
            return (tmp_wav.clone(), Some(tmp_wav));
        }
        let _ = std::fs::remove_file(&tmp_wav);
    }

    // macOS built-in `afconvert` handles `.m4a`/`.mp3`/`.aac`/`.aiff` with zero installs.
    #[cfg(target_os = "macos")]
    {
        let ok = Command::new("/usr/bin/afconvert")
            .args([
                "-f",
                "WAVE",
                "-d",
                "LEI16@44100",
                &source.to_string_lossy(),
                &tmp_wav.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && tts::is_valid_wav_file(&tmp_wav) {
            return (tmp_wav.clone(), Some(tmp_wav));
        }
        let _ = std::fs::remove_file(&tmp_wav);
    }

    // Fallback: upload original file directly; `Asumi-RVC` bridge auto-decodes via ffmpeg.
    (source.to_path_buf(), None)
}

fn translate_stage(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("separat") || lower.contains("mdx") || lower.contains("uvr") {
        "分离人声与伴奏".to_string()
    } else if lower.contains("rvc") || lower.contains("convert") || lower.contains("infer") {
        "あすみ声线转换".to_string()
    } else if lower.contains("pitch") || lower.contains("qc") || lower.contains("patch") {
        "精修音高与细节校准".to_string()
    } else if lower.contains("mix") || lower.contains("master") || lower.contains("merge") {
        "混音与母带合成".to_string()
    } else if lower.contains("queue") || lower.contains("pending") {
        "排队等待 GPU".to_string()
    } else if lower.contains("done") || lower.contains("complete") {
        "转换完成".to_string()
    } else if raw.trim().is_empty() {
        "推理中".to_string()
    } else {
        raw.trim().to_string()
    }
}

fn download_result_file(base_url: &str, filename: &str, dest: &Path) -> Result<(), String> {
    let encoded: String = form_urlencoded::byte_serialize(filename.as_bytes()).collect();
    let url = format!("{base_url}/result/{encoded}");
    let out = crate::paths::curl_command()
        .args([
            "-fsS",
            "--noproxy",
            "*",
            "--connect-timeout",
            "10",
            "--max-time",
            "180",
            "-o",
            &dest.to_string_lossy(),
            &url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("下载翻唱成品失败：{e}"))?;

    if !out.status.success() {
        let _ = std::fs::remove_file(dest);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("下载成品失败：{err}"));
    }
    if !tts::is_valid_wav_file(dest) {
        let _ = std::fs::remove_file(dest);
        return Err("下载到的翻唱音频不是有效的 WAV 文件".to_string());
    }
    Ok(())
}

/// Start a background AI cover conversion job (or immediately reuse a cached cover).
pub fn start_cover_job(app: AppHandle, req: ConvertRequest) -> Result<Value, String> {
    let source = PathBuf::from(req.source_path.trim());
    if !source.is_file() {
        return Err(format!("找不到音频文件：{}", source.display()));
    }

    let cfg = settings::get();
    let base_url = cfg.rvc_url.trim().trim_end_matches('/').to_string();
    if base_url.is_empty() {
        return Err("未配置 Asumi-RVC 服务地址，请在设置 → 音乐中填写".to_string());
    }

    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.rvc_model)
        .to_string();
    let auto_pitch = req.auto_pitch.unwrap_or(cfg.rvc_auto_pitch);
    let pitch = req
        .pitch
        .unwrap_or(cfg.rvc_pitch as f32)
        .clamp(-24.0, 24.0);
    let sync_bgm_pitch = req.sync_bgm_pitch.unwrap_or(true);
    let max_f0_hz = req.max_f0_hz.unwrap_or(460.0).clamp(280.0, 620.0);
    let protect = req.protect.unwrap_or(0.33).clamp(0.0, 0.5);
    let index_rate = req.index_rate.unwrap_or(cfg.rvc_index_rate).clamp(0.0, 1.0);
    let separate = req.separate.unwrap_or(cfg.rvc_separate);
    let quality = match req.quality.as_deref().unwrap_or(&cfg.rvc_quality) {
        "hq" => "hq".to_string(),
        _ => "fast".to_string(),
    };

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let stem = source
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("未命名歌曲");
            audio::normalize_nfc(stem)
        });

    let cache_key = compute_cache_key(
        &source,
        &model,
        pitch,
        auto_pitch,
        sync_bgm_pitch,
        max_f0_hz,
        protect,
        index_rate,
        separate,
        &quality,
    );

    // Check deterministic cache unless `force == true`.
    if !req.force {
        if let Some(cached) = list_covers().into_iter().find(|c| c.cache_key == cache_key) {
            if req.auto_play {
                let _ = play_cover(&app, &cached.id, false);
            }
            sing_win::notify_update(&app);
            return Ok(json!({
                "status": "cached",
                "cover": cached,
            }));
        }
    }

    // Prevent concurrent jobs.
    if current_job_state().running {
        return Err("当前已有一首翻唱正在制作中，请稍候或先取消当前任务".to_string());
    }

    let job_id = JOB_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    JOB_CANCEL.store(false, Ordering::SeqCst);

    set_job_state(
        &app,
        ActiveJobState {
            running: true,
            job_id,
            title: title.clone(),
            stage: "准备音频中".to_string(),
            progress: 5,
            error: None,
            quality: quality.clone(),
            pitch_info: None,
        },
    );

    let auto_play = req.auto_play;
    let worker_title = title.clone();
    std::thread::spawn(move || {
        let result = run_cover_worker(
            &app,
            job_id,
            &base_url,
            &source,
            &worker_title,
            &cache_key,
            &model,
            pitch,
            auto_pitch,
            sync_bgm_pitch,
            max_f0_hz,
            protect,
            index_rate,
            separate,
            &quality,
        );

        match result {
            Ok(entry) => {
                set_job_state(
                    &app,
                    ActiveJobState {
                        running: false,
                        job_id,
                        title: entry.title.clone(),
                        stage: "转换完成".to_string(),
                        progress: 100,
                        error: None,
                        quality: entry.quality.clone(),
                        pitch_info: entry.pitch_info.clone(),
                    },
                );
                if auto_play {
                    let _ = play_cover(&app, &entry.id, false);
                } else {
                    pet::set_emotion(&app, "glad");
                    pet::say_pair(
                        &app,
                        &format!("「{}」的翻唱准备好啦，先輩要听听看吗……？", entry.title),
                        &format!("「{}」のカバーができたよ、先輩……聴いてみる？", entry.title),
                    );
                    pet::speech_done(&app);
                }
            }
            Err(err) => {
                let cancelled = JOB_CANCEL.load(Ordering::SeqCst);
                set_job_state(
                    &app,
                    ActiveJobState {
                        running: false,
                        job_id,
                        title: worker_title.clone(),
                        stage: if cancelled { "已取消".to_string() } else { "失败".to_string() },
                        progress: 0,
                        error: if cancelled { None } else { Some(err.clone()) },
                        quality,
                        pitch_info: None,
                    },
                );
                if !cancelled {
                    eprintln!("[asumi] sing convert failed: {err}");
                }
            }
        }
    });

    Ok(json!({
        "status": "started",
        "jobId": job_id,
        "title": title,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_cover_worker(
    app: &AppHandle,
    job_id: u64,
    base_url: &str,
    source: &Path,
    title: &str,
    cache_key: &str,
    model: &str,
    pitch: f32,
    auto_pitch: bool,
    sync_bgm_pitch: bool,
    max_f0_hz: f32,
    protect: f32,
    index_rate: f32,
    separate: bool,
    quality: &str,
) -> Result<CoverEntry, String> {
    let check_cancel = || -> Result<(), String> {
        if JOB_CANCEL.load(Ordering::SeqCst) {
            Err("任务已取消".to_string())
        } else {
            Ok(())
        }
    };

    check_cancel()?;
    let (upload_path, temp_guard) = maybe_predecode_to_wav(source);
    struct TempCleanup(Option<PathBuf>);
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let _cleanup = TempCleanup(temp_guard);

    check_cancel()?;
    set_job_state(
        app,
        ActiveJobState {
            running: true,
            job_id,
            title: title.to_string(),
            stage: "上传音频至 Asumi-RVC".to_string(),
            progress: 12,
            error: None,
            quality: quality.to_string(),
            pitch_info: None,
        },
    );

    let convert_url = format!("{base_url}/convert");
    let file_form = format!("audio=@{}", upload_path.to_string_lossy());
    let model_form = format!("model={model}");
    let pitch_form = format!("pitch={pitch:.1}");
    let auto_pitch_form = format!("auto_pitch={}", if auto_pitch { "true" } else { "false" });
    let sync_bgm_form = format!(
        "sync_bgm_pitch={}",
        if sync_bgm_pitch { "true" } else { "false" }
    );
    let max_f0_form = format!("max_f0_hz={max_f0_hz:.0}");
    let protect_form = format!("protect={protect:.2}");
    let index_form = format!("index_rate={index_rate:.2}");
    let separate_form = format!("separate={}", if separate { "true" } else { "false" });
    let quality_form = format!("quality={quality}");

    let post_out = crate::paths::curl_command()
        .args([
            "-sS",
            "--noproxy",
            "*",
            "--connect-timeout",
            "10",
            "--max-time",
            "180",
            "-X",
            "POST",
            "-F",
            &file_form,
            "-F",
            &model_form,
            "-F",
            &pitch_form,
            "-F",
            &auto_pitch_form,
            "-F",
            &sync_bgm_form,
            "-F",
            &max_f0_form,
            "-F",
            &protect_form,
            "-F",
            &index_form,
            "-F",
            &separate_form,
            "-F",
            &quality_form,
            &convert_url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("提交翻唱任务失败：{e}"))?;

    if !post_out.status.success() {
        let err = String::from_utf8_lossy(&post_out.stderr).trim().to_string();
        return Err(format!("无法提交到 Asumi-RVC：{err}"));
    }

    let post_body = String::from_utf8_lossy(&post_out.stdout);
    let post_json: Value = serde_json::from_str(&post_body)
        .map_err(|e| format!("Asumi-RVC 返回异常：{e}（{}）", post_body.trim()))?;
    if let Some(err) = post_json.get("error").and_then(Value::as_str) {
        return Err(format!("Asumi-RVC 拒绝任务：{err}"));
    }
    let task_id = post_json
        .get("task_id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Asumi-RVC 未返回 task_id（{}）", post_body.trim()))?
        .to_string();

    // Poll `/status/<task_id>` until done/error/cancelled (timeout 18 minutes for long HQ tracks).
    let poll_started = Instant::now();
    let max_wait = Duration::from_secs(18 * 60);
    let status_url = format!("{base_url}/status/{task_id}");

    let mut latest_pitch_info: Option<String> = None;
    let (result_file, vocal_file) = loop {
        check_cancel()?;
        if poll_started.elapsed() > max_wait {
            return Err("翻唱推理超时（超过 18 分钟）".to_string());
        }

        std::thread::sleep(Duration::from_millis(1500));
        check_cancel()?;

        let poll_out = crate::paths::curl_command()
            .args([
                "-sS",
                "--noproxy",
                "*",
                "--connect-timeout",
                "5",
                "--max-time",
                "15",
                &status_url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();

        let Ok(out) = poll_out else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let Ok(st) = serde_json::from_slice::<Value>(&out.stdout) else {
            continue;
        };

        let status_str = st.get("status").and_then(Value::as_str).unwrap_or("");
        if let Some(pi) = st.get("pitch_info").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            latest_pitch_info = Some(pi.to_string());
        }
        let stage_raw = st
            .get("stage")
            .and_then(Value::as_str)
            .or_else(|| st.get("message").and_then(Value::as_str))
            .unwrap_or(status_str);
        let progress = st
            .get("progress")
            .and_then(Value::as_f64)
            .map(|p| {
                let scaled = if p <= 1.0 && p > 0.0 { p * 100.0 } else { p };
                scaled.clamp(15.0, 95.0).round() as u8
            })
            .unwrap_or(50);

        if status_str == "done" || status_str == "completed" {
            let final_name = st
                .get("file")
                .and_then(Value::as_str)
                .or_else(|| st.get("result_file").and_then(Value::as_str))
                .or_else(|| st.get("output_file").and_then(Value::as_str))
                .or_else(|| st.pointer("/result/result_file").and_then(Value::as_str))
                .or_else(|| st.pointer("/result/output_file").and_then(Value::as_str))
                .or_else(|| st.pointer("/result/final_file").and_then(Value::as_str))
                .map(str::to_string)
                .ok_or_else(|| format!("任务完成但未返回成品文件名（{st}）"))?;
            let vocal_name = st
                .get("asumi_vocal")
                .and_then(Value::as_str)
                .or_else(|| st.get("vocal").and_then(Value::as_str))
                .or_else(|| st.get("vocal_file").and_then(Value::as_str))
                .or_else(|| st.pointer("/result/vocal_file").and_then(Value::as_str))
                .map(str::to_string);
            break (final_name, vocal_name);
        }

        if status_str == "error" || status_str == "failed" {
            let err = st
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("远程推理发生未知错误");
            return Err(format!("翻唱失败：{err}"));
        }

        set_job_state(
            app,
            ActiveJobState {
                running: true,
                job_id,
                title: title.to_string(),
                stage: translate_stage(stage_raw),
                progress,
                error: None,
                quality: quality.to_string(),
                pitch_info: latest_pitch_info.clone(),
            },
        );
    };

    check_cancel()?;
    set_job_state(
        app,
        ActiveJobState {
            running: true,
            job_id,
            title: title.to_string(),
            stage: "下载翻唱成品".to_string(),
            progress: 96,
            error: None,
            quality: quality.to_string(),
            pitch_info: latest_pitch_info.clone(),
        },
    );

    let dir = covers_dir();
    let _ = std::fs::create_dir_all(&dir);
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut id_hasher = DefaultHasher::new();
    cache_key.hash(&mut id_hasher);
    now_secs.hash(&mut id_hasher);
    let cover_id = format!("cover_{:012x}", id_hasher.finish() & 0xffff_ffff_ffff);

    let final_wav_name = format!("{cover_id}_final.wav");
    let final_wav_path = dir.join(&final_wav_name);
    download_result_file(base_url, &result_file, &final_wav_path)?;

    let mut vocal_wav_name: Option<String> = None;
    let mut envelope_source = final_wav_path.clone();
    if let Some(vf) = vocal_file.as_deref().filter(|s| !s.trim().is_empty()) {
        let vname = format!("{cover_id}_vocal.wav");
        let vpath = dir.join(&vname);
        if download_result_file(base_url, vf, &vpath).is_ok() {
            vocal_wav_name = Some(vname);
            envelope_source = vpath;
        }
    }

    let (duration_secs, _) = compute_wav_vocal_envelope(&envelope_source)
        .or_else(|_| compute_wav_vocal_envelope(&final_wav_path))
        .unwrap_or_else(|_| (0.0, Vec::new()));

    let target_fmt = settings::get().rvc_audio_format;
    let final_stored_path = compress_wav_file(&final_wav_path, &target_fmt, 256);
    let final_stored_name = final_stored_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .unwrap_or(final_wav_name);

    let vocal_stored_name = vocal_wav_name.map(|vname| {
        let vpath = dir.join(&vname);
        let compressed = compress_wav_file(&vpath, &target_fmt, 160);
        compressed
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .unwrap_or(vname)
    });

    let entry = CoverEntry {
        id: cover_id,
        title: title.to_string(),
        source_path: source.to_string_lossy().to_string(),
        cache_key: cache_key.to_string(),
        model: model.to_string(),
        pitch: pitch.round() as i32,
        pitch_offset: pitch,
        pitch_info: latest_pitch_info,
        auto_pitch,
        index_rate,
        separate,
        quality: quality.to_string(),
        final_wav: final_stored_name,
        vocal_wav: vocal_stored_name,
        duration_secs,
        vocal_envelope: Vec::new(),
        created_at: now_secs,
    };

    if let Ok(mut guard) = LIBRARY.lock() {
        guard.retain(|c| c.cache_key != entry.cache_key);
        guard.insert(0, entry.clone());
        persist_library(&dir, &guard);
    }

    Ok(entry)
}

/// Cancel the active conversion job if one is running.
pub fn cancel_job(app: &AppHandle) {
    JOB_CANCEL.store(true, Ordering::SeqCst);
    let mut st = current_job_state();
    if st.running {
        st.running = false;
        st.stage = "已取消".to_string();
        set_job_state(app, st);
    }
}

fn kill_active_player() {
    if let Ok(mut guard) = PLAYER.lock() {
        if let Some((_, mut child)) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Stop singing without touching the pet's UI state (used when `audio.rs` takes over).
pub fn stop_quiet() {
    PLAY_SEQ.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut guard) = PLAYBACK.lock() {
        *guard = None;
    }
    kill_active_player();
}

/// Stop singing and restore pet headphones/mouth/lyrics state.
pub fn stop(app: &AppHandle) {
    let was_playing = is_singing();
    stop_quiet();
    if was_playing {
        pet::set_singing(app, false, "");
        pet::set_lyrics(app, &json!({ "playing": false }));
        crate::tray::refresh(app);
        sing_win::notify_update(app);
    }
}

/// Play a persisted cover on the desktop pet with headphones, vocal-RMS lip-sync, and lyrics.
pub fn play_cover(app: &AppHandle, id_or_query: &str, vocal_only: bool) -> Result<CoverEntry, String> {
    let cover = find_cover(id_or_query)
        .ok_or_else(|| format!("翻唱库中找不到「{id_or_query}」"))?;

    let dir = covers_dir();
    let wav_name = if vocal_only {
        cover.vocal_wav.as_deref().unwrap_or(&cover.final_wav)
    } else {
        &cover.final_wav
    };
    let wav_path = dir.join(wav_name);
    if !wav_path.is_file() {
        return Err(format!("找不到翻唱音频文件：{}", wav_path.display()));
    }

    // Mutually exclusive with local ambient audio playback.
    audio::stop();

    let generation = PLAY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    kill_active_player();

    let started_at = Instant::now();
    if let Ok(mut guard) = PLAYBACK.lock() {
        *guard = Some(ActivePlayback {
            generation,
            cover_id: cover.id.clone(),
            title: cover.title.clone(),
            vocal_only,
            duration_secs: cover.duration_secs,
            started_at,
        });
    }

    let vol = settings::get().audio_volume.clamp(0.05, 2.0);
    pet::set_singing(app, true, &cover.title);
    crate::tray::refresh(app);
    sing_win::notify_update(app);

    let handle = app.clone();
    let title = cover.title.clone();
    let source_path = cover.source_path.clone();
    let duration_secs = cover.duration_secs;

    std::thread::spawn(move || {
        sing_playback_worker(
            &handle,
            generation,
            &wav_path,
            vol,
            &title,
            &source_path,
            duration_secs,
        );
    });

    Ok(cover)
}

#[allow(clippy::too_many_arguments)]
fn sing_playback_worker(
    app: &AppHandle,
    generation: u64,
    wav_path: &Path,
    volume: f32,
    title: &str,
    source_path: &str,
    duration_secs: f64,
) {
    let child = spawn_platform_player(wav_path, volume);
    let Ok(child) = child else {
        eprintln!("[asumi] sing player failed to start for {}", wav_path.display());
        cleanup_finished_singing(app, generation);
        return;
    };

    if let Ok(mut guard) = PLAYER.lock() {
        if PLAY_SEQ.load(Ordering::SeqCst) != generation {
            let mut stale = child;
            let _ = stale.kill();
            let _ = stale.wait();
            return;
        }
        *guard = Some((generation, child));
    }

    // Best-effort synced lyrics lookup (local `.lrc`/`.lrcx` sidecar or cached LRCLIB).
    let lrc_lines = if settings::get().desktop_lyrics {
        music::lookup_synced_lyrics_for_sing(app, title, source_path, duration_secs)
    } else {
        Vec::new()
    };

    let started = Instant::now();
    let mut last_lyric = String::new();
    let mut last_ui_notify = Instant::now();

    loop {
        std::thread::sleep(Duration::from_millis(SING_PLAYBACK_TICK_MS));
        if PLAY_SEQ.load(Ordering::SeqCst) != generation {
            return;
        }

        // Check if platform player process exited.
        let finished = {
            let Ok(mut guard) = PLAYER.lock() else {
                return;
            };
            match guard.as_mut() {
                Some((g, child)) if *g == generation => match child.try_wait() {
                    Ok(Some(_)) => {
                        *guard = None;
                        true
                    }
                    Ok(None) => false,
                    Err(_) => {
                        *guard = None;
                        true
                    }
                },
                _ => return,
            }
        };
        if finished {
            break;
        }

        let elapsed = started.elapsed().as_secs_f64();

        // Synced desktop lyrics capsule.
        if !lrc_lines.is_empty() && settings::get().desktop_lyrics {
            let active_line = music::active_lyric_at(&lrc_lines, elapsed)
                .unwrap_or_else(|| format!("♪ {title}"));
            if active_line != last_lyric {
                last_lyric = active_line.clone();
                pet::set_lyrics(
                    app,
                    &json!({
                        "playing": true,
                        "title": title,
                        "artist": "錦 あすみ (AI 翻唱)",
                        "line": active_line,
                    }),
                );
            }
        }

        // Refresh Singing Studio progress bar once per second.
        if last_ui_notify.elapsed() >= Duration::from_secs(1) {
            last_ui_notify = Instant::now();
            sing_win::notify_update(app);
        }
    }

    cleanup_finished_singing(app, generation);
}

fn cleanup_finished_singing(app: &AppHandle, generation: u64) {
    let mut cleared = false;
    if let Ok(mut guard) = PLAYBACK.lock() {
        if guard.as_ref().map(|a| a.generation) == Some(generation) {
            *guard = None;
            cleared = true;
        }
    }
    if cleared {
        pet::set_singing(app, false, "");
        pet::set_lyrics(app, &json!({ "playing": false }));
        crate::tray::refresh(app);
        sing_win::notify_update(app);
    }
}

#[cfg(target_os = "macos")]
fn spawn_platform_player(path: &Path, volume: f32) -> std::io::Result<Child> {
    Command::new("/usr/bin/afplay")
        .arg("-v")
        .arg(format!("{volume:.2}"))
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(target_os = "windows")]
fn spawn_platform_player(path: &Path, volume: f32) -> std::io::Result<Child> {
    let script = r#"
Add-Type -AssemblyName PresentationCore
$player = New-Object System.Windows.Media.MediaPlayer
$uri = [Uri]::new($env:ASUMI_AUDIO_PATH)
$player.Open($uri)
$player.Volume = [Math]::Max(0.0, [Math]::Min(1.0, [double]$env:ASUMI_AUDIO_VOL))
$timeout = [DateTime]::UtcNow.AddSeconds(5)
while (-not $player.NaturalDuration.HasTimeSpan -and [DateTime]::UtcNow -lt $timeout) {
    Start-Sleep -Milliseconds 40
}
$player.Play()
if ($player.NaturalDuration.HasTimeSpan) {
    $dur = $player.NaturalDuration.TimeSpan.TotalMilliseconds
    $elapsed = 0
    while ($elapsed -lt $dur + 200) {
        Start-Sleep -Milliseconds 120
        $elapsed += 120
        if ($player.Position.TotalMilliseconds -ge $dur - 60) { break }
    }
} else {
    Start-Sleep -Seconds 3
}
$player.Stop()
$player.Close()
"#;
    crate::paths::powershell_command()
        .args(["-Sta", "-Command", script])
        .env("ASUMI_AUDIO_PATH", path)
        .env("ASUMI_AUDIO_VOL", format!("{:.2}", volume.clamp(0.0, 1.0)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn spawn_platform_player(_path: &Path, _volume: f32) -> std::io::Result<Child> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "playback unsupported on this platform",
    ))
}

/// Delete a persisted cover from disk and `library.json`.
pub fn delete_cover(app: &AppHandle, id: &str) -> Result<(), String> {
    if current_playback_state().map(|p| p.cover_id == id).unwrap_or(false) {
        stop(app);
    }
    let dir = covers_dir();
    let mut removed: Option<CoverEntry> = None;
    if let Ok(mut guard) = LIBRARY.lock() {
        if let Some(pos) = guard.iter().position(|c| c.id == id) {
            removed = Some(guard.remove(pos));
            persist_library(&dir, &guard);
        }
    }
    if let Some(entry) = removed {
        let _ = std::fs::remove_file(dir.join(&entry.final_wav));
        if let Some(vf) = entry.vocal_wav {
            let _ = std::fs::remove_file(dir.join(vf));
        }
        sing_win::notify_update(app);
        Ok(())
    } else {
        Err("未找到该翻唱记录".to_string())
    }
}

/// Compress a freshly downloaded WAV cover file into the requested storage format
/// (`m4a` AAC or `flac` lossless). Deletes the original `.wav` only after verifying
/// the compressed output is valid; falls back to returning `wav_path` on any error.
pub fn compress_wav_file(wav_path: &Path, target_fmt: &str, bitrate_kbps: u32) -> PathBuf {
    let fmt = target_fmt.trim().to_ascii_lowercase();
    if fmt == "wav" || !wav_path.is_file() {
        return wav_path.to_path_buf();
    }
    if fmt != "m4a" && fmt != "flac" {
        return wav_path.to_path_buf();
    }

    let parent = wav_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = wav_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("cover");
    let target = parent.join(format!("{stem}.{fmt}"));
    let tmp = parent.join(format!(".tmp_{stem}.{fmt}"));
    let _ = std::fs::remove_file(&tmp);

    let mut encoded = false;
    if let Some(ffmpeg) = music::resolve_ffmpeg_bin() {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-i", &wav_path.to_string_lossy()]);
        if fmt == "m4a" {
            cmd.args([
                "-c:a",
                "aac",
                "-b:a",
                &format!("{bitrate_kbps}k"),
                "-movflags",
                "+faststart",
            ]);
        } else {
            cmd.args(["-c:a", "flac", "-compression_level", "8"]);
        }
        cmd.arg(&tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        encoded = cmd.status().map(|s| s.success()).unwrap_or(false);
    }

    #[cfg(target_os = "macos")]
    if !encoded && fmt == "m4a" {
        let bitrate_bps = bitrate_kbps.saturating_mul(1000).to_string();
        encoded = Command::new("/usr/bin/afconvert")
            .args([
                "-f",
                "m4af",
                "-d",
                "aac",
                "-b",
                &bitrate_bps,
                &wav_path.to_string_lossy(),
                &tmp.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    }

    let ok_size = std::fs::metadata(&tmp).map(|m| m.len() > 256).unwrap_or(false);
    if encoded && ok_size && std::fs::rename(&tmp, &target).is_ok() {
        if target != wav_path {
            let _ = std::fs::remove_file(wav_path);
        }
        return target;
    }
    let _ = std::fs::remove_file(&tmp);
    wav_path.to_path_buf()
}

/// Transcode an existing cover file to a different audio extension during export.
fn transcode_audio_for_export(src: &Path, dest: &Path) -> Result<(), String> {
    let dest_ext = dest
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if let Some(ffmpeg) = music::resolve_ffmpeg_bin() {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-y", "-i", &src.to_string_lossy()]);
        match dest_ext.as_str() {
            "m4a" => {
                cmd.args(["-c:a", "aac", "-b:a", "256k", "-movflags", "+faststart"]);
            }
            "flac" => {
                cmd.args(["-c:a", "flac", "-compression_level", "8"]);
            }
            "wav" => {
                cmd.args(["-c:a", "pcm_s16le"]);
            }
            _ => {}
        }
        let ok = cmd
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && dest.is_file() {
            return Ok(());
        }
    }

    #[cfg(target_os = "macos")]
    if matches!(dest_ext.as_str(), "wav" | "m4a") {
        let mut cmd = Command::new("/usr/bin/afconvert");
        if dest_ext == "wav" {
            cmd.args(["-f", "WAVE", "-d", "LEI16@44100"]);
        } else {
            cmd.args(["-f", "m4af", "-d", "aac", "-b", "256000"]);
        }
        let ok = cmd
            .arg(src)
            .arg(dest)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok && dest.is_file() {
            return Ok(());
        }
    }

    std::fs::copy(src, dest)
        .map(|_| ())
        .map_err(|e| format!("导出失败：{e}"))
}

/// Compress existing `.wav` files in the cover library into `target_fmt` (`m4a` / `flac`)
/// and strip legacy `vocal_envelope` arrays from `library.json`.
pub fn compress_existing_covers(app: Option<&AppHandle>, target_fmt: &str) -> Result<Value, String> {
    if LIBRARY_COMPRESSING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Ok(json!({
            "converted": 0,
            "savedBytes": 0,
            "busy": true,
            "format": target_fmt,
        }));
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            LIBRARY_COMPRESSING.store(false, Ordering::SeqCst);
        }
    }
    let _guard = Guard;

    let fmt = target_fmt.trim().to_ascii_lowercase();
    let do_audio = matches!(fmt.as_str(), "m4a" | "flac");
    let dir = covers_dir();
    let playing_id = current_playback_state()
        .filter(|p| p.playing)
        .map(|p| p.cover_id);

    let snapshot = list_covers();
    let mut converted_files: usize = 0;
    let mut saved_bytes: u64 = 0;
    let mut any_changed = false;

    for entry in snapshot {
        if playing_id.as_deref() == Some(entry.id.as_str()) {
            continue;
        }
        let mut new_final = entry.final_wav.clone();
        let mut new_vocal = entry.vocal_wav.clone();
        let had_envelope = !entry.vocal_envelope.is_empty();
        let mut entry_changed = had_envelope;

        if do_audio && entry.final_wav.to_ascii_lowercase().ends_with(".wav") {
            let p = dir.join(&entry.final_wav);
            let before = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            let out = compress_wav_file(&p, &fmt, 256);
            if out != p {
                let after = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                saved_bytes = saved_bytes.saturating_add(before.saturating_sub(after));
                if let Some(name) = out.file_name().and_then(|s| s.to_str()) {
                    new_final = name.to_string();
                    converted_files += 1;
                    entry_changed = true;
                }
            }
        }

        if do_audio {
            if let Some(ref vf) = entry.vocal_wav {
                if vf.to_ascii_lowercase().ends_with(".wav") {
                    let p = dir.join(vf);
                    let before = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                    let out = compress_wav_file(&p, &fmt, 160);
                    if out != p {
                        let after = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                        saved_bytes = saved_bytes.saturating_add(before.saturating_sub(after));
                        if let Some(name) = out.file_name().and_then(|s| s.to_str()) {
                            new_vocal = Some(name.to_string());
                            converted_files += 1;
                            entry_changed = true;
                        }
                    }
                }
            }
        }

        if entry_changed {
            any_changed = true;
            if let Ok(mut guard) = LIBRARY.lock() {
                if let Some(item) = guard.iter_mut().find(|c| c.id == entry.id) {
                    item.final_wav = new_final;
                    item.vocal_wav = new_vocal;
                    item.vocal_envelope.clear();
                }
                persist_library(&dir, &guard);
            }
        }
    }

    if any_changed {
        if let Some(app_handle) = app {
            sing_win::notify_update(app_handle);
        }
    }

    Ok(json!({
        "converted": converted_files,
        "savedBytes": saved_bytes,
        "format": fmt,
    }))
}

/// Export a cover audio file to a user-chosen destination path.
pub fn export_cover(id: &str, vocal_only: bool) -> Result<Option<String>, String> {
    let cover = find_cover(id).ok_or_else(|| "未找到该翻唱记录".to_string())?;
    let dir = covers_dir();
    let file_name = if vocal_only {
        cover.vocal_wav.as_deref().unwrap_or(&cover.final_wav)
    } else {
        &cover.final_wav
    };
    let src = dir.join(file_name);
    if !src.is_file() {
        return Err("源文件已不存在".to_string());
    }
    let src_ext = src
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "wav".to_string());
    let suffix = if vocal_only {
        format!("_asumi_vocal.{src_ext}")
    } else {
        format!("_asumi_cover.{src_ext}")
    };
    let default_name = format!("{}{suffix}", cover.title);
    let filter = match src_ext.as_str() {
        "m4a" => "M4A 音频 (*.m4a)|*.m4a|WAV 音频 (*.wav)|*.wav|FLAC 无损 (*.flac)|*.flac|所有文件 (*.*)|*.*",
        "flac" => "FLAC 无损 (*.flac)|*.flac|M4A 音频 (*.m4a)|*.m4a|WAV 音频 (*.wav)|*.wav|所有文件 (*.*)|*.*",
        _ => "WAV 音频 (*.wav)|*.wav|M4A 音频 (*.m4a)|*.m4a|FLAC 无损 (*.flac)|*.flac|所有文件 (*.*)|*.*",
    };
    let Some(dest) = dialogs::pick_save_file("导出あすみ翻唱音频", &default_name, filter)? else {
        return Ok(None);
    };
    let dest_ext = dest
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| src_ext.clone());
    if dest_ext == src_ext {
        std::fs::copy(&src, &dest).map_err(|e| format!("导出失败：{e}"))?;
    } else {
        transcode_audio_for_export(&src, &dest)?;
    }
    Ok(Some(dest.to_string_lossy().to_string()))
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn sing_bootstrap() -> SingBootstrapPayload {
    let cfg = settings::get();
    SingBootstrapPayload {
        theme: cfg.settings_theme,
        covers_dir: covers_dir().to_string_lossy().to_string(),
        rvc_url: cfg.rvc_url,
        rvc_model: cfg.rvc_model,
        rvc_index_rate: cfg.rvc_index_rate,
        rvc_auto_pitch: cfg.rvc_auto_pitch,
        rvc_pitch: cfg.rvc_pitch,
        rvc_separate: cfg.rvc_separate,
        rvc_quality: cfg.rvc_quality,
        rvc_audio_format: cfg.rvc_audio_format,
        drop_audio_to_sing: cfg.drop_audio_to_sing,
        library: list_covers(),
        job: current_job_state(),
        playback: current_playback_state(),
    }
}

#[tauri::command]
pub fn sing_probe_backend(url: Option<String>) -> RvcBackendHealth {
    let target = url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| settings::get().rvc_url);
    rvc_health(&target)
}

#[tauri::command]
pub fn sing_pick_audio() -> Result<Option<String>, String> {
    let picked = dialogs::pick_open_file(
        "选择要让あすみ翻唱的歌曲",
        "音频文件 (*.mp3;*.m4a;*.flac;*.wav;*.ogg;*.aac;*.aiff)|*.mp3;*.m4a;*.flac;*.wav;*.ogg;*.aac;*.aiff|所有文件 (*.*)|*.*",
    )?;
    Ok(picked.map(|p| p.to_string_lossy().to_string()))
}

#[tauri::command]
pub fn sing_start_convert(app: AppHandle, req: ConvertRequest) -> Result<Value, String> {
    start_cover_job(app, req)
}

#[tauri::command]
pub fn sing_cancel_job(app: AppHandle) {
    cancel_job(&app);
}

#[tauri::command]
pub fn sing_play(app: AppHandle, id: String, vocal_only: Option<bool>) -> Result<CoverEntry, String> {
    play_cover(&app, &id, vocal_only.unwrap_or(false))
}

#[tauri::command]
pub fn sing_stop(app: AppHandle) {
    stop(&app);
}

#[tauri::command]
pub fn sing_delete_cover(app: AppHandle, id: String) -> Result<(), String> {
    delete_cover(&app, &id)
}

#[tauri::command]
pub fn sing_export_cover(id: String, vocal_only: Option<bool>) -> Result<Option<String>, String> {
    export_cover(&id, vocal_only.unwrap_or(false))
}

#[tauri::command]
pub fn sing_compress_library(app: AppHandle) -> Result<Value, String> {
    let cfg = settings::get();
    let fmt = if cfg.rvc_audio_format == "wav" {
        "m4a"
    } else {
        cfg.rvc_audio_format.as_str()
    };
    compress_existing_covers(Some(&app), fmt)
}

#[tauri::command]
pub fn sing_open_covers_dir() -> Result<(), String> {
    let dir = covers_dir();
    let _ = std::fs::create_dir_all(&dir);
    crate::paths::open_path_or_url(&dir.to_string_lossy());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pcm16_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let riff_len = 36 + data_len;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn parses_pcm16_wav_and_quantizes_vocal_envelope() {
        // 0.5s silence + 0.5s full-scale square wave at 4000 Hz => 20 frames (20 Hz).
        let sr = 4000u32;
        let mut samples = vec![0i16; 2000];
        samples.extend(std::iter::repeat_n(16384i16, 2000));
        let wav = make_pcm16_wav(sr, &samples);

        let (dur, env) = compute_wav_vocal_envelope_bytes(&wav).expect("valid wav");
        assert!((dur - 1.0).abs() < 0.01);
        assert_eq!(env.len(), 20);
        // First half silent, second half high energy.
        assert!(env[..10].iter().all(|&v| v == 0));
        assert!(env[10..].iter().all(|&v| v >= 240));
    }

    #[test]
    fn cache_key_is_deterministic_and_sensitive_to_quality() {
        let p = Path::new("/tmp/nonexistent-asumi-test.m4a");
        let k1 = compute_cache_key(p, "asumi.pth", 0.0, true, true, 460.0, 0.33, 0.75, true, "fast");
        let k2 = compute_cache_key(p, "asumi.pth", 0.0, true, true, 460.0, 0.33, 0.75, true, "fast");
        let k3 = compute_cache_key(p, "asumi.pth", 0.0, true, true, 460.0, 0.33, 0.75, true, "hq");
        let k4 = compute_cache_key(p, "asumi.pth", -1.5, true, true, 460.0, 0.33, 0.75, true, "fast");
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert_eq!(k1.len(), 24);
    }

    #[test]
    fn detects_audio_extensions_case_insensitively() {
        assert!(is_audio_path("/Users/test/song.M4A"));
        assert!(is_audio_path("track.flac"));
        assert!(!is_audio_path("notes.pdf"));
    }

    #[test]
    fn skips_empty_vocal_envelope_in_json_and_compresses_wav_when_encoder_present() {
        let entry = CoverEntry {
            id: "cover_test".to_string(),
            title: "Test".to_string(),
            source_path: "/tmp/a.mp3".to_string(),
            cache_key: "abc".to_string(),
            model: "asumi.pth".to_string(),
            pitch: 0,
            pitch_offset: 0.0,
            pitch_info: None,
            auto_pitch: true,
            index_rate: 0.75,
            separate: true,
            quality: "fast".to_string(),
            final_wav: "cover_test_final.m4a".to_string(),
            vocal_wav: None,
            duration_secs: 1.0,
            vocal_envelope: Vec::new(),
            created_at: 1,
        };
        let serialized = serde_json::to_string(&entry).expect("serialize");
        assert!(
            !serialized.contains("vocalEnvelope"),
            "empty vocal_envelope should be omitted from library.json"
        );

        let tmp_dir = std::env::temp_dir().join(format!(
            "asumi-sing-compress-test-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let wav_path = tmp_dir.join("tone_final.wav");
        // 1 second of 440 Hz sine wave at 44100 Hz.
        let sr = 44100u32;
        let samples: Vec<i16> = (0..sr)
            .map(|i| {
                let t = i as f64 / sr as f64;
                ((t * 440.0 * std::f64::consts::TAU).sin() * 12000.0) as i16
            })
            .collect();
        std::fs::write(&wav_path, make_pcm16_wav(sr, &samples)).expect("write wav");

        let has_encoder = music::resolve_ffmpeg_bin().is_some() || cfg!(target_os = "macos");
        let out = compress_wav_file(&wav_path, "m4a", 160);
        if has_encoder {
            assert_eq!(out.extension().and_then(|s| s.to_str()), Some("m4a"));
            assert!(out.is_file());
            assert!(!wav_path.exists());
        } else {
            assert_eq!(out, wav_path);
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}

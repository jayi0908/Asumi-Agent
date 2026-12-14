//! Asumi's voice: the cloned Japanese model, and how the shell reaches it.
//!
//! The model is a fine-tuned Style-Bert-VITS2 JP-Extra voice that lives in its
//! own repository and is served over HTTP by that repository. Nothing about it
//! is bundled: it needs a Python environment with torch and a 240 MB model, so
//! the user clones it once and points the app at it — the same shape as the
//! self-hosted model route.
//!
//! Three rules shape this module:
//!
//! * **Only Japanese is spoken.** The model's frontend is Japanese-only, so it
//!   does not fail on Chinese or English input — it reads them with Japanese
//!   phonemes, which is worse than silence. A line is therefore spoken only
//!   when it contains kana; everything else is dropped. That is also what makes
//!   bilingual replies work: the Chinese line is read by the user while the
//!   Japanese line is voiced.
//! * **A bad answer is silence.** If the service is not healthy, or answers
//!   with something that is not a WAV, nothing is played — no fallback voice.
//!   Speaking the wrong voice would be worse than not speaking.
//! * **The service starts itself, once.** The first Japanese line may have to
//!   pay for a lazy start; after that the process stays warm for the app's
//!   lifetime and is stopped on exit.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use crate::pet;
use crate::settings::{self, ShellSettings};

/// How long a health probe may take before the service counts as absent.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a synthesis request may take. Covers the cold model load.
const SYNTH_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a lazy start may take to become healthy.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// The service process, when this app is the one that started it.
static SERVICE: Mutex<Option<Child>> = Mutex::new(None);
/// The current player and the speech generation that owns it, so a new line can
/// cut off the previous one.
static PLAYER: Mutex<Option<(u64, Child)>> = Mutex::new(None);
/// Speech generations: a newer utterance invalidates an older one's work.
static SPEECH_SEQ: AtomicU64 = AtomicU64::new(0);
/// Per-request tag so concurrent synthesis and prefetch never collide on temp files.
static SYNTH_SEQ: AtomicU64 = AtomicU64::new(0);
/// Persistent voice-cache directory (`<app_config_dir>/voice-cache`).
static CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();
/// Maximum number of cached WAV files retained on disk (LRU by mtime).
const MAX_CACHED_WAVS: usize = 160;

/// Initialize persistent local `voice-cache` directory on app startup.
pub fn init_cache(app: &AppHandle) {
    if let Ok(config_dir) = app.path().app_config_dir() {
        let dir = config_dir.join("voice-cache");
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = CACHE_DIR.set(dir);
        }
    }
}

fn cache_dir() -> Option<&'static Path> {
    CACHE_DIR.get().map(PathBuf::as_path)
}

/// Deterministic SHA-256 cache filename keyed by
/// `(base_url, text, emotion, style, style_weight, effective_length)`.
pub(crate) fn voice_cache_key(
    base_url: &str,
    text: &str,
    emotion: &str,
    effective_length: f64,
) -> String {
    let mut hasher = Sha256::new();
    let norm_url = base_url.trim().trim_end_matches('/');
    let norm_text = text.trim();
    let norm_emotion = emotion.trim();
    let profile = voice_profile(norm_emotion);
    hasher.update(
        format!(
            "v3|{norm_url}|{norm_text}|{norm_emotion}|{}|{:.2}|{effective_length:.3}",
            profile.style, profile.style_weight
        )
        .as_bytes(),
    );
    let digest = hex::encode(hasher.finalize());
    format!("{}.wav", &digest[..32])
}

fn is_ja_boundary_before(ch: char) -> bool {
    matches!(
        ch,
        '、' | '。' | '！' | '？' | '!' | '?' | ',' | '.' | '…' | '⋯' | '　' | ' ' | '\n' | '\t'
    )
}

fn is_ja_boundary_after(ch: char) -> bool {
    matches!(
        ch,
        'っ' | 'ッ' | '…' | '⋯' | '.' | '、' | ',' | '。' | 'ー' | '～' | '〜' | '!' | '！' | '?' | '？' | '　' | ' ' | '\n'
    )
}

fn replace_interjection_at_boundary(input: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    let mut i = 0usize;
    while i < input.len() {
        if input[i..].starts_with(needle) {
            let prev_ok = i == 0
                || input[..i]
                    .chars()
                    .next_back()
                    .map(is_ja_boundary_before)
                    .unwrap_or(true);
            let after_idx = i + needle.len();
            let next_ok = after_idx >= input.len()
                || input[after_idx..]
                    .chars()
                    .next()
                    .map(is_ja_boundary_after)
                    .unwrap_or(true);
            if prev_ok && next_ok {
                out.push_str(replacement);
                i = after_idx;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Normalize Japanese dialogue before sending to Style-Bert-VITS2 so pyopenjtalk G2P
/// and the duration predictor stay inside their clean training distribution:
/// * Collapses `……` / `...` into natural `、` / `。` pauses (preventing 6 consecutive `.` tokens).
/// * Fixes `……っ` -> `っ、` (preventing isolated glottal stop after 6 period tokens).
/// * Guards MeCab particle misreadings (`はひ` -> `ハヒ`, `えへ` -> `エヘ`, `頭をなで` -> `あたまをなで`).
pub(crate) fn sanitize_ja_for_sbv2(raw: &str) -> String {
    let mut s = raw
        .trim()
        .replace(['「', '」', '『', '』'], "")
        .replace("頭をなで", "あたまをなで")
        .replace("頭を撫で", "あたまをなで");

    s = s.replace("えへへ", "エヘヘ");
    s = replace_interjection_at_boundary(&s, "はひ", "ハヒ");
    s = replace_interjection_at_boundary(&s, "えへ", "エヘ");

    // Collapse ellipsis runs (`…`, `⋯`, or `..+`) cleanly.
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut idx = 0usize;
    while idx < chars.len() {
        let ch = chars[idx];
        let is_ellipsis = ch == '…' || ch == '⋯';
        let is_dot_run = ch == '.' && idx + 1 < chars.len() && chars[idx + 1] == '.';
        if is_ellipsis || is_dot_run {
            while idx < chars.len() && matches!(chars[idx], '…' | '⋯' | '.') {
                idx += 1;
            }
            if idx < chars.len() && chars[idx] == 'っ' {
                out.push('っ');
                idx += 1;
                if idx < chars.len() && !matches!(chars[idx], '、' | '。' | '！' | '？' | '!' | '?' | ',') {
                    out.push('、');
                }
            } else {
                let trailing_only_space = chars[idx..].iter().all(|c| c.is_whitespace());
                if trailing_only_space {
                    if !out.ends_with(['。', '！', '？', '!', '?']) && !out.is_empty() {
                        out.push('。');
                    }
                } else if !out.is_empty()
                    && !out.ends_with(['、', '。', '！', '？', '!', '?', ','])
                    && !matches!(chars[idx], '、' | '。' | '！' | '？' | '!' | '?' | ',')
                {
                    out.push('、');
                }
            }
            continue;
        }
        if ch == '　' {
            if !out.is_empty() && !out.ends_with(['、', '。', '！', '？', '!', '?', ' ']) {
                out.push('、');
            }
            idx += 1;
            continue;
        }
        out.push(ch);
        idx += 1;
    }

    let cleaned = out
        .replace("、、", "、")
        .replace("、。", "。")
        .trim()
        .to_string();
    if cleaned.is_empty() {
        raw.trim().to_string()
    } else {
        cleaned
    }
}

/// Validate that raw bytes form a plausible RIFF/WAVE payload (not an HTML/JSON error).
pub(crate) fn is_valid_wav_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 128 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

/// Validate a WAV file on disk.
pub(crate) fn is_valid_wav_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 128 {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 12];
    if f.read_exact(&mut hdr).is_err() {
        return false;
    }
    &hdr[0..4] == b"RIFF" && &hdr[8..12] == b"WAVE"
}

pub(crate) fn lookup_cached_wav(dir: &Path, key: &str) -> Option<Vec<u8>> {
    let path = dir.join(key);
    if !is_valid_wav_file(&path) {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if is_valid_wav_bytes(&bytes) {
        Some(bytes)
    } else {
        None
    }
}

pub(crate) fn store_cached_wav(dir: &Path, key: &str, bytes: &[u8]) -> Option<PathBuf> {
    if !is_valid_wav_bytes(bytes) {
        return None;
    }
    let _ = std::fs::create_dir_all(dir);
    let final_path = dir.join(key);
    let tmp_path = dir.join(format!(
        ".tmp-{}-{}.wav",
        std::process::id(),
        SYNTH_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::write(&tmp_path, bytes).is_err() {
        return None;
    }
    if std::fs::rename(&tmp_path, &final_path).is_err() {
        let _ = std::fs::copy(&tmp_path, &final_path);
        let _ = std::fs::remove_file(&tmp_path);
    }
    prune_voice_cache(dir, MAX_CACHED_WAVS);
    Some(final_path)
}

pub(crate) fn prune_voice_cache(dir: &Path, max_files: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut wavs: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("wav") {
                return None;
            }
            if p.file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.starts_with(".tmp-"))
                .unwrap_or(false)
            {
                return None;
            }
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            Some((p, mtime))
        })
        .collect();
    if wavs.len() <= max_files {
        return;
    }
    wavs.sort_by_key(|(_, mtime)| *mtime);
    let remove_count = wavs.len() - max_files;
    for (path, _) in wavs.into_iter().take(remove_count) {
        let _ = std::fs::remove_file(path);
    }
}

fn has_cached_wav(base: &str, text: &str, length: f64, emotion: &str) -> bool {
    let Some(dir) = cache_dir() else {
        return false;
    };
    let clean_text = sanitize_ja_for_sbv2(text);
    let profile = voice_profile(emotion);
    let effective_length = (length * profile.length_mul).clamp(0.5, 2.0);
    let key = voice_cache_key(base, &clean_text, emotion, effective_length);
    is_valid_wav_file(&dir.join(key))
}

/// Prosody, acoustic style vector, and semantic-cue profile sent to Style-Bert-VITS2 per Asumi emotion.
struct EmotionVoiceProfile {
    style: &'static str,
    style_weight: f64,
    length_mul: f64,
    intonation_scale: f64,
    sdp_ratio: f64,
    noise: f64,
    noise_w: f64,
    assist_text: Option<&'static str>,
    assist_text_weight: f64,
}

fn voice_profile(emotion: &str) -> EmotionVoiceProfile {
    // Keep `intonation_scale = 1.0` across every emotion so Style-Bert-VITS2 never
    // falls back to `pyworld` WORLD vocoder resynthesis (which degrades audio quality
    // and introduces F0 trembling on soft/breathy female speech). Pair genuine
    // representative-clip `style_vectors.npy` styles (`Neutral`, `Happy`, `Relieved`,
    // `Shy`, `Pout`, `Sad`) with gentle `assist_text_weight` (`0.18–0.26`) so acoustic
    // timbre and sentence-level DeBERTa prosody reinforce each other cleanly.
    match emotion.trim() {
        "glad" => EmotionVoiceProfile {
            style: "Happy",
            style_weight: 1.00,
            length_mul: 0.98,
            intonation_scale: 1.0,
            sdp_ratio: 0.22,
            noise: 0.56,
            noise_w: 0.74,
            assist_text: Some("先輩、ありがとうございます、嬉しいです。"),
            assist_text_weight: 0.22,
        },
        "excited" => EmotionVoiceProfile {
            style: "Happy",
            style_weight: 1.12,
            length_mul: 0.95,
            intonation_scale: 1.0,
            sdp_ratio: 0.24,
            noise: 0.57,
            noise_w: 0.75,
            assist_text: Some("先輩、すごく楽しみですね。"),
            assist_text_weight: 0.26,
        },
        "grin" => EmotionVoiceProfile {
            style: "Happy",
            style_weight: 0.92,
            length_mul: 0.99,
            intonation_scale: 1.0,
            sdp_ratio: 0.20,
            noise: 0.55,
            noise_w: 0.72,
            assist_text: Some("エヘヘ、なんだか嬉しいですね。"),
            assist_text_weight: 0.20,
        },
        "relieved" => EmotionVoiceProfile {
            style: "Relieved",
            style_weight: 1.00,
            length_mul: 1.03,
            intonation_scale: 1.0,
            sdp_ratio: 0.16,
            noise: 0.52,
            noise_w: 0.68,
            assist_text: Some("よかったです、安心しました。"),
            assist_text_weight: 0.18,
        },
        "embarrassed" => EmotionVoiceProfile {
            style: "Shy",
            style_weight: 1.05,
            length_mul: 1.04,
            intonation_scale: 1.0,
            sdp_ratio: 0.22,
            noise: 0.55,
            noise_w: 0.73,
            assist_text: Some("あの、先輩、少し恥ずかしいです。"),
            assist_text_weight: 0.24,
        },
        "doubt" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 0.82,
            length_mul: 1.01,
            intonation_scale: 1.0,
            sdp_ratio: 0.20,
            noise: 0.54,
            noise_w: 0.72,
            assist_text: Some("あの、それはどういうことでしょうか？"),
            assist_text_weight: 0.20,
        },
        "surprised" => EmotionVoiceProfile {
            style: "Shy",
            style_weight: 0.90,
            length_mul: 0.96,
            intonation_scale: 1.0,
            sdp_ratio: 0.23,
            noise: 0.56,
            noise_w: 0.74,
            assist_text: Some("あっ、先輩、本当ですか？"),
            assist_text_weight: 0.22,
        },
        "stunned" => EmotionVoiceProfile {
            style: "Shy",
            style_weight: 0.85,
            length_mul: 1.05,
            intonation_scale: 1.0,
            sdp_ratio: 0.18,
            noise: 0.53,
            noise_w: 0.70,
            assist_text: Some("えっ、あの、びっくりしました。"),
            assist_text_weight: 0.20,
        },
        "pout" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 1.05,
            length_mul: 1.00,
            intonation_scale: 1.0,
            sdp_ratio: 0.21,
            noise: 0.55,
            noise_w: 0.73,
            assist_text: Some("もう、先輩、少し困りますよ。"),
            assist_text_weight: 0.22,
        },
        "reproach" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 1.00,
            length_mul: 1.00,
            intonation_scale: 1.0,
            sdp_ratio: 0.19,
            noise: 0.54,
            noise_w: 0.71,
            assist_text: Some("先輩、あまり無理をしてはだめですよ。"),
            assist_text_weight: 0.20,
        },
        "angry" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 1.12,
            length_mul: 0.97,
            intonation_scale: 1.0,
            sdp_ratio: 0.22,
            noise: 0.56,
            noise_w: 0.74,
            assist_text: Some("もう、さすがに怒りますよ、先輩。"),
            assist_text_weight: 0.24,
        },
        "agitated" => EmotionVoiceProfile {
            style: "Shy",
            style_weight: 1.00,
            length_mul: 0.95,
            intonation_scale: 1.0,
            sdp_ratio: 0.24,
            noise: 0.57,
            noise_w: 0.75,
            assist_text: Some("あの、どうしましょう、大変です。"),
            assist_text_weight: 0.24,
        },
        "sad" => EmotionVoiceProfile {
            style: "Sad",
            style_weight: 1.00,
            length_mul: 1.07,
            intonation_scale: 1.0,
            sdp_ratio: 0.17,
            noise: 0.52,
            noise_w: 0.68,
            assist_text: Some("なんだか、少し寂しいですね。"),
            assist_text_weight: 0.22,
        },
        "cry" => EmotionVoiceProfile {
            style: "Sad",
            style_weight: 1.10,
            length_mul: 1.08,
            intonation_scale: 1.0,
            sdp_ratio: 0.22,
            noise: 0.54,
            noise_w: 0.72,
            assist_text: Some("うぅ、ごめんなさい、先輩。"),
            assist_text_weight: 0.24,
        },
        "sigh" => EmotionVoiceProfile {
            style: "Relieved",
            style_weight: 0.90,
            length_mul: 1.06,
            intonation_scale: 1.0,
            sdp_ratio: 0.16,
            noise: 0.52,
            noise_w: 0.68,
            assist_text: Some("ふぅ、少し疲れましたね。"),
            assist_text_weight: 0.18,
        },
        "helpless" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 0.88,
            length_mul: 1.04,
            intonation_scale: 1.0,
            sdp_ratio: 0.18,
            noise: 0.53,
            noise_w: 0.70,
            assist_text: Some("あの、すみません先輩、困ってしまいました。"),
            assist_text_weight: 0.20,
        },
        "serious" => EmotionVoiceProfile {
            style: "Neutral",
            style_weight: 1.00,
            length_mul: 1.00,
            intonation_scale: 1.0,
            sdp_ratio: 0.15,
            noise: 0.52,
            noise_w: 0.68,
            assist_text: None,
            assist_text_weight: 0.0,
        },
        "confident" => EmotionVoiceProfile {
            style: "Neutral",
            style_weight: 1.00,
            length_mul: 0.98,
            intonation_scale: 1.0,
            sdp_ratio: 0.19,
            noise: 0.54,
            noise_w: 0.71,
            assist_text: Some("はい、私に任せてくださいね、先輩。"),
            assist_text_weight: 0.20,
        },
        "disgust" => EmotionVoiceProfile {
            style: "Pout",
            style_weight: 0.95,
            length_mul: 1.03,
            intonation_scale: 1.0,
            sdp_ratio: 0.18,
            noise: 0.53,
            noise_w: 0.70,
            assist_text: Some("あの、それは少し遠慮したいです。"),
            assist_text_weight: 0.20,
        },
        _ => EmotionVoiceProfile {
            style: "Neutral",
            style_weight: 1.00,
            length_mul: 1.00,
            intonation_scale: 1.0,
            sdp_ratio: 0.18,
            noise: 0.54,
            noise_w: 0.72,
            assist_text: None,
            assist_text_weight: 0.0,
        },
    }
}

/// Pause between spoken lines, so a reply reads like galgame dialogue.
const LINE_GAP: Duration = Duration::from_millis(1000);

/// Stop any in-progress speech immediately and let the caption withdraw.
pub fn stop(app: &AppHandle) {
    let _ = begin_speech();
    pet::withdraw(app);
}

/// Whether a TTS playback child process is currently active.
pub fn is_speaking() -> bool {
    PLAYER
        .lock()
        .ok()
        .map(|guard| guard.is_some())
        .unwrap_or(false)
}

/// Speak one bilingual reply, line by line.
///
/// The model splits its reply into short lines — one galgame beat each. This
/// plays them in order: it shows a line's caption, plays that line's voice,
/// holds the caption until the voice stops, waits `LINE_GAP`, and moves on.
/// While a line plays, the next line's voice is synthesized in the background,
/// so the pause between lines is usually just the gap. Synthesis and playback
/// never overlap on the model itself — it serializes its own inference — so the
/// prefetch is pipelining, not concurrency.
pub fn say(app: &AppHandle, lines: &[(String, String, String)]) {
    let with_blush: Vec<(String, String, String, Option<bool>)> = lines
        .iter()
        .map(|(ja, zh, emotion)| (ja.clone(), zh.clone(), emotion.clone(), None))
        .collect();
    say_with_blush(app, &with_blush);
}

/// Speak one bilingual reply, line by line, preserving optional per-line blush state.
pub fn say_with_blush(app: &AppHandle, lines: &[(String, String, String, Option<bool>)]) {
    if lines.is_empty() {
        return;
    }
    let shell = settings::get();
    let system = shell.voice_backend == "system";
    let quiet = crate::companion::is_quiet();

    // Claim the utterance before any slow work, so a newer reply supersedes
    // this one even while the service is still warming up.
    let generation = begin_speech();

    // Show line 0's expression & bilingual caption immediately (0 ms visual feedback)
    // before any `/health` check or cold HTTP synthesis runs, so clicking the pet
    // never appears unresponsive while waiting for audio.
    if let Some((ja0, zh0, emotion0, blush0)) = lines.first() {
        if let Some(b) = *blush0 {
            pet::set_speech_differential(app, None, emotion0, b);
        } else {
            pet::set_emotion(app, emotion0);
        }
        pet::say_pair(app, zh0, ja0);
        if !ja0.trim().is_empty() {
            eprintln!("[asumi] tts: line 1 [{}] \"{}\"", emotion0, preview(ja0));
        }
    }

    let voiced: Vec<bool> = lines
        .iter()
        .map(|(ja, _, _, _)| !quiet && wants_voice(system, ja))
        .collect();
    let cached_flags: Vec<bool> = lines
        .iter()
        .enumerate()
        .map(|(i, (ja, _, emotion, _))| {
            !system && voiced[i] && has_cached_wav(&shell.tts_url, ja, shell.tts_length, emotion)
        })
        .collect();
    let needs_service = !system
        && voiced
            .iter()
            .zip(cached_flags.iter())
            .any(|(&v, &c)| v && !c);
    let service_ready = if !needs_service {
        true
    } else {
        match ensure_service(&shell) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("[asumi] tts: {error}; staying silent");
                false
            }
        }
    };
    if !is_current(generation) {
        return;
    }

    // Outfit/body selection is decided on startup or explicit "刷新立绘",
    // so utterances only update facial emotion line by line.
    let mut prefetched: Option<Receiver<Result<Vec<u8>, String>>> = None;
    for (index, (ja, zh, emotion, blush)) in lines.iter().enumerate() {
        if !is_current(generation) {
            return;
        }

        // Line 0 was already displayed immediately above; show subsequent lines
        // right on beat before waiting for their prefetched audio.
        if index > 0 {
            if let Some(b) = *blush {
                pet::set_speech_differential(app, None, emotion, b);
            } else {
                pet::set_emotion(app, emotion);
            }
            pet::say_pair(app, zh, ja);
            if !ja.trim().is_empty() {
                eprintln!("[asumi] tts: line {} [{}] \"{}\"", index + 1, emotion, preview(ja));
            }
        }

        let audible = voiced[index] && (service_ready || cached_flags[index]);
        let audio = if audible && !system {
            match prefetched.take() {
                // Started while the previous line was playing.
                Some(receiver) => receiver.recv().ok().and_then(|result| result.ok()),
                None => synthesize_now(generation, &shell, ja, emotion),
            }
        } else {
            None
        };

        // Start the next line now; it synthesizes during this line's playback.
        if let Some((next_ja, _, next_emotion, _)) = lines.get(index + 1) {
            let next_can_run =
                !system && voiced[index + 1] && (service_ready || cached_flags[index + 1]);
            if next_can_run {
                prefetched = Some(synthesize_later(generation, &shell, next_ja, next_emotion));
            }
        }

        let played = if system && audible {
            crate::voice::speak(ja)
                .map(|player| await_player(generation, player))
                .unwrap_or(false)
        } else if let Some(wav) = audio {
            match play(generation, &wav) {
                Ok(played) => played,
                Err(error) => {
                    eprintln!("[asumi] tts: {error}; staying silent");
                    false
                }
            }
        } else {
            false
        };

        if !is_current(generation) {
            return;
        }
        if !played {
            // Nothing to time the caption against — no voice, service down, or a
            // failed request: let the typewriter stream finish before the 5s dwell.
            std::thread::sleep(Duration::from_millis(pet::speech_typing_ms(zh, ja)));
            if !is_current(generation) {
                return;
            }
        }
        // Signals the pet page that this line finished speaking; on the last line,
        // `__asumiSpeechDone` holds the caption & expression for 5 seconds (`DWELL_MS`)
        // before withdrawing and restoring her resting emotion together.
        pet::speech_done(app);

        if index + 1 < lines.len() {
            std::thread::sleep(LINE_GAP);
        }
    }
}

/// Whether a line should be voiced at all.
fn wants_voice(system: bool, ja: &str) -> bool {
    let line = ja.trim();
    if line.is_empty() {
        return false;
    }
    // System voices read any script; the cloned model is Japanese-only, so a
    // line without kana is Chinese or English that reached the wrong field and
    // is better left silent than read with Japanese phonemes.
    system || line.chars().any(is_kana)
}

/// Claim the next speech generation, cutting off whatever is still playing.
fn begin_speech() -> u64 {
    let generation = SPEECH_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(mut guard) = PLAYER.lock() {
        if let Some((_, mut previous)) = guard.take() {
            // A companion should finish her sentence over the old one, not
            // alongside it.
            let _ = previous.kill();
            let _ = previous.wait();
        }
    }
    generation
}

/// Whether this utterance is still the most recent one.
fn is_current(generation: u64) -> bool {
    SPEECH_SEQ.load(Ordering::SeqCst) == generation
}

/// Synthesize one line here and now.
fn synthesize_now(
    generation: u64,
    shell: &ShellSettings,
    text: &str,
    emotion: &str,
) -> Option<Vec<u8>> {
    if !is_current(generation) {
        return None;
    }
    match synthesize(&shell.tts_url, text, shell.tts_length, emotion) {
        Ok(audio) => Some(audio),
        Err(error) => {
            eprintln!("[asumi] tts: {error}; staying silent");
            None
        }
    }
}

/// Synthesize one line on a worker, so it is ready when its turn comes.
fn synthesize_later(
    generation: u64,
    shell: &ShellSettings,
    text: &str,
    emotion: &str,
) -> Receiver<Result<Vec<u8>, String>> {
    let (sender, receiver) = mpsc::channel();
    let base = shell.tts_url.clone();
    let length = shell.tts_length;
    let text = text.to_string();
    let emotion = emotion.to_string();
    std::thread::spawn(move || {
        let result = if is_current(generation) {
            synthesize(&base, &text, length, &emotion)
        } else {
            Err("superseded".to_string())
        };
        let _ = sender.send(result);
    });
    receiver
}

/// Own one player to completion.
///
/// The wait runs off the mutex so a new utterance can still replace the player.
/// Returns whether this line still owned it when it stopped: a superseded line
/// must not time a caption that now belongs to the line that replaced it.
fn await_player(generation: u64, mut player: Child) -> bool {
    {
        let Ok(mut guard) = PLAYER.lock() else {
            return false;
        };
        // Checked under the lock: a line superseded while it was still
        // synthesizing must not join the audio of the line that replaced it.
        if !is_current(generation) {
            let _ = player.kill();
            let _ = player.wait();
            return false;
        }
        *guard = Some((generation, player));
    }
    loop {
        std::thread::sleep(Duration::from_millis(60));
        let Ok(mut guard) = PLAYER.lock() else {
            return false;
        };
        match guard.as_mut() {
            Some((owner, child)) if *owner == generation => match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    guard.take();
                    break;
                }
                Ok(None) => {}
            },
            _ => return false,
        }
    }
    is_current(generation)
}

/// Make sure the service is answering, starting it when allowed to.
fn ensure_service(settings: &ShellSettings) -> Result<(), String> {
    if healthy(&settings.tts_url) {
        return Ok(());
    }

    if !settings.tts_lazy_start {
        return Err(format!("voice service at {} is not answering", settings.tts_url));
    }
    if settings.tts_repo.is_empty() {
        return Err("voice service is not answering and no repository is configured to start it".into());
    }

    let repo = PathBuf::from(&settings.tts_repo);
    if !repo.is_dir() {
        return Err(format!("voice repository not found: {}", repo.display()));
    }

    let port = port_of(&settings.tts_url)
        .ok_or_else(|| format!("voice service URL has no port: {}", settings.tts_url))?;

    // Only start once: a second call while the first is warming up would spawn
    // a competing process and lose the port race.
    let mut guard = SERVICE.lock().map_err(|_| "voice service lock poisoned")?;
    if guard.is_some() && healthy(&settings.tts_url) {
        return Ok(());
    }
    if guard.is_none() {
        let py = crate::paths::resolve_python_bin(&settings.tts_python);
        let mut cmd = Command::new(&py);
        cmd.args([
                "-m",
                "uvicorn",
                "asumi_tts.server:app",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(&repo)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // The service logs its requests; keep them with the app's output.
            .stderr(Stdio::inherit());
        crate::paths::apply_gui_safe_env(&mut cmd);
        let child = cmd
            .spawn()
            .map_err(|e| format!("could not start {py}: {e}"))?;
        eprintln!("[asumi] tts: started the voice service (pid {})", child.id());
        *guard = Some(child);
    }
    drop(guard);

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if healthy(&settings.tts_url) {
            eprintln!("[asumi] tts: voice service is up");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!("voice service did not come up within {START_TIMEOUT:?}"))
}

/// Fast loopback TCP reachability check so an offline local TTS server fails
/// in <= 120ms instead of blocking on Windows Winsock's 2s curl SYN timeout.
fn loopback_port_reachable(base: &str) -> Option<bool> {
    let parsed = url::Url::parse(base).ok()?;
    let host = parsed.host_str()?;
    if host != "127.0.0.1" && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    Some(std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(120)).is_ok())
}

/// Whether the service reports itself ready.
fn healthy(base: &str) -> bool {
    if loopback_port_reachable(base) == Some(false) {
        return false;
    }
    let status = crate::paths::curl_command()
        .args([
            "-fsS",
            "--noproxy",
            "*",
            "--max-time",
            &HEALTH_TIMEOUT.as_secs().to_string(),
            &format!("{}/health", base.trim_end_matches('/')),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(status) if status.success())
}

/// Ask the service for one line, returning the WAV bytes.
///
/// The body goes through a file: the text is user- and model-authored, and
/// quoting it into an argument list is how a stray quote turns into a broken
/// request. The answer is checked for a RIFF/WAVE header, because "the request
/// succeeded" and "the answer is audio" are different claims.
fn synthesize(base: &str, text: &str, length: f64, emotion: &str) -> Result<Vec<u8>, String> {
    let clean_text = sanitize_ja_for_sbv2(text);
    let profile = voice_profile(emotion);
    let effective_length = (length * profile.length_mul).clamp(0.5, 2.0);
    let cache_key = voice_cache_key(base, &clean_text, emotion, effective_length);
    if let Some(dir) = cache_dir() {
        if let Some(cached) = lookup_cached_wav(dir, &cache_key) {
            return Ok(cached);
        }
    }

    let dir = std::env::temp_dir();
    let seq = SYNTH_SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("asumi-tts-{}-{seq}", std::process::id());
    let request_path = dir.join(format!("{tag}.json"));
    let audio_path = dir.join(format!("{tag}.wav"));

    let mut payload = json!({
        "text": clean_text,
        "style": profile.style,
        "style_weight": profile.style_weight,
        "length": effective_length,
        "intonation_scale": profile.intonation_scale,
        "sdp_ratio": profile.sdp_ratio,
        "noise": profile.noise,
        "noise_w": profile.noise_w,
    });
    if let (Some(assist), Some(map)) = (profile.assist_text, payload.as_object_mut()) {
        map.insert("assist_text".into(), json!(assist));
        map.insert("assist_text_weight".into(), json!(profile.assist_text_weight));
    }

    let endpoint = format!("{}/tts", base.trim_end_matches('/'));
    let post_tts = |body: &str| -> Result<std::process::Output, String> {
        std::fs::write(&request_path, body)
            .map_err(|e| format!("could not stage the request: {e}"))?;
        crate::paths::curl_command()
            .args([
                "-fsS",
                "--noproxy",
                "*",
                "--max-time",
                &SYNTH_TIMEOUT.as_secs().to_string(),
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                &format!("@{}", request_path.display()),
                "-o",
                &audio_path.display().to_string(),
                &endpoint,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("could not reach the voice service: {e}"))
    };

    let mut output = post_tts(&payload.to_string())?;

    // Compatibility fallback for older single-style Asumi-TTS servers that reject
    // non-Neutral style names with HTTP 500 instead of falling back to Neutral.
    if !output.status.success() && profile.style != "Neutral" {
        if let Some(map) = payload.as_object_mut() {
            map.remove("style");
            map.remove("style_weight");
        }
        output = post_tts(&payload.to_string())?;
    }

    let _ = std::fs::remove_file(&request_path);

    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = std::fs::remove_file(&audio_path);
        return Err(if reason.is_empty() {
            format!("voice service refused the request ({})", output.status)
        } else {
            format!("voice service refused the request: {reason}")
        });
    }

    let bytes = std::fs::read(&audio_path).map_err(|e| format!("could not read the audio: {e}"))?;
    let _ = std::fs::remove_file(&audio_path);

    if !is_valid_wav_bytes(&bytes) {
        return Err("voice service answered with something that is not a WAV".into());
    }
    if let Some(cdir) = cache_dir() {
        let _ = store_cached_wav(cdir, &cache_key, &bytes);
    }
    Ok(bytes)
}

#[cfg(target_os = "windows")]
fn log_windows_player_error(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("asumi-tts-player.log");
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

/// Play one WAV and stay with it, so the caption lasts as long as the voice.
fn play(generation: u64, audio: &[u8]) -> Result<bool, String> {
    let path = std::env::temp_dir().join(format!("asumi-voice-{}.wav", std::process::id()));
    std::fs::write(&path, audio).map_err(|e| format!("could not write the audio: {e}"))?;

    #[cfg(target_os = "macos")]
    let player = Command::new("/usr/bin/afplay")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not play the audio: {e}"))?;

    #[cfg(target_os = "windows")]
    let mut player = crate::paths::powershell_command()
        .args([
            "-Command",
            "(New-Object System.Media.SoundPlayer $env:ASUMI_WAV_PATH).PlaySync()",
        ])
        .env("ASUMI_WAV_PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            let msg = format!("could not spawn powershell SoundPlayer: {e}");
            log_windows_player_error(&msg);
            msg
        })?;

    #[cfg(target_os = "windows")]
    let stderr_pipe = player.stderr.take();

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return Err("audio playback is not supported on this platform".into());

    #[cfg(target_os = "macos")]
    {
        Ok(await_player(generation, player))
    }

    #[cfg(target_os = "windows")]
    {
        let ok = await_player(generation, player);
        if let Some(mut err_pipe) = stderr_pipe {
            let mut buf = String::new();
            let _ = err_pipe.read_to_string(&mut buf);
            let trimmed = buf.trim();
            if !trimmed.is_empty() {
                log_windows_player_error(&format!("SoundPlayer stderr: {trimmed}"));
            }
        }
        Ok(ok)
    }
}

/// The port in a service URL, when it names one.
fn port_of(url: &str) -> Option<u16> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next()?;
    authority.rsplit(':').next()?.parse().ok()
}

/// Kana: the script that marks text as Japanese rather than Chinese.
fn is_kana(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}')
}

/// A short single-line form of `text`, for the log.
fn preview(text: &str) -> String {
    let flat = text.replace('\n', " / ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(48).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Stop anything this module started: the player first, so the app can exit
/// without a voice still talking, then the service.
pub fn shutdown() {
    if let Ok(mut guard) = PLAYER.lock() {
        if let Some((_, mut player)) = guard.take() {
            let _ = player.kill();
            let _ = player.wait();
        }
    }
    if let Ok(mut guard) = SERVICE.lock() {
        if let Some(mut service) = guard.take() {
            let _ = service.kill();
            let _ = service.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_wav(size: usize) -> Vec<u8> {
        let mut buf = vec![0u8; size.max(128)];
        buf[0..4].copy_from_slice(b"RIFF");
        buf[8..12].copy_from_slice(b"WAVE");
        buf
    }

    #[test]
    fn voice_cache_key_is_deterministic_and_sensitive_to_inputs() {
        let k1 = voice_cache_key("http://127.0.0.1:8077/", "先輩、こんにちは", "glad", 0.96);
        let k2 = voice_cache_key("http://127.0.0.1:8077", "先輩、こんにちは", "glad", 0.96);
        let k3 = voice_cache_key("http://127.0.0.1:8077", "先輩、こんにちは", "pout", 0.96);
        let k4 = voice_cache_key("http://127.0.0.1:8077", "先輩、こんにちは", "glad", 1.05);
        assert_eq!(k1, k2);
        assert!(k1.ends_with(".wav"));
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }

    #[test]
    fn validates_wav_headers_and_prunes_cache() {
        let dir = std::env::temp_dir().join(format!("asumi-vcache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(!is_valid_wav_bytes(b"{\"error\":\"bad\"}"));
        assert!(!is_valid_wav_bytes(b"RIFF1234WAVE"));
        let wav = fake_wav(256);
        assert!(is_valid_wav_bytes(&wav));

        let key = voice_cache_key("http://127.0.0.1:8077", "テスト", "default", 1.0);
        assert!(lookup_cached_wav(&dir, &key).is_none());
        let stored = store_cached_wav(&dir, &key, &wav).expect("should store wav");
        assert!(is_valid_wav_file(&stored));
        assert_eq!(lookup_cached_wav(&dir, &key).unwrap().len(), 256);

        // Store 4 more files and prune down to 2.
        for i in 0..4 {
            let k = format!("extra_{i:02}.wav");
            let _ = store_cached_wav(&dir, &k, &wav);
        }
        prune_voice_cache(&dir, 2);
        let remaining = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
            .count();
        assert_eq!(remaining, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_japanese_ellipsis_and_mecab_interjections_for_sbv2() {
        assert_eq!(
            sanitize_ja_for_sbv2("はひ……っ、あの、先輩……急につつかれるとびっくりします……"),
            "ハヒっ、あの、先輩、急につつかれるとびっくりします。"
        );
        assert_eq!(
            sanitize_ja_for_sbv2("えへ……先輩でしたら、頭をなでられても大丈夫ですよ"),
            "エヘ、先輩でしたら、あたまをなでられても大丈夫ですよ"
        );
        assert_eq!(
            sanitize_ja_for_sbv2("あっ、先輩！　あの、何かお手伝いできることはありますか？"),
            "あっ、先輩！あの、何かお手伝いできることはありますか？"
        );
    }

    #[test]
    fn voice_profiles_avoid_pyworld_and_map_to_valid_styles() {
        let valid_styles = ["Neutral", "Happy", "Relieved", "Shy", "Pout", "Sad"];
        for emo in [
            "default", "glad", "excited", "grin", "relieved", "embarrassed", "doubt",
            "surprised", "stunned", "pout", "reproach", "angry", "agitated", "sad",
            "cry", "sigh", "helpless", "serious", "confident", "disgust",
        ] {
            let p = voice_profile(emo);
            assert!(
                valid_styles.contains(&p.style),
                "emotion {emo} mapped to unknown style: {}",
                p.style
            );
            assert!(
                (0.80..=1.20).contains(&p.style_weight),
                "emotion {emo} style_weight out of safe range: {}",
                p.style_weight
            );
            assert!(
                (p.intonation_scale - 1.0).abs() < f64::EPSILON,
                "emotion {emo} must keep intonation_scale=1.0 to avoid pyworld resynthesis"
            );
            assert!(p.sdp_ratio <= 0.30, "emotion {emo} sdp_ratio too high: {}", p.sdp_ratio);
            assert!(p.noise <= 0.60, "emotion {emo} noise too high: {}", p.noise);
            assert!(
                p.assist_text_weight <= 0.30,
                "emotion {emo} assist_text_weight too high: {}",
                p.assist_text_weight
            );
        }
    }
}

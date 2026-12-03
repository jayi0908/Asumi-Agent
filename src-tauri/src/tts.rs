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

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::json;
use tauri::AppHandle;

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

/// Prosody & semantic-cue profile sent to Style-Bert-VITS2 per Asumi emotion.
struct EmotionVoiceProfile {
    length_mul: f64,
    intonation_scale: f64,
    sdp_ratio: f64,
    noise: f64,
    noise_w: f64,
    assist_text: Option<&'static str>,
    assist_text_weight: f64,
}

fn voice_profile(emotion: &str) -> EmotionVoiceProfile {
    match emotion.trim() {
        "glad" => EmotionVoiceProfile {
            length_mul: 0.96,
            intonation_scale: 1.22,
            sdp_ratio: 0.40,
            noise: 0.68,
            noise_w: 0.86,
            assist_text: Some("わあ、すごく嬉しいです！えへへ！"),
            assist_text_weight: 0.70,
        },
        "excited" => EmotionVoiceProfile {
            length_mul: 0.90,
            intonation_scale: 1.32,
            sdp_ratio: 0.48,
            noise: 0.72,
            noise_w: 0.90,
            assist_text: Some("わぁっ！やったぁ！すごく楽しみですっ！"),
            assist_text_weight: 0.78,
        },
        "grin" => EmotionVoiceProfile {
            length_mul: 0.98,
            intonation_scale: 1.16,
            sdp_ratio: 0.38,
            noise: 0.68,
            noise_w: 0.85,
            assist_text: Some("えへへ……なんだかにやけちゃいますね。"),
            assist_text_weight: 0.68,
        },
        "relieved" => EmotionVoiceProfile {
            length_mul: 1.06,
            intonation_scale: 0.95,
            sdp_ratio: 0.30,
            noise: 0.60,
            noise_w: 0.78,
            assist_text: Some("ふぅ……よかったです、ほっとしました。"),
            assist_text_weight: 0.65,
        },
        "embarrassed" => EmotionVoiceProfile {
            length_mul: 1.08,
            intonation_scale: 1.15,
            sdp_ratio: 0.44,
            noise: 0.70,
            noise_w: 0.88,
            assist_text: Some("はひ……っ、あの、すごく恥ずかしいです……"),
            assist_text_weight: 0.75,
        },
        "doubt" => EmotionVoiceProfile {
            length_mul: 1.03,
            intonation_scale: 1.24,
            sdp_ratio: 0.36,
            noise: 0.66,
            noise_w: 0.84,
            assist_text: Some("えっ？それって、どういうことですか？"),
            assist_text_weight: 0.72,
        },
        "surprised" => EmotionVoiceProfile {
            length_mul: 0.90,
            intonation_scale: 1.35,
            sdp_ratio: 0.46,
            noise: 0.72,
            noise_w: 0.90,
            assist_text: Some("えっ！？ほ、本当ですかっ！？"),
            assist_text_weight: 0.78,
        },
        "stunned" => EmotionVoiceProfile {
            length_mul: 1.10,
            intonation_scale: 1.08,
            sdp_ratio: 0.34,
            noise: 0.64,
            noise_w: 0.82,
            assist_text: Some("え……あ、あの……ぽかんとしちゃいました……"),
            assist_text_weight: 0.70,
        },
        "pout" => EmotionVoiceProfile {
            length_mul: 0.98,
            intonation_scale: 1.22,
            sdp_ratio: 0.42,
            noise: 0.68,
            noise_w: 0.86,
            assist_text: Some("むぅ……もう、先輩のいじわるですっ。"),
            assist_text_weight: 0.75,
        },
        "reproach" => EmotionVoiceProfile {
            length_mul: 0.97,
            intonation_scale: 1.18,
            sdp_ratio: 0.36,
            noise: 0.64,
            noise_w: 0.82,
            assist_text: Some("もう、先輩、だめじゃないですか……。"),
            assist_text_weight: 0.72,
        },
        "angry" => EmotionVoiceProfile {
            length_mul: 0.92,
            intonation_scale: 1.28,
            sdp_ratio: 0.42,
            noise: 0.68,
            noise_w: 0.86,
            assist_text: Some("もうっ！さすがに怒りますよっ！"),
            assist_text_weight: 0.78,
        },
        "agitated" => EmotionVoiceProfile {
            length_mul: 0.89,
            intonation_scale: 1.30,
            sdp_ratio: 0.48,
            noise: 0.74,
            noise_w: 0.92,
            assist_text: Some("あわわっ、ど、どうしましょうっ、大変ですっ！"),
            assist_text_weight: 0.78,
        },
        "sad" => EmotionVoiceProfile {
            length_mul: 1.14,
            intonation_scale: 0.84,
            sdp_ratio: 0.32,
            noise: 0.60,
            noise_w: 0.76,
            assist_text: Some("……なんだか、少し寂しいです……。"),
            assist_text_weight: 0.75,
        },
        "cry" => EmotionVoiceProfile {
            length_mul: 1.16,
            intonation_scale: 0.92,
            sdp_ratio: 0.46,
            noise: 0.72,
            noise_w: 0.88,
            assist_text: Some("うぅ……ぐすっ、悲しいです……先輩……。"),
            assist_text_weight: 0.80,
        },
        "sigh" => EmotionVoiceProfile {
            length_mul: 1.13,
            intonation_scale: 0.82,
            sdp_ratio: 0.28,
            noise: 0.58,
            noise_w: 0.75,
            assist_text: Some("はぁ……ちょっと疲れちゃいましたね……。"),
            assist_text_weight: 0.70,
        },
        "helpless" => EmotionVoiceProfile {
            length_mul: 1.07,
            intonation_scale: 0.94,
            sdp_ratio: 0.34,
            noise: 0.62,
            noise_w: 0.79,
            assist_text: Some("もう……しょうがないですね、先輩は……。"),
            assist_text_weight: 0.68,
        },
        "serious" => EmotionVoiceProfile {
            length_mul: 1.00,
            intonation_scale: 0.92,
            sdp_ratio: 0.16,
            noise: 0.56,
            noise_w: 0.74,
            assist_text: Some("はい、真面目にしっかり確認しますね。"),
            assist_text_weight: 0.60,
        },
        "confident" => EmotionVoiceProfile {
            length_mul: 0.96,
            intonation_scale: 1.14,
            sdp_ratio: 0.30,
            noise: 0.62,
            noise_w: 0.80,
            assist_text: Some("任せてください！ちゃんとできますよ！"),
            assist_text_weight: 0.68,
        },
        "disgust" => EmotionVoiceProfile {
            length_mul: 1.04,
            intonation_scale: 0.90,
            sdp_ratio: 0.34,
            noise: 0.62,
            noise_w: 0.80,
            assist_text: Some("うっ……それはちょっと、遠慮したいです……。"),
            assist_text_weight: 0.72,
        },
        _ => EmotionVoiceProfile {
            length_mul: 1.00,
            intonation_scale: 1.00,
            sdp_ratio: 0.22,
            noise: 0.65,
            noise_w: 0.80,
            assist_text: None,
            assist_text_weight: 0.0,
        },
    }
}

/// Pause between spoken lines, so a reply reads like galgame dialogue.
const LINE_GAP: Duration = Duration::from_millis(1000);
/// How long a caption waits when its line has no voice to time it against.
const SILENT_DWELL: Duration = Duration::from_millis(1800);

/// Stop any in-progress speech immediately and let the caption withdraw.
pub fn stop(app: &AppHandle) {
    let _ = begin_speech();
    pet::speech_done(app);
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
    if lines.is_empty() {
        return;
    }
    let shell = settings::get();
    let system = shell.voice_backend == "system";
    let quiet = crate::companion::is_quiet();

    // Claim the utterance before any slow work, so a newer reply supersedes
    // this one even while the service is still warming up.
    let generation = begin_speech();

    let voiced: Vec<bool> = lines
        .iter()
        .map(|(ja, _, _)| !quiet && wants_voice(system, ja))
        .collect();
    let service_ready = if system || !voiced.iter().any(|voiced| *voiced) {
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
    for (index, (ja, zh, emotion)) in lines.iter().enumerate() {
        if !is_current(generation) {
            return;
        }

        let audible = voiced[index] && service_ready;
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
        if let Some((next_ja, _, next_emotion)) = lines.get(index + 1) {
            if !system && service_ready && wants_voice(system, next_ja) {
                prefetched = Some(synthesize_later(generation, &shell, next_ja, next_emotion));
            }
        }

        // The line's expression rides with it, so the face changes line by line.
        pet::set_emotion(app, emotion);
        pet::say_pair(app, zh, ja);
        if !ja.trim().is_empty() {
            eprintln!("[asumi] tts: line {} [{}] \"{}\"", index + 1, emotion, preview(ja));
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
            // failed request: let the line be read for a beat.
            std::thread::sleep(SILENT_DWELL);
            if !is_current(generation) {
                return;
            }
        }
        pet::speech_done(app);

        if index + 1 < lines.len() {
            std::thread::sleep(LINE_GAP);
        }
    }

    // Restore whatever expression/blush Asumi wore before this utterance started,
    // so she never freezes on the emotion of her closing sentence. The outfit is
    // untouched. Skipped when a newer utterance already owns the face.
    if is_current(generation) {
        pet::restore_emotion(app);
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
    let dir = std::env::temp_dir();
    let seq = SYNTH_SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("asumi-tts-{}-{seq}", std::process::id());
    let request_path = dir.join(format!("{tag}.json"));
    let audio_path = dir.join(format!("{tag}.wav"));

    let profile = voice_profile(emotion);
    let effective_length = (length * profile.length_mul).clamp(0.5, 2.0);
    let mut payload = json!({
        "text": text,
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

    let body = payload.to_string();
    std::fs::write(&request_path, body).map_err(|e| format!("could not stage the request: {e}"))?;

    let output = crate::paths::curl_command()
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
            &format!("{}/tts", base.trim_end_matches('/')),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("could not reach the voice service: {e}"))?;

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

    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("voice service answered with something that is not a WAV".into());
    }
    Ok(bytes)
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
    let player = crate::paths::powershell_command()
        .args([
            "-Command",
            "(New-Object System.Media.SoundPlayer $env:ASUMI_WAV_PATH).PlaySync()",
        ])
        .env("ASUMI_WAV_PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not play the audio: {e}"))?;

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    return Err("audio playback is not supported on this platform".into());

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Ok(await_player(generation, player))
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

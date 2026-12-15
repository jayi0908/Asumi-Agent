//! Ambient / character audio playback.
//!
//! Audio clips (BGM, voice snippets, sound effects) are copyrighted game or
//! user-supplied material, so they live outside this repository in the user's
//! configured `audio_dir` (defaulting to `<repo>/assets/audio` in dev).
//!
//! Playback runs through macOS `afplay` on a background worker so the MCP
//! server and UI never block. Only one track plays at a time; starting a new
//! track or calling `stop()` kills the previous player cleanly.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use serde::Serialize;

use crate::settings;

const EXTENSIONS: [&str; 7] = ["mp3", "wav", "m4a", "aac", "flac", "ogg", "aiff"];

#[derive(Clone)]
struct ActivePlayback {
    generation: u64,
    track: AudioTrack,
    started_at: Instant,
    looping: bool,
}

static PLAYER: Mutex<Option<(u64, Child)>> = Mutex::new(None);
static ACTIVE: Mutex<Option<ActivePlayback>> = Mutex::new(None);
static PLAY_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrack {
    /// Track identifier (filename without extension, NFC-normalized).
    pub name: String,
    /// File name including extension (NFC-normalized for display/matching).
    pub file: String,
    /// Exact absolute path on disk (kept raw for filesystem access on macOS).
    pub path: String,
}

/// Normalize Japanese NFD dakuten (`\u{3099}`) and handakuten (`\u{309A}`) sequences to NFC
/// so macOS APFS/HFS+ decomposed filenames match model/user NFC queries.
pub fn normalize_nfc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match chars.peek().copied() {
            Some('\u{3099}') => {
                if let Some(composed) = compose_dakuten(ch) {
                    chars.next();
                    out.push(composed);
                } else {
                    out.push(ch);
                }
            }
            Some('\u{309A}') => {
                if let Some(composed) = compose_handakuten(ch) {
                    chars.next();
                    out.push(composed);
                } else {
                    out.push(ch);
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn compose_dakuten(base: char) -> Option<char> {
    match base {
        'う' => Some('ゔ'),
        'ウ' => Some('ヴ'),
        'ゝ' => Some('ゞ'),
        'ヽ' => Some('ヾ'),
        'ワ' => Some('ヷ'),
        'ヰ' => Some('ヸ'),
        'ヱ' => Some('ヹ'),
        'ヲ' => Some('ヺ'),
        'か' | 'き' | 'く' | 'け' | 'こ'
        | 'さ' | 'し' | 'す' | 'せ' | 'そ'
        | 'た' | 'ち' | 'つ' | 'て' | 'と'
        | 'は' | 'ひ' | 'ふ' | 'へ' | 'ほ'
        | 'カ' | 'キ' | 'ク' | 'ケ' | 'コ'
        | 'サ' | 'シ' | 'ス' | 'セ' | 'ソ'
        | 'タ' | 'チ' | 'ツ' | 'テ' | 'ト'
        | 'ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ' => char::from_u32(base as u32 + 1),
        _ => None,
    }
}

fn compose_handakuten(base: char) -> Option<char> {
    match base {
        'は' | 'ひ' | 'ふ' | 'へ' | 'ほ'
        | 'ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ' => char::from_u32(base as u32 + 2),
        _ => None,
    }
}

/// Directory scanned for audio clips: `settings.audio_dir` or bundled/dev `assets/audio`.
pub fn dir() -> PathBuf {
    let configured = settings::get().audio_dir.trim().to_string();
    if !configured.is_empty() {
        return crate::paths::expand_tilde(&configured);
    }
    crate::paths::resolve_resource("assets/audio")
}

/// List all playable audio tracks in a specific directory.
fn list_tracks_in(root: &Path) -> Vec<AudioTrack> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut tracks = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) {
            continue;
        }
        let file_raw = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let name_raw = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(file_raw);
        let file = normalize_nfc(file_raw);
        let name = normalize_nfc(name_raw);
        tracks.push(AudioTrack {
            name,
            file,
            path: path.to_string_lossy().to_string(),
        });
    }
    tracks.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    tracks
}

/// List all playable audio tracks in the configured audio directory.
pub fn list_tracks() -> Vec<AudioTrack> {
    list_tracks_in(&dir())
}

/// Resolve a user/model-supplied track name inside `root` (matching NFC/NFD stem,
/// filename, case-insensitive, or unique substring).
fn resolve_track_in(root: &Path, query: &str) -> Option<AudioTrack> {
    let q = normalize_nfc(query.trim());
    if q.is_empty() {
        return None;
    }
    let tracks = list_tracks_in(root);
    if let Some(exact) = tracks.iter().find(|t| t.name == q || t.file == q) {
        return Some(exact.clone());
    }
    let lower = q.to_lowercase();
    if let Some(ci) = tracks
        .iter()
        .find(|t| t.name.to_lowercase() == lower || t.file.to_lowercase() == lower)
    {
        return Some(ci.clone());
    }
    let mut partial = tracks
        .iter()
        .filter(|t| t.name.to_lowercase().contains(&lower) || t.file.to_lowercase().contains(&lower));
    match (partial.next(), partial.next()) {
        (Some(only), None) => Some(only.clone()),
        _ => None,
    }
}

/// Resolve a user/model-supplied track name (matching NFC/NFD stem, filename, case-insensitive, or unique substring).
pub fn resolve_track(query: &str) -> Option<AudioTrack> {
    resolve_track_in(&dir(), query)
}

/// Return the currently playing local audio track, elapsed seconds, and loop flag.
pub fn current_track() -> Option<(AudioTrack, u64, bool)> {
    let Ok(guard) = ACTIVE.lock() else {
        return None;
    };
    let active = guard.as_ref()?;
    if PLAY_SEQ.load(Ordering::SeqCst) != active.generation {
        return None;
    }
    Some((
        active.track.clone(),
        active.started_at.elapsed().as_secs(),
        active.looping,
    ))
}

/// Stop any currently playing track.
pub fn stop() {
    PLAY_SEQ.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut guard) = ACTIVE.lock() {
        *guard = None;
    }
    kill_active();
}

/// Alias for app exit cleanup.
pub fn shutdown() {
    stop();
}

fn kill_active() {
    if let Ok(mut guard) = PLAYER.lock() {
        if let Some((_, mut child)) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Play a track by name (stem or filename), optionally looping.
pub fn play(name: &str, volume: Option<f32>, looping: bool) -> Result<AudioTrack, String> {
    let track = resolve_track(name).ok_or_else(|| {
        let root = dir();
        format!(
            "找不到音频「{name}」（目录：{}）。请先用 asumi_audio_list 查看可用音频。",
            root.display()
        )
    })?;

    let vol = volume
        .unwrap_or_else(|| settings::get().audio_volume)
        .clamp(0.05, 2.0);
    crate::sing::stop_quiet();
    let generation = PLAY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    kill_active();
    if let Ok(mut guard) = ACTIVE.lock() {
        *guard = Some(ActivePlayback {
            generation,
            track: track.clone(),
            started_at: Instant::now(),
            looping,
        });
    }

    let path = PathBuf::from(&track.path);
    std::thread::spawn(move || {
        play_worker(generation, &path, vol, looping);
    });

    eprintln!(
        "[asumi] audio play -> {} (volume={vol:.2}, loop={looping})",
        track.file
    );
    Ok(track)
}

#[cfg(target_os = "macos")]
fn play_worker(generation: u64, path: &Path, volume: f32, looping: bool) {
    loop {
        if PLAY_SEQ.load(Ordering::SeqCst) != generation {
            return;
        }
        let child = Command::new("/usr/bin/afplay")
            .arg("-v")
            .arg(format!("{volume:.2}"))
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = child else {
            eprintln!("[asumi] afplay failed to start for {}", path.display());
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

        // Wait until this playback finishes or is superseded by a newer generation.
        loop {
            std::thread::sleep(std::time::Duration::from_millis(120));
            if PLAY_SEQ.load(Ordering::SeqCst) != generation {
                return;
            }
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
        }

        if !looping {
            if let Ok(mut guard) = ACTIVE.lock() {
                if guard.as_ref().map(|a| a.generation) == Some(generation) {
                    *guard = None;
                }
            }
            return;
        }
    }
}

#[cfg(target_os = "windows")]
fn play_worker(generation: u64, path: &Path, volume: f32, looping: bool) {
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
    loop {
        if PLAY_SEQ.load(Ordering::SeqCst) != generation {
            return;
        }
        let child = crate::paths::powershell_command()
            .args(["-Sta", "-Command", script])
            .env("ASUMI_AUDIO_PATH", path)
            .env("ASUMI_AUDIO_VOL", format!("{:.2}", volume.clamp(0.0, 1.0)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = child else {
            eprintln!("[asumi] Windows MediaPlayer failed to start for {}", path.display());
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

        loop {
            std::thread::sleep(std::time::Duration::from_millis(120));
            if PLAY_SEQ.load(Ordering::SeqCst) != generation {
                return;
            }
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
        }

        if !looping {
            if let Ok(mut guard) = ACTIVE.lock() {
                if guard.as_ref().map(|a| a.generation) == Some(generation) {
                    *guard = None;
                }
            }
            return;
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn play_worker(_generation: u64, path: &Path, _volume: f32, _looping: bool) {
    eprintln!("[asumi] audio playback not implemented on this platform: {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_nfd_japanese_to_nfc() {
        let nfd = "三度日のオルコ\u{3099}ール.mp3";
        assert_eq!(normalize_nfc(nfd), "三度日のオルゴール.mp3");
        assert_eq!(normalize_nfc("は\u{309A}ひ\u{309A}ふ\u{3099}"), "ぱぴぶ");
    }

    #[test]
    fn resolves_local_orgel_track_in_nfc_and_nfd() {
        let dir = std::env::temp_dir().join(format!("asumi-audio-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp audio dir");
        let nfd_file = dir.join("三度日のオルコ\u{3099}ール.mp3");
        std::fs::write(&nfd_file, b"stub").expect("write dummy NFD audio file");

        let found_stem = resolve_track_in(&dir, "三度日のオルゴール");
        assert!(found_stem.is_some(), "expected NFC stem lookup to match NFD file on disk");
        let found_file = resolve_track_in(&dir, "三度日のオルコ\u{3099}ール.mp3");
        assert!(found_file.is_some(), "expected NFD file lookup to match");
        let found_sub = resolve_track_in(&dir, "オルゴール");
        assert!(found_sub.is_some(), "expected unique substring lookup to match");
        assert!(Path::new(&found_stem.unwrap().path).is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

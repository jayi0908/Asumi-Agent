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

use serde::Serialize;

use crate::settings;

const EXTENSIONS: [&str; 7] = ["mp3", "wav", "m4a", "aac", "flac", "ogg", "aiff"];

static PLAYER: Mutex<Option<(u64, Child)>> = Mutex::new(None);
static PLAY_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioTrack {
    /// Track identifier (filename without extension, or relative path stem).
    pub name: String,
    /// File name including extension.
    pub file: String,
    /// Absolute path on disk.
    pub path: String,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Directory scanned for audio clips: `settings.audio_dir` or `<repo>/assets/audio`.
pub fn dir() -> PathBuf {
    let configured = settings::get().audio_dir.trim().to_string();
    if !configured.is_empty() {
        return PathBuf::from(configured);
    }
    repo_root().join("assets").join("audio")
}

/// List all playable audio tracks in the configured audio directory.
pub fn list_tracks() -> Vec<AudioTrack> {
    let root = dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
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
        let file = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&file)
            .to_string();
        tracks.push(AudioTrack {
            name,
            file,
            path: path.to_string_lossy().to_string(),
        });
    }
    tracks.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    tracks
}

/// Resolve a user/model-supplied track name (matching stem, filename, or case-insensitive stem).
fn resolve_track(query: &str) -> Option<AudioTrack> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let tracks = list_tracks();
    if let Some(exact) = tracks.iter().find(|t| t.name == q || t.file == q) {
        return Some(exact.clone());
    }
    let lower = q.to_ascii_lowercase();
    tracks
        .into_iter()
        .find(|t| t.name.to_ascii_lowercase() == lower || t.file.to_ascii_lowercase() == lower)
}

/// Stop any currently playing track.
pub fn stop() {
    PLAY_SEQ.fetch_add(1, Ordering::SeqCst);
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
    let generation = PLAY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
    kill_active();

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
            return;
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn play_worker(_generation: u64, path: &Path, _volume: f32, _looping: bool) {
    eprintln!("[asumi] audio playback not implemented on this platform: {}", path.display());
}

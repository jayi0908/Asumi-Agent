//! Shell-side settings: how Asumi looks, sounds, and presents herself.
//!
//! These are the settings that belong to the desktop shell rather than to the
//! agent. Anything about the model, the persona, or skills lives in the
//! engine's own settings document and is edited in the engine's UI; nothing is
//! duplicated here.
//!
//! The store is a small JSON file in the app's config directory, so it is
//! shared by the tray, the pet window, and the settings window, and survives
//! restarts.

use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// How Asumi enters and leaves the screen. There is no top-right peek: the
/// sprite form is anchored to the bottom-right corner.
pub const APPEARANCES: [&str; 2] = ["fade", "peek-bottom"];

/// Whether and how long Asumi stays on screen.
pub const PRESENCES: [&str; 3] = ["always", "ghost", "hidden"];

/// Which engine voices Asumi.
pub const VOICE_BACKENDS: [&str; 2] = ["asumi", "system"];

/// What the pet is wearing: the chibi sticker, or the layered game sprite.
pub const PET_FORMS: [&str; 2] = ["sd", "tachie"];

/// Resolution packs the sprite form can load. `fa` is the bust crop and is not
/// selectable — the settings list only borrows it for thumbnails.
pub const SPRITE_PACKS: [&str; 3] = ["no", "z1", "z2"];

/// How a sprite body is chosen for each appearance.
pub const SPRITE_MODES: [&str; 3] = ["fixed", "subset", "all"];

/// Settings window visual theme preference.
pub const SETTINGS_THEMES: [&str; 3] = ["system", "light", "dark"];

/// Known external agent desktop applications that Asumi can launch.
pub const KNOWN_HARNESSES: [&str; 3] = [
    "DeepSeek Harness Uncensored",
    "DeepSeek Harness",
    "Antigravity",
];

/// Check whether a macOS `.app` bundle with `name` exists in `/Applications` or `~/Applications`.
pub fn harness_installed(name: &str) -> bool {
    let bundle = format!("{name}.app");
    if PathBuf::from("/Applications").join(&bundle).exists() {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        if PathBuf::from(home).join("Applications").join(&bundle).exists() {
            return true;
        }
    }
    false
}

/// Scan `/Applications` (and `~/Applications`) for installed supported Harnesses.
pub fn detected_harnesses() -> Vec<String> {
    KNOWN_HARNESSES
        .iter()
        .filter(|name| harness_installed(name))
        .map(|name| (*name).to_string())
        .collect()
}

const FILE: &str = "shell-settings.json";

/// One configured information source for periodic / on-demand digest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeedSource {
    /// Human-readable label, e.g. "Hacker News" or "DeepSeek Blog".
    pub name: String,
    /// Website, RSS/Atom feed, or social URL.
    pub url: String,
    /// Optional focus note, e.g. "关注 AI Agent 与 Rust 相关动态".
    pub note: String,
}

/// Persisted shell settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ShellSettings {
    /// Appearance module: `fade` | `peek-bottom`.
    pub appearance: String,
    /// Presence mode: `always` | `ghost` | `hidden`.
    pub presence: String,
    /// Voice for every script; empty means "pick by script".
    pub voice: String,
    /// Voice for kana text.
    pub voice_ja: String,
    /// Voice for Han text without kana.
    pub voice_zh: String,
    /// Voice for everything else.
    pub voice_en: String,
    /// When true the pet ignores the pointer, so clicks pass through to
    /// whatever is behind her. Turning it off is what lets the pet be dragged
    /// and right-clicked.
    pub click_through: bool,
    /// Whether the pet window floats above every other window.
    pub on_top: bool,
    /// Whether the pet follows the user across virtual desktops / Spaces.
    pub all_spaces: bool,
    /// When true the pet cannot be dragged; she stays where she is.
    pub no_move: bool,
    /// Saved top-left position of the pet in physical pixels. `None` means she
    /// is parked in the bottom-right corner and should follow the work area.
    pub pet_x: Option<i32>,
    /// See [`pet_x`].
    pub pet_y: Option<i32>,
    /// Voice backend: `asumi` (the cloned voice service) or `system` (`say`).
    pub voice_backend: String,
    /// Where the Asumi-TTS repository lives. Empty means "do not launch".
    pub tts_repo: String,
    /// Base URL of the voice service.
    pub tts_url: String,
    /// Start the service on first use instead of requiring it to be running.
    pub tts_lazy_start: bool,
    /// Interpreter used to start the service.
    pub tts_python: String,
    /// Speech rate: the service's `length`, where >1 is slower.
    pub tts_length: f64,
    /// Which form the pet wears: `sd` (the chibi sticker) or `tachie` (the
    /// layered game sprite).
    pub pet_form: String,
    /// Where the layered sprite art lives. Empty means `<repo>/assets`.
    pub sprite_root: String,
    /// Resolution pack to load for the sprite form: `no` | `z1` | `z2` | `fa`.
    pub sprite_pack: String,
    /// How a body is chosen for each appearance: `fixed` | `subset` | `all`.
    pub sprite_mode: String,
    /// The one body loaded in `fixed` mode.
    pub sprite_body: String,
    /// The bodies eligible in `subset` mode.
    pub sprite_bodies: Vec<String>,
    /// macOS Shortcuts the agent is allowed to run, by name.
    pub shortcuts: Vec<String>,
    /// Shell scripts the agent is allowed to run, as absolute paths.
    pub scripts: Vec<String>,
    /// Local port for the Streamable HTTP MCP server (`127.0.0.1:<port>/mcp`).
    pub mcp_port: u16,
    /// When true, `asumi_say` speaks even long replies (replaces `/asumi`).
    pub force_speak: bool,
    /// External agent app opened from the tray / pet context menu.
    pub dsh_app: String,
    /// Directory containing ambient/character audio files. Empty means `<repo>/assets/audio`.
    pub audio_dir: String,
    /// Default playback volume for `audio.rs` (0.05..=2.0).
    pub audio_volume: f32,
    /// Configured information sources for Asumi's digest skill.
    pub feeds: Vec<FeedSource>,
    /// Enable gentle local startup greetings, hourly stretch & late-night reminders.
    pub companion_reminders: bool,
    /// Copy a ready-to-paste DSH prompt when files are dropped onto Asumi.
    pub inbox_auto_copy: bool,
    /// Unix day (`secs / 86400`) when Asumi first met the user, for companionship day count.
    pub first_met_day: u64,
    /// Subtitle backdrop hex color, e.g. `#180c2e`.
    pub caption_bg_color: String,
    /// Subtitle backdrop opacity (`0.0` = transparent, `1.0` = opaque).
    pub caption_bg_opacity: f32,
    /// Enable official Gemini API multimodal audio listening in `asumi_music_analyze`.
    pub gemini_enable_audio: bool,
    /// Optional official Gemini API Key (if empty, falls back to env / DSH `.credentials.yaml`).
    pub gemini_api_key: String,
    /// Gemini model id used for multimodal audio listening, e.g. `gemini-2.5-flash`.
    pub gemini_audio_model: String,
    /// When launching Antigravity, inject scoped local proxy env vars (matching `antigravity-proxy-macos.command`).
    pub agy_inject_proxy: bool,
    /// Optional explicit local proxy port for Antigravity launch (e.g. `7890`); empty = auto-detect.
    pub agy_proxy_port: String,
    /// Settings UI color theme: `system` | `light` | `dark`.
    pub settings_theme: String,
}

impl Default for ShellSettings {
    fn default() -> Self {
        let default_harness = detected_harnesses()
            .into_iter()
            .next()
            .unwrap_or_else(|| "DeepSeek Harness Uncensored".to_string());
        Self {
            appearance: "fade".to_string(),
            presence: "always".to_string(),
            voice: crate::voice::default_voice_all(),
            voice_ja: crate::voice::default_voice("ja"),
            voice_zh: crate::voice::default_voice("zh"),
            voice_en: crate::voice::default_voice("en"),
            click_through: false,
            on_top: true,
            all_spaces: true,
            no_move: false,
            pet_x: None,
            pet_y: None,
            voice_backend: "asumi".to_string(),
            tts_repo: String::new(),
            tts_url: "http://127.0.0.1:8077".to_string(),
            tts_lazy_start: true,
            tts_python: "python3".to_string(),
            tts_length: 1.0,
            pet_form: "sd".to_string(),
            sprite_root: String::new(),
            sprite_pack: "z1".to_string(),
            sprite_mode: "all".to_string(),
            sprite_body: String::new(),
            sprite_bodies: Vec::new(),
            shortcuts: Vec::new(),
            scripts: Vec::new(),
            mcp_port: crate::mcp::DEFAULT_PORT,
            force_speak: false,
            dsh_app: default_harness,
            audio_dir: String::new(),
            audio_volume: 0.8,
            feeds: Vec::new(),
            companion_reminders: true,
            inbox_auto_copy: true,
            first_met_day: 0,
            caption_bg_color: "#180c2e".to_string(),
            caption_bg_opacity: 0.76,
            gemini_enable_audio: true,
            gemini_api_key: String::new(),
            gemini_audio_model: "gemini-2.5-flash".to_string(),
            agy_inject_proxy: false,
            agy_proxy_port: String::new(),
            settings_theme: "dark".to_string(),
        }
    }
}

impl ShellSettings {
    /// Clamp free-form values, so a hand-edited file cannot put the shell in a
    /// state no surface can select its way out of.
    fn normalized(mut self) -> Self {
        if !APPEARANCES.contains(&self.appearance.as_str()) {
            self.appearance = ShellSettings::default().appearance;
        }
        if !PRESENCES.contains(&self.presence.as_str()) {
            self.presence = ShellSettings::default().presence;
        }
        if !VOICE_BACKENDS.contains(&self.voice_backend.as_str()) {
            self.voice_backend = ShellSettings::default().voice_backend;
        }
        if !PET_FORMS.contains(&self.pet_form.as_str()) {
            self.pet_form = ShellSettings::default().pet_form;
        }
        if !SPRITE_PACKS.contains(&self.sprite_pack.as_str()) {
            self.sprite_pack = ShellSettings::default().sprite_pack;
        }
        if !SPRITE_MODES.contains(&self.sprite_mode.as_str()) {
            self.sprite_mode = ShellSettings::default().sprite_mode;
        }
        // A rate outside this range is a hand-edit mistake; clamp rather than
        // let it reach the model.
        self.tts_length = self.tts_length.clamp(0.5, 2.0);
        if self.mcp_port == 0 {
            self.mcp_port = crate::mcp::DEFAULT_PORT;
        }
        // If the saved Harness app is empty or no longer installed, switch to an installed one.
        let installed = detected_harnesses();
        if self.dsh_app.trim().is_empty()
            || (!installed.is_empty() && !harness_installed(self.dsh_app.trim()))
        {
            if let Some(first) = installed.into_iter().next() {
                self.dsh_app = first;
            } else if self.dsh_app.trim().is_empty() {
                self.dsh_app = "DeepSeek Harness Uncensored".to_string();
            }
        }
        self.audio_volume = self.audio_volume.clamp(0.05, 2.0);
        self.caption_bg_opacity = self.caption_bg_opacity.clamp(0.0, 1.0);
        if !is_hex_color(&self.caption_bg_color) {
            self.caption_bg_color = "#180c2e".to_string();
        }
        if self.gemini_audio_model.trim().is_empty() {
            self.gemini_audio_model = "gemini-2.5-flash".to_string();
        }
        if !SETTINGS_THEMES.contains(&self.settings_theme.as_str()) {
            self.settings_theme = "dark".to_string();
        }
        self.agy_proxy_port = self.agy_proxy_port.trim().to_string();
        self.feeds.retain(|f| !f.url.trim().is_empty());
        self
    }
}

fn is_hex_color(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(u8::is_ascii_hexdigit)
}

static SETTINGS: Mutex<Option<ShellSettings>> = Mutex::new(None);

fn path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(FILE))
}

/// Absolute path to the persisted `shell-settings.json` file.
pub fn config_file_path(app: &AppHandle) -> Option<PathBuf> {
    path(app)
}

/// Read the settings from disk into the process cache.
pub fn load(app: &AppHandle) -> ShellSettings {
    let loaded = path(app)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<ShellSettings>(&text).ok())
        .unwrap_or_default()
        .normalized();

    if let Ok(mut guard) = SETTINGS.lock() {
        *guard = Some(loaded.clone());
    }
    loaded
}

/// The current settings, falling back to defaults before `load` has run.
pub fn get() -> ShellSettings {
    SETTINGS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

/// Replace the settings in memory, then persist them.
///
/// Writing is best-effort: losing the file costs the user their preferences,
/// which must not stop the tray or the pet from responding.
pub fn put(app: &AppHandle, next: ShellSettings) -> ShellSettings {
    let next = next.normalized();
    if let Ok(mut guard) = SETTINGS.lock() {
        *guard = Some(next.clone());
    }
    if let Some(path) = path(app) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&next) {
            Ok(text) => {
                if let Err(error) = std::fs::write(&path, format!("{text}\n")) {
                    eprintln!("[asumi] could not save shell settings: {error}");
                }
            }
            Err(error) => eprintln!("[asumi] could not encode shell settings: {error}"),
        }
    }
    next
}

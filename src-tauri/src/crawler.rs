//! Extensible skill-like notification crawler, component pipeline, and local feed store.
//!
//! Inspired by community architectures (Huginn pipelines, RSSHub routes/components,
//! and changedetection.io monitors), each [`CrawlerTarget`] assembles:
//!   1. One **Fetcher** (`builtin:http_public`, `builtin:cas_sso`, `builtin:webhook`, or `custom:<slug>`)
//!   2. One or more chained **Processors / Formatters** (`builtin:auto_parse`, `builtin:rss_atom`,
//!      `builtin:html_selector`, `builtin:regex_extract`, `builtin:json_extract`, `builtin:page_diff`,
//!      `builtin:keyword_filter`, `builtin:template_formatter`, or `custom:<slug>`)
//!   3. A **Schedule** (`interval` minutes, `daily` HH:MM slots, or `manual` / real-time webhook)
//!   4. **Notification & Retention** rules (macOS system notification + optional pet reaction)

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dom_query::{Document, Matcher};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use url::Url;

use crate::{companion, mcp, pet, settings, tray, tts};

const TARGETS_FILE: &str = "crawler-targets.json";
const ITEMS_FILE: &str = "crawler-items.json";
const KEYCHAIN_SERVICE: &str = "com.asumi.agent.crawler";
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_SEEN_PER_TARGET: usize = 500;
const MAX_WEBHOOK_QUEUE: usize = 200;
const MAX_STORED_ITEMS: usize = 2000;
const MAX_SCRIPT_OUTPUT: usize = 2 * 1024 * 1024;

static TARGETS_LOCK: Mutex<()> = Mutex::new(());
static ITEMS_LOCK: Mutex<()> = Mutex::new(());
static WEBHOOK_QUEUE_LOCK: Mutex<()> = Mutex::new(());
static BG_WEBVIEW_LOCK: Mutex<()> = Mutex::new(());
static RUNNING_TARGETS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static ID_SEQ: AtomicU64 = AtomicU64::new(1);

// ─────────────────────────────────────────────────────────────────────────────
// Data Structures
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentParamSpec {
    pub key: String,
    pub label: String,
    /// `"text" | "password" | "number" | "boolean" | "select" | "textarea"`
    #[serde(default = "default_param_kind")]
    pub kind: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub default_value: Value,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub options: Vec<Value>,
}

fn default_param_kind() -> String {
    "text".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentMeta {
    pub id: String,
    pub name: String,
    /// `"fetcher"` | `"processor"`
    pub kind: String,
    /// `"fetch"` | `"extract"` | `"transform"`
    pub stage_hint: String,
    /// `"builtin"` | `"bundled"` | `"custom"`
    pub source: String,
    pub description: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub params_schema: Vec<ComponentParamSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ComponentStep {
    pub component_id: String,
    pub params: Value,
}

impl Default for ComponentStep {
    fn default() -> Self {
        Self {
            component_id: "builtin:http_public".to_string(),
            params: json!({}),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CrawlSchedule {
    /// `"interval"` | `"daily"` | `"manual"`
    pub mode: String,
    pub interval_mins: u64,
    pub daily_times: Vec<String>,
}

impl Default for CrawlSchedule {
    fn default() -> Self {
        Self {
            mode: "interval".to_string(),
            interval_mins: 30,
            daily_times: vec!["09:00".to_string(), "18:00".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CrawlerTarget {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub url: String,
    pub note: String,
    pub fetcher: ComponentStep,
    pub processors: Vec<ComponentStep>,
    pub schedule: CrawlSchedule,
    pub notify_system: bool,
    pub notify_pet: bool,
    pub max_keep_items: usize,
}

impl Default for CrawlerTarget {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: true,
            url: String::new(),
            note: String::new(),
            fetcher: ComponentStep {
                component_id: "builtin:http_public".to_string(),
                params: json!({}),
            },
            processors: vec![ComponentStep {
                component_id: "builtin:auto_parse".to_string(),
                params: json!({}),
            }],
            schedule: CrawlSchedule::default(),
            notify_system: true,
            notify_pet: true,
            max_keep_items: 100,
        }
    }
}

impl CrawlerTarget {
    fn normalized(mut self) -> Self {
        if self.id.trim().is_empty() {
            self.id = next_id("target");
        } else {
            self.id = sanitize_id(&self.id);
        }
        self.name = self.name.trim().to_string();
        self.url = self.url.trim().to_string();
        self.note = self.note.trim().to_string();
        if self.name.is_empty() {
            self.name = if !self.url.is_empty() {
                self.url.clone()
            } else {
                self.id.clone()
            };
        }
        if self.fetcher.component_id.trim().is_empty() {
            self.fetcher.component_id = "builtin:http_public".to_string();
        }
        if !self.fetcher.params.is_object() {
            self.fetcher.params = json!({});
        }
        // Auto-generate webhook token if builtin:webhook has none.
        if self.fetcher.component_id == "builtin:webhook" {
            let existing = self
                .fetcher
                .params
                .get("webhookToken")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if existing.is_empty() {
                let token = format!("whk_{}", &sha256_hex(&format!("{}:{}", self.id, now_millis()))[..16]);
                if let Some(obj) = self.fetcher.params.as_object_mut() {
                    obj.insert("webhookToken".to_string(), Value::String(token));
                }
            }
        }
        if self.processors.is_empty() {
            self.processors.push(ComponentStep {
                component_id: "builtin:auto_parse".to_string(),
                params: json!({}),
            });
        }
        for step in &mut self.processors {
            if !step.params.is_object() {
                step.params = json!({});
            }
        }
        if !matches!(self.schedule.mode.as_str(), "interval" | "daily" | "manual") {
            self.schedule.mode = "interval".to_string();
        }
        self.schedule.interval_mins = self.schedule.interval_mins.clamp(1, 10_080);
        self.schedule.daily_times = self
            .schedule
            .daily_times
            .iter()
            .filter_map(|t| normalize_hhmm(t))
            .collect();
        self.max_keep_items = self.max_keep_items.clamp(10, 500);
        self
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TargetRuntimeStatus {
    pub last_run_at: u64,
    pub last_success_at: u64,
    pub last_new_count: usize,
    pub last_error: String,
    pub auth_required: bool,
    pub consecutive_failures: u32,
    pub last_daily_trigger_slot: String,
    #[serde(skip_deserializing)]
    pub running: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct TargetsStore {
    targets: Vec<CrawlerTarget>,
    statuses: BTreeMap<String, TargetRuntimeStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RawPayload {
    pub target_id: String,
    pub source_url: String,
    pub final_url: String,
    pub status_code: u16,
    pub content_type: String,
    pub body: String,
    pub headers: BTreeMap<String, String>,
    pub fetched_at: u64,
    pub meta: Value,
}

impl Default for RawPayload {
    fn default() -> Self {
        Self {
            target_id: String::new(),
            source_url: String::new(),
            final_url: String::new(),
            status_code: 200,
            content_type: String::new(),
            body: String::new(),
            headers: BTreeMap::new(),
            fetched_at: now_unix(),
            meta: json!({}),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FeedItem {
    pub id: String,
    pub target_id: String,
    pub target_name: String,
    pub title: String,
    pub summary: String,
    pub content: String,
    pub url: String,
    pub author: String,
    pub category: String,
    pub published_at: u64,
    pub crawled_at: u64,
    pub read: bool,
    /// Transient raw JSON entry carried across in-memory processor steps
    /// (e.g. `json_extract` -> `template_formatter`), never persisted to disk.
    #[serde(skip, default)]
    pub(crate) raw_entry: Option<Value>,
}

impl Default for FeedItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            target_id: String::new(),
            target_name: String::new(),
            title: String::new(),
            summary: String::new(),
            content: String::new(),
            url: String::new(),
            author: String::new(),
            category: String::new(),
            published_at: 0,
            crawled_at: now_unix(),
            read: false,
            raw_entry: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct FeedItemStore {
    items: Vec<FeedItem>,
    seen_fingerprints: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrawlRunReport {
    pub target_id: String,
    pub target_name: String,
    pub ok: bool,
    pub auth_required: bool,
    pub new_count: usize,
    pub total_extracted: usize,
    pub error: String,
}

#[derive(Debug)]
enum CrawlError {
    AuthRequired(String),
    Failed(String),
}

impl CrawlError {
    fn message(&self) -> &str {
        match self {
            Self::AuthRequired(s) | Self::Failed(s) => s.as_str(),
        }
    }
    fn is_auth(&self) -> bool {
        matches!(self, Self::AuthRequired(_))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomComponentManifest {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    stage_hint: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    entry: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    params: Vec<ComponentParamSpec>,
}

#[derive(Debug, Clone)]
struct LoadedCustomComponent {
    meta: ComponentMeta,
    dir: PathBuf,
    entry_path: PathBuf,
    timeout_secs: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SecretOverride {
    pub(crate) password: Option<String>,
    pub(crate) cookie: Option<String>,
    pub(crate) webhook_secret: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageTrace {
    pub stage: String,
    pub component_id: String,
    pub component_name: String,
    pub elapsed_ms: u64,
    pub count: usize,
    pub detail: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities & Paths
// ─────────────────────────────────────────────────────────────────────────────

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn next_id(prefix: &str) -> String {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{seq}", now_millis())
}

fn sanitize_id(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        next_id("id")
    } else {
        cleaned
    }
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn normalize_hhmm(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    let h: u32 = h_str.trim().parse().ok()?;
    let m: u32 = m_str.trim().parse().ok()?;
    if h < 24 && m < 60 {
        Some(format!("{h:02}:{m:02}"))
    } else {
        None
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_dir(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| repo_root().join(".asumi-cache"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn targets_path(app: &AppHandle) -> PathBuf {
    config_dir(app).join(TARGETS_FILE)
}

fn items_path(app: &AppHandle) -> PathBuf {
    config_dir(app).join(ITEMS_FILE)
}

fn cookies_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-cookies");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn snapshots_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-snapshots");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn webhook_queue_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-webhook-queue");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn primary_components_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-components");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn dshu_components_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home)
        .join(".dsh-uncensored")
        .join("crawler-components")
}

fn bundled_components_dir() -> PathBuf {
    crate::paths::resolve_resource("integrations/crawler-components")
}

fn set_private_file_mode(path: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn resolve_url(base: &str, href: &str) -> String {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined) = base_url.join(trimmed) {
            return joined.to_string();
        }
    }
    trimmed.to_string()
}

fn compute_fingerprint(item: &FeedItem) -> String {
    let seed = if !item.id.trim().is_empty() {
        format!("id:{}", item.id.trim())
    } else if !item.url.trim().is_empty() {
        format!("url:{}|{}", item.url.trim(), item.title.trim())
    } else {
        format!("txt:{}|{}", item.title.trim(), truncate_chars(item.summary.trim(), 120))
    };
    sha256_hex(&seed)[..24].to_string()
}

fn is_target_running(target_id: &str) -> bool {
    RUNNING_TARGETS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|set| set.contains(target_id)))
        .unwrap_or(false)
}

fn try_mark_running(target_id: &str) -> bool {
    let Ok(mut guard) = RUNNING_TARGETS.lock() else {
        return false;
    };
    let set = guard.get_or_insert_with(HashSet::new);
    set.insert(target_id.to_string())
}

fn unmark_running(target_id: &str) {
    if let Ok(mut guard) = RUNNING_TARGETS.lock() {
        if let Some(set) = guard.as_mut() {
            set.remove(target_id);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// macOS Keychain Credential Store
// ─────────────────────────────────────────────────────────────────────────────

fn secret_account(target_id: &str, field: &str) -> String {
    format!("{}:{field}", sanitize_id(target_id))
}

#[cfg(target_os = "macos")]
fn keychain_set(account: &str, value: &str) -> Result<(), String> {
    let out = Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
            "-w",
            value,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法调用 macOS 钥匙串：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "写入 macOS 钥匙串失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_set(_account: &str, _value: &str) -> Result<(), String> {
    Err("钥匙串存储仅支持 macOS".to_string())
}

#[cfg(target_os = "macos")]
fn keychain_get(account: &str) -> Option<String> {
    let out = Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
            "-w",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

#[cfg(not(target_os = "macos"))]
fn keychain_get(_account: &str) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn keychain_delete(account: &str) {
    let _ = Command::new("/usr/bin/security")
        .args([
            "delete-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            account,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(target_os = "macos"))]
fn keychain_delete(_account: &str) {}

fn keychain_has(account: &str) -> bool {
    keychain_get(account).is_some()
}

// ─────────────────────────────────────────────────────────────────────────────
// Persistence & Migration
// ─────────────────────────────────────────────────────────────────────────────

fn load_targets_store(app: &AppHandle) -> TargetsStore {
    let path = targets_path(app);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<TargetsStore>(&s).ok())
        .unwrap_or_default()
}

fn save_targets_store(app: &AppHandle, store: &TargetsStore) {
    let path = targets_path(app);
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

fn load_items_store(app: &AppHandle) -> FeedItemStore {
    let path = items_path(app);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<FeedItemStore>(&s).ok())
        .unwrap_or_default()
}

fn save_items_store(app: &AppHandle, store: &FeedItemStore) {
    let path = items_path(app);
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

/// Initialize directories and migrate legacy `settings.feeds` if `crawler-targets.json` does not exist yet.
pub fn init(app: &AppHandle) {
    let _ = primary_components_dir(app);
    let _ = cookies_dir(app);
    let _ = snapshots_dir(app);
    let _ = webhook_queue_dir(app);

    let path = targets_path(app);
    if !path.is_file() {
        let legacy = settings::get().feeds;
        if !legacy.is_empty() {
            let _g = TARGETS_LOCK.lock();
            let mut store = TargetsStore::default();
            for feed in legacy {
                let url = feed.url.trim().to_string();
                if url.is_empty() {
                    continue;
                }
                let target = CrawlerTarget {
                    id: next_id("feed"),
                    name: if feed.name.trim().is_empty() {
                        url.clone()
                    } else {
                        feed.name.trim().to_string()
                    },
                    enabled: true,
                    url,
                    note: feed.note.trim().to_string(),
                    fetcher: ComponentStep {
                        component_id: "builtin:http_public".to_string(),
                        params: json!({}),
                    },
                    processors: vec![ComponentStep {
                        component_id: "builtin:auto_parse".to_string(),
                        params: json!({}),
                    }],
                    schedule: CrawlSchedule {
                        mode: "interval".to_string(),
                        interval_mins: 60,
                        daily_times: vec!["09:00".to_string()],
                    },
                    notify_system: true,
                    notify_pet: true,
                    max_keep_items: 100,
                }
                .normalized();
                store.targets.push(target);
            }
            save_targets_store(app, &store);
            eprintln!("[asumi] migrated {} legacy feed(s) into crawler targets", store.targets.len());
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Component Catalog (Built-in + Bundled + User Custom Skill-Like Components)
// ─────────────────────────────────────────────────────────────────────────────

fn param_spec(
    key: &str,
    label: &str,
    kind: &str,
    placeholder: &str,
    default_value: Value,
) -> ComponentParamSpec {
    ComponentParamSpec {
        key: key.to_string(),
        label: label.to_string(),
        kind: kind.to_string(),
        placeholder: placeholder.to_string(),
        default_value,
        required: false,
        options: Vec::new(),
    }
}

fn select_param(
    key: &str,
    label: &str,
    default_value: &str,
    options: &[(&str, &str)],
) -> ComponentParamSpec {
    ComponentParamSpec {
        key: key.to_string(),
        label: label.to_string(),
        kind: "select".to_string(),
        placeholder: String::new(),
        default_value: Value::String(default_value.to_string()),
        required: false,
        options: options
            .iter()
            .map(|(v, l)| json!({ "value": v, "label": l }))
            .collect(),
    }
}

pub fn builtin_components() -> Vec<ComponentMeta> {
    vec![
        // Fetchers
        ComponentMeta {
            id: "builtin:http_public".to_string(),
            name: "公开 HTTP / RSS 抓取".to_string(),
            kind: "fetcher".to_string(),
            stage_hint: "fetch".to_string(),
            source: "builtin".to_string(),
            description: "无需认证的通用网页、RSS/Atom 或 JSON 接口抓取，支持自定义请求头、代理与 GBK/UTF-8 自动解码。".to_string(),
            path: String::new(),
            params_schema: vec![
                select_param("method", "请求方法", "GET", &[("GET", "GET"), ("POST", "POST")]),
                param_spec("headers", "自定义请求头", "textarea", "每行一条 Key: Value，如 Accept: application/json", json!("")),
                param_spec("body", "请求体（POST 可选）", "textarea", "JSON 或表单内容", json!("")),
                param_spec("useCookieJar", "携带并持久化会话 Cookie（支持从内嵌浏览器继承登录态）", "boolean", "", json!(false)),
                param_spec("proxy", "代理地址（可选）", "text", "http://127.0.0.1:7890", json!("")),
                param_spec("timeoutSecs", "超时时间（秒）", "number", "25", json!(25)),
            ],
        },
        ComponentMeta {
            id: "builtin:webview_dom".to_string(),
            name: "浏览器动态渲染抓取（SPA / 动态页面）".to_string(),
            kind: "fetcher".to_string(),
            stage_hint: "fetch".to_string(),
            source: "builtin".to_string(),
            description: "使用隐藏的内置 WebKit 浏览器完整执行页面 JS（Angular / Vue / React）并自动共享内嵌浏览器的登录会话（Cookie / LocalStorage），剔除隐藏空模板后提取真实渲染内容，专治动态课程平台与门户。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("waitForSelector", "等待出现的 CSS 选择器（可选）", "text", "如 .notification-item, .notice-list li", json!("")),
                param_spec("waitMs", "渲染等待时间（毫秒）", "number", "3500", json!(3500)),
            ],
        },
        ComponentMeta {
            id: "builtin:cas_sso".to_string(),
            name: "CAS 统一身份认证抓取".to_string(),
            kind: "fetcher".to_string(),
            stage_hint: "fetch".to_string(),
            source: "builtin".to_string(),
            description: "自动复用 Cookie 会话，失效时提取 execution/lt 等隐藏表单字段完成 CAS 单点登录并跟随 ticket 跳转；支持密码加密脚本钩子与备用 Cookie，凭据存入 macOS 钥匙串。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("casLoginUrl", "CAS 登录地址（可留空自动跟随跳转）", "text", "https://sso.example.edu.cn/cas/login", json!("")),
                param_spec("serviceUrl", "回调 Service 地址（默认目标地址）", "text", "留空默认使用上方目标地址", json!("")),
                param_spec("username", "账号 / 学号", "text", "输入统一身份认证账号", json!("")),
                param_spec("usernameField", "账号表单字段名", "text", "username", json!("username")),
                param_spec("passwordField", "密码表单字段名", "text", "password", json!("password")),
                param_spec("extraFormFields", "附加表单字段（可选）", "textarea", "每行 key=value，如 _eventId=submit", json!("")),
                param_spec("passwordEncryptScript", "密码加密脚本路径（可选）", "text", "/path/to/encrypt.py（stdin 接收 password/salt/loginHtml）", json!("")),
                param_spec("timeoutSecs", "超时时间（秒）", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:webhook".to_string(),
            name: "Webhook 接收与拉取".to_string(),
            kind: "fetcher".to_string(),
            stage_hint: "fetch".to_string(),
            source: "builtin".to_string(),
            description: "在本地服务暴露 POST /webhook/<token> 接收外部推送（支持实时触发或队列汇聚），也可同时配置远程 URL 定时拉取。".to_string(),
            path: String::new(),
            params_schema: vec![
                select_param(
                    "mode",
                    "工作模式",
                    "both",
                    &[
                        ("both", "本地入站接收 + 远程定时拉取"),
                        ("inbound", "仅本地入站接收（/webhook/<token>）"),
                        ("poll", "仅定时拉取远程接口"),
                    ],
                ),
                param_spec("webhookToken", "入站 Token（自动生成）", "text", "whk_...", json!("")),
                param_spec("webhookImmediate", "收到入站推送时立即处理并通知", "boolean", "", json!(true)),
                select_param("pollMethod", "远程拉取方法", "GET", &[("GET", "GET"), ("POST", "POST")]),
                param_spec("pollHeaders", "远程拉取请求头（可选）", "textarea", "Key: Value", json!("")),
                param_spec("pollBody", "远程拉取请求体（POST 可选）", "textarea", "", json!("")),
            ],
        },
        // Processors
        ComponentMeta {
            id: "builtin:auto_parse".to_string(),
            name: "智能自动解析（RSS / JSON / 网页）".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "根据响应类型自动选择 RSS/Atom、JSON 或网页链接列表解析，适合快速上手。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("maxItems", "单次最多提取条数", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:rss_atom".to_string(),
            name: "RSS / Atom 订阅解析".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "解析标准 RSS 2.0、RDF 与 Atom 1.0 订阅源，自动清理摘要并保留正文内容与原文链接。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("maxItems", "单次最多提取条数", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:html_selector".to_string(),
            name: "HTML CSS 选择器列表提取".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "使用 CSS 选择器从公告栏/新闻列表页提取每条标题、链接、摘要与发布时间，自动补全相对 URL。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("itemSelector", "列表项选择器", "text", "如 ul.news-list li 或 .notice-item", json!("article, .news-list li, .notice-list li")),
                param_spec("titleSelector", "标题选择器（相对列表项）", "text", "如 a 或 .title（留空取整项文本）", json!("a")),
                param_spec("urlSelector", "链接选择器（相对列表项）", "text", "默认 a", json!("a")),
                param_spec("urlAttr", "链接属性名", "text", "href", json!("href")),
                param_spec("summarySelector", "摘要选择器（可选）", "text", "如 p, .desc", json!("")),
                param_spec("dateSelector", "日期选择器（可选）", "text", "如 .date, time, span.time", json!("")),
                param_spec("maxItems", "单次最多提取条数", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:regex_extract".to_string(),
            name: "正则表达式提取".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "用正则命名捕获组 (?P<title>...)、(?P<url>...)、(?P<summary>...)、(?P<date>...) 从任意文本提取通知条目。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("pattern", "正则表达式", "textarea", r#"<a[^>]+href="(?P<url>[^"]+)"[^>]*>(?P<title>[^<]+)</a>"#, json!("")),
                param_spec("maxItems", "单次最多提取条数", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:json_extract".to_string(),
            name: "JSON / Webhook 结构映射".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "按点路径提取 JSON 数组或 Webhook 负载中的标题、链接、摘要与正文；支持多字段回退（a | b）、按通知类型分派自然语言模板（typeTemplates）、枚举转译（enumMap）与时间本地化（| datetime）。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("itemsPath", "数组路径（留空自动识别）", "text", "如 notifications / data.list / queuedEvents", json!("")),
                param_spec("typeField", "通知类型字段（多态模板分派）", "text", "如 type（留空自动识别 type/event/action）", json!("")),
                param_spec("typeTemplates", "按类型自然语言模板（JSON 对象，可选）", "textarea", r#"{"homework_expiring_today":"课程《{{payload.course_name}}》的作业「{{payload.homework_title}}」将于 {{payload.end_time | datetime}} 截止","*":"【{{payload.course_name}}】{{payload.homework_title | payload.activity_title | type | map}}"}"#, json!("")),
                param_spec("titleTemplate", "通用标题模板（支持 {{a | b}} 与 | datetime）", "text", "如 【{{payload.course_name}}】{{payload.homework_title | payload.activity_title}}", json!("")),
                param_spec("titleField", "标题字段路径（支持 | 多字段回退）", "text", "如 payload.homework_title | payload.activity_title | title", json!("")),
                param_spec("urlField", "链接字段路径", "text", "如 url / html_url / link", json!("")),
                param_spec("urlTemplate", "链接拼接模板（可选）", "text", "如 https://example.edu.cn/course/{{payload.course_id}}/content", json!("")),
                param_spec("summaryTemplate", "摘要模板（可选）", "text", "如 {{type | map}} · {{payload.end_time | datetime}}", json!("")),
                param_spec("summaryField", "摘要字段路径", "text", "如 summary / description", json!("")),
                param_spec("enumMap", "枚举值自然语言映射（JSON 或每行 key=文案）", "textarea", r#"{"homework_expiring_today":"作业今日截止","homework_score_updated":"作业成绩已更新"}"#, json!("")),
                param_spec("contentField", "正文字段路径", "text", "如 content / body", json!("")),
                param_spec("idField", "唯一 ID 字段路径", "text", "如 id / sha / guid", json!("")),
                param_spec("dateField", "时间字段路径", "text", "如 timestamp / created_at / publishedAt", json!("")),
                param_spec("maxItems", "单次最多提取条数", "number", "30", json!(30)),
            ],
        },
        ComponentMeta {
            id: "builtin:page_diff".to_string(),
            name: "网页内容变动监控（Diff）".to_string(),
            kind: "processor".to_string(),
            stage_hint: "extract".to_string(),
            source: "builtin".to_string(),
            description: "借鉴 changedetection.io：监控整页或指定 CSS 区域的正文文本变化，仅在发生实质变动时生成增删对比通知。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("focusSelector", "监控区域 CSS 选择器（留空监控整页）", "text", "如 #main-content 或 .announcement", json!("")),
                param_spec("ignoreRegex", "忽略动态噪声正则（可选）", "text", r#"如 \d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}"#, json!("")),
            ],
        },
        ComponentMeta {
            id: "builtin:keyword_filter".to_string(),
            name: "关键词过滤".to_string(),
            kind: "processor".to_string(),
            stage_hint: "transform".to_string(),
            source: "builtin".to_string(),
            description: "按包含/排除关键词筛选提取出的条目（多个关键词用逗号或换行分隔）。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("includeKeywords", "必须包含其一（留空不过滤）", "textarea", "如 奖学金, 选课, 通知", json!("")),
                param_spec("excludeKeywords", "排除包含任意关键词的条目", "textarea", "如 广告, 招聘", json!("")),
                param_spec("caseSensitive", "区分大小写", "boolean", "", json!(false)),
            ],
        },
        ComponentMeta {
            id: "builtin:template_formatter".to_string(),
            name: "模板格式化与修饰".to_string(),
            kind: "processor".to_string(),
            stage_hint: "transform".to_string(),
            source: "builtin".to_string(),
            description: "统一格式化标题与摘要，支持 {{title}}、{{summary}}、{{target}}、{{author}}、{{category}}、{{url}}，以及上游 JSON 条目字段插值与枚举映射。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("titleTemplate", "标题模板（留空保持原标题）", "text", "如 【{{target}}】{{title}}", json!("")),
                param_spec("summaryTemplate", "摘要模板（留空保持原摘要）", "text", "如 {{category}} · {{summary}}", json!("")),
                param_spec("enumMap", "枚举映射表（可选，JSON 或每行 key=文案）", "textarea", "", json!("")),
                param_spec("summaryMaxChars", "摘要最大字数", "number", "180", json!(180)),
                param_spec("stripHtml", "清理正文残留 HTML 标签", "boolean", "", json!(true)),
            ],
        },
    ]
}

fn parse_skill_md_description(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("description:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn scan_custom_components_root(
    root: &Path,
    source: &str,
    out: &mut BTreeMap<String, LoadedCustomComponent>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let manifest_path = dir.join("component.json");
        if !manifest_path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<CustomComponentManifest>(&raw) else {
            eprintln!("[asumi] invalid crawler component manifest: {}", manifest_path.display());
            continue;
        };
        let folder_slug = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("custom")
            .to_string();
        let slug = if manifest.id.trim().is_empty() {
            sanitize_id(&folder_slug)
        } else {
            sanitize_id(&manifest.id)
        };
        let component_id = format!("custom:{slug}");
        if out.contains_key(&component_id) {
            // Higher-priority root already registered this slug.
            continue;
        }
        let kind = match manifest.kind.trim().to_ascii_lowercase().as_str() {
            "fetcher" => "fetcher".to_string(),
            _ => "processor".to_string(),
        };
        let stage_hint = if !manifest.stage_hint.trim().is_empty() {
            manifest.stage_hint.trim().to_string()
        } else if kind == "fetcher" {
            "fetch".to_string()
        } else {
            "transform".to_string()
        };
        let entry_rel = if manifest.entry.trim().is_empty() {
            "run.py".to_string()
        } else {
            manifest.entry.trim().to_string()
        };
        let entry_path = dir.join(&entry_rel);
        if !entry_path.is_file() {
            continue;
        }
        let desc = if !manifest.description.trim().is_empty() {
            manifest.description.trim().to_string()
        } else {
            parse_skill_md_description(&dir.join("SKILL.md")).unwrap_or_default()
        };
        let meta = ComponentMeta {
            id: component_id.clone(),
            name: if manifest.name.trim().is_empty() {
                slug.clone()
            } else {
                manifest.name.trim().to_string()
            },
            kind,
            stage_hint,
            source: source.to_string(),
            description: desc,
            path: dir.to_string_lossy().to_string(),
            params_schema: manifest.params,
        };
        out.insert(
            component_id,
            LoadedCustomComponent {
                meta,
                dir,
                entry_path,
                timeout_secs: manifest.timeout_secs.unwrap_or(30).clamp(3, 120),
            },
        );
    }
}

fn discover_custom_components(app: &AppHandle) -> BTreeMap<String, LoadedCustomComponent> {
    let mut map = BTreeMap::new();
    // Priority order: user app_config_dir -> ~/.dsh-uncensored -> repo bundled
    scan_custom_components_root(&primary_components_dir(app), "custom", &mut map);
    scan_custom_components_root(&dshu_components_dir(), "custom", &mut map);
    scan_custom_components_root(&bundled_components_dir(), "bundled", &mut map);
    map
}

fn all_components(app: &AppHandle) -> Vec<ComponentMeta> {
    let mut list = builtin_components();
    for custom in discover_custom_components(app).into_values() {
        list.push(custom.meta);
    }
    list
}

// ─────────────────────────────────────────────────────────────────────────────
// HTTP / Curl & Charset Decoding
// ─────────────────────────────────────────────────────────────────────────────

fn parse_headers_param(val: Option<&Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(v) = val else { return out };
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                if !k.trim().is_empty() {
                    out.push((k.trim().to_string(), s.trim().to_string()));
                }
            }
        }
    } else if let Some(text) = v.as_str() {
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return parse_headers_param(Some(&parsed));
            }
        }
        for line in trimmed.lines() {
            if let Some((k, val)) = line.split_once(':') {
                let k = k.trim();
                let val = val.trim();
                if !k.is_empty() {
                    out.push((k.to_string(), val.to_string()));
                }
            }
        }
    }
    out
}

fn parse_kv_param(val: Option<&Value>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(v) = val else { return out };
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            let s = match val {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            if !k.trim().is_empty() {
                out.push((k.trim().to_string(), s));
            }
        }
    } else if let Some(text) = v.as_str() {
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return parse_kv_param(Some(&parsed));
            }
        }
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, val)) = line.split_once('=') {
                let k = k.trim();
                if !k.is_empty() {
                    out.push((k.to_string(), val.trim().to_string()));
                }
            }
        }
    }
    out
}

fn decode_response_bytes(bytes: &[u8], content_type: &str) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let ct_lower = content_type.to_ascii_lowercase();
    let mut charset = if ct_lower.contains("gbk")
        || ct_lower.contains("gb2312")
        || ct_lower.contains("gb18030")
    {
        "GB18030"
    } else if ct_lower.contains("shift_jis") || ct_lower.contains("sjis") {
        "SHIFT_JIS"
    } else if ct_lower.contains("big5") {
        "BIG5"
    } else {
        "GB18030"
    };
    let head_lossy = String::from_utf8_lossy(&bytes[..bytes.len().min(2048)]).to_ascii_lowercase();
    if head_lossy.contains("charset=shift_jis") || head_lossy.contains("charset=\"shift_jis\"") {
        charset = "SHIFT_JIS";
    } else if head_lossy.contains("charset=big5") || head_lossy.contains("charset=\"big5\"") {
        charset = "BIG5";
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(mut child) = Command::new("/usr/bin/iconv")
            .args(["-f", charset, "-t", "UTF-8//IGNORE"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(bytes);
            }
            if let Ok(out) = child.wait_with_output() {
                if out.status.success() && !out.stdout.is_empty() {
                    if let Ok(decoded) = String::from_utf8(out.stdout) {
                        return decoded;
                    }
                }
            }
        }
    }

    String::from_utf8_lossy(bytes).to_string()
}

fn parse_final_http_headers(raw_headers: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    // curl -D writes headers for every redirect hop; keep the last block.
    for block in raw_headers.split("\r\n\r\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut block_map = BTreeMap::new();
        for line in trimmed.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                block_map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        if !block_map.is_empty() {
            map = block_map;
        }
    }
    map
}

struct CurlRequest<'a> {
    url: &'a str,
    method: &'a str,
    headers: &'a [(String, String)],
    body: Option<&'a str>,
    timeout_secs: u64,
    proxy: Option<&'a str>,
    cookie_jar: Option<&'a Path>,
}

fn execute_curl(target_id: &str, req: CurlRequest<'_>) -> Result<RawPayload, String> {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir();
    let pid = std::process::id();
    let hdr_file = tmp.join(format!("asumi-crawl-hdr-{pid}-{seq}.txt"));
    let body_file = tmp.join(format!("asumi-crawl-body-{pid}-{seq}.bin"));
    let req_hdr_file = tmp.join(format!("asumi-crawl-reqhdr-{pid}-{seq}.txt"));
    let req_body_file = tmp.join(format!("asumi-crawl-reqbody-{pid}-{seq}.bin"));

    let mut has_ua = false;
    let mut header_lines = String::new();
    for (k, v) in req.headers {
        if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        }
        header_lines.push_str(&format!("{k}: {v}\n"));
    }
    if !has_ua {
        header_lines.push_str(&format!("User-Agent: {DEFAULT_UA}\n"));
    }
    let _ = std::fs::write(&req_hdr_file, &header_lines);
    set_private_file_mode(&req_hdr_file);

    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-sS",
        "-L",
        "--compressed",
        "--max-redirs",
        "12",
        "--connect-timeout",
        "10",
        "--max-time",
        &req.timeout_secs.clamp(3, 120).to_string(),
        "-X",
        req.method,
        "-H",
        &format!("@{}", req_hdr_file.display()),
        "-D",
        &hdr_file.to_string_lossy(),
        "-o",
        &body_file.to_string_lossy(),
        "-w",
        "%{http_code}\n%{url_effective}\n%{content_type}",
    ]);

    if let Some(jar) = req.cookie_jar {
        if let Some(parent) = jar.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        cmd.arg("-b").arg(jar).arg("-c").arg(jar);
    }

    if let Some(proxy) = req.proxy.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--proxy").arg(proxy);
    }

    if let Some(body) = req.body {
        let _ = std::fs::write(&req_body_file, body.as_bytes());
        set_private_file_mode(&req_body_file);
        cmd.arg("--data-binary")
            .arg(format!("@{}", req_body_file.display()));
    }

    cmd.arg(req.url);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd.output().map_err(|e| format!("无法启动 curl：{e}"));

    if let Some(jar) = req.cookie_jar {
        if jar.is_file() {
            set_private_file_mode(jar);
        }
    }

    let result = match output {
        Ok(out) if out.status.success() => {
            let meta_text = String::from_utf8_lossy(&out.stdout);
            let mut lines = meta_text.lines();
            let status_code = lines
                .next()
                .and_then(|s| s.trim().parse::<u16>().ok())
                .unwrap_or(0);
            let final_url = lines
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(req.url)
                .to_string();
            let content_type = lines.next().unwrap_or("").trim().to_string();

            let raw_hdr = std::fs::read_to_string(&hdr_file).unwrap_or_default();
            let body_bytes = std::fs::read(&body_file).unwrap_or_default();
            let decoded = decode_response_bytes(&body_bytes, &content_type);

            Ok(RawPayload {
                target_id: target_id.to_string(),
                source_url: req.url.to_string(),
                final_url,
                status_code,
                content_type,
                body: decoded,
                headers: parse_final_http_headers(&raw_hdr),
                fetched_at: now_unix(),
                meta: json!({}),
            })
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!("HTTP 请求失败（退出码 {:?}）", out.status.code())
            } else {
                format!("HTTP 请求失败：{stderr}")
            })
        }
        Err(e) => Err(e),
    };

    let _ = std::fs::remove_file(&hdr_file);
    let _ = std::fs::remove_file(&body_file);
    let _ = std::fs::remove_file(&req_hdr_file);
    let _ = std::fs::remove_file(&req_body_file);

    result
}

// ─────────────────────────────────────────────────────────────────────────────
// CAS Authentication Helpers
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct CasFormInfo {
    action_url: String,
    hidden_fields: Vec<(String, String)>,
    salt: String,
}

fn looks_like_cas_login(url_effective: &str, cas_login_url: &str, html: &str) -> bool {
    let eff_lower = url_effective.to_ascii_lowercase();
    if !cas_login_url.trim().is_empty() {
        let cas_prefix = cas_login_url
            .trim()
            .split('?')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if !cas_prefix.is_empty() && eff_lower.starts_with(&cas_prefix) {
            return true;
        }
    }
    if eff_lower.contains("/cas/login")
        || eff_lower.contains("/authserver/login")
        || eff_lower.contains("/sso/login")
    {
        return true;
    }
    let has_pwd = html.contains("type=\"password\"") || html.contains("type='password'");
    let has_cas_token = html.contains("name=\"execution\"")
        || html.contains("name='execution'")
        || html.contains("name=\"lt\"")
        || html.contains("name='lt'");
    has_pwd && has_cas_token
}

fn detect_captcha_challenge(html: &str) -> Option<String> {
    let doc = Document::from(html);
    if let Ok(m) = Matcher::new(
        r#"input[name*="captcha" i]:not([type="hidden"]), input[id*="captcha" i]:not([type="hidden"]), input[name*="verifycode" i]:not([type="hidden"])"#,
    ) {
        let sel = doc.select_matcher(&m);
        if sel.length() > 0 {
            // Check if explicitly hidden by inline display:none on input itself
            let any_visible = sel.iter().any(|el| {
                let style = el
                    .attr("style")
                    .map(|s| s.to_string().to_ascii_lowercase())
                    .unwrap_or_default();
                !style.contains("display:none") && !style.contains("display: none")
            });
            if any_visible {
                return Some(
                    "CAS 登录页要求输入图形或滑动验证码，程序不会自动绕过验证码。请在浏览器登录后粘贴会话 Cookie，或稍后重试。"
                        .to_string(),
                );
            }
        }
    }
    if html.contains("\"needCaptcha\":true")
        || html.contains("needCaptcha = true")
        || html.contains("请输入验证码")
    {
        return Some(
            "CAS 登录触发了验证码校验，程序不会自动绕过验证码。请在浏览器登录后于配置中粘贴会话 Cookie。"
                .to_string(),
        );
    }
    None
}

fn extract_cas_form(login_page_url: &str, html: &str) -> CasFormInfo {
    let doc = Document::from(html);
    let mut action_url = login_page_url.to_string();
    let mut hidden_fields = Vec::new();
    let mut salt = String::new();

    if let Ok(form_m) = Matcher::new("form") {
        let forms = doc.select_matcher(&form_m);
        // Prefer a form that contains a password input or `execution`/`lt`
        let chosen = forms
            .iter()
            .find(|f| {
                let h = f.inner_html().to_string();
                h.contains("password") || h.contains("execution") || h.contains("name=\"lt\"")
            })
            .or_else(|| forms.iter().next());

        if let Some(form) = chosen {
            if let Some(action) = form.attr("action") {
                let act = action.to_string();
                if !act.trim().is_empty() {
                    action_url = resolve_url(login_page_url, &act);
                }
            }
            if let Ok(input_m) = Matcher::new("input[type=\"hidden\"], input[type='hidden']") {
                for input in form.select_matcher(&input_m).iter() {
                    let name = input.attr("name").map(|s| s.to_string()).unwrap_or_default();
                    let value = input.attr("value").map(|s| s.to_string()).unwrap_or_default();
                    let id = input.attr("id").map(|s| s.to_string()).unwrap_or_default();
                    if id == "pwdEncryptSalt" || name == "pwdDefaultEncryptSalt" || name == "salt" {
                        if !value.is_empty() {
                            salt = value.clone();
                        }
                    }
                    if !name.trim().is_empty() {
                        hidden_fields.push((name, value));
                    }
                }
            }
        }
    }

    if salt.is_empty() {
        if let Ok(re) = Regex::new(r#"pwdDefaultEncryptSalt\s*=\s*["']([^"']+)["']"#) {
            if let Some(caps) = re.captures(html) {
                if let Some(m) = caps.get(1) {
                    salt = m.as_str().to_string();
                }
            }
        }
    }

    CasFormInfo {
        action_url,
        hidden_fields,
        salt,
    }
}

fn fetch_cas_sso(
    app: &AppHandle,
    target: &CrawlerTarget,
    secrets: &SecretOverride,
    temp_cookie_jar: Option<&Path>,
) -> Result<RawPayload, CrawlError> {
    if target.url.trim().is_empty() {
        return Err(CrawlError::Failed("CAS 抓取需要填写目标地址 URL".to_string()));
    }
    let params = &target.fetcher.params;
    let cas_login_url = params
        .get("casLoginUrl")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let service_url = params
        .get("serviceUrl")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(target.url.as_str());
    let username = params
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let username_field = params
        .get("usernameField")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("username");
    let password_field = params
        .get("passwordField")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("password");
    let encrypt_script = params
        .get("passwordEncryptScript")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let timeout_secs = params
        .get("timeoutSecs")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(5, 120);

    let default_jar = cookies_dir(app).join(format!("{}.cookies", sanitize_id(&target.id)));
    let jar = temp_cookie_jar.unwrap_or(default_jar.as_path());

    // Resolve manual Cookie override (draft or Keychain)
    let manual_cookie = secrets
        .cookie
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| keychain_get(&secret_account(&target.id, "cookie")));

    // Step 1: Probe target URL with existing cookie jar (or manual cookie)
    let mut probe_headers = Vec::new();
    if let Some(ref ck) = manual_cookie {
        probe_headers.push(("Cookie".to_string(), ck.clone()));
    }
    let probe = execute_curl(
        &target.id,
        CurlRequest {
            url: &target.url,
            method: "GET",
            headers: &probe_headers,
            body: None,
            timeout_secs,
            proxy: None,
            cookie_jar: Some(&jar),
        },
    )
    .map_err(CrawlError::Failed)?;

    if probe.status_code >= 200
        && probe.status_code < 400
        && !looks_like_cas_login(&probe.final_url, cas_login_url, &probe.body)
    {
        return Ok(probe);
    }

    // Step 2: Need CAS login. Check credentials.
    let raw_password = secrets
        .password
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| keychain_get(&secret_account(&target.id, "password")));

    if username.is_empty() || raw_password.is_none() {
        return Err(CrawlError::AuthRequired(
            "CAS 会话未登录或已过期，且未配置账号/密码（请在爬取配置中填写账号密码存入钥匙串，或更新会话 Cookie）。"
                .to_string(),
        ));
    }
    let raw_password = raw_password.unwrap();

    // If probe already landed on the CAS login page, reuse its HTML; otherwise fetch casLoginUrl?service=...
    let login_page = if looks_like_cas_login(&probe.final_url, cas_login_url, &probe.body) {
        probe
    } else if !cas_login_url.is_empty() {
        let encoded_service: String =
            form_urlencoded::byte_serialize(service_url.as_bytes()).collect();
        let sep = if cas_login_url.contains('?') { '&' } else { '?' };
        let full_login_url = format!("{cas_login_url}{sep}service={encoded_service}");
        execute_curl(
            &target.id,
            CurlRequest {
                url: &full_login_url,
                method: "GET",
                headers: &[],
                body: None,
                timeout_secs,
                proxy: None,
                cookie_jar: Some(&jar),
            },
        )
        .map_err(CrawlError::Failed)?
    } else {
        return Err(CrawlError::AuthRequired(
            "目标页面未自动跳转至 CAS 登录页，请在组件参数中明确填写 CAS 登录地址。".to_string(),
        ));
    };

    // Strict CAPTCHA compliance check: never attempt to solve or bypass
    if let Some(captcha_msg) = detect_captcha_challenge(&login_page.body) {
        return Err(CrawlError::AuthRequired(captcha_msg));
    }

    let form = extract_cas_form(&login_page.final_url, &login_page.body);
    let final_password = if !encrypt_script.is_empty() {
        let script_path = PathBuf::from(encrypt_script);
        let input = json!({
            "password": raw_password,
            "salt": form.salt,
            "loginUrl": login_page.final_url,
            "loginHtml": truncate_chars(&login_page.body, 65_536),
        });
        let out = run_external_script(&script_path, script_path.parent(), &input, 20)
            .map_err(|e| CrawlError::Failed(format!("密码加密脚本执行失败：{e}")))?;
        if let Ok(parsed) = serde_json::from_str::<Value>(&out) {
            parsed
                .get("encryptedPassword")
                .or_else(|| parsed.get("password"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    CrawlError::Failed("密码加密脚本 JSON 输出缺少 encryptedPassword 字段".to_string())
                })?
        } else {
            out.trim().to_string()
        }
    } else {
        raw_password
    };

    // Assemble form fields: hidden fields first, then username/password/extra overrides
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in form.hidden_fields {
        fields.insert(k, v);
    }
    fields.entry("_eventId".to_string()).or_insert_with(|| "submit".to_string());
    fields.insert(username_field.to_string(), username.to_string());
    fields.insert(password_field.to_string(), final_password);
    for (k, v) in parse_kv_param(params.get("extraFormFields")) {
        fields.insert(k, v);
    }

    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (k, v) in &fields {
        serializer.append_pair(k, v);
    }
    let encoded_body = serializer.finish();

    let post_headers = vec![
        (
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        ),
        ("Referer".to_string(), login_page.final_url.clone()),
    ];
    let login_res = execute_curl(
        &target.id,
        CurlRequest {
            url: &form.action_url,
            method: "POST",
            headers: &post_headers,
            body: Some(&encoded_body),
            timeout_secs,
            proxy: None,
            cookie_jar: Some(&jar),
        },
    )
    .map_err(CrawlError::Failed)?;

    if looks_like_cas_login(&login_res.final_url, cas_login_url, &login_res.body) {
        if let Some(captcha_msg) = detect_captcha_challenge(&login_res.body) {
            return Err(CrawlError::AuthRequired(captcha_msg));
        }
        return Err(CrawlError::AuthRequired(
            "CAS 认证未通过（账号密码错误、需要前端密码加密脚本，或触发了二次验证）。".to_string(),
        ));
    }

    if login_res.final_url == target.url || service_url == target.url {
        return Ok(login_res);
    }

    // Fetch the actual target URL using the freshly authenticated session cookie jar
    let final_res = execute_curl(
        &target.id,
        CurlRequest {
            url: &target.url,
            method: "GET",
            headers: &[],
            body: None,
            timeout_secs,
            proxy: None,
            cookie_jar: Some(&jar),
        },
    )
    .map_err(CrawlError::Failed)?;

    if looks_like_cas_login(&final_res.final_url, cas_login_url, &final_res.body) {
        return Err(CrawlError::AuthRequired(
            "CAS 登录后访问目标地址仍被重定向回登录页，请检查 Service 地址或权限。".to_string(),
        ));
    }
    Ok(final_res)
}

// ─────────────────────────────────────────────────────────────────────────────
// Webhook Queue & Inbound Handler
// ─────────────────────────────────────────────────────────────────────────────

fn webhook_queue_path(app: &AppHandle, target_id: &str) -> PathBuf {
    webhook_queue_dir(app).join(format!("{}.json", sanitize_id(target_id)))
}

fn push_webhook_queue(app: &AppHandle, target_id: &str, event: Value) {
    let _g = WEBHOOK_QUEUE_LOCK.lock();
    let path = webhook_queue_path(app, target_id);
    let mut events: Vec<Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    events.push(event);
    if events.len() > MAX_WEBHOOK_QUEUE {
        let overflow = events.len() - MAX_WEBHOOK_QUEUE;
        events.drain(0..overflow);
    }
    if let Ok(text) = serde_json::to_string_pretty(&events) {
        let _ = std::fs::write(path, text);
    }
}

fn drain_webhook_queue(app: &AppHandle, target_id: &str, dry_run: bool) -> Vec<Value> {
    let _g = WEBHOOK_QUEUE_LOCK.lock();
    let path = webhook_queue_path(app, target_id);
    let events: Vec<Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if !dry_run && !events.is_empty() {
        let _ = std::fs::remove_file(&path);
    }
    events
}

fn fetch_webhook(
    app: &AppHandle,
    target: &CrawlerTarget,
    secrets: &SecretOverride,
    dry_run: bool,
) -> Result<RawPayload, CrawlError> {
    let params = &target.fetcher.params;
    let mode = params
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("both");
    let queued = if mode == "inbound" || mode == "both" {
        drain_webhook_queue(app, &target.id, dry_run)
    } else {
        Vec::new()
    };

    let should_poll = (mode == "poll" || mode == "both") && !target.url.trim().is_empty();
    if should_poll {
        let method = params
            .get("pollMethod")
            .and_then(|v| v.as_str())
            .unwrap_or("GET");
        let mut headers = parse_headers_param(params.get("pollHeaders"));
        let secret = secrets
            .webhook_secret
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| keychain_get(&secret_account(&target.id, "webhook_secret")));
        if let Some(sec) = secret {
            headers.push(("Authorization".to_string(), format!("Bearer {sec}")));
            headers.push(("X-Webhook-Secret".to_string(), sec));
        }
        let body_opt = params
            .get("pollBody")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());

        let mut payload = execute_curl(
            &target.id,
            CurlRequest {
                url: &target.url,
                method,
                headers: &headers,
                body: body_opt,
                timeout_secs: 25,
                proxy: None,
                cookie_jar: None,
            },
        )
        .map_err(CrawlError::Failed)?;

        if !queued.is_empty() {
            payload.meta = json!({ "queuedEvents": queued });
        }
        return Ok(payload);
    }

    let wrapped = json!({ "queuedEvents": queued });
    Ok(RawPayload {
        target_id: target.id.clone(),
        source_url: format!("webhook://{}", target.id),
        final_url: format!("webhook://{}", target.id),
        status_code: 200,
        content_type: "application/json".to_string(),
        body: serde_json::to_string(&wrapped).unwrap_or_else(|_| "{}".to_string()),
        headers: BTreeMap::new(),
        fetched_at: now_unix(),
        meta: wrapped,
    })
}

/// Handle an inbound `POST /webhook/<token>` HTTP request from `mcp.rs`.
pub fn handle_inbound_webhook(
    app: &AppHandle,
    token: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (u16, Value) {
    let token = token.trim();
    if token.is_empty() {
        return (400, json!({ "ok": false, "error": "missing webhook token" }));
    }
    let target = {
        let _g = TARGETS_LOCK.lock();
        let store = load_targets_store(app);
        store.targets.into_iter().find(|t| {
            t.fetcher.component_id == "builtin:webhook"
                && t.fetcher
                    .params
                    .get("webhookToken")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    == Some(token)
        })
    };
    let Some(target) = target else {
        return (404, json!({ "ok": false, "error": "webhook target not found" }));
    };
    if !target.enabled {
        return (202, json!({ "ok": true, "ignored": true, "reason": "target disabled" }));
    }

    // Optional secret verification via X-Webhook-Secret or Authorization: Bearer
    if let Some(expected_secret) = keychain_get(&secret_account(&target.id, "webhook_secret")) {
        let provided = headers
            .iter()
            .find(|(k, _)| k == "x-webhook-secret")
            .map(|(_, v)| v.as_str())
            .or_else(|| {
                headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .and_then(|(_, v)| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
            })
            .unwrap_or("")
            .trim();
        if provided != expected_secret {
            return (401, json!({ "ok": false, "error": "invalid webhook secret" }));
        }
    }

    let body_text = String::from_utf8_lossy(body).to_string();
    let parsed_event = serde_json::from_str::<Value>(&body_text)
        .unwrap_or_else(|_| json!({ "title": format!("{} Webhook 消息", target.name), "content": body_text, "receivedAt": now_unix() }));

    let immediate = target
        .fetcher
        .params
        .get("webhookImmediate")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    if !immediate {
        push_webhook_queue(app, &target.id, parsed_event);
        return (
            202,
            json!({ "ok": true, "queued": true, "targetId": target.id }),
        );
    }

    let raw = RawPayload {
        target_id: target.id.clone(),
        source_url: format!("webhook://{token}"),
        final_url: format!("webhook://{token}"),
        status_code: 200,
        content_type: headers
            .iter()
            .find(|(k, _)| k == "content-type")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "application/json".to_string()),
        body: serde_json::to_string(&parsed_event).unwrap_or(body_text),
        headers: headers.iter().cloned().collect(),
        fetched_at: now_unix(),
        meta: json!({ "inbound": true }),
    };

    let custom_map = discover_custom_components(app);
    match run_processors(app, &target, &raw, &custom_map, false) {
        Ok(items) => {
            let new_count = ingest_items_and_notify(app, &target, items);
            update_target_status_success(app, &target.id, new_count);
            (
                200,
                json!({ "ok": true, "targetId": target.id, "newCount": new_count }),
            )
        }
        Err(err) => {
            update_target_status_error(app, &target.id, &err, false);
            (500, json!({ "ok": false, "error": err }))
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// External Script Execution (Custom Skill-Like Components & CAS Encrypt Hooks)
// ─────────────────────────────────────────────────────────────────────────────

fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n <= MAX_SCRIPT_OUTPUT {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    })
}

fn run_external_script(
    entry_path: &Path,
    working_dir: Option<&Path>,
    stdin_payload: &Value,
    timeout_secs: u64,
) -> Result<String, String> {
    if !entry_path.is_file() {
        return Err(format!("脚本文件不存在：{}", entry_path.display()));
    }
    let ext = entry_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut cmd = match ext.as_str() {
        "py" => {
            let mut c = Command::new("python3");
            c.arg(entry_path);
            c
        }
        "js" | "mjs" | "cjs" => {
            let mut c = Command::new("node");
            c.arg(entry_path);
            c
        }
        "sh" => {
            let mut c = Command::new("/bin/sh");
            c.arg(entry_path);
            c
        }
        _ => Command::new(entry_path),
    };
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    crate::paths::apply_gui_safe_env(&mut cmd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动自定义脚本 {}：{e}", entry_path.display()))?;

    let payload_bytes = serde_json::to_vec(stdin_payload).unwrap_or_else(|_| b"{}".to_vec());
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload_bytes);
    }

    let stdout_handle = child.stdout.take().map(spawn_pipe_reader);
    let stderr_handle = child.stderr.take().map(spawn_pipe_reader);
    let started = Instant::now();
    let limit = Duration::from_secs(timeout_secs.clamp(3, 120));

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if started.elapsed() >= limit {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(e) => return Err(format!("等待脚本退出失败：{e}")),
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match status {
        Some(st) if st.success() => Ok(stdout),
        Some(st) => Err(format!(
            "脚本退出失败（退出码 {:?}）：{}",
            st.code(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        )),
        None => Err(format!("脚本执行超时（{} 秒）已被终止", limit.as_secs())),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Built-in Processors & Formatters
// ─────────────────────────────────────────────────────────────────────────────

fn compile_matcher(sel: &str) -> Result<Matcher, String> {
    let trimmed = sel.trim();
    if trimmed.is_empty() {
        return Err("CSS 选择器不能为空".to_string());
    }
    Matcher::new(trimmed).map_err(|e| format!("无效的 CSS 选择器 `{trimmed}`: {e:?}"))
}

fn html_to_clean_text(html: &str) -> String {
    if !html.contains('<') {
        return html.trim().to_string();
    }
    let frag = Document::fragment(html);
    frag.formatted_text().to_string().trim().to_string()
}

fn process_rss_atom(target: &CrawlerTarget, raw: &RawPayload, params: &Value) -> Result<Vec<FeedItem>, String> {
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let mut reader = Reader::from_str(&raw.body);
    reader.config_mut().allow_dangling_amp = true;
    reader.config_mut().allow_unmatched_ends = true;

    let mut items = Vec::new();
    let mut in_entry = false;
    let mut current = FeedItem::default();
    let mut current_tag = String::new();
    let mut text_buf = String::new();
    let now = now_unix();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "item" || name == "entry" {
                    in_entry = true;
                    current = FeedItem {
                        target_id: target.id.clone(),
                        target_name: target.name.clone(),
                        crawled_at: now,
                        ..Default::default()
                    };
                    current_tag.clear();
                    text_buf.clear();
                } else if in_entry {
                    if name == "link" {
                        // Atom <link href="..." rel="alternate">
                        let mut href = String::new();
                        let mut rel = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.local_name().as_ref())
                                .to_ascii_lowercase();
                            let v = String::from_utf8_lossy(&attr.value).to_string();
                            if k == "href" {
                                href = v;
                            } else if k == "rel" {
                                rel = v;
                            }
                        }
                        if !href.is_empty() && (rel.is_empty() || rel == "alternate" || current.url.is_empty()) {
                            current.url = resolve_url(&raw.final_url, &href);
                        }
                    } else if name == "category" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.local_name().as_ref())
                                .to_ascii_lowercase();
                            if k == "term" || k == "label" {
                                let v = String::from_utf8_lossy(&attr.value).trim().to_string();
                                if !v.is_empty() && current.category.is_empty() {
                                    current.category = v;
                                }
                            }
                        }
                    }
                    current_tag = name;
                    text_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry {
                    let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                    if name == "link" {
                        let mut href = String::new();
                        let mut rel = String::new();
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.local_name().as_ref())
                                .to_ascii_lowercase();
                            let v = String::from_utf8_lossy(&attr.value).to_string();
                            if k == "href" {
                                href = v;
                            } else if k == "rel" {
                                rel = v;
                            }
                        }
                        if !href.is_empty() && (rel.is_empty() || rel == "alternate" || current.url.is_empty()) {
                            current.url = resolve_url(&raw.final_url, &href);
                        }
                    } else if name == "category" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.local_name().as_ref())
                                .to_ascii_lowercase();
                            if k == "term" || k == "label" {
                                let v = String::from_utf8_lossy(&attr.value).trim().to_string();
                                if !v.is_empty() && current.category.is_empty() {
                                    current.category = v;
                                }
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_entry && !current_tag.is_empty() {
                    if let Ok(s) = t.xml_content() {
                        text_buf.push_str(&s);
                    } else {
                        text_buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::CData(c)) => {
                if in_entry && !current_tag.is_empty() {
                    text_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if in_entry && !current_tag.is_empty() {
                    if let Ok(Some(ch)) = r.resolve_char_ref() {
                        text_buf.push(ch);
                    } else {
                        match r.decode().ok().as_deref() {
                            Some("amp") => text_buf.push('&'),
                            Some("lt") => text_buf.push('<'),
                            Some("gt") => text_buf.push('>'),
                            Some("quot") => text_buf.push('"'),
                            Some("apos") => text_buf.push('\''),
                            Some(other) => {
                                text_buf.push('&');
                                text_buf.push_str(other);
                                text_buf.push(';');
                            }
                            None => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if in_entry {
                    if name == "item" || name == "entry" {
                        in_entry = false;
                        if !current.title.is_empty() || !current.content.is_empty() {
                            if current.title.is_empty() {
                                current.title = truncate_chars(&current.summary, 60);
                            }
                            if current.content.is_empty() {
                                current.content = current.summary.clone();
                            }
                            if current.summary.is_empty() {
                                current.summary = truncate_chars(&current.content, 180);
                            }
                            if current.id.is_empty() {
                                current.id = compute_fingerprint(&current);
                            }
                            items.push(current.clone());
                            if items.len() >= max_items {
                                break;
                            }
                        }
                    } else if name == current_tag {
                        let val = text_buf.trim().to_string();
                        match name.as_str() {
                            "title" => current.title = html_to_clean_text(&val),
                            "link" => {
                                if !val.is_empty() && current.url.is_empty() {
                                    current.url = resolve_url(&raw.final_url, &val);
                                }
                            }
                            "guid" | "id" => {
                                if !val.is_empty() {
                                    current.id = val;
                                }
                            }
                            "description" | "summary" => {
                                let clean = html_to_clean_text(&val);
                                if current.summary.is_empty() {
                                    current.summary = truncate_chars(&clean, 240);
                                }
                                if current.content.is_empty() {
                                    current.content = clean;
                                }
                            }
                            "encoded" | "content" => {
                                let clean = html_to_clean_text(&val);
                                if !clean.is_empty() {
                                    current.content = clean.clone();
                                    if current.summary.is_empty() {
                                        current.summary = truncate_chars(&clean, 240);
                                    }
                                }
                            }
                            "author" | "creator" | "name" => {
                                if current.author.is_empty() && !val.is_empty() {
                                    current.author = val;
                                }
                            }
                            "category" => {
                                if current.category.is_empty() && !val.is_empty() {
                                    current.category = val;
                                }
                            }
                            "pubdate" | "published" | "updated" | "date" => {
                                if current.published_at == 0 && !val.is_empty() {
                                    current.published_at = parse_loose_timestamp(&val).unwrap_or(0);
                                }
                            }
                            _ => {}
                        }
                        current_tag.clear();
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML/RSS 解析失败：{e}")),
            _ => {}
        }
    }

    Ok(items)
}

fn process_html_selector(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let item_sel_str = params
        .get("itemSelector")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("article, .news-list li, .notice-list li, li a");
    let title_sel_str = params
        .get("titleSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("a")
        .trim();
    let url_sel_str = params
        .get("urlSelector")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("a");
    let url_attr = params
        .get("urlAttr")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("href");
    let summary_sel_str = params
        .get("summarySelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let date_sel_str = params
        .get("dateSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let item_matcher = compile_matcher(item_sel_str)?;
    let title_matcher = if !title_sel_str.is_empty() {
        Some(compile_matcher(title_sel_str)?)
    } else {
        None
    };
    let url_matcher = compile_matcher(url_sel_str)?;
    let summary_matcher = if !summary_sel_str.is_empty() {
        Some(compile_matcher(summary_sel_str)?)
    } else {
        None
    };
    let date_matcher = if !date_sel_str.is_empty() {
        Some(compile_matcher(date_sel_str)?)
    } else {
        None
    };

    let doc = Document::from(raw.body.as_str());
    let now = now_unix();
    let mut items = Vec::new();

    for node_sel in doc.select_matcher(&item_matcher).iter() {
        let title = if let Some(ref tm) = title_matcher {
            let t = node_sel.select_matcher(tm).formatted_text().to_string();
            if t.trim().is_empty() {
                node_sel.formatted_text().to_string()
            } else {
                t
            }
        } else {
            node_sel.formatted_text().to_string()
        }
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

        if title.is_empty() {
            continue;
        }

        let href = node_sel
            .select_matcher(&url_matcher)
            .attr(url_attr)
            .or_else(|| node_sel.attr(url_attr))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let url = resolve_url(&raw.final_url, &href);

        let summary = if let Some(ref sm) = summary_matcher {
            node_sel
                .select_matcher(sm)
                .formatted_text()
                .to_string()
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let date_str = if let Some(ref dm) = date_matcher {
            node_sel
                .select_matcher(dm)
                .formatted_text()
                .to_string()
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let mut content_parts = Vec::new();
        if !date_str.is_empty() {
            content_parts.push(format!("日期：{date_str}"));
        }
        if !summary.is_empty() {
            content_parts.push(summary.clone());
        } else {
            let full_txt = node_sel.formatted_text().to_string().trim().to_string();
            if full_txt != title && !full_txt.is_empty() {
                content_parts.push(full_txt);
            }
        }
        if !url.is_empty() {
            content_parts.push(format!("链接：{url}"));
        }

        let mut item = FeedItem {
            id: String::new(),
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title,
            summary: if !summary.is_empty() {
                truncate_chars(&summary, 200)
            } else if !date_str.is_empty() {
                date_str.clone()
            } else {
                String::new()
            },
            content: content_parts.join("\n\n"),
            url,
            author: String::new(),
            category: String::new(),
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: None,
        };
        item.id = compute_fingerprint(&item);
        items.push(item);
        if items.len() >= max_items {
            break;
        }
    }

    Ok(items)
}

fn process_regex_extract(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let pattern = params
        .get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if pattern.is_empty() {
        return Err("正则提取组件需要提供 `pattern` 参数".to_string());
    }
    let re = Regex::new(pattern).map_err(|e| format!("无效的正则表达式：{e}"))?;
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;
    let now = now_unix();
    let mut items = Vec::new();

    for caps in re.captures_iter(&raw.body) {
        let title = caps
            .name("title")
            .or_else(|| caps.get(1))
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let raw_url = caps
            .name("url")
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let url = resolve_url(&raw.final_url, &raw_url);
        let summary = caps
            .name("summary")
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_default();
        let content = caps
            .name("content")
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_else(|| summary.clone());
        let date_str = caps
            .name("date")
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let explicit_id = caps
            .name("id")
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();

        let mut item = FeedItem {
            id: explicit_id,
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title,
            summary: truncate_chars(&summary, 200),
            content: if content.is_empty() {
                url.clone()
            } else {
                content
            },
            url,
            author: String::new(),
            category: String::new(),
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: None,
        };
        if item.id.is_empty() {
            item.id = compute_fingerprint(&item);
        }
        items.push(item);
        if items.len() >= max_items {
            break;
        }
    }

    Ok(items)
}

fn json_get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for segment in trimmed.split('.') {
        if segment.is_empty() {
            continue;
        }
        if let Ok(idx) = segment.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(segment)?;
        }
    }
    Some(cur)
}

fn json_get_path_value(root: &Value, path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(prefix) = trimmed
        .strip_suffix(".length")
        .or_else(|| trimmed.strip_suffix(".count"))
    {
        if let Some(target) = json_get_path(root, prefix) {
            match target {
                Value::Array(arr) => return Some(arr.len().to_string()),
                Value::Object(map) => return Some(map.len().to_string()),
                Value::String(s) => return Some(s.chars().count().to_string()),
                _ => {}
            }
        }
    }
    json_get_path(root, trimmed).and_then(value_as_display_string)
}

fn json_first_string(obj: &Value, explicit: &str, fallbacks: &[&str]) -> String {
    if !explicit.trim().is_empty() {
        for candidate in explicit.split(['|', ',']) {
            let key = candidate.trim();
            if key.is_empty() {
                continue;
            }
            if let Some(s) = json_get_path_value(obj, key) {
                return s;
            }
        }
    }
    for key in fallbacks {
        if let Some(s) = json_get_path_value(obj, key) {
            return s;
        }
    }
    String::new()
}

fn value_as_display_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn parse_string_map_param(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(v) = val else {
        return map;
    };
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = value_as_display_string(val) {
                map.insert(k.trim().to_string(), s);
            }
        }
        return map;
    }
    let Some(raw) = v.as_str() else {
        return map;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return map;
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            for (k, val) in obj {
                if let Some(s) = value_as_display_string(&val) {
                    map.insert(k.trim().to_string(), s);
                }
            }
            return map;
        }
    }
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, val)) = line.split_once('=').or_else(|| line.split_once(':')) {
            let k = k.trim();
            let val = val.trim();
            if !k.is_empty() && !val.is_empty() {
                map.insert(k.to_string(), val.to_string());
            }
        }
    }
    map
}

fn is_raw_machine_enum(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 4 || t.len() > 80 || !t.contains('_') {
        return false;
    }
    let mut has_alpha = false;
    for ch in t.chars() {
        if ch.is_ascii_alphabetic() {
            has_alpha = true;
        } else if !(ch.is_ascii_digit() || ch == '_' || ch == '.' || ch == '-') {
            return false;
        }
    }
    has_alpha && !t.starts_with('_') && !t.ends_with('_')
}

fn clean_rendered_sentence(input: &str) -> String {
    let mut s = input.to_string();
    // Collapse empty paired brackets left behind when optional fields are absent
    for empty in ["《》", "「」", "【】", "[]", "()", "（）", "\"\"", "''"] {
        s = s.replace(empty, "");
    }
    // Normalize runs of horizontal whitespace
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed
        .trim()
        .trim_start_matches(['-', '·', '—', ':', '：'])
        .trim_end_matches(['-', '·', '—', ':', '：'])
        .trim();
    trimmed.to_string()
}

fn eval_template_expr(entry: &Value, expr: &str, enum_map: &BTreeMap<String, String>) -> String {
    let mut current: Option<String> = None;
    for raw_seg in expr.split('|') {
        let seg = raw_seg.trim();
        if seg.is_empty() {
            continue;
        }
        let lower = seg.to_ascii_lowercase();
        if matches!(lower.as_str(), "datetime" | "date" | "time") {
            if let Some(ref cur) = current {
                current = Some(format_human_datetime(cur));
            }
            continue;
        }
        if matches!(lower.as_str(), "map" | "enum") {
            if let Some(ref cur) = current {
                if let Some(mapped) = enum_map.get(cur) {
                    current = Some(mapped.clone());
                }
            }
            continue;
        }
        if current.is_some() {
            continue;
        }
        // Quoted literal fallback
        if (seg.starts_with('"') && seg.ends_with('"') && seg.len() >= 2)
            || (seg.starts_with('\'') && seg.ends_with('\'') && seg.len() >= 2)
        {
            let lit = seg[1..seg.len() - 1].trim();
            if !lit.is_empty() {
                current = Some(lit.to_string());
            }
            continue;
        }
        // Try path lookup (also strip leading `n.` or `item.` if copied from Angular templates)
        let candidate = json_get_path_value(entry, seg).or_else(|| {
            seg.strip_prefix("n.")
                .or_else(|| seg.strip_prefix("item."))
                .and_then(|stripped| json_get_path_value(entry, stripped))
        });
        if candidate.is_some() {
            current = candidate;
        }
    }
    current.unwrap_or_default()
}

fn interpolate_with_delims(
    entry: &Value,
    tpl: &str,
    open: &str,
    close: &str,
    enum_map: &BTreeMap<String, String>,
) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after = &rest[start + open.len()..];
        if let Some(end) = after.find(close) {
            let expr = after[..end].trim();
            out.push_str(&eval_template_expr(entry, expr, enum_map));
            rest = &after[end + close.len()..];
        } else {
            out.push_str(open);
            rest = after;
            break;
        }
    }
    out.push_str(rest);
    out
}

fn interpolate_entry_template(
    entry: &Value,
    tpl: &str,
    enum_map: &BTreeMap<String, String>,
) -> String {
    let pass1 = interpolate_with_delims(entry, tpl, "{{", "}}", enum_map);
    let pass2 = interpolate_with_delims(entry, &pass1, "[[", "]]", enum_map);
    clean_rendered_sentence(&pass2)
}

fn strip_unresolved_placeholders(input: &str) -> String {
    let pass1 = strip_unresolved_single_delim(input, "{{", "}}");
    let pass2 = strip_unresolved_single_delim(&pass1, "[[", "]]");
    clean_rendered_sentence(&pass2)
}

fn strip_unresolved_single_delim(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = input;
    while let Some(start) = cursor.find(open) {
        out.push_str(&cursor[..start]);
        let after = &cursor[start + open.len()..];
        if let Some(end) = after.find(close) {
            cursor = &after[end + close.len()..];
        } else {
            out.push_str(open);
            cursor = after;
            break;
        }
    }
    out.push_str(cursor);
    out
}

fn build_readable_json_summary(entry: &Value, enum_map: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let target_obj = entry
        .get("payload")
        .and_then(|v| v.as_object())
        .or_else(|| entry.as_object());
    if let Some(obj) = target_obj {
        for (k, v) in obj {
            let kl = k.to_ascii_lowercase();
            if kl == "id"
                || kl.ends_with("_id")
                || kl.ends_with("id") && kl.len() <= 12
                || kl == "top"
                || kl == "read"
                || kl == "removed"
                || kl == "deleted"
                || kl == "url"
                || kl == "href"
            {
                continue;
            }
            let Some(raw_val) = value_as_display_string(v) else {
                continue;
            };
            if raw_val == "true" || raw_val == "false" {
                continue;
            }
            let display = if kl.contains("time") || kl.ends_with("_at") || kl == "date" {
                format_human_datetime(&raw_val)
            } else if let Some(mapped) = enum_map.get(&raw_val) {
                mapped.clone()
            } else if is_raw_machine_enum(&raw_val) {
                continue;
            } else {
                raw_val
            };
            if !display.is_empty() && !parts.iter().any(|p| p == &display) {
                parts.push(truncate_chars(&display, 64));
                if parts.len() >= 4 {
                    break;
                }
            }
        }
    }
    parts.join(" · ")
}

fn process_json_extract(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let parsed: Value =
        serde_json::from_str(&raw.body).map_err(|e| format!("响应不是合法 JSON：{e}"))?;
    let items_path = params
        .get("itemsPath")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let arr_slice: Vec<Value> = if !items_path.is_empty() {
        match json_get_path(&parsed, items_path) {
            Some(Value::Array(arr)) => arr.clone(),
            Some(other) => vec![other.clone()],
            None => Vec::new(),
        }
    } else if let Some(arr) = parsed.as_array() {
        arr.clone()
    } else if let Some(arr) = parsed
        .get("queuedEvents")
        .or_else(|| parsed.get("notifications"))
        .or_else(|| parsed.get("items"))
        .or_else(|| parsed.get("notices"))
        .or_else(|| parsed.get("messages"))
        .or_else(|| parsed.get("list"))
        .or_else(|| parsed.get("records"))
        .or_else(|| parsed.get("results"))
        .or_else(|| parsed.get("rows"))
        .or_else(|| parsed.get("data").and_then(|d| d.as_array().map(|_| d)))
        .or_else(|| parsed.get("data").and_then(|d| d.get("list")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("items")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("notifications")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("records")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("rows")))
        .or_else(|| parsed.get("commits"))
        .and_then(|v| v.as_array())
    {
        arr.clone()
    } else {
        vec![parsed]
    };

    let type_f = params.get("typeField").and_then(|v| v.as_str()).unwrap_or("");
    let type_templates = parse_string_map_param(params.get("typeTemplates"));
    let enum_map = parse_string_map_param(params.get("enumMap"));
    let title_tpl = params
        .get("titleTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_tpl = params
        .get("summaryTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let title_f = params.get("titleField").and_then(|v| v.as_str()).unwrap_or("");
    let url_f = params.get("urlField").and_then(|v| v.as_str()).unwrap_or("");
    let url_tpl = params
        .get("urlTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_f = params.get("summaryField").and_then(|v| v.as_str()).unwrap_or("");
    let content_f = params.get("contentField").and_then(|v| v.as_str()).unwrap_or("");
    let id_f = params.get("idField").and_then(|v| v.as_str()).unwrap_or("");
    let date_f = params.get("dateField").and_then(|v| v.as_str()).unwrap_or("");
    let author_f = params.get("authorField").and_then(|v| v.as_str()).unwrap_or("");
    let cat_f = params.get("categoryField").and_then(|v| v.as_str()).unwrap_or("");

    let now = now_unix();
    let mut items = Vec::new();
    for entry in arr_slice.into_iter().take(max_items) {
        let entry_type = json_first_string(&entry, type_f, &["type", "event", "action", "kind", "category"]);

        // 1. Resolve title: typeTemplates -> titleTemplate -> titleField + smart fallbacks
        let mut title = String::new();
        if !type_templates.is_empty() {
            let matched_tpl = type_templates
                .get(&entry_type)
                .or_else(|| type_templates.get("*"))
                .or_else(|| type_templates.get("_default"));
            if let Some(tpl) = matched_tpl {
                title = interpolate_entry_template(&entry, tpl, &enum_map);
            }
        }
        if title.is_empty() && !title_tpl.is_empty() {
            title = interpolate_entry_template(&entry, title_tpl, &enum_map);
        }
        if title.is_empty() {
            title = json_first_string(
                &entry,
                title_f,
                &[
                    "title",
                    "name",
                    "subject",
                    "message",
                    "text",
                    "payload.title",
                    "payload.homework_title",
                    "payload.activity_title",
                    "payload.bulletin_title",
                    "payload.exam_title",
                    "payload.material_title",
                    "payload.course_name",
                    "data.title",
                    "head_commit.message",
                    "release.name",
                    "issue.title",
                    "pull_request.title",
                    "event",
                ],
            );
            if let Some(mapped) = enum_map.get(&title) {
                title = mapped.clone();
            }
        }

        let url_raw = if !url_tpl.is_empty() {
            interpolate_entry_template(&entry, url_tpl, &enum_map)
        } else {
            json_first_string(
                &entry,
                url_f,
                &[
                    "url",
                    "link",
                    "html_url",
                    "href",
                    "payload.url",
                    "head_commit.url",
                    "release.html_url",
                    "issue.html_url",
                    "pull_request.html_url",
                ],
            )
        };
        let url = resolve_url(&raw.final_url, &url_raw);

        let mut summary = if !summary_tpl.is_empty() {
            interpolate_entry_template(&entry, summary_tpl, &enum_map)
        } else {
            json_first_string(
                &entry,
                summary_f,
                &[
                    "summary",
                    "description",
                    "desc",
                    "excerpt",
                    "msg",
                    "payload.summary",
                    "payload.content",
                    "payload.description",
                ],
            )
        };
        if let Some(mapped) = enum_map.get(&summary) {
            summary = mapped.clone();
        } else if is_raw_machine_enum(&summary) {
            let readable = build_readable_json_summary(&entry, &enum_map);
            if !readable.is_empty() {
                summary = readable;
            }
        }

        let content = json_first_string(
            &entry,
            content_f,
            &[
                "content",
                "body",
                "markdown",
                "payload.content",
                "payload.description",
                "release.body",
                "issue.body",
            ],
        );
        let id = json_first_string(&entry, id_f, &["id", "guid", "uuid", "sha", "tag_name"]);
        let date_str = json_first_string(
            &entry,
            date_f,
            &[
                "publishedAt",
                "published_at",
                "created_at",
                "updated_at",
                "timestamp",
                "payload.created_at",
                "payload.end_time",
                "date",
                "time",
            ],
        );
        let author = json_first_string(
            &entry,
            author_f,
            &[
                "author",
                "author.name",
                "payload.author",
                "payload.creator",
                "sender.login",
                "user.login",
                "creator",
            ],
        );
        let mut category = json_first_string(&entry, cat_f, &["category", "type", "action", "tag"]);
        if let Some(mapped) = enum_map.get(&category) {
            category = mapped.clone();
        }

        let readable_fallback = if summary.is_empty() || content.is_empty() {
            build_readable_json_summary(&entry, &enum_map)
        } else {
            String::new()
        };
        if summary.is_empty() && !readable_fallback.is_empty() {
            summary = readable_fallback.clone();
        }

        let final_content = if !content.is_empty() {
            content
        } else if !summary.is_empty() {
            summary.clone()
        } else if !readable_fallback.is_empty() {
            readable_fallback
        } else {
            serde_json::to_string_pretty(&entry).unwrap_or_default()
        };
        let final_title = if !title.is_empty() {
            title
        } else {
            format!("{} 新消息", target.name)
        };
        let mut item = FeedItem {
            id,
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title: final_title,
            summary: if !summary.is_empty() {
                truncate_chars(&summary, 200)
            } else {
                truncate_chars(&final_content, 180)
            },
            content: final_content,
            url,
            author,
            category,
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: Some(entry),
        };
        if item.id.is_empty() {
            item.id = compute_fingerprint(&item);
        }
        items.push(item);
    }

    Ok(items)
}

fn process_page_diff(
    app: &AppHandle,
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
    dry_run: bool,
) -> Result<Vec<FeedItem>, String> {
    let focus_sel = params
        .get("focusSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let ignore_re = params
        .get("ignoreRegex")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let doc = Document::from(raw.body.as_str());
    let mut text = if !focus_sel.is_empty() {
        let matcher = compile_matcher(focus_sel)?;
        doc.select_matcher(&matcher).formatted_text().to_string()
    } else {
        doc.formatted_text().to_string()
    };

    if !ignore_re.is_empty() {
        let re = Regex::new(ignore_re).map_err(|e| format!("无效的忽略正则：{e}"))?;
        text = re.replace_all(&text, "").to_string();
    }

    let normalized_lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let normalized = normalized_lines.join("\n");

    let snap_path = snapshots_dir(app).join(format!("{}.txt", sanitize_id(&target.id)));
    let prev = std::fs::read_to_string(&snap_path).ok();

    if !dry_run {
        let _ = std::fs::write(&snap_path, &normalized);
    }

    let Some(prev_text) = prev else {
        // First snapshot baseline
        let hash = sha256_hex(&normalized)[..16].to_string();
        return Ok(vec![FeedItem {
            id: format!("diff-init-{hash}"),
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title: format!("{}（已建立页面监控基线）", target.name),
            summary: truncate_chars(&normalized, 180),
            content: truncate_chars(&normalized, 8000),
            url: raw.final_url.clone(),
            author: String::new(),
            category: "page-diff".to_string(),
            published_at: now_unix(),
            crawled_at: now_unix(),
            read: false,
            raw_entry: None,
        }]);
    };

    if prev_text == normalized {
        return Ok(Vec::new());
    }

    let prev_set: HashSet<&str> = prev_text.lines().collect();
    let next_set: HashSet<&str> = normalized.lines().collect();
    let added: Vec<&str> = normalized
        .lines()
        .filter(|l| !prev_set.contains(*l))
        .take(40)
        .collect();
    let removed: Vec<&str> = prev_text
        .lines()
        .filter(|l| !next_set.contains(*l))
        .take(20)
        .collect();

    let mut diff_lines = Vec::new();
    for line in &added {
        diff_lines.push(format!("+ {line}"));
    }
    for line in &removed {
        diff_lines.push(format!("- {line}"));
    }
    let summary = if let Some(first) = added.first() {
        format!("新增 {} 处 / 移除 {} 处：{}", added.len(), removed.len(), truncate_chars(first, 120))
    } else {
        format!("页面内容发生变动（新增 {} 处，移除 {} 处）", added.len(), removed.len())
    };
    let hash = sha256_hex(&normalized)[..16].to_string();

    Ok(vec![FeedItem {
        id: format!("diff-{hash}"),
        target_id: target.id.clone(),
        target_name: target.name.clone(),
        title: format!("{} 页面内容更新", target.name),
        summary,
        content: diff_lines.join("\n"),
        url: raw.final_url.clone(),
        author: String::new(),
        category: "page-diff".to_string(),
        published_at: now_unix(),
        crawled_at: now_unix(),
        read: false,
        raw_entry: None,
    }])
}

fn process_auto_parse(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let trimmed = raw.body.trim_start();
    let ct = raw.content_type.to_ascii_lowercase();
    if ct.contains("xml")
        || ct.contains("rss")
        || ct.contains("atom")
        || trimmed.starts_with("<?xml")
        || trimmed.starts_with("<rss")
        || trimmed.starts_with("<feed")
        || trimmed.starts_with("<rdf:RDF")
    {
        return process_rss_atom(target, raw, params);
    }
    if ct.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(items) = process_json_extract(target, raw, params) {
            if !items.is_empty() {
                return Ok(items);
            }
        }
    }
    let html_items = process_html_selector(target, raw, params)?;
    if !html_items.is_empty() {
        return Ok(html_items);
    }
    // Fallback: single page text summary item
    let clean = html_to_clean_text(&raw.body);
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let mut item = FeedItem {
        id: String::new(),
        target_id: target.id.clone(),
        target_name: target.name.clone(),
        title: format!("{} 页面内容", target.name),
        summary: truncate_chars(&clean, 180),
        content: truncate_chars(&clean, 6000),
        url: raw.final_url.clone(),
        author: String::new(),
        category: String::new(),
        published_at: now_unix(),
        crawled_at: now_unix(),
        read: false,
        raw_entry: None,
    };
    item.id = compute_fingerprint(&item);
    Ok(vec![item])
}

fn split_keywords(raw: &str) -> Vec<String> {
    raw.split([',', '，', ';', '；', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn process_keyword_filter(items: Vec<FeedItem>, params: &Value) -> Vec<FeedItem> {
    let include = split_keywords(
        params
            .get("includeKeywords")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let exclude = split_keywords(
        params
            .get("excludeKeywords")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let case_sensitive = params
        .get("caseSensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    items
        .into_iter()
        .filter(|item| {
            let haystack_raw = format!("{}\n{}\n{}", item.title, item.summary, item.content);
            let haystack = if case_sensitive {
                haystack_raw
            } else {
                haystack_raw.to_lowercase()
            };
            if !include.is_empty() {
                let matched = include.iter().any(|kw| {
                    let needle = if case_sensitive {
                        kw.clone()
                    } else {
                        kw.to_lowercase()
                    };
                    haystack.contains(&needle)
                });
                if !matched {
                    return false;
                }
            }
            if !exclude.is_empty() {
                let blocked = exclude.iter().any(|kw| {
                    let needle = if case_sensitive {
                        kw.clone()
                    } else {
                        kw.to_lowercase()
                    };
                    haystack.contains(&needle)
                });
                if blocked {
                    return false;
                }
            }
            true
        })
        .collect()
}

fn process_template_formatter(
    target: &CrawlerTarget,
    items: Vec<FeedItem>,
    params: &Value,
) -> Vec<FeedItem> {
    let title_tpl = params
        .get("titleTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_tpl = params
        .get("summaryTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let enum_map = parse_string_map_param(params.get("enumMap"));
    let max_summary = params
        .get("summaryMaxChars")
        .and_then(|v| v.as_u64())
        .unwrap_or(180)
        .clamp(20, 1000) as usize;
    let strip_html = params
        .get("stripHtml")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    items
        .into_iter()
        .map(|mut item| {
            if strip_html {
                item.summary = html_to_clean_text(&item.summary);
                item.content = html_to_clean_text(&item.content);
            }
            if !title_tpl.is_empty() {
                let replaced = title_tpl
                    .replace("{{title}}", &item.title)
                    .replace("{{summary}}", &item.summary)
                    .replace("{{target}}", &target.name)
                    .replace("{{author}}", &item.author)
                    .replace("{{category}}", &item.category)
                    .replace("{{url}}", &item.url);
                let resolved = if replaced.contains("{{") || replaced.contains("[[") {
                    if let Some(ref raw_entry) = item.raw_entry {
                        interpolate_entry_template(raw_entry, &replaced, &enum_map)
                    } else {
                        strip_unresolved_placeholders(&replaced)
                    }
                } else {
                    clean_rendered_sentence(&replaced)
                };
                if !resolved.is_empty() {
                    item.title = resolved;
                }
            }
            if !summary_tpl.is_empty() {
                let replaced = summary_tpl
                    .replace("{{title}}", &item.title)
                    .replace("{{summary}}", &item.summary)
                    .replace("{{target}}", &target.name)
                    .replace("{{author}}", &item.author)
                    .replace("{{category}}", &item.category)
                    .replace("{{url}}", &item.url);
                let resolved = if replaced.contains("{{") || replaced.contains("[[") {
                    if let Some(ref raw_entry) = item.raw_entry {
                        interpolate_entry_template(raw_entry, &replaced, &enum_map)
                    } else {
                        strip_unresolved_placeholders(&replaced)
                    }
                } else {
                    clean_rendered_sentence(&replaced)
                };
                if !resolved.is_empty() {
                    item.summary = resolved;
                }
            }
            item.summary = truncate_chars(&item.summary, max_summary);
            item
        })
        .collect()
}

fn parse_loose_timestamp(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(num) = s.parse::<u64>() {
        return Some(if num > 10_000_000_000 { num / 1000 } else { num });
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return u64::try_from(dt.timestamp()).ok();
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                return u64::try_from(local_dt.timestamp()).ok();
            }
        }
    }
    for fmt in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(nd) = NaiveDate::parse_from_str(s, fmt) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                    return u64::try_from(local_dt.timestamp()).ok();
                }
            }
        }
    }
    None
}

fn format_human_datetime(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Ok(num) = s.parse::<i64>() {
        let secs = if num > 10_000_000_000 { num / 1000 } else { num };
        if let Some(dt) = Utc.timestamp_opt(secs, 0).single() {
            return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
    }
    if let Ok(ts) = parse_loose_timestamp(s).ok_or(()) {
        if let Some(dt) = Utc.timestamp_opt(ts as i64, 0).single() {
            return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
        }
    }
    s.to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// Pipeline Execution (Fetcher -> Chained Processors)
// ─────────────────────────────────────────────────────────────────────────────

/// Diagnose whether extracted items suffer from unrendered frontend template
/// artifacts (`[[ ... ]]`, `{{ ... }}`, `《》`, `「」`) or untranslated raw
/// machine enum codes (`homework_expiring_today`, `homework_score_updated`).
pub(crate) fn diagnose_extraction_quality(items: &[FeedItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut tpl_bad = 0usize;
    let mut enum_bad = 0usize;
    let mut generic_bad = 0usize;
    let mut sample_enum = String::new();

    for item in items {
        let s = format!("{} {}", item.title, item.summary);
        let has_angular = s.contains("[[") && s.contains("]]");
        let has_mustache = s.contains("{{") && s.contains("}}");
        let has_ejs = s.contains("<%") && s.contains("%>");
        let has_empty_slots = s.contains("《》") || s.contains("「」");
        if has_angular || has_mustache || has_ejs || has_empty_slots {
            tpl_bad += 1;
        }
        let title_has_enum_suffix = item
            .title
            .rsplit_once(" - ")
            .map(|(_, tail)| is_raw_machine_enum(tail))
            .unwrap_or(false);
        if is_raw_machine_enum(&item.title) || is_raw_machine_enum(&item.summary) || title_has_enum_suffix {
            enum_bad += 1;
            if sample_enum.is_empty() {
                sample_enum = if is_raw_machine_enum(&item.summary) {
                    item.summary.clone()
                } else {
                    item.title.clone()
                };
            }
        }
        if item.title.ends_with(" 新消息") {
            generic_bad += 1;
        }
    }

    if tpl_bad * 4 >= items.len() {
        return Some(
            "提取结果包含未渲染的模板占位符（如 `[[...]]`、`{{...}}` 或 `《》`/`「」` 空括号），请改用真实数据接口配置 `builtin:json_extract`（不要把 JSON 字段路径放到 `template_formatter`），或改用 `builtin:webview_dom` + `builtin:html_selector`。".to_string(),
        );
    }
    if enum_bad * 10 >= items.len() * 3 {
        return Some(format!(
            "提取结果中出现大量未转译的后端枚举字段（如 `{sample_enum}`），对用户不可读。请结合 `domSnapshot.frontendTemplateHints` 与 `domSnapshot.candidateLists` 中的前端自然语言文案，在 `builtin:json_extract` 中配置 `typeField` + `typeTemplates` + `enumMap`（支持 `{{a | b}}` 多字段回退与 `{{time | datetime}}` 时间格式化），将每种通知类型还原为流畅的自然语言句子。"
        ));
    }
    if generic_bad * 2 >= items.len() {
        return Some(
            "多数条目标题为空并回退为通用占位标题，请检查多态 JSON 字段名并使用 `titleField` 多字段回退（如 `payload.homework_title | payload.activity_title | title`）或 `typeTemplates`。".to_string(),
        );
    }
    None
}

/// Detect whether extracted items are mostly unrendered frontend SPA templates
/// or untranslated raw enum artifacts.
#[cfg(test)]
pub(crate) fn has_unrendered_template_artifacts(items: &[FeedItem]) -> bool {
    diagnose_extraction_quality(items).is_some()
}

fn fetch_webview_dom(app: &AppHandle, target: &CrawlerTarget) -> Result<RawPayload, CrawlError> {
    if target.url.trim().is_empty() {
        return Err(CrawlError::Failed("目标地址 URL 不能为空".to_string()));
    }
    let parsed_url = Url::parse(target.url.trim())
        .map_err(|e| CrawlError::Failed(format!("无效的目标地址：{e}")))?;

    let wait_selector = target
        .fetcher
        .params
        .get("waitForSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let wait_ms = target
        .fetcher
        .params
        .get("waitMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(3500)
        .clamp(1200, 15_000);

    let _bg_guard = BG_WEBVIEW_LOCK.lock();
    let label = format!("crawler-bg-{}", ID_SEQ.fetch_add(1, Ordering::Relaxed));

    let bg_win = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_url))
        .title("Asumi Background Renderer")
        .inner_size(1280.0, 800.0)
        .visible(false)
        .focused(false)
        .skip_taskbar(true)
        .build()
        .map_err(|e| CrawlError::Failed(format!("无法启动后台渲染浏览器：{e}")))?;

    let started = Instant::now();
    let min_wait = Duration::from_millis(1400);
    let max_wait = Duration::from_millis(wait_ms);
    let sel_json = serde_json::to_string(&wait_selector).unwrap_or_else(|_| "\"\"".to_string());

    let ready_js = format!(
        r#"(() => {{
  try {{
    if (document.readyState !== 'complete') return 'loading';
    const sel = {sel_json};
    if (!sel) return 'ready';
    const nodes = document.querySelectorAll(sel);
    for (const n of nodes) {{
      const st = window.getComputedStyle(n);
      if (!st || st.display === 'none' || st.visibility === 'hidden') continue;
      const txt = (n.innerText || '').trim();
      if (txt.length > 3 && !/\[\[[\s\S]*?\]\]|\u007b\u007b[\s\S]*?\u007d\u007d|《》|「」/.test(txt)) return 'ready';
    }}
    return 'waiting';
  }} catch (_) {{
    return 'ready';
  }}
}})()"#
    );

    while started.elapsed() < max_wait {
        std::thread::sleep(Duration::from_millis(400));
        if started.elapsed() < min_wait {
            continue;
        }
        if let Some(state) =
            crate::browser_recorder::eval_webview_js_string(&bg_win, &ready_js, Duration::from_secs(2))
        {
            if state == "ready" {
                // Brief settle window for remaining microtasks
                std::thread::sleep(Duration::from_millis(300));
                break;
            }
        }
    }

    let extract_js = r#"(() => {
  const hiddenMarked = [];
  try {
    const isVis = (el) => {
      if (!el || el.nodeType !== 1) return false;
      if (el.hasAttribute('hidden') || el.hasAttribute('ng-cloak') || el.classList.contains('ng-hide')) return false;
      const st = window.getComputedStyle(el);
      return st && st.display !== 'none' && st.visibility !== 'hidden';
    };
    if (document.body) {
      document.body.querySelectorAll('*').forEach((el) => {
        if (!isVis(el)) {
          el.setAttribute('data-asumi-hidden', '1');
          hiddenMarked.push(el);
        }
      });
    }
    const clone = document.documentElement.cloneNode(true);
    clone.querySelectorAll('script, style, svg, template, noscript, iframe, [data-asumi-hidden]').forEach((n) => n.remove());
    return JSON.stringify({
      finalUrl: location.href,
      html: clone.outerHTML || ''
    });
  } catch (e) {
    return JSON.stringify({ finalUrl: location.href, html: document.documentElement ? document.documentElement.outerHTML : '' });
  } finally {
    for (const el of hiddenMarked) el.removeAttribute('data-asumi-hidden');
  }
})()"#;

    let extracted =
        crate::browser_recorder::eval_webview_js_string(&bg_win, extract_js, Duration::from_secs(5));
    let _ = bg_win.close();

    let Some(raw_json) = extracted else {
        return Err(CrawlError::Failed("后台浏览器渲染超时或未能读取 DOM 内容".to_string()));
    };
    let parsed: Value = serde_json::from_str(&raw_json)
        .map_err(|e| CrawlError::Failed(format!("后台渲染结果解析失败：{e}")))?;
    let final_url = parsed
        .get("finalUrl")
        .and_then(|v| v.as_str())
        .unwrap_or(&target.url)
        .to_string();
    let html = parsed
        .get("html")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if looks_like_cas_login(&final_url, "", &html) {
        return Err(CrawlError::AuthRequired(
            "浏览器动态渲染被重定向至登录页，会话可能已过期，请打开「内嵌浏览器录制」重新登录一次以刷新会话。"
                .to_string(),
        ));
    }

    Ok(RawPayload {
        target_id: target.id.clone(),
        source_url: target.url.clone(),
        final_url,
        status_code: 200,
        content_type: "text/html; charset=utf-8 (webview-rendered)".to_string(),
        body: html,
        headers: BTreeMap::new(),
        fetched_at: now_unix(),
        meta: json!({ "renderedByWebview": true }),
    })
}

fn run_fetcher(
    app: &AppHandle,
    target: &CrawlerTarget,
    custom_map: &BTreeMap<String, LoadedCustomComponent>,
    secrets: &SecretOverride,
    dry_run: bool,
    temp_cookie_jar: Option<&Path>,
) -> Result<(RawPayload, Option<Vec<FeedItem>>), CrawlError> {
    match target.fetcher.component_id.as_str() {
        "builtin:http_public" => {
            if target.url.trim().is_empty() {
                return Err(CrawlError::Failed("目标地址 URL 不能为空".to_string()));
            }
            let params = &target.fetcher.params;
            let method = params
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("GET");
            let mut headers = parse_headers_param(params.get("headers"));
            let has_cookie_hdr = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie"));
            if !has_cookie_hdr {
                let saved_cookie = secrets
                    .cookie
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| keychain_get(&secret_account(&target.id, "cookie")));
                if let Some(ck) = saved_cookie {
                    headers.push(("Cookie".to_string(), ck));
                }
            }
            let default_jar = cookies_dir(app).join(format!("{}.cookies", sanitize_id(&target.id)));
            let use_jar = params
                .get("useCookieJar")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || temp_cookie_jar.is_some()
                || default_jar.is_file();
            let cookie_jar = if use_jar {
                Some(temp_cookie_jar.unwrap_or(default_jar.as_path()))
            } else {
                None
            };
            let body = params
                .get("body")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let proxy = params.get("proxy").and_then(|v| v.as_str());
            let timeout = params
                .get("timeoutSecs")
                .and_then(|v| v.as_u64())
                .unwrap_or(25);
            let raw = execute_curl(
                &target.id,
                CurlRequest {
                    url: &target.url,
                    method,
                    headers: &headers,
                    body,
                    timeout_secs: timeout,
                    proxy,
                    cookie_jar,
                },
            )
            .map_err(CrawlError::Failed)?;
            Ok((raw, None))
        }
        "builtin:webview_dom" => {
            let raw = fetch_webview_dom(app, target)?;
            Ok((raw, None))
        }
        "builtin:cas_sso" => {
            let raw = fetch_cas_sso(app, target, secrets, temp_cookie_jar)?;
            Ok((raw, None))
        }
        "builtin:webhook" => {
            let raw = fetch_webhook(app, target, secrets, dry_run)?;
            Ok((raw, None))
        }
        other => {
            let Some(comp) = custom_map.get(other) else {
                return Err(CrawlError::Failed(format!("未找到抓取组件：{other}")));
            };
            let default_jar = cookies_dir(app).join(format!("{}.cookies", sanitize_id(&target.id)));
    let jar = temp_cookie_jar.unwrap_or(default_jar.as_path());
            let input = json!({
                "stage": "fetch",
                "target": target,
                "params": target.fetcher.params,
                "cookiesPath": jar.to_string_lossy(),
            });
            let stdout = run_external_script(&comp.entry_path, Some(&comp.dir), &input, comp.timeout_secs)
                .map_err(CrawlError::Failed)?;
            let parsed: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| CrawlError::Failed(format!("自定义抓取组件输出非合法 JSON：{e}")))?;
            if parsed.get("authRequired").and_then(|v| v.as_bool()).unwrap_or(false) {
                let msg = parsed
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("自定义抓取组件报告认证失效");
                return Err(CrawlError::AuthRequired(msg.to_string()));
            }
            let direct_items = parsed
                .get("items")
                .and_then(|v| v.as_array())
                .map(|arr| parse_script_items(target, arr));
            let raw = RawPayload {
                target_id: target.id.clone(),
                source_url: target.url.clone(),
                final_url: parsed
                    .get("finalUrl")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&target.url)
                    .to_string(),
                status_code: parsed
                    .get("statusCode")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(200) as u16,
                content_type: parsed
                    .get("contentType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("text/plain")
                    .to_string(),
                body: parsed
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                headers: BTreeMap::new(),
                fetched_at: now_unix(),
                meta: parsed.get("meta").cloned().unwrap_or_else(|| json!({})),
            };
            Ok((raw, direct_items))
        }
    }
}

fn parse_script_items(target: &CrawlerTarget, arr: &[Value]) -> Vec<FeedItem> {
    let now = now_unix();
    arr.iter()
        .filter_map(|v| {
            let title = v.get("title").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
            if title.is_empty() {
                return None;
            }
            let summary = v.get("summary").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
            let content = v
                .get("content")
                .and_then(|s| s.as_str())
                .unwrap_or(&summary)
                .trim()
                .to_string();
            let mut item = FeedItem {
                id: v.get("id").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                target_id: target.id.clone(),
                target_name: target.name.clone(),
                title,
                summary: if summary.is_empty() {
                    truncate_chars(&content, 180)
                } else {
                    summary
                },
                content,
                url: v.get("url").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                author: v.get("author").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                category: v.get("category").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                published_at: v.get("publishedAt").and_then(|n| n.as_u64()).unwrap_or(0),
                crawled_at: now,
                read: false,
                raw_entry: None,
            };
            if item.id.is_empty() {
                item.id = compute_fingerprint(&item);
            }
            Some(item)
        })
        .collect()
}

fn run_processors(
    app: &AppHandle,
    target: &CrawlerTarget,
    raw: &RawPayload,
    custom_map: &BTreeMap<String, LoadedCustomComponent>,
    dry_run: bool,
) -> Result<Vec<FeedItem>, String> {
    let mut items: Vec<FeedItem> = Vec::new();
    let steps = if target.processors.is_empty() {
        vec![ComponentStep {
            component_id: "builtin:auto_parse".to_string(),
            params: json!({}),
        }]
    } else {
        target.processors.clone()
    };

    for step in &steps {
        match step.component_id.as_str() {
            "builtin:auto_parse" => {
                items = process_auto_parse(target, raw, &step.params)?;
            }
            "builtin:rss_atom" => {
                items = process_rss_atom(target, raw, &step.params)?;
            }
            "builtin:html_selector" => {
                items = process_html_selector(target, raw, &step.params)?;
            }
            "builtin:regex_extract" => {
                items = process_regex_extract(target, raw, &step.params)?;
            }
            "builtin:json_extract" => {
                items = process_json_extract(target, raw, &step.params)?;
            }
            "builtin:page_diff" => {
                items = process_page_diff(app, target, raw, &step.params, dry_run)?;
            }
            "builtin:keyword_filter" => {
                items = process_keyword_filter(items, &step.params);
            }
            "builtin:template_formatter" => {
                items = process_template_formatter(target, items, &step.params);
            }
            other => {
                let Some(comp) = custom_map.get(other) else {
                    return Err(format!("未找到处理组件：{other}"));
                };
                let input = json!({
                    "stage": "process",
                    "target": target,
                    "params": step.params,
                    "raw": raw,
                    "items": items,
                });
                let stdout =
                    run_external_script(&comp.entry_path, Some(&comp.dir), &input, comp.timeout_secs)?;
                let parsed: Value = serde_json::from_str(stdout.trim())
                    .map_err(|e| format!("自定义处理组件输出非合法 JSON：{e}"))?;
                let arr = parsed
                    .get("items")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| "自定义处理组件输出缺少 `items` 数组".to_string())?;
                items = parse_script_items(target, arr);
            }
        }
    }

    Ok(items)
}

// ─────────────────────────────────────────────────────────────────────────────
// Ingestion, Deduplication, Notifications & Live UI Push
// ─────────────────────────────────────────────────────────────────────────────

fn emit_ui_events(app: &AppHandle, reason: &str) {
    let payload = json!({
        "type": reason,
        "unread": unread_count(app),
    });
    let encoded = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    if let Some(win) = app.get_webview_window(crate::feeds_win::LABEL) {
        let _ = win.eval(&format!(
            "window.__asumiFeedsEvent && window.__asumiFeedsEvent({encoded})"
        ));
    }
    if let Some(win) = app.get_webview_window(crate::prefs::LABEL) {
        let _ = win.eval(&format!(
            "window.__asumiCrawlerEvent && window.__asumiCrawlerEvent({encoded})"
        ));
    }
    tray::refresh(app);
}

fn ingest_items_and_notify(app: &AppHandle, target: &CrawlerTarget, extracted: Vec<FeedItem>) -> usize {
    let (new_items, is_initial) = {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(app);
        let seen = store
            .seen_fingerprints
            .entry(target.id.clone())
            .or_default();
        let is_initial = seen.is_empty();
        let mut seen_set: HashSet<String> = seen.iter().cloned().collect();
        let mut newly_added = Vec::new();

        for mut item in extracted {
            item.target_id = target.id.clone();
            item.target_name = target.name.clone();
            let fp = compute_fingerprint(&item);
            if seen_set.insert(fp.clone()) {
                item.id = format!("{}:{}", sanitize_id(&target.id), fp);
                seen.push(fp);
                newly_added.push(item);
            }
        }

        if seen.len() > MAX_SEEN_PER_TARGET {
            let overflow = seen.len() - MAX_SEEN_PER_TARGET;
            seen.drain(0..overflow);
        }

        if !newly_added.is_empty() {
            // Prepend newest items
            let mut combined = newly_added.clone();
            combined.extend(store.items);

            // Enforce per-target max_keep_items
            let mut target_count = 0usize;
            combined.retain(|it| {
                if it.target_id == target.id {
                    target_count += 1;
                    target_count <= target.max_keep_items
                } else {
                    true
                }
            });
            combined.truncate(MAX_STORED_ITEMS);
            store.items = combined;
            save_items_store(app, &store);
        }

        (newly_added, is_initial)
    };

    let new_count = new_items.len();
    if new_count > 0 {
        if target.notify_system {
            let first_title = new_items
                .first()
                .map(|i| truncate_chars(&i.title, 48))
                .unwrap_or_default();
            let (title, body) = if is_initial {
                (
                    format!("{} 已就绪", target.name),
                    format!("首次同步收录 {new_count} 条信息：「{first_title}」等，详情请在程序内「通知动态」查看。"),
                )
            } else if new_count == 1 {
                (
                    format!("{} 有新通知", target.name),
                    format!("{first_title} — 详情请在程序内「通知动态」查看。"),
                )
            } else {
                (
                    format!("{} 有 {new_count} 条新通知", target.name),
                    format!("最新：「{first_title}」等 — 详情请在程序内「通知动态」查看。"),
                )
            };
            let _ = crate::notify::send(app, &title, &body);
        }

        if target.notify_pet && !is_initial && !companion::is_quiet() && !tts::is_speaking() {
            let zh = format!("先輩，「{}」有 {new_count} 条新通知哦，可在通知动态里查看！", target.name);
            let ja = format!("先輩、「{}」に新しいお知らせが{new_count}件届いていますよ！", target.name);
            let hold_ms = pet::speech_hold_ms(&zh, &ja);
            pet::set_emotion(app, "glad");
            pet::say_pair(app, &zh, &ja);
            let handle = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(hold_ms));
                pet::speech_done(&handle);
                pet::restore_emotion(&handle);
            });
        }
        emit_ui_events(app, "items-updated");
    }

    new_count
}

fn update_target_status_success(app: &AppHandle, target_id: &str, new_count: usize) {
    let now = now_unix();
    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(app);
        let st = store.statuses.entry(target_id.to_string()).or_default();
        st.last_run_at = now;
        st.last_success_at = now;
        st.last_new_count = new_count;
        st.last_error.clear();
        st.auth_required = false;
        st.consecutive_failures = 0;
        save_targets_store(app, &store);
    }
    emit_ui_events(app, "status-updated");
}

fn update_target_status_error(app: &AppHandle, target_id: &str, err: &str, auth_required: bool) {
    let now = now_unix();
    let should_notify_auth = {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(app);
        let st = store.statuses.entry(target_id.to_string()).or_default();
        let was_auth_required = st.auth_required;
        st.last_run_at = now;
        st.last_error = err.to_string();
        st.auth_required = auth_required;
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        let target_name = store
            .targets
            .iter()
            .find(|t| t.id == target_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| target_id.to_string());
        save_targets_store(app, &store);
        if auth_required && !was_auth_required {
            Some(target_name)
        } else {
            None
        }
    };
    if let Some(target_name) = should_notify_auth {
        let _ = crate::notify::send(app, &format!("{target_name} 需要重新认证"), err);
    }
    emit_ui_events(app, "status-updated");
}

/// Execute one crawler target synchronously (must be called off the UI thread).
pub fn run_target_sync(app: &AppHandle, target_id: &str) -> CrawlRunReport {
    let target = {
        let _g = TARGETS_LOCK.lock();
        load_targets_store(app)
            .targets
            .into_iter()
            .find(|t| t.id == target_id)
    };
    let Some(target) = target else {
        return CrawlRunReport {
            target_id: target_id.to_string(),
            target_name: String::new(),
            ok: false,
            auth_required: false,
            new_count: 0,
            total_extracted: 0,
            error: "未找到指定的爬取对象".to_string(),
        };
    };

    if !try_mark_running(&target.id) {
        return CrawlRunReport {
            target_id: target.id,
            target_name: target.name,
            ok: false,
            auth_required: false,
            new_count: 0,
            total_extracted: 0,
            error: "该爬取对象正在运行中，请稍候".to_string(),
        };
    }

    let custom_map = discover_custom_components(app);
    let secrets = SecretOverride::default();

    let result = match run_fetcher(app, &target, &custom_map, &secrets, false, None) {
        Ok((raw, Some(direct_items))) => {
            // If fetcher returned pre-parsed items directly, only run transform processors if any
            let mut items = direct_items;
            let mut err_opt = None;
            for step in &target.processors {
                match step.component_id.as_str() {
                    "builtin:keyword_filter" => items = process_keyword_filter(items, &step.params),
                    "builtin:template_formatter" => {
                        items = process_template_formatter(&target, items, &step.params);
                    }
                    other if other.starts_with("custom:") => {
                        if let Some(comp) = custom_map.get(other) {
                            let input = json!({
                                "stage": "process",
                                "target": target,
                                "params": step.params,
                                "raw": raw,
                                "items": items,
                            });
                            match run_external_script(
                                &comp.entry_path,
                                Some(&comp.dir),
                                &input,
                                comp.timeout_secs,
                            ) {
                                Ok(out) => {
                                    if let Ok(v) = serde_json::from_str::<Value>(out.trim()) {
                                        if let Some(arr) = v.get("items").and_then(|a| a.as_array()) {
                                            items = parse_script_items(&target, arr);
                                        }
                                    }
                                }
                                Err(e) => {
                                    err_opt = Some(e);
                                    break;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            match err_opt {
                Some(e) => Err(CrawlError::Failed(e)),
                None => Ok(items),
            }
        }
        Ok((raw, None)) => {
            run_processors(app, &target, &raw, &custom_map, false).map_err(CrawlError::Failed)
        }
        Err(err) => Err(err),
    };

    unmark_running(&target.id);

    match result {
        Ok(items) => {
            let total_extracted = items.len();
            let new_count = ingest_items_and_notify(app, &target, items);
            update_target_status_success(app, &target.id, new_count);
            CrawlRunReport {
                target_id: target.id,
                target_name: target.name,
                ok: true,
                auth_required: false,
                new_count,
                total_extracted,
                error: String::new(),
            }
        }
        Err(err) => {
            let msg = err.message().to_string();
            let is_auth = err.is_auth();
            update_target_status_error(app, &target.id, &msg, is_auth);
            CrawlRunReport {
                target_id: target.id,
                target_name: target.name,
                ok: false,
                auth_required: is_auth,
                new_count: 0,
                total_extracted: 0,
                error: msg,
            }
        }
    }
}

pub fn run_all_sync(app: &AppHandle) -> Vec<CrawlRunReport> {
    let ids: Vec<String> = {
        let _g = TARGETS_LOCK.lock();
        load_targets_store(app)
            .targets
            .into_iter()
            .filter(|t| t.enabled)
            .map(|t| t.id)
            .collect()
    };
    ids.into_iter().map(|id| run_target_sync(app, &id)).collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Background Scheduler
// ─────────────────────────────────────────────────────────────────────────────

fn current_local_date_hhmm() -> (String, String) {
    let out = Command::new("/bin/date")
        .arg("+%Y-%m-%d %H:%M")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let trimmed = out.trim();
    if let Some((d, hm)) = trimmed.split_once(' ') {
        (d.to_string(), hm.to_string())
    } else {
        (String::new(), String::new())
    }
}

fn is_schedule_due(
    schedule: &CrawlSchedule,
    status: &TargetRuntimeStatus,
    now_secs: u64,
    local_date: &str,
    local_hhmm: &str,
) -> Option<String> {
    match schedule.mode.as_str() {
        "interval" => {
            let interval_secs = schedule.interval_mins.max(1) * 60;
            if status.last_run_at == 0 || now_secs.saturating_sub(status.last_run_at) >= interval_secs
            {
                Some(String::new())
            } else {
                None
            }
        }
        "daily" => {
            if local_date.is_empty() || local_hhmm.is_empty() {
                return None;
            }
            if schedule.daily_times.iter().any(|t| t == local_hhmm) {
                let slot = format!("{local_date} {local_hhmm}");
                if status.last_daily_trigger_slot != slot {
                    return Some(slot);
                }
            }
            None
        }
        _ => None,
    }
}

pub fn spawn_scheduler(app: AppHandle) {
    std::thread::spawn(move || {
        // Brief grace period after app launch so window & tray initialize first.
        std::thread::sleep(Duration::from_secs(8));
        loop {
            let now = now_unix();
            let (local_date, local_hhmm) = current_local_date_hhmm();
            let due_targets: Vec<String> = {
                let _g = TARGETS_LOCK.lock();
                let mut store = load_targets_store(&app);
                let mut due = Vec::new();
                let mut dirty = false;

                for target in &store.targets {
                    if !target.enabled || is_target_running(&target.id) {
                        continue;
                    }
                    let status = store.statuses.entry(target.id.clone()).or_default();
                    if let Some(daily_slot) =
                        is_schedule_due(&target.schedule, status, now, &local_date, &local_hhmm)
                    {
                        if !daily_slot.is_empty() {
                            status.last_daily_trigger_slot = daily_slot;
                            dirty = true;
                        }
                        due.push(target.id.clone());
                    }
                }
                if dirty {
                    save_targets_store(&app, &store);
                }
                due
            };

            for target_id in due_targets {
                let handle = app.clone();
                std::thread::spawn(move || {
                    let _ = run_target_sync(&handle, &target_id);
                });
            }

            std::thread::sleep(Duration::from_secs(15));
        }
    });
}

// ─────────────────────────────────────────────────────────────────────────────
// Public Read Helpers for Tray, Menu & MCP
// ─────────────────────────────────────────────────────────────────────────────

pub fn unread_count(app: &AppHandle) -> usize {
    let _g = ITEMS_LOCK.lock();
    load_items_store(app)
        .items
        .iter()
        .filter(|i| !i.read)
        .count()
}

pub fn summary_counts(app: &AppHandle) -> (usize, usize) {
    let unread = unread_count(app);
    let total_targets = {
        let _g = TARGETS_LOCK.lock();
        load_targets_store(app).targets.len()
    };
    (unread, total_targets)
}

pub fn list_targets_for_mcp(app: &AppHandle) -> Vec<(CrawlerTarget, TargetRuntimeStatus, usize)> {
    let store = {
        let _g = TARGETS_LOCK.lock();
        load_targets_store(app)
    };
    let items_store = {
        let _g = ITEMS_LOCK.lock();
        load_items_store(app)
    };
    let mut unread_by_target: BTreeMap<String, usize> = BTreeMap::new();
    for item in &items_store.items {
        if !item.read {
            *unread_by_target.entry(item.target_id.clone()).or_default() += 1;
        }
    }
    store
        .targets
        .into_iter()
        .map(|t| {
            let mut st = store.statuses.get(&t.id).cloned().unwrap_or_default();
            st.running = is_target_running(&t.id);
            let unread = unread_by_target.get(&t.id).copied().unwrap_or(0);
            (t, st, unread)
        })
        .collect()
}

pub fn query_items_for_mcp(
    app: &AppHandle,
    target_id: Option<&str>,
    unread_only: bool,
    limit: usize,
    mark_read: bool,
) -> Vec<FeedItem> {
    let _g = ITEMS_LOCK.lock();
    let mut store = load_items_store(app);
    let limit = limit.clamp(1, 100);
    let mut result = Vec::new();
    let mut changed = false;

    for item in &mut store.items {
        if let Some(tid) = target_id.filter(|s| !s.trim().is_empty()) {
            if item.target_id != tid {
                continue;
            }
        }
        if unread_only && item.read {
            continue;
        }
        result.push(item.clone());
        if mark_read && !item.read {
            item.read = true;
            changed = true;
        }
        if result.len() >= limit {
            break;
        }
    }

    if changed {
        save_items_store(app, &store);
        drop(_g);
        emit_ui_events(app, "items-updated");
    }
    result
}

// ─────────────────────────────────────────────────────────────────────────────
// Tauri Commands
// ─────────────────────────────────────────────────────────────────────────────

#[tauri::command]
pub fn crawler_catalog(app: AppHandle) -> Value {
    let comps = all_components(&app);
    let fetchers: Vec<&ComponentMeta> = comps.iter().filter(|c| c.kind == "fetcher").collect();
    let processors: Vec<&ComponentMeta> = comps.iter().filter(|c| c.kind == "processor").collect();
    let port = mcp::configured_port();
    json!({
        "fetchers": fetchers,
        "processors": processors,
        "componentsDir": primary_components_dir(&app).to_string_lossy(),
        "webhookBaseUrl": format!("http://127.0.0.1:{port}/webhook"),
    })
}

#[tauri::command]
pub fn crawler_targets(app: AppHandle) -> Value {
    let rows = list_targets_for_mcp(&app);
    let total_unread: usize = rows.iter().map(|(_, _, u)| *u).sum();
    let list: Vec<Value> = rows
        .into_iter()
        .map(|(target, status, unread)| {
            let has_password = keychain_has(&secret_account(&target.id, "password"));
            let has_cookie = keychain_has(&secret_account(&target.id, "cookie"));
            let has_webhook_secret = keychain_has(&secret_account(&target.id, "webhook_secret"));
            json!({
                "target": target,
                "status": status,
                "unread": unread,
                "secrets": {
                    "hasPassword": has_password,
                    "hasCookie": has_cookie,
                    "hasWebhookSecret": has_webhook_secret,
                }
            })
        })
        .collect();
    json!({
        "targets": list,
        "totalUnread": total_unread,
    })
}

#[tauri::command]
pub fn crawler_save_target(
    app: AppHandle,
    target: CrawlerTarget,
    secret_password: Option<String>,
    secret_cookie: Option<String>,
    secret_webhook: Option<String>,
    clear_secrets: Option<bool>,
) -> Result<Value, String> {
    let normalized = target.normalized();
    if clear_secrets.unwrap_or(false) {
        keychain_delete(&secret_account(&normalized.id, "password"));
        keychain_delete(&secret_account(&normalized.id, "cookie"));
        keychain_delete(&secret_account(&normalized.id, "webhook_secret"));
    }
    if let Some(pwd) = secret_password.filter(|s| !s.is_empty()) {
        keychain_set(&secret_account(&normalized.id, "password"), &pwd)?;
    }
    if let Some(ck) = secret_cookie.filter(|s| !s.trim().is_empty()) {
        keychain_set(&secret_account(&normalized.id, "cookie"), ck.trim())?;
    }
    if let Some(wh) = secret_webhook.filter(|s| !s.trim().is_empty()) {
        keychain_set(&secret_account(&normalized.id, "webhook_secret"), wh.trim())?;
    }

    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(&app);
        if let Some(existing) = store.targets.iter_mut().find(|t| t.id == normalized.id) {
            *existing = normalized.clone();
        } else {
            store.targets.push(normalized.clone());
        }
        save_targets_store(&app, &store);
    }

    emit_ui_events(&app, "targets-updated");
    Ok(json!({ "ok": true, "target": normalized }))
}

#[tauri::command]
pub fn crawler_delete_target(app: AppHandle, target_id: String) -> Value {
    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(&app);
        store.targets.retain(|t| t.id != target_id);
        store.statuses.remove(&target_id);
        save_targets_store(&app, &store);
    }
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        store.items.retain(|i| i.target_id != target_id);
        store.seen_fingerprints.remove(&target_id);
        save_items_store(&app, &store);
    }
    let _ = std::fs::remove_file(cookies_dir(&app).join(format!("{}.cookies", sanitize_id(&target_id))));
    let _ = std::fs::remove_file(snapshots_dir(&app).join(format!("{}.txt", sanitize_id(&target_id))));
    let _ = std::fs::remove_file(webhook_queue_path(&app, &target_id));
    keychain_delete(&secret_account(&target_id, "password"));
    keychain_delete(&secret_account(&target_id, "cookie"));
    keychain_delete(&secret_account(&target_id, "webhook_secret"));

    emit_ui_events(&app, "targets-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub fn crawler_toggle_target(app: AppHandle, target_id: String, enabled: bool) -> Value {
    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(&app);
        if let Some(t) = store.targets.iter_mut().find(|t| t.id == target_id) {
            t.enabled = enabled;
        }
        save_targets_store(&app, &store);
    }
    emit_ui_events(&app, "targets-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub async fn crawler_run_target(app: AppHandle, target_id: String) -> Value {
    let handle = app.clone();
    let report = tauri::async_runtime::spawn_blocking(move || run_target_sync(&handle, &target_id))
        .await
        .unwrap_or_else(|e| CrawlRunReport {
            target_id: String::new(),
            target_name: String::new(),
            ok: false,
            auth_required: false,
            new_count: 0,
            total_extracted: 0,
            error: format!("任务异常：{e}"),
        });
    json!(report)
}

#[tauri::command]
pub async fn crawler_run_all(app: AppHandle) -> Value {
    let handle = app.clone();
    let reports = tauri::async_runtime::spawn_blocking(move || run_all_sync(&handle))
        .await
        .unwrap_or_default();
    let total_new: usize = reports.iter().map(|r| r.new_count).sum();
    json!({ "ok": true, "totalNew": total_new, "reports": reports })
}

fn component_display_name(
    id: &str,
    custom_map: &BTreeMap<String, LoadedCustomComponent>,
) -> String {
    if let Some(c) = custom_map.get(id) {
        return c.meta.name.clone();
    }
    builtin_components()
        .into_iter()
        .find(|c| c.id == id)
        .map(|c| c.name)
        .unwrap_or_else(|| id.to_string())
}

/// Persist exported browser cookies (Netscape cookie jar + Keychain Cookie header) for a target.
pub fn persist_browser_session(
    app: &AppHandle,
    target_id: &str,
    cookie_jar_text: &str,
    cookie_header: &str,
) {
    if !cookie_jar_text.trim().is_empty() {
        let jar = cookies_dir(app).join(format!("{}.cookies", sanitize_id(target_id)));
        if let Some(parent) = jar.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::write(&jar, cookie_jar_text).is_ok() {
            set_private_file_mode(&jar);
        }
    }
    if !cookie_header.trim().is_empty() {
        let _ = keychain_set(&secret_account(target_id, "cookie"), cookie_header.trim());
    }
}

/// Save or update a `CrawlerTarget` programmatically (used by browser synthesizer).
pub(crate) fn save_target_internal(app: &AppHandle, target: CrawlerTarget) -> CrawlerTarget {
    let normalized = target.normalized();
    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(app);
        if let Some(existing) = store.targets.iter_mut().find(|t| t.id == normalized.id) {
            *existing = normalized.clone();
        } else {
            store.targets.push(normalized.clone());
        }
        save_targets_store(app, &store);
    }
    emit_ui_events(app, "targets-updated");
    normalized
}

/// Dry-run test pipeline with per-stage timing, item counts, and full preview items
/// (ignores `seen_fingerprints` deduplication so all extractable items are shown).
pub(crate) fn run_test_detailed(
    app: &AppHandle,
    target: &CrawlerTarget,
    secrets: &SecretOverride,
    temp_cookie_jar: Option<&Path>,
) -> Value {
    run_test_detailed_with_extra(app, target, secrets, temp_cookie_jar, None)
}

/// Same as `run_test_detailed`, with an optional staged temporary custom component
/// `(component_id, dir_path, entry_path)` for safe closed-loop preview testing.
pub(crate) fn run_test_detailed_with_extra(
    app: &AppHandle,
    target: &CrawlerTarget,
    secrets: &SecretOverride,
    temp_cookie_jar: Option<&Path>,
    extra_custom: Option<(&str, &Path, &Path)>,
) -> Value {
    let started_total = Instant::now();
    let normalized = target.clone().normalized();
    let mut custom_map = discover_custom_components(app);
    if let Some((comp_id, dir, entry)) = extra_custom {
        custom_map.insert(
            comp_id.to_string(),
            LoadedCustomComponent {
                meta: ComponentMeta {
                    id: comp_id.to_string(),
                    name: comp_id.to_string(),
                    kind: "processor".to_string(),
                    stage_hint: "transform".to_string(),
                    source: "custom".to_string(),
                    description: String::new(),
                    path: dir.to_string_lossy().to_string(),
                    params_schema: Vec::new(),
                },
                dir: dir.to_path_buf(),
                entry_path: entry.to_path_buf(),
                timeout_secs: 20,
            },
        );
    }
    let mut stages: Vec<StageTrace> = Vec::new();

    let t_fetch = Instant::now();
    let fetch_res = run_fetcher(app, &normalized, &custom_map, secrets, true, temp_cookie_jar);
    let fetch_ms = t_fetch.elapsed().as_millis() as u64;

    let (raw, direct_items) = match fetch_res {
        Ok(pair) => pair,
        Err(err) => {
            stages.push(StageTrace {
                stage: "fetch".to_string(),
                component_id: normalized.fetcher.component_id.clone(),
                component_name: component_display_name(&normalized.fetcher.component_id, &custom_map),
                elapsed_ms: fetch_ms,
                count: 0,
                detail: format!("失败：{}", err.message()),
            });
            return json!({
                "ok": false,
                "targetName": normalized.name,
                "elapsedMs": started_total.elapsed().as_millis() as u64,
                "authRequired": err.is_auth(),
                "stages": stages,
                "error": err.message(),
                "items": [],
            });
        }
    };

    let body_bytes = raw.body.len();
    stages.push(StageTrace {
        stage: "fetch".to_string(),
        component_id: normalized.fetcher.component_id.clone(),
        component_name: component_display_name(&normalized.fetcher.component_id, &custom_map),
        elapsed_ms: fetch_ms,
        count: body_bytes,
        detail: format!(
            "HTTP {} · {} bytes{}",
            raw.status_code,
            body_bytes,
            if raw.content_type.is_empty() {
                String::new()
            } else {
                format!(" · {}", raw.content_type)
            }
        ),
    });

    let mut items = direct_items.clone().unwrap_or_default();
    let steps = if normalized.processors.is_empty() {
        vec![ComponentStep {
            component_id: "builtin:auto_parse".to_string(),
            params: json!({}),
        }]
    } else {
        normalized.processors.clone()
    };

    for (idx, step) in steps.iter().enumerate() {
        // If fetcher returned pre-parsed items directly, skip redundant extractors on step 0.
        if direct_items.is_some()
            && idx == 0
            && matches!(
                step.component_id.as_str(),
                "builtin:auto_parse"
                    | "builtin:rss_atom"
                    | "builtin:html_selector"
                    | "builtin:regex_extract"
                    | "builtin:json_extract"
                    | "builtin:page_diff"
            )
        {
            continue;
        }
        let t_step = Instant::now();
        let step_res: Result<Vec<FeedItem>, String> = match step.component_id.as_str() {
            "builtin:auto_parse" => process_auto_parse(&normalized, &raw, &step.params),
            "builtin:rss_atom" => process_rss_atom(&normalized, &raw, &step.params),
            "builtin:html_selector" => process_html_selector(&normalized, &raw, &step.params),
            "builtin:regex_extract" => process_regex_extract(&normalized, &raw, &step.params),
            "builtin:json_extract" => process_json_extract(&normalized, &raw, &step.params),
            "builtin:page_diff" => process_page_diff(app, &normalized, &raw, &step.params, true),
            "builtin:keyword_filter" => Ok(process_keyword_filter(items.clone(), &step.params)),
            "builtin:template_formatter" => {
                Ok(process_template_formatter(&normalized, items.clone(), &step.params))
            }
            other => match custom_map.get(other) {
                Some(comp) => {
                    let input = json!({
                        "stage": "process",
                        "target": normalized,
                        "params": step.params,
                        "raw": raw,
                        "items": items,
                    });
                    run_external_script(&comp.entry_path, Some(&comp.dir), &input, comp.timeout_secs)
                        .and_then(|stdout| {
                            let parsed: Value = serde_json::from_str(stdout.trim())
                                .map_err(|e| format!("自定义处理组件输出非合法 JSON：{e}"))?;
                            let arr = parsed
                                .get("items")
                                .and_then(|v| v.as_array())
                                .ok_or_else(|| "自定义处理组件输出缺少 `items` 数组".to_string())?;
                            Ok(parse_script_items(&normalized, arr))
                        })
                }
                None => Err(format!("未找到处理组件：{other}")),
            },
        };
        let step_ms = t_step.elapsed().as_millis() as u64;
        let comp_name = component_display_name(&step.component_id, &custom_map);
        match step_res {
            Ok(next_items) => {
                let count = next_items.len();
                stages.push(StageTrace {
                    stage: format!("process-{}", idx + 1),
                    component_id: step.component_id.clone(),
                    component_name: comp_name,
                    elapsed_ms: step_ms,
                    count,
                    detail: format!("输出 {count} 条"),
                });
                items = next_items;
            }
            Err(err) => {
                stages.push(StageTrace {
                    stage: format!("process-{}", idx + 1),
                    component_id: step.component_id.clone(),
                    component_name: comp_name,
                    elapsed_ms: step_ms,
                    count: 0,
                    detail: format!("失败：{err}"),
                });
                return json!({
                    "ok": false,
                    "targetName": normalized.name,
                    "statusCode": raw.status_code,
                    "finalUrl": raw.final_url,
                    "contentType": raw.content_type,
                    "bodyBytes": body_bytes,
                    "elapsedMs": started_total.elapsed().as_millis() as u64,
                    "stages": stages,
                    "rawPreview": truncate_chars(&raw.body, 4000),
                    "error": err,
                    "items": [],
                });
            }
        }
    }

    let total_extracted = items.len();
    json!({
        "ok": true,
        "targetName": normalized.name,
        "statusCode": raw.status_code,
        "finalUrl": raw.final_url,
        "contentType": raw.content_type,
        "bodyBytes": body_bytes,
        "elapsedMs": started_total.elapsed().as_millis() as u64,
        "totalExtracted": total_extracted,
        "stages": stages,
        "rawPreview": truncate_chars(&raw.body, 4000),
        "items": items.into_iter().take(25).collect::<Vec<_>>(),
    })
}

#[tauri::command]
pub async fn crawler_test_target(
    app: AppHandle,
    target: CrawlerTarget,
    secret_password: Option<String>,
    secret_cookie: Option<String>,
    secret_webhook: Option<String>,
    session_id: Option<String>,
) -> Value {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut secrets = SecretOverride {
            password: secret_password,
            cookie: secret_cookie,
            webhook_secret: secret_webhook,
        };
        let mut temp_jar_path: Option<PathBuf> = None;
        if let Some(sid) = session_id.as_deref().filter(|s| !s.trim().is_empty()) {
            if let Some(staged) = crate::browser_recorder::get_staged_session(sid) {
                if secrets.cookie.as_deref().unwrap_or("").trim().is_empty()
                    && !staged.cookie_header.is_empty()
                {
                    secrets.cookie = Some(staged.cookie_header);
                }
                if !staged.cookie_jar_netscape.is_empty() {
                    let p = std::env::temp_dir().join(format!(
                        "asumi-test-jar-{}-{}.cookies",
                        std::process::id(),
                        ID_SEQ.fetch_add(1, Ordering::Relaxed)
                    ));
                    if std::fs::write(&p, &staged.cookie_jar_netscape).is_ok() {
                        set_private_file_mode(&p);
                        temp_jar_path = Some(p);
                    }
                }
            }
        }
        let report = run_test_detailed(&handle, &target, &secrets, temp_jar_path.as_deref());
        if let Some(p) = temp_jar_path {
            let _ = std::fs::remove_file(p);
        }
        report
    })
    .await
    .unwrap_or_else(|e| json!({ "ok": false, "error": format!("测试任务异常：{e}") }))
}

#[tauri::command]
pub async fn crawler_test_saved_target(app: AppHandle, target_id: String) -> Value {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let target = {
            let _g = TARGETS_LOCK.lock();
            load_targets_store(&handle)
                .targets
                .into_iter()
                .find(|t| t.id == target_id)
        };
        let Some(target) = target else {
            return json!({ "ok": false, "error": "未找到指定的爬取对象" });
        };
        run_test_detailed(&handle, &target, &SecretOverride::default(), None)
    })
    .await
    .unwrap_or_else(|e| json!({ "ok": false, "error": format!("测试任务异常：{e}") }))
}

#[tauri::command]
pub fn crawler_reset_target_state(app: AppHandle, target_id: String) -> Value {
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        store.seen_fingerprints.remove(&target_id);
        save_items_store(&app, &store);
    }
    let _ = std::fs::remove_file(cookies_dir(&app).join(format!("{}.cookies", sanitize_id(&target_id))));
    let _ = std::fs::remove_file(snapshots_dir(&app).join(format!("{}.txt", sanitize_id(&target_id))));
    emit_ui_events(&app, "status-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub fn crawler_create_component(
    app: AppHandle,
    slug: String,
    name: String,
    kind: String,
    description: String,
) -> Result<Value, String> {
    let clean_slug = sanitize_id(&slug.to_ascii_lowercase());
    if clean_slug.is_empty() {
        return Err("组件 ID 不能为空".to_string());
    }
    let kind_norm = if kind.trim().eq_ignore_ascii_case("fetcher") {
        "fetcher"
    } else {
        "processor"
    };
    let dir = primary_components_dir(&app).join(&clean_slug);
    if dir.exists() {
        return Err(format!("组件目录已存在：{}", dir.display()));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建组件目录失败：{e}"))?;

    let display_name = if name.trim().is_empty() {
        clean_slug.clone()
    } else {
        name.trim().to_string()
    };
    let desc = if description.trim().is_empty() {
        format!("自定义 {kind_norm} 组件")
    } else {
        description.trim().to_string()
    };

    let manifest = json!({
        "id": clean_slug,
        "name": display_name,
        "kind": kind_norm,
        "stageHint": if kind_norm == "fetcher" { "fetch" } else { "transform" },
        "description": desc,
        "entry": "run.py",
        "timeoutSecs": 30,
        "params": [
            {
                "key": "keyword",
                "label": "自定义参数示例",
                "kind": "text",
                "defaultValue": "",
                "placeholder": "在设置 UI 中填写后将通过 params 传入"
            }
        ]
    });
    std::fs::write(
        dir.join("component.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n",
    )
    .map_err(|e| format!("写入 component.json 失败：{e}"))?;

    let skill_md = format!(
        "---\nname: {clean_slug}\ndescription: {desc}\n---\n\n# {display_name}\n\n自定义 Asumi 爬取组件（`{kind_norm}`）。\n编辑 `run.py` 即可定制抓取或格式化处理逻辑，输入与输出均为标准 JSON（`stdin -> stdout`）。\n"
    );
    let _ = std::fs::write(dir.join("SKILL.md"), skill_md);

    let starter_py = if kind_norm == "fetcher" {
        r#"#!/usr/bin/env python3
"""Asumi Custom Fetcher Component Template (JSON stdin -> stdout)."""
import json
import sys
import urllib.request


def main():
    payload = json.load(sys.stdin)
    target = payload.get("target") or {}
    params = payload.get("params") or {}
    url = target.get("url", "")
    if not url:
        print(json.dumps({"body": "", "statusCode": 400, "contentType": "text/plain"}))
        return

    req = urllib.request.Request(url, headers={"User-Agent": "Asumi-Crawler/1.0"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        body = resp.read().decode("utf-8", errors="replace")
        out = {
            "statusCode": resp.status,
            "finalUrl": resp.geturl(),
            "contentType": resp.headers.get("Content-Type", "text/html"),
            "body": body,
            "meta": {"customParam": params.get("keyword", "")},
        }
    print(json.dumps(out, ensure_ascii=False))


if __name__ == "__main__":
    main()
"#
    } else {
        r#"#!/usr/bin/env python3
"""Asumi Custom Processor/Formatter Component Template (JSON stdin -> stdout)."""
import json
import sys


def main():
    payload = json.load(sys.stdin)
    target = payload.get("target") or {}
    params = payload.get("params") or {}
    raw = payload.get("raw") or {}
    items = payload.get("items") or []
    prefix = (params.get("keyword") or "").strip()

    # If previous stage did not extract items yet, create one from raw payload:
    if not items and raw.get("body"):
        items = [{
            "title": f"{target.get('name', '通知')} 更新",
            "summary": raw["body"][:160],
            "content": raw["body"][:4000],
            "url": raw.get("finalUrl", target.get("url", "")),
        }]

    formatted = []
    for item in items:
        title = item.get("title", "")
        if prefix and not title.startswith(prefix):
            item["title"] = f"{prefix} {title}"
        formatted.append(item)

    print(json.dumps({"items": formatted}, ensure_ascii=False))


if __name__ == "__main__":
    main()
"#
    };
    let script_path = dir.join("run.py");
    std::fs::write(&script_path, starter_py).map_err(|e| format!("写入 run.py 失败：{e}"))?;
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
    }

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open").arg(&dir).spawn();
    }

    Ok(json!({
        "ok": true,
        "id": format!("custom:{clean_slug}"),
        "dir": dir.to_string_lossy(),
    }))
}

#[tauri::command]
pub fn crawler_open_components_dir(app: AppHandle) {
    let dir = primary_components_dir(&app);
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open").arg(&dir).spawn();
    }
}

#[tauri::command]
pub fn feed_items_query(
    app: AppHandle,
    target_id: Option<String>,
    unread_only: Option<bool>,
    search: Option<String>,
    limit: Option<usize>,
) -> Value {
    let target_rows = list_targets_for_mcp(&app);
    let total_unread: usize = target_rows.iter().map(|(_, _, u)| *u).sum();
    let targets_summary: Vec<Value> = target_rows
        .into_iter()
        .map(|(t, st, unread)| {
            json!({
                "id": t.id,
                "name": t.name,
                "enabled": t.enabled,
                "url": t.url,
                "unread": unread,
                "status": st,
            })
        })
        .collect();

    let kw = search.unwrap_or_default().trim().to_lowercase();
    let unread_flag = unread_only.unwrap_or(false);
    let cap = limit.unwrap_or(200).clamp(1, 500);

    let items: Vec<FeedItem> = {
        let _g = ITEMS_LOCK.lock();
        load_items_store(&app)
            .items
            .into_iter()
            .filter(|it| {
                if let Some(ref tid) = target_id.as_deref().filter(|s| !s.trim().is_empty()) {
                    if it.target_id != *tid {
                        return false;
                    }
                }
                if unread_flag && it.read {
                    return false;
                }
                if !kw.is_empty() {
                    let hay = format!("{} {} {}", it.title, it.summary, it.content).to_lowercase();
                    if !hay.contains(&kw) {
                        return false;
                    }
                }
                true
            })
            .take(cap)
            .collect()
    };

    json!({
        "targets": targets_summary,
        "totalUnread": total_unread,
        "items": items,
        "theme": settings::get().settings_theme,
    })
}

#[tauri::command]
pub fn feed_item_set_read(app: AppHandle, item_id: String, read: bool) -> Value {
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        if let Some(item) = store.items.iter_mut().find(|i| i.id == item_id) {
            item.read = read;
            save_items_store(&app, &store);
        }
    }
    emit_ui_events(&app, "items-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub fn feed_items_mark_all_read(app: AppHandle, target_id: Option<String>) -> Value {
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        for item in &mut store.items {
            if let Some(tid) = target_id.as_deref().filter(|s| !s.trim().is_empty()) {
                if item.target_id != tid {
                    continue;
                }
            }
            item.read = true;
        }
        save_items_store(&app, &store);
    }
    emit_ui_events(&app, "items-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub fn feed_item_delete(app: AppHandle, item_id: String) -> Value {
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        store.items.retain(|i| i.id != item_id);
        save_items_store(&app, &store);
    }
    emit_ui_events(&app, "items-updated");
    json!({ "ok": true })
}

#[tauri::command]
pub fn feed_items_clear(
    app: AppHandle,
    target_id: Option<String>,
    read_only: Option<bool>,
) -> Value {
    let only_read = read_only.unwrap_or(false);
    {
        let _g = ITEMS_LOCK.lock();
        let mut store = load_items_store(&app);
        store.items.retain(|item| {
            let matches_target = target_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|tid| item.target_id == tid)
                .unwrap_or(true);
            if !matches_target {
                return true;
            }
            if only_read {
                !item.read
            } else {
                false
            }
        });
        save_items_store(&app, &store);
    }
    emit_ui_events(&app, "items-updated");
    json!({ "ok": true })
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_target() -> CrawlerTarget {
        CrawlerTarget {
            id: "test-target".to_string(),
            name: "测试通知源".to_string(),
            url: "https://notice.example.edu.cn/list.html".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn parses_rss_and_atom_feeds() {
        let target = sample_target();
        let rss_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0">
  <channel>
    <title>Campus News</title>
    <item>
      <title>关于 2026 年奖学金评选的通知 &amp; 细则</title>
      <link>/notice/101.html</link>
      <guid>notice-101</guid>
      <description><![CDATA[<p>请于周五前提交申请表。</p>]]></description>
    </item>
  </channel>
</rss>"#;
        let raw = RawPayload {
            final_url: target.url.clone(),
            content_type: "application/rss+xml".to_string(),
            body: rss_xml.to_string(),
            ..Default::default()
        };
        let items = process_rss_atom(&target, &raw, &json!({})).expect("rss parse ok");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "关于 2026 年奖学金评选的通知 & 细则");
        assert_eq!(items[0].url, "https://notice.example.edu.cn/notice/101.html");
        assert_eq!(items[0].id, "notice-101");
        assert!(items[0].summary.contains("请于周五前提交申请表"));

        let atom_xml = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>tag:example.org,2026:release-1</id>
    <title>v2.0.0 Released</title>
    <link href="https://github.com/org/repo/releases/v2.0.0" rel="alternate"/>
    <summary>Major crawler update</summary>
  </entry>
</feed>"#;
        let raw_atom = RawPayload {
            final_url: "https://github.com/org/repo/releases.atom".to_string(),
            content_type: "application/atom+xml".to_string(),
            body: atom_xml.to_string(),
            ..Default::default()
        };
        let atom_items = process_rss_atom(&target, &raw_atom, &json!({})).expect("atom parse ok");
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].title, "v2.0.0 Released");
        assert_eq!(atom_items[0].url, "https://github.com/org/repo/releases/v2.0.0");
    }

    #[test]
    fn html_selector_extracts_and_handles_invalid_selector_without_panic() {
        let target = sample_target();
        let html = r#"<html><body><ul class="notices">
            <li><a href="/doc/1">选课时间调整通知</a><span class="date">2026-12-01</span></li>
            <li><a href="https://other.edu.cn/2">图书馆延长开放</a><span class="date">2026-12-02</span></li>
        </ul></body></html>"#;
        let raw = RawPayload {
            final_url: target.url.clone(),
            body: html.to_string(),
            ..Default::default()
        };
        let items = process_html_selector(
            &target,
            &raw,
            &json!({
                "itemSelector": "ul.notices li",
                "titleSelector": "a",
                "urlSelector": "a",
                "dateSelector": ".date"
            }),
        )
        .expect("html extract ok");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "选课时间调整通知");
        assert_eq!(items[0].url, "https://notice.example.edu.cn/doc/1");
        assert_eq!(items[1].url, "https://other.edu.cn/2");

        // Invalid selector must return Err, never panic
        let err = process_html_selector(&target, &raw, &json!({ "itemSelector": "div[invalid===" }));
        assert!(err.is_err());
    }

    #[test]
    fn regex_and_json_extract_and_filter_chain() {
        let target = sample_target();
        let raw_txt = RawPayload {
            final_url: target.url.clone(),
            body: r#"<a href="/a1">奖学金名单公示</a> | <a href="/a2">食堂菜品广告</a>"#.to_string(),
            ..Default::default()
        };
        let items = process_regex_extract(
            &target,
            &raw_txt,
            &json!({ "pattern": r#"<a href="(?P<url>[^"]+)">(?P<title>[^<]+)</a>"# }),
        )
        .expect("regex ok");
        assert_eq!(items.len(), 2);

        let filtered = process_keyword_filter(
            items,
            &json!({ "includeKeywords": "奖学金", "excludeKeywords": "广告" }),
        );
        assert_eq!(filtered.len(), 1);

        let formatted = process_template_formatter(
            &target,
            filtered,
            &json!({ "titleTemplate": "【{{target}}】{{title}}" }),
        );
        assert_eq!(formatted[0].title, "【测试通知源】奖学金名单公示");

        let raw_json = RawPayload {
            final_url: "webhook://whk_1".to_string(),
            content_type: "application/json".to_string(),
            body: r#"{"queuedEvents":[{"id":"e1","title":"Build Passed","url":"https://ci.local/1","summary":"All green"}]}"#.to_string(),
            ..Default::default()
        };
        let json_items = process_json_extract(&target, &raw_json, &json!({})).expect("json ok");
        assert_eq!(json_items.len(), 1);
        assert_eq!(json_items[0].title, "Build Passed");

        let raw_tpl_json = RawPayload {
            final_url: "https://jwc.example.edu.cn/api/list".to_string(),
            content_type: "application/json".to_string(),
            body: r#"{"data":{"list":[{"id":9527,"col":"102","title":"2026秋季选课公告"}]}}"#.to_string(),
            ..Default::default()
        };
        let tpl_items = process_json_extract(
            &target,
            &raw_tpl_json,
            &json!({
                "itemsPath": "data.list",
                "titleField": "title",
                "idField": "id",
                "urlTemplate": "https://jwc.example.edu.cn/info/{{col}}/{{id}}.htm"
            }),
        )
        .expect("json template ok");
        assert_eq!(tpl_items.len(), 1);
        assert_eq!(tpl_items[0].url, "https://jwc.example.edu.cn/info/102/9527.htm");
    }

    #[test]
    fn detects_unrendered_spa_template_artifacts() {
        let bad_items = vec![
            FeedItem {
                title: "课程《》已于开课".to_string(),
                ..Default::default()
            },
            FeedItem {
                title: "课程《》的作业「」提交即将于[[ n.payload.end_time|datetime ]]截止".to_string(),
                ..Default::default()
            },
        ];
        assert!(has_unrendered_template_artifacts(&bad_items));

        let good_items = vec![
            FeedItem {
                title: "课程《编译原理》的作业「实验三」提交即将于 2026-12-05 23:59 截止".to_string(),
                ..Default::default()
            },
            FeedItem {
                title: "课程《操作系统》的成绩已公布".to_string(),
                ..Default::default()
            },
        ];
        assert!(!has_unrendered_template_artifacts(&good_items));
    }

    #[test]
    fn cas_form_extraction_and_captcha_guard() {
        let html = r#"<html><body>
            <form id="fm1" action="/cas/login?service=https%3A%2F%2Fjwc.edu.cn" method="post">
                <input type="text" name="username" />
                <input type="password" name="password" />
                <input type="hidden" name="execution" value="e1s1" />
                <input type="hidden" name="lt" value="LT-12345" />
                <input type="hidden" id="pwdEncryptSalt" name="pwdDefaultEncryptSalt" value="SALT_XYZ" />
            </form>
        </body></html>"#;
        assert!(looks_like_cas_login("https://sso.edu.cn/cas/login", "", html));
        assert!(detect_captcha_challenge(html).is_none());

        let form = extract_cas_form("https://sso.edu.cn/cas/login", html);
        assert_eq!(form.action_url, "https://sso.edu.cn/cas/login?service=https%3A%2F%2Fjwc.edu.cn");
        assert_eq!(form.salt, "SALT_XYZ");
        assert!(form.hidden_fields.iter().any(|(k, v)| k == "execution" && v == "e1s1"));
        assert!(form.hidden_fields.iter().any(|(k, v)| k == "lt" && v == "LT-12345"));

        let captcha_html = r#"<form><input name="captchaResponse" type="text" /></form>"#;
        assert!(detect_captcha_challenge(captcha_html).is_some());
    }

    #[test]
    fn schedule_due_interval_and_daily_slot_guard() {
        let interval = CrawlSchedule {
            mode: "interval".to_string(),
            interval_mins: 10,
            daily_times: vec![],
        };
        let mut st = TargetRuntimeStatus::default();
        assert!(is_schedule_due(&interval, &st, 1000, "2026-12-02", "09:00").is_some());
        st.last_run_at = 1000;
        assert!(is_schedule_due(&interval, &st, 1200, "2026-12-02", "09:03").is_none());
        assert!(is_schedule_due(&interval, &st, 1600, "2026-12-02", "09:10").is_some());

        let daily = CrawlSchedule {
            mode: "daily".to_string(),
            interval_mins: 60,
            daily_times: vec!["09:00".to_string(), "18:30".to_string()],
        };
        assert_eq!(
            is_schedule_due(&daily, &st, 2000, "2026-12-02", "09:00").as_deref(),
            Some("2026-12-02 09:00")
        );
        st.last_daily_trigger_slot = "2026-12-02 09:00".to_string();
        assert!(is_schedule_due(&daily, &st, 2015, "2026-12-02", "09:00").is_none());
        assert_eq!(
            is_schedule_due(&daily, &st, 3000, "2026-12-02", "18:30").as_deref(),
            Some("2026-12-02 18:30")
        );
    }

    #[test]
    fn external_script_json_protocol_works() {
        let dir = std::env::temp_dir().join(format!("asumi-test-comp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("run.py");
        std::fs::write(
            &script,
            "import json, sys\nd = json.load(sys.stdin)\nprint(json.dumps({'items': [{'title': 'Hello ' + d['params']['tag'], 'summary': 'ok'}]}))\n",
        )
        .unwrap();
        let out = run_external_script(&script, Some(&dir), &json!({ "params": { "tag": "Asumi" } }), 10)
            .expect("script ok");
        let parsed: Value = serde_json::from_str(out.trim()).expect("json ok");
        assert_eq!(parsed["items"][0]["title"], "Hello Asumi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_extract_polymorphic_type_templates_and_datetime() {
        let target = CrawlerTarget {
            id: "zju-test".to_string(),
            name: "学在浙大通知动态".to_string(),
            url: "https://courses.zju.edu.cn/ntf/users/1/notifications".to_string(),
            ..Default::default()
        };
        let body = json!({
            "notifications": [
                {
                    "id": 101,
                    "type": "homework_expiring_today",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "course_id": 102447,
                        "course_name": "抽象代数",
                        "homework_title": "第8周作业",
                        "end_time": "2026-12-02T05:25:00Z"
                    }
                },
                {
                    "id": 102,
                    "type": "homework_score_updated",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "course_id": 102447,
                        "course_name": "抽象代数",
                        "homework_title": "第7周作业"
                    }
                },
                {
                    "id": 103,
                    "type": "bulletin_created",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "course_id": 100533,
                        "course_name": "实分析",
                        "bulletin_title": "期末答疑安排"
                    }
                }
            ]
        })
        .to_string();
        let raw = RawPayload {
            final_url: target.url.clone(),
            content_type: "application/json".to_string(),
            body,
            ..Default::default()
        };
        let params = json!({
            "typeField": "type",
            "typeTemplates": {
                "homework_expiring_today": "课程《{{payload.course_name}}》的作业「{{payload.homework_title}}」即将于 {{payload.end_time | datetime}} 截止",
                "homework_score_updated": "课程《{{payload.course_name}}》的作业「{{payload.homework_title}}」成绩已更新",
                "*": "课程《{{payload.course_name}}》{{type | map}}：「{{payload.bulletin_title | payload.activity_title | payload.homework_title}}」"
            },
            "summaryTemplate": "{{type | map}} · {{payload.course_name}}",
            "urlTemplate": "https://courses.zju.edu.cn/course/{{payload.course_id}}/content",
            "enumMap": {
                "homework_expiring_today": "作业今日截止",
                "homework_score_updated": "作业成绩已更新",
                "bulletin_created": "发布新公告"
            }
        });
        let items = process_json_extract(&target, &raw, &params).expect("json extract ok");
        assert_eq!(items.len(), 3);
        assert!(items[0].title.starts_with("课程《抽象代数》的作业「第8周作业」即将于 2026-12-02 "));
        assert!(items[0].title.ends_with(" 截止"));
        assert_eq!(items[0].summary, "作业今日截止 · 抽象代数");
        assert_eq!(items[0].url, "https://courses.zju.edu.cn/course/102447/content");
        assert_eq!(items[1].title, "课程《抽象代数》的作业「第7周作业」成绩已更新");
        assert_eq!(items[2].title, "课程《实分析》发布新公告：「期末答疑安排」");
        assert!(diagnose_extraction_quality(&items).is_none());
    }

    #[test]
    fn template_formatter_interpolates_raw_entry_and_strips_unresolved() {
        let target = CrawlerTarget {
            id: "legacy".to_string(),
            name: "课程通知".to_string(),
            ..Default::default()
        };
        let raw = RawPayload {
            final_url: "https://courses.zju.edu.cn/ntf".to_string(),
            content_type: "application/json".to_string(),
            body: json!({
                "notifications": [
                    {
                        "id": 1,
                        "type": "homework_score_updated",
                        "payload": {
                            "course_name": "抽象代数",
                            "homework_title": "第7周作业"
                        }
                    }
                ]
            })
            .to_string(),
            ..Default::default()
        };
        let extracted = process_json_extract(&target, &raw, &json!({})).expect("extract ok");
        let formatted = process_template_formatter(
            &target,
            extracted,
            &json!({
                "titleTemplate": "[{{payload.course_name}}] {{payload.activity_title | payload.homework_title}} - {{type | map}}",
                "enumMap": { "homework_score_updated": "作业成绩已更新" }
            }),
        );
        assert_eq!(formatted[0].title, "[抽象代数] 第7周作业 - 作业成绩已更新");
        assert!(!formatted[0].title.contains("{{"));
    }

    #[test]
    fn quality_gate_flags_raw_snake_case_enums_and_templates() {
        let enum_items = vec![
            FeedItem {
                title: "抽象代数".to_string(),
                summary: "homework_expiring_today".to_string(),
                ..Default::default()
            },
            FeedItem {
                title: "抽象代数".to_string(),
                summary: "homework_score_updated".to_string(),
                ..Default::default()
            },
        ];
        assert!(diagnose_extraction_quality(&enum_items).is_some());

        let tpl_items = vec![FeedItem {
            title: "[{{payload.course_name}}] {{payload.activity_title}}".to_string(),
            summary: "ok".to_string(),
            ..Default::default()
        }];
        assert!(diagnose_extraction_quality(&tpl_items).is_some());

        let good_items = vec![FeedItem {
            title: "课程《抽象代数》的作业「第8周作业」成绩已更新".to_string(),
            summary: "作业成绩已更新 · 抽象代数".to_string(),
            ..Default::default()
        }];
        assert!(diagnose_extraction_quality(&good_items).is_none());
    }
}

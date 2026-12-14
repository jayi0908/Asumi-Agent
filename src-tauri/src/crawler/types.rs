//! Crawler data models, persistence, paths, Keychain secret wrappers, and component catalog.

use std::collections::{BTreeMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};
use url::Url;

use crate::settings;

pub(super) const TARGETS_FILE: &str = "crawler-targets.json";
pub(super) const ITEMS_FILE: &str = "crawler-items.json";
const KEYCHAIN_SERVICE: &str = "com.asumi.agent.crawler";
pub(super) const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(super) const MAX_SEEN_PER_TARGET: usize = 500;
pub(super) const MAX_WEBHOOK_QUEUE: usize = 200;
pub(super) const MAX_STORED_ITEMS: usize = 2000;
pub(super) const MAX_SCRIPT_OUTPUT: usize = 2 * 1024 * 1024;

pub(super) static TARGETS_LOCK: Mutex<()> = Mutex::new(());
pub(super) static ITEMS_LOCK: Mutex<()> = Mutex::new(());
pub(super) static WEBHOOK_QUEUE_LOCK: Mutex<()> = Mutex::new(());
pub(super) static BG_WEBVIEW_LOCK: Mutex<()> = Mutex::new(());
pub(super) static RUNNING_TARGETS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
pub(super) static ID_SEQ: AtomicU64 = AtomicU64::new(1);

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
    pub(super) fn normalized(mut self) -> Self {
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
pub(super) struct TargetsStore {
    pub(super) targets: Vec<CrawlerTarget>,
    pub(super) statuses: BTreeMap<String, TargetRuntimeStatus>,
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
pub(super) struct FeedItemStore {
    pub(super) items: Vec<FeedItem>,
    pub(super) seen_fingerprints: BTreeMap<String, Vec<String>>,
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
pub(super) enum CrawlError {
    AuthRequired(String),
    Failed(String),
}

impl CrawlError {
    pub(super) fn message(&self) -> &str {
        match self {
            Self::AuthRequired(s) | Self::Failed(s) => s.as_str(),
        }
    }
    pub(super) fn is_auth(&self) -> bool {
        matches!(self, Self::AuthRequired(_))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CustomComponentManifest {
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
pub(super) struct LoadedCustomComponent {
    pub(super) meta: ComponentMeta,
    pub(super) dir: PathBuf,
    pub(super) entry_path: PathBuf,
    pub(super) timeout_secs: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SecretOverride {
    pub(crate) password: Option<String>,
    pub(crate) cookie: Option<String>,
    pub(crate) auth_header: Option<String>,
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

pub(super) fn now_unix() -> u64 {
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

pub(super) fn next_id(prefix: &str) -> String {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{seq}", now_millis())
}

pub(super) fn sanitize_id(raw: &str) -> String {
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

pub(super) fn sha256_hex(input: &str) -> String {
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

pub(super) fn config_dir(app: &AppHandle) -> PathBuf {
    let dir = app
        .path()
        .app_config_dir()
        .unwrap_or_else(|_| crate::paths::dev_repo_root().join(".asumi-cache"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(super) fn targets_path(app: &AppHandle) -> PathBuf {
    config_dir(app).join(TARGETS_FILE)
}

pub(super) fn items_path(app: &AppHandle) -> PathBuf {
    config_dir(app).join(ITEMS_FILE)
}

pub(super) fn cookies_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-cookies");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(super) fn snapshots_dir(app: &AppHandle) -> PathBuf {
    let dir = config_dir(app).join("crawler-snapshots");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(super) fn webhook_queue_dir(app: &AppHandle) -> PathBuf {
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
    crate::paths::home_dir()
        .unwrap_or_default()
        .join(".dsh-uncensored")
        .join("crawler-components")
}

fn bundled_components_dir() -> PathBuf {
    crate::paths::resolve_resource("integrations/crawler-components")
}

pub(super) fn set_private_file_mode(path: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

pub(super) fn truncate_chars(text: &str, max_chars: usize) -> String {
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

pub(super) fn resolve_url(base: &str, href: &str) -> String {
    let trimmed = href.trim();
    if trimmed.is_empty() || trimmed == "#" {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("mailto:")
    {
        return String::new();
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return trimmed.to_string();
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined) = base_url.join(trimmed) {
            return joined.to_string();
        }
    }
    trimmed.to_string()
}

pub(super) fn compute_fingerprint(item: &FeedItem) -> String {
    let seed = if !item.id.trim().is_empty() {
        format!("id:{}", item.id.trim())
    } else if !item.url.trim().is_empty() {
        format!("url:{}|{}", item.url.trim(), item.title.trim())
    } else {
        format!("txt:{}|{}", item.title.trim(), truncate_chars(item.summary.trim(), 120))
    };
    sha256_hex(&seed)[..24].to_string()
}

pub(super) fn is_target_running(target_id: &str) -> bool {
    RUNNING_TARGETS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|set| set.contains(target_id)))
        .unwrap_or(false)
}

pub(super) fn try_mark_running(target_id: &str) -> bool {
    let Ok(mut guard) = RUNNING_TARGETS.lock() else {
        return false;
    };
    let set = guard.get_or_insert_with(HashSet::new);
    set.insert(target_id.to_string())
}

pub(super) fn unmark_running(target_id: &str) {
    if let Ok(mut guard) = RUNNING_TARGETS.lock() {
        if let Some(set) = guard.as_mut() {
            set.remove(target_id);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// macOS Keychain Credential Store (delegated to shared `crate::keychain`)
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn secret_account(target_id: &str, field: &str) -> String {
    format!("{}:{field}", sanitize_id(target_id))
}

pub(super) fn keychain_set(account: &str, value: &str) -> Result<(), String> {
    crate::keychain::set(KEYCHAIN_SERVICE, account, value)
}

pub(super) fn keychain_get(account: &str) -> Option<String> {
    crate::keychain::get(KEYCHAIN_SERVICE, account)
}

pub(super) fn keychain_has(account: &str) -> bool {
    keychain_get(account).is_some()
}

pub(super) fn keychain_delete(account: &str) {
    crate::keychain::delete(KEYCHAIN_SERVICE, account)
}

// Persistence & Migration
// ─────────────────────────────────────────────────────────────────────────────

static TARGETS_STORE_CACHE: Mutex<Option<TargetsStore>> = Mutex::new(None);

pub(super) fn load_targets_store(app: &AppHandle) -> TargetsStore {
    if let Ok(guard) = TARGETS_STORE_CACHE.lock() {
        if let Some(ref cached) = *guard {
            return cached.clone();
        }
    }
    let path = targets_path(app);
    let loaded = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<TargetsStore>(&s).ok())
        .unwrap_or_default();
    if let Ok(mut guard) = TARGETS_STORE_CACHE.lock() {
        *guard = Some(loaded.clone());
    }
    loaded
}

pub(super) fn save_targets_store(app: &AppHandle, store: &TargetsStore) {
    if let Ok(mut guard) = TARGETS_STORE_CACHE.lock() {
        *guard = Some(store.clone());
    }
    let path = targets_path(app);
    if let Ok(text) = serde_json::to_string_pretty(store) {
        let _ = std::fs::write(path, format!("{text}\n"));
    }
}

pub(super) fn load_items_store(app: &AppHandle) -> FeedItemStore {
    let path = items_path(app);
    let existed = path.is_file();
    let mut store = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<FeedItemStore>(&s).ok())
        .unwrap_or_default();

    let mut changed = false;
    let before_len = store.items.len();
    store
        .items
        .retain(|it| !super::processors::is_pagination_ui_noise(&it.title));
    if store.items.len() != before_len {
        changed = true;
    }

    for it in &mut store.items {
        let lower_url = it.url.trim().to_ascii_lowercase();
        if lower_url == "#"
            || lower_url.starts_with("javascript:")
            || lower_url.starts_with("vbscript:")
        {
            it.url.clear();
            let filtered_content = it
                .content
                .split("\n\n")
                .filter(|part| {
                    let p = part.trim().to_ascii_lowercase();
                    !(p.starts_with("链接：javascript:")
                        || p.starts_with("链接：vbscript:")
                        || p == "链接：#")
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            if filtered_content != it.content {
                it.content = filtered_content;
            }
            changed = true;
        }
    }

    if existed && changed {
        save_items_store(app, &store);
    }
    store
}

pub(super) fn save_items_store(app: &AppHandle, store: &FeedItemStore) {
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
            name: "CAS / 统一身份认证抓取".to_string(),
            kind: "fetcher".to_string(),
            stage_hint: "fetch".to_string(),
            source: "builtin".to_string(),
            description: "支持 CAS / OIDC 统一身份认证下的 HTML 页面与异步 JSON/XHR 接口抓取：自动复用 Cookie 与 Token 会话，凭证失效时优先通过内置浏览器会话静默续期，也支持钥匙串凭据自动重登与密码加密脚本。".to_string(),
            path: String::new(),
            params_schema: vec![
                param_spec("casLoginUrl", "统一身份认证登录地址（可留空自动识别）", "text", "https://sso.example.edu.cn/cas/login", json!("")),
                param_spec("serviceUrl", "认证入口 / 前端页面地址（API 抓取时用于自动续期会话）", "text", "留空默认使用上方目标地址", json!("")),
                select_param("method", "目标请求方法", "GET", &[("GET", "GET"), ("POST", "POST")]),
                param_spec("headers", "自定义请求头（可选）", "textarea", "每行一条 Key: Value，如 X-Requested-With: XMLHttpRequest", json!("")),
                param_spec("body", "请求体（POST 可选）", "textarea", "JSON 或表单内容", json!("")),
                param_spec("autoWebviewRenew", "凭证过期时通过内置浏览器静默续期会话（适配 OIDC / SPA Token）", "boolean", "", json!(true)),
                param_spec("username", "账号 / 学号（可选，用于免打开浏览器自动重登）", "text", "输入统一身份认证账号", json!("")),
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
                param_spec("typeTemplates", "按类型自然语言模板（JSON 对象，可选）", "textarea", r#"{"task_due_soon":"【{{payload.project}}】「{{payload.title}}」将于 {{payload.due_at | datetime}} 截止","*":"【{{payload.project | category}}】{{payload.title | payload.subject | type | map}}"}"#, json!("")),
                param_spec("titleTemplate", "通用标题模板（支持 {{a | b}} 与 | datetime）", "text", "如 【{{payload.project}}】{{payload.title | payload.subject}}", json!("")),
                param_spec("titleField", "标题字段路径（支持 | 多字段回退）", "text", "如 payload.title | payload.subject | title", json!("")),
                param_spec("urlField", "链接字段路径", "text", "如 url / html_url / link", json!("")),
                param_spec("urlTemplate", "链接拼接模板（可选）", "text", "如 https://example.com/items/{{payload.id}}", json!("")),
                param_spec("summaryTemplate", "摘要模板（可选）", "text", "如 {{type | map}} · {{payload.due_at | datetime}}", json!("")),
                param_spec("summaryField", "摘要字段路径", "text", "如 summary / description", json!("")),
                param_spec("enumMap", "枚举值自然语言映射（JSON 或每行 key=文案）", "textarea", r#"{"task_due_soon":"即将截止","status_updated":"状态已更新"}"#, json!("")),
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

pub(super) fn discover_custom_components(app: &AppHandle) -> BTreeMap<String, LoadedCustomComponent> {
    let mut map = BTreeMap::new();
    // Priority order: user app_config_dir -> ~/.dsh-uncensored -> repo bundled
    scan_custom_components_root(&primary_components_dir(app), "custom", &mut map);
    scan_custom_components_root(&dshu_components_dir(), "custom", &mut map);
    scan_custom_components_root(&bundled_components_dir(), "bundled", &mut map);
    map
}

pub(super) fn all_components(app: &AppHandle) -> Vec<ComponentMeta> {
    let mut list = builtin_components();
    for custom in discover_custom_components(app).into_values() {
        list.push(custom.meta);
    }
    list
}


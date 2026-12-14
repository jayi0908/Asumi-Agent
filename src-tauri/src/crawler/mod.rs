//! Extensible skill-like notification crawler, component pipeline, and local feed store.
//!
//! Modular layout:
//! * [`types`]      — data models, persistence, Keychain wrappers, and component catalog
//! * [`fetchers`]   — HTTP/curl, CAS SSO, inbound Webhook queue, hidden WebView DOM, external scripts
//! * [`processors`] — RSS/Atom, HTML CSS, Regex, generalized JSON/template mapper, Diff, Filter, Quality Gate
//! * `mod.rs`       — pipeline orchestration, deduplication/notifications, scheduler, MCP helpers & Tauri commands

mod fetchers;
mod processors;
mod types;

use std::collections::{BTreeMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::{companion, mcp, pet, settings, tray, tts};

pub use fetchers::handle_inbound_webhook;
pub(crate) use fetchers::{
    clear_webview_auth_cooldown, infer_entry_url, is_sso_login_url, probe_url_requires_auth,
};
pub(crate) use processors::diagnose_extraction_quality;
pub(crate) use types::SecretOverride;
pub use types::{
    builtin_components, init, primary_components_dir, ComponentMeta, ComponentParamSpec,
    ComponentStep, CrawlRunReport, CrawlerTarget, FeedItem, RawPayload, StageTrace,
    TargetRuntimeStatus,
};

use fetchers::{run_external_script, run_fetcher, webhook_queue_path};
use processors::{
    execute_processor_step, parse_script_items, process_keyword_filter, process_template_formatter,
    run_processors,
};
use types::*;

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
        let existing_titles: HashSet<String> = store
            .items
            .iter()
            .filter(|existing| existing.target_id == target.id)
            .map(|existing| existing.title.trim().to_string())
            .collect();
        let mut newly_added = Vec::new();
        let mut seen_changed = false;

        for mut item in extracted {
            item.target_id = target.id.clone();
            item.target_name = target.name.clone();
            let fp = compute_fingerprint(&item);
            if seen_set.insert(fp.clone()) {
                seen.push(fp.clone());
                seen_changed = true;
                if item.url.trim().is_empty() && existing_titles.contains(item.title.trim()) {
                    continue;
                }
                item.id = format!("{}:{}", sanitize_id(&target.id), fp);
                newly_added.push(item);
            }
        }

        if seen.len() > MAX_SEEN_PER_TARGET {
            let overflow = seen.len() - MAX_SEEN_PER_TARGET;
            seen.drain(0..overflow);
            seen_changed = true;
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
        } else if seen_changed {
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
            let typing_ms = pet::speech_typing_ms(&zh, &ja);
            pet::set_emotion(app, "glad");
            pet::say_pair(app, &zh, &ja);
            let handle = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(typing_ms));
                pet::speech_done(&handle);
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
    let now = chrono::Local::now();
    (
        now.format("%Y-%m-%d").to_string(),
        now.format("%H:%M").to_string(),
    )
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

            std::thread::sleep(Duration::from_secs(30));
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
            let has_auth_header = keychain_has(&secret_account(&target.id, "auth_header"));
            let has_webhook_secret = keychain_has(&secret_account(&target.id, "webhook_secret"));
            json!({
                "target": target,
                "status": status,
                "unread": unread,
                "secrets": {
                    "hasPassword": has_password,
                    "hasCookie": has_cookie,
                    "hasAuthHeader": has_auth_header,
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
        keychain_delete(&secret_account(&normalized.id, "auth_header"));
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
    clear_webview_auth_cooldown(&normalized.id);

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
    keychain_delete(&secret_account(&target_id, "auth_header"));
    keychain_delete(&secret_account(&target_id, "webhook_secret"));
    clear_webview_auth_cooldown(&target_id);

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

/// Persist exported browser cookies (Netscape cookie jar + Keychain Cookie & Auth headers) for a target.
pub fn persist_browser_session(
    app: &AppHandle,
    target_id: &str,
    cookie_jar_text: &str,
    cookie_header: &str,
) {
    persist_browser_session_full(app, target_id, cookie_jar_text, cookie_header, "");
}

pub fn persist_browser_session_full(
    app: &AppHandle,
    target_id: &str,
    cookie_jar_text: &str,
    cookie_header: &str,
    auth_header: &str,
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
    if !auth_header.trim().is_empty() {
        let _ = keychain_set(&secret_account(target_id, "auth_header"), auth_header.trim());
    }
    clear_webview_auth_cooldown(target_id);
}

pub(crate) fn save_target_secrets(
    target_id: &str,
    password: Option<&str>,
    cookie: Option<&str>,
) -> Result<(), String> {
    if let Some(pwd) = password.filter(|s| !s.is_empty()) {
        keychain_set(&secret_account(target_id, "password"), pwd)?;
    }
    if let Some(ck) = cookie.map(str::trim).filter(|s| !s.is_empty()) {
        keychain_set(&secret_account(target_id, "cookie"), ck)?;
    }
    clear_webview_auth_cooldown(target_id);
    Ok(())
}

pub fn get_target_by_id(app: &AppHandle, target_id: &str) -> Option<CrawlerTarget> {
    let _g = TARGETS_LOCK.lock();
    load_targets_store(app)
        .targets
        .into_iter()
        .find(|t| t.id == target_id)
}

pub fn clear_target_auth_error(app: &AppHandle, target_id: &str) {
    {
        let _g = TARGETS_LOCK.lock();
        let mut store = load_targets_store(app);
        let st = store.statuses.entry(target_id.to_string()).or_default();
        st.auth_required = false;
        st.last_error.clear();
        st.consecutive_failures = 0;
        save_targets_store(app, &store);
    }
    clear_webview_auth_cooldown(target_id);
    emit_ui_events(app, "status-updated");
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
        let step_res = execute_processor_step(
            app,
            &normalized,
            &raw,
            step,
            items.clone(),
            &custom_map,
            true,
        );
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
            auth_header: None,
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
                if !staged.auth_header.is_empty() {
                    secrets.auth_header = Some(staged.auth_header);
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

    crate::paths::open_path_or_url(&dir.to_string_lossy());

    Ok(json!({
        "ok": true,
        "id": format!("custom:{clean_slug}"),
        "dir": dir.to_string_lossy(),
    }))
}

#[tauri::command]
pub fn crawler_open_components_dir(app: AppHandle) {
    let dir = primary_components_dir(&app);
    crate::paths::open_path_or_url(&dir.to_string_lossy());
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
    use super::fetchers::*;
    use super::processors::*;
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
            id: "notify-test".to_string(),
            name: "项目协作通知".to_string(),
            url: "https://notify.example.com/api/events".to_string(),
            ..Default::default()
        };
        let body = json!({
            "notifications": [
                {
                    "id": 101,
                    "type": "task_due_soon",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "project_id": 42,
                        "project": "分布式存储引擎",
                        "task_title": "实现 Raft 日志压缩",
                        "due_at": "2026-12-02T05:25:00Z"
                    }
                },
                {
                    "id": 102,
                    "type": "status_updated",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "project_id": 42,
                        "project": "分布式存储引擎",
                        "task_title": "完善快照校验"
                    }
                },
                {
                    "id": 103,
                    "type": "announcement_created",
                    "timestamp": 1796102835326u64,
                    "payload": {
                        "project_id": 77,
                        "project": "桌面客户端",
                        "bulletin_title": "发布周期调整说明"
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
                "task_due_soon": "【{{payload.project}}】任务「{{payload.task_title}}」即将于 {{payload.due_at | datetime}} 截止",
                "status_updated": "【{{payload.project}}】任务「{{payload.task_title}}」状态已更新",
                "*": "【{{payload.project}}】{{type | map}}：「{{payload.bulletin_title | payload.task_title}}」"
            },
            "summaryTemplate": "{{type | map}} · {{payload.project}}",
            "urlTemplate": "https://notify.example.com/projects/{{payload.project_id}}/items",
            "enumMap": {
                "task_due_soon": "任务即将截止",
                "status_updated": "任务状态已更新",
                "announcement_created": "发布新公告"
            }
        });
        let items = process_json_extract(&target, &raw, &params).expect("json extract ok");
        assert_eq!(items.len(), 3);
        assert!(items[0].title.starts_with("【分布式存储引擎】任务「实现 Raft 日志压缩」即将于 2026-12-02 "));
        assert!(items[0].title.ends_with(" 截止"));
        assert_eq!(items[0].summary, "任务即将截止 · 分布式存储引擎");
        assert_eq!(items[0].url, "https://notify.example.com/projects/42/items");
        assert_eq!(items[1].title, "【分布式存储引擎】任务「完善快照校验」状态已更新");
        assert_eq!(items[2].title, "【桌面客户端】发布新公告：「发布周期调整说明」");
        assert!(diagnose_extraction_quality(&items).is_none());
    }

    #[test]
    fn template_formatter_interpolates_raw_entry_and_strips_unresolved() {
        let target = CrawlerTarget {
            id: "legacy".to_string(),
            name: "通用事件通知".to_string(),
            ..Default::default()
        };
        let raw = RawPayload {
            final_url: "https://notify.example.com/api/events".to_string(),
            content_type: "application/json".to_string(),
            body: json!({
                "notifications": [
                    {
                        "id": 1,
                        "type": "status_updated",
                        "payload": {
                            "project": "分布式存储引擎",
                            "task_title": "完善快照校验"
                        }
                    }
                ]
            })
            .to_string(),
            ..Default::default()
        };
        let extracted = process_json_extract(&target, &raw, &json!({})).expect("extract ok");
        assert_eq!(extracted[0].title, "完善快照校验");
        let formatted = process_template_formatter(
            &target,
            extracted,
            &json!({
                "titleTemplate": "[{{payload.project}}] {{payload.missing | payload.task_title}} - {{type | map}}",
                "enumMap": { "status_updated": "状态已更新" }
            }),
        );
        assert_eq!(formatted[0].title, "[分布式存储引擎] 完善快照校验 - 状态已更新");
        assert!(!formatted[0].title.contains("{{"));
    }

    #[test]
    fn quality_gate_flags_raw_snake_case_enums_and_templates() {
        let enum_items = vec![
            FeedItem {
                title: "分布式存储引擎".to_string(),
                summary: "task_due_soon".to_string(),
                ..Default::default()
            },
            FeedItem {
                title: "分布式存储引擎".to_string(),
                summary: "status_updated".to_string(),
                ..Default::default()
            },
        ];
        assert!(diagnose_extraction_quality(&enum_items).is_some());

        let tpl_items = vec![FeedItem {
            title: "[{{payload.project}}] {{payload.title}}".to_string(),
            summary: "ok".to_string(),
            ..Default::default()
        }];
        assert!(diagnose_extraction_quality(&tpl_items).is_some());

        let good_items = vec![FeedItem {
            title: "【分布式存储引擎】任务「完善快照校验」状态已更新".to_string(),
            summary: "状态已更新 · 分布式存储引擎".to_string(),
            ..Default::default()
        }];
        assert!(diagnose_extraction_quality(&good_items).is_none());
    }

    #[test]
    fn detects_http_401_and_soft_json_auth_expiry_without_false_positives() {
        // 1. Exact MoLink 401 UNAUTHORIZED response
        let molink_401 = RawPayload {
            source_url: "http://10.130.151.13:36003/api/notifications".to_string(),
            final_url: "http://10.130.151.13:36003/api/notifications".to_string(),
            status_code: 401,
            content_type: "application/json; charset=utf-8".to_string(),
            body: r#"{"code":"UNAUTHORIZED","message":"登录状态已失效，请重新登录","requestId":"8e4aa053"}"#.to_string(),
            ..Default::default()
        };
        let err = detect_auth_expired_response(&molink_401, "").expect("must detect 401");
        assert!(err.contains("HTTP 401"));
        assert!(err.contains("登录状态已失效"));

        // 2. HTTP 200 soft-401 JSON
        let soft_401 = RawPayload {
            source_url: "https://oa.example.edu.cn/api/list".to_string(),
            final_url: "https://oa.example.edu.cn/api/list".to_string(),
            status_code: 200,
            content_type: "application/json".to_string(),
            body: r#"{"code":401,"msg":"登录已过期，请重新登录","data":null}"#.to_string(),
            ..Default::default()
        };
        assert!(detect_auth_expired_response(&soft_401, "").is_some());

        // 3. Keycloak / OIDC / ZJU CAS login redirect URLs
        assert!(is_sso_login_url("https://zjuam.zju.edu.cn/cas/login?service=https%3A%2F%2Fzdbk.zju.edu.cn"));
        assert!(is_sso_login_url("https://identity.zju.edu.cn/auth/realms/zju/protocol/openid-connect/auth?client_id=molink"));
        assert!(is_sso_login_url("https://sso.example.edu.cn/oauth2/authorize?response_type=code"));
        assert!(!is_sso_login_url("https://news.ycombinator.com/rss"));

        let cas_redir = RawPayload {
            source_url: "https://zdbk.zju.edu.cn/jwglxt/xtgl/login_cxLoginNews.html".to_string(),
            final_url: "https://zjuam.zju.edu.cn/cas/login?service=https%3A%2F%2Fzdbk.zju.edu.cn".to_string(),
            status_code: 200,
            body: "<html><form><input type=\"password\" name=\"password\"></form></html>".to_string(),
            ..Default::default()
        };
        assert!(detect_auth_expired_response(&cas_redir, "").is_some());

        // 4. Zero false positives on normal announcement JSON mentioning "统一身份认证" / "登录"
        let normal_json = RawPayload {
            source_url: "http://10.130.151.13:36003/api/notifications".to_string(),
            final_url: "http://10.130.151.13:36003/api/notifications".to_string(),
            status_code: 200,
            content_type: "application/json".to_string(),
            body: r#"{"code":0,"message":"ok","items":[{"id":"1","title":"关于统一身份认证系统升级与重新登录说明"}]}"#.to_string(),
            ..Default::default()
        };
        assert!(detect_auth_expired_response(&normal_json, "").is_none());
    }

    #[test]
    fn infers_entry_url_from_service_url_or_url_template() {
        let mut t = sample_target();
        t.url = "http://10.130.151.13:36003/api/notifications".to_string();
        t.processors = vec![ComponentStep {
            component_id: "builtin:json_extract".to_string(),
            params: json!({ "urlTemplate": "http://10.130.151.13:36004/app/notifications" }),
        }];
        assert_eq!(infer_entry_url(&t), "http://10.130.151.13:36004/app/notifications");

        t.fetcher.params = json!({ "serviceUrl": "https://portal.example.edu.cn/home" });
        assert_eq!(infer_entry_url(&t), "https://portal.example.edu.cn/home");
    }
}

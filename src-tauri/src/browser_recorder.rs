//! Agentic proxy browser (`crawler-browser`), live XHR/fetch & navigation traffic
//! recorder, `WKHTTPCookieStore` session exporter, and AI self-coding crawler
//! synthesizer.
//!
//! Security model:
//! * The `"crawler-browser"` window is intentionally NOT listed in any Tauri
//!   capability file (`window.__TAURI_INTERNALS__` is not exposed to remote pages).
//! * Recorder telemetry flows exclusively over the custom `asumirec://` URI
//!   scheme (verified by `ctx.webview_label() == LABEL` + a per-session random
//!   token held inside a private JS IIFE closure) and `asumicmd://` navigation
//!   actions intercepted & cancelled in `on_navigation`.
//! * Raw cookies and passwords are never sent to external LLM APIs; only cookie
//!   names and structural metadata are included in prompts while live session
//!   cookies stay strictly in local Rust memory, `0600` cookie jars, and macOS
//!   Keychain.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use url::Url;

use crate::crawler::{self, CrawlerTarget, SecretOverride};
use crate::{chat, prefs};

/// Window label of the built-in proxy browser recorder.
pub const LABEL: &str = "crawler-browser";

const MAX_API_CALLS: usize = 60;
const MAX_NAVIGATIONS: usize = 60;

static RECORDER_SEQ: AtomicU64 = AtomicU64::new(1);
static RECORDER_STATE: Mutex<Option<RecorderState>> = Mutex::new(None);
static STAGED_SESSIONS: Mutex<Option<BTreeMap<String, StagedBrowserSession>>> = Mutex::new(None);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NavRecord {
    pub url: String,
    pub ts: u64,
    pub is_cas_like: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CapturedApiCall {
    pub url: String,
    pub method: String,
    pub page_url: String,
    pub request_headers: BTreeMap<String, String>,
    pub has_auth_header: bool,
    /// Sensitive auth headers (e.g. `Authorization: Bearer ...`) captured locally for
    /// Keychain persistence and preview testing; NEVER serialized to LLM prompts.
    #[serde(default, skip_serializing)]
    pub raw_auth_headers: BTreeMap<String, String>,
    pub request_body: String,
    pub status: u16,
    pub content_type: String,
    pub response_preview: String,
    pub score: i32,
    pub ts: u64,
}

impl Default for CapturedApiCall {
    fn default() -> Self {
        Self {
            url: String::new(),
            method: "GET".to_string(),
            page_url: String::new(),
            request_headers: BTreeMap::new(),
            has_auth_header: false,
            raw_auth_headers: BTreeMap::new(),
            request_body: String::new(),
            status: 200,
            content_type: String::new(),
            response_preview: String::new(),
            score: 0,
            ts: now_unix(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StagedBrowserSession {
    pub cookie_jar_netscape: String,
    pub cookie_header: String,
    pub auth_header: String,
    pub cookie_names: Vec<String>,
    pub cookie_domains: Vec<String>,
    pub detected_cas_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposedCustomComponent {
    pub slug: String,
    pub name: String,
    #[serde(default = "default_proc_kind")]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    pub python_code: String,
}

fn default_proc_kind() -> String {
    "processor".to_string()
}

#[derive(Debug, Clone, Default)]
struct RecorderState {
    active: bool,
    token: String,
    session_id: String,
    goal: String,
    current_url: String,
    page_title: String,
    detected_cas_url: String,
    reauth_target_id: Option<String>,
    reauth_target_name: String,
    navigations: Vec<NavRecord>,
    api_calls: Vec<CapturedApiCall>,
    dom_snapshot: Option<Value>,
    dom_snapshot_seq: u64,
    synthesizing: bool,
}

/// Evaluate a JS expression that returns a string inside a macOS `WKWebView`
/// directly from the host process — completely immune to page CSP and CORS.
#[cfg(target_os = "macos")]
pub(crate) fn eval_webview_js_string(
    win: &tauri::WebviewWindow,
    js: &str,
    timeout: Duration,
) -> Option<String> {
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSError, NSString};
    use objc2_web_kit::WKWebView;
    use std::sync::mpsc::sync_channel;

    let (tx, rx) = sync_channel::<Option<String>>(1);
    let script = js.to_string();
    let ok = win
        .with_webview(move |webview| unsafe {
            let wk_ptr = webview.inner().cast::<WKWebView>();
            if wk_ptr.is_null() {
                let _ = tx.send(None);
                return;
            }
            let wk: &WKWebView = &*wk_ptr;
            let tx_inner = tx.clone();
            let handler = block2::RcBlock::new(move |val: *mut AnyObject, err: *mut NSError| {
                if !err.is_null() || val.is_null() {
                    let _ = tx_inner.send(None);
                    return;
                }
                let ns_str: &NSString = &*(val.cast::<NSString>());
                let _ = tx_inner.send(Some(ns_str.to_string()));
            });
            let ns_js = NSString::from_str(&script);
            wk.evaluateJavaScript_completionHandler(&ns_js, Some(&handler));
        })
        .is_ok();
    if !ok {
        return None;
    }
    rx.recv_timeout(timeout).ok().flatten()
}

#[cfg(target_os = "windows")]
pub(crate) fn eval_webview_js_string(
    win: &tauri::WebviewWindow,
    js: &str,
    timeout: Duration,
) -> Option<String> {
    use std::sync::mpsc::sync_channel;
    use webview2_com::ExecuteScriptCompletedHandler;
    use windows_core::PCWSTR;

    let (tx, rx) = sync_channel::<Option<String>>(1);
    let script = js.to_string();
    let ok = win
        .with_webview(move |webview| {
            let Ok(core) = (unsafe { webview.controller().CoreWebView2() }) else {
                let _ = tx.send(None);
                return;
            };
            let wide: Vec<u16> = script.encode_utf16().chain(std::iter::once(0)).collect();
            let tx_inner = tx.clone();
            let handler = ExecuteScriptCompletedHandler::create(Box::new(
                move |hr, result_json: String| {
                    if hr.is_err() {
                        let _ = tx_inner.send(None);
                        return Ok(());
                    }
                    let parsed = serde_json::from_str::<String>(&result_json).ok().or_else(|| {
                        let t = result_json.trim();
                        if t.is_empty() || t == "null" {
                            None
                        } else {
                            Some(t.to_string())
                        }
                    });
                    let _ = tx_inner.send(parsed);
                    Ok(())
                },
            ));
            let res = unsafe { core.ExecuteScript(PCWSTR(wide.as_ptr()), &handler) };
            if res.is_err() {
                let _ = tx.send(None);
            }
        })
        .is_ok();
    if !ok {
        return None;
    }
    rx.recv_timeout(timeout).ok().flatten()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub(crate) fn eval_webview_js_string(
    _win: &tauri::WebviewWindow,
    _js: &str,
    _timeout: Duration,
) -> Option<String> {
    None
}

fn ingest_api_calls(app: &AppHandle, incoming: Vec<CapturedApiCall>) {
    if incoming.is_empty() {
        return;
    }
    let mut added = false;
    if let Ok(mut guard) = RECORDER_STATE.lock() {
        if let Some(st) = guard.as_mut() {
            for mut call in incoming {
                if call.url.trim().is_empty() {
                    continue;
                }
                call.request_body = truncate_str(&call.request_body, 4000);
                call.response_preview = truncate_str(&call.response_preview, 16_000);
                call.ts = now_unix();
                call.score = score_api_call(&call);
                st.api_calls
                    .retain(|c| !(c.method == call.method && c.url == call.url));
                st.api_calls.push(call);
                added = true;
            }
            if st.api_calls.len() > MAX_API_CALLS {
                let overflow = st.api_calls.len() - MAX_API_CALLS;
                st.api_calls.drain(0..overflow);
            }
        }
    }
    if added {
        push_status_event(app);
    }
}

fn drain_browser_apis(app: &AppHandle, win: &tauri::WebviewWindow) {
    let js = "(() => { try { return typeof window.__asumiDrainApis === 'function' ? String(window.__asumiDrainApis()) : '[]'; } catch (_) { return '[]'; } })()";
    if let Some(raw) = eval_webview_js_string(win, js, Duration::from_secs(2)) {
        if let Ok(calls) = serde_json::from_str::<Vec<CapturedApiCall>>(&raw) {
            ingest_api_calls(app, calls);
        }
    }
}

fn pull_browser_dom_snapshot(app: &AppHandle, win: &tauri::WebviewWindow) {
    let js = "(() => { try { return typeof window.__asumiCollectSnapshot === 'function' ? String(window.__asumiCollectSnapshot()) : ''; } catch (_) { return ''; } })()";
    if let Some(raw) = eval_webview_js_string(win, js, Duration::from_secs(4)) {
        if let Ok(payload) = serde_json::from_str::<Value>(&raw) {
            if payload.is_object() {
                if let Ok(mut guard) = RECORDER_STATE.lock() {
                    if let Some(st) = guard.as_mut() {
                        if let Some(u) = payload.get("pageUrl").and_then(|v| v.as_str()) {
                            if !u.trim().is_empty() {
                                st.current_url = u.to_string();
                            }
                        }
                        if let Some(t) = payload.get("pageTitle").and_then(|v| v.as_str()) {
                            st.page_title = t.to_string();
                        }
                        st.dom_snapshot = Some(payload);
                        st.dom_snapshot_seq = st.dom_snapshot_seq.saturating_add(1);
                    }
                }
                push_status_event(app);
            }
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn random_hex(prefix: &str, len: usize) -> String {
    let seq = RECORDER_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(format!("{prefix}:{}:{seq}:{}", std::process::id(), now_nanos()).as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..len.min(digest.len())].to_string()
}

fn looks_like_cas_url(url: &str) -> bool {
    crawler::is_sso_login_url(url)
}

fn has_sso_callback_params(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("ticket=st-")
        || lower.contains("ticket=pt-")
        || lower.contains("samlresponse=")
        || (lower.contains("code=") && (lower.contains("state=") || lower.contains("session_state=")))
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Score a captured XHR/fetch call by how likely it is to be a notification/news list API.
fn score_api_call(call: &CapturedApiCall) -> i32 {
    let mut score = 0i32;
    let ct = call.content_type.to_ascii_lowercase();
    let body = call.response_preview.trim();
    let url_l = call.url.to_ascii_lowercase();

    if call.status >= 200 && call.status < 300 {
        score += 10;
    } else {
        score -= 20;
    }
    if ct.contains("json") || body.starts_with('{') || body.starts_with('[') {
        score += 30;
    } else if ct.contains("xml") || ct.contains("rss") || ct.contains("atom") {
        score += 35;
    } else if ct.contains("html") && body.len() > 400 {
        score += 10;
    }

    if body.contains('[') && body.contains(']') && body.len() > 120 {
        score += 15;
    }
    for kw in [
        "title", "notice", "news", "list", "items", "records", "article", "message", "notify",
        "announcement", "subject", "publish", "date", "time", "feed",
    ] {
        if body.to_ascii_lowercase().contains(kw) {
            score += 6;
        }
        if url_l.contains(kw) {
            score += 8;
        }
    }
    for noise in [
        "analytics", "track", "telemetry", "beacon", "log", "heartbeat", "ping", "metrics",
        "captcha", "font", "icon",
    ] {
        if url_l.contains(noise) {
            score -= 25;
        }
    }
    score
}

/// Retrieve staged browser session cookies by `session_id`.
pub fn get_staged_session(session_id: &str) -> Option<StagedBrowserSession> {
    STAGED_SESSIONS
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(session_id).cloned()))
}

fn put_staged_session(session_id: &str, session: StagedBrowserSession) {
    if let Ok(mut guard) = STAGED_SESSIONS.lock() {
        let map = guard.get_or_insert_with(BTreeMap::new);
        map.insert(session_id.to_string(), session);
        // Keep at most 10 recent staged sessions
        while map.len() > 10 {
            if let Some(first_key) = map.keys().next().cloned() {
                map.remove(&first_key);
            } else {
                break;
            }
        }
    }
}

fn emit_recorder_event(app: &AppHandle, payload: &Value) {
    if let Some(win) = app.get_webview_window(prefs::LABEL) {
        if let Ok(encoded) = serde_json::to_string(payload) {
            let _ = win.eval(&format!(
                "window.__asumiRecorderEvent && window.__asumiRecorderEvent({encoded})"
            ));
        }
    }
}

fn snapshot_status_json(app: &AppHandle) -> Value {
    let browser_open = app.get_webview_window(LABEL).is_some();
    let guard = RECORDER_STATE.lock().ok();
    let st = guard.as_ref().and_then(|g| g.as_ref());
    match st {
        Some(s) => json!({
            "active": browser_open && s.active,
            "browserOpen": browser_open,
            "synthesizing": s.synthesizing,
            "sessionId": s.session_id,
            "goal": s.goal,
            "currentUrl": s.current_url,
            "pageTitle": s.page_title,
            "detectedCasUrl": s.detected_cas_url,
            "reauthTargetId": s.reauth_target_id.clone().unwrap_or_default(),
            "reauthTargetName": s.reauth_target_name,
            "apiCount": s.api_calls.len(),
            "navCount": s.navigations.len(),
            "hasDomSnapshot": s.dom_snapshot.is_some(),
        }),
        None => json!({
            "active": false,
            "browserOpen": browser_open,
            "synthesizing": false,
            "sessionId": "",
            "goal": "",
            "currentUrl": "",
            "pageTitle": "",
            "detectedCasUrl": "",
            "reauthTargetId": "",
            "reauthTargetName": "",
            "apiCount": 0,
            "navCount": 0,
            "hasDomSnapshot": false,
        }),
    }
}

fn push_status_event(app: &AppHandle) {
    let st = snapshot_status_json(app);
    emit_recorder_event(app, &json!({ "type": "status", "status": st }));
}

// ─────────────────────────────────────────────────────────────────────────────
// Custom URI Scheme (`asumirec://`) Handler
// ─────────────────────────────────────────────────────────────────────────────

fn http_json_response(status: u16, body: &Value) -> tauri::http::Response<Vec<u8>> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    tauri::http::Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
        .header("Access-Control-Allow-Headers", "Content-Type, X-Asumi-Token")
        .body(bytes)
        .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
}

/// Handle `asumirec://localhost/...` telemetry POSTs from `crawler-browser`.
pub fn handle_uri_scheme_request(
    app: &AppHandle,
    webview_label: &str,
    req: tauri::http::Request<Vec<u8>>,
) -> tauri::http::Response<Vec<u8>> {
    if webview_label != LABEL {
        return http_json_response(403, &json!({ "ok": false, "error": "forbidden webview" }));
    }
    if req.method().as_str() == "OPTIONS" {
        return tauri::http::Response::builder()
            .status(204)
            .header("Access-Control-Allow-Origin", "*")
            .header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
            .header("Access-Control-Allow-Headers", "Content-Type, X-Asumi-Token")
            .header("Access-Control-Allow-Private-Network", "true")
            .body(Vec::new())
            .unwrap_or_else(|_| tauri::http::Response::new(Vec::new()));
    }

    let provided_token = req
        .headers()
        .get("x-asumi-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            req.uri().query().and_then(|q| {
                q.split('&')
                    .find_map(|kv| kv.strip_prefix("token="))
                    .map(str::to_string)
            })
        })
        .unwrap_or_default();

    let token_valid = RECORDER_STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.active && !s.token.is_empty() && s.token == provided_token))
        .unwrap_or(false);
    if !token_valid {
        return http_json_response(401, &json!({ "ok": false, "error": "invalid token" }));
    }

    let path = req.uri().path();
    let payload: Value = serde_json::from_slice(req.body()).unwrap_or(Value::Null);

    match path {
        "/api-event" => {
            if let Ok(mut call) = serde_json::from_value::<CapturedApiCall>(payload) {
                if !call.url.trim().is_empty() {
                    call.request_body = truncate_str(&call.request_body, 4000);
                    call.response_preview = truncate_str(&call.response_preview, 16_000);
                    call.ts = now_unix();
                    call.score = score_api_call(&call);
                    if let Ok(mut guard) = RECORDER_STATE.lock() {
                        if let Some(st) = guard.as_mut() {
                            // Deduplicate identical method + url by replacing with fresher call
                            st.api_calls
                                .retain(|c| !(c.method == call.method && c.url == call.url));
                            st.api_calls.push(call);
                            if st.api_calls.len() > MAX_API_CALLS {
                                let overflow = st.api_calls.len() - MAX_API_CALLS;
                                st.api_calls.drain(0..overflow);
                            }
                        }
                    }
                    push_status_event(app);
                }
            }
            http_json_response(200, &json!({ "ok": true }))
        }
        "/dom-snapshot" => {
            if payload.is_object() {
                if let Ok(mut guard) = RECORDER_STATE.lock() {
                    if let Some(st) = guard.as_mut() {
                        if let Some(u) = payload.get("pageUrl").and_then(|v| v.as_str()) {
                            if !u.trim().is_empty() {
                                st.current_url = u.to_string();
                            }
                        }
                        if let Some(t) = payload.get("pageTitle").and_then(|v| v.as_str()) {
                            st.page_title = t.to_string();
                        }
                        st.dom_snapshot = Some(payload);
                        st.dom_snapshot_seq = st.dom_snapshot_seq.saturating_add(1);
                    }
                }
                push_status_event(app);
            }
            http_json_response(200, &json!({ "ok": true }))
        }
        "/trigger-synthesize" => {
            let handle = app.clone();
            std::thread::spawn(move || {
                trigger_synthesize_and_notify(&handle, None);
            });
            http_json_response(200, &json!({ "ok": true }))
        }
        _ => http_json_response(404, &json!({ "ok": false, "error": "unknown endpoint" })),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Injected Proxy Browser Recorder & Shadow-DOM HUD Script
// ─────────────────────────────────────────────────────────────────────────────

fn build_recorder_init_script(token: &str, reauth_mode: bool) -> String {
    let token_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_string());
    let reauth_js = if reauth_mode { "true" } else { "false" };
    format!(
        r#"(() => {{
  if (window.__asumiRecorderBooted) return;
  window.__asumiRecorderBooted = true;
  const TOKEN = {token_json};
  const REAUTH_MODE = {reauth_js};
  const IS_TOP = window === window.top;
  const STATIC_RE = /\.(png|jpe?g|gif|webp|svg|ico|css|woff2?|ttf|otf|eot|mp3|mp4|webm|pdf|zip)(\?|#|$)/i;
  const TPL_RE = /\[\[[\s\S]*?\]\]|\u007b\u007b[\s\S]*?\u007d\u007d|《》|「」/;
  let apiCapturedCount = 0;
  let pickedElement = null;
  let pickingMode = false;
  window.__asumiPendingApis = window.__asumiPendingApis || [];
  const templateHintsSet = new Set();

  function recordTemplateHintsFromDom() {{
    try {{
      if (templateHintsSet.size >= 45) return;
      const pushHint = (label, raw) => {{
        if (templateHintsSet.size >= 45) return;
        const txt = String(raw || '').replace(/<[^>]+>/g, ' ').replace(/\s+/g, ' ').trim();
        if (txt.length < 4 || txt.length > 260) return;
        if (!/\[\[[\s\S]*?\]\]|\u007b\u007b[\s\S]*?\u007d\u007d/.test(txt) && !label) return;
        const entry = label ? '[' + label + '] ' + txt : txt;
        if (entry.length <= 280) templateHintsSet.add(entry);
      }};

      // 1. AngularJS / SPA <script type="text/ng-template"> and <template> tags
      document.querySelectorAll('script[type*="template"], template').forEach((node) => {{
        const html = node.tagName === 'TEMPLATE' ? (node.innerHTML || '') : (node.textContent || '');
        if (!html || html.length > 60000) return;
        try {{
          const tmp = document.createElement('div');
          tmp.innerHTML = html;
          const sw = tmp.querySelectorAll('[ng-switch-when], [data-ng-switch-when], [ng-if], [v-if], [data-type]');
          if (sw.length) {{
            sw.forEach((el) => {{
              const lbl = el.getAttribute('ng-switch-when') || el.getAttribute('data-ng-switch-when') || el.getAttribute('data-type') || '';
              pushHint(lbl, el.textContent || '');
            }});
          }} else {{
            pushHint(node.id || '', html);
          }}
        }} catch (_) {{}}
      }});

      // 2. Live DOM ng-switch-when / template branches (including hidden ones!)
      document.querySelectorAll('[ng-switch-when], [data-ng-switch-when], [ng-bind-template]').forEach((el) => {{
        const lbl = el.getAttribute('ng-switch-when') || el.getAttribute('data-ng-switch-when') || '';
        const raw = el.getAttribute('ng-bind-template') || el.textContent || '';
        pushHint(lbl, raw);
      }});
    }} catch (_) {{}}
  }}

  function pushApiEvent(ev) {{
    try {{
      window.__asumiPendingApis.push(ev);
      if (window.__asumiPendingApis.length > 60) {{
        window.__asumiPendingApis.splice(0, window.__asumiPendingApis.length - 60);
      }}
    }} catch (_) {{}}
  }}

  window.__asumiDrainApis = () => {{
    try {{
      const batch = window.__asumiPendingApis.splice(0, 60);
      return JSON.stringify(batch);
    }} catch (_) {{
      return '[]';
    }}
  }};

  function isSensitiveAuthHeader(kl) {{
    return kl === 'authorization' || kl === 'x-auth-token' || kl === 'x-access-token' || kl === 'token' || kl === 'satoken' || kl === 'authentication';
  }}

  function splitHeaders(hdrs) {{
    const safe = {{}};
    const auth = {{}};
    if (!hdrs) return {{ safe, auth }};
    const entries = hdrs instanceof Headers ? Array.from(hdrs.entries())
      : Array.isArray(hdrs) ? hdrs : Object.entries(hdrs);
    for (const [k, v] of entries) {{
      const kl = String(k || '').toLowerCase();
      if (!kl || kl === 'cookie' || kl === 'x-asumi-token') continue;
      if (isSensitiveAuthHeader(kl)) {{
        const val = String(v || '').slice(0, 4096);
        if (val) auth[k] = val;
      }} else {{
        safe[k] = String(v || '').slice(0, 200);
      }}
    }}
    return {{ safe, auth }};
  }}

  function shouldRecordUrl(u) {{
    if (!u || typeof u !== 'string') return false;
    if (u.startsWith('asumirec:') || u.startsWith('asumicmd:') || u.includes('asumirec.localhost') || u.startsWith('data:') || u.startsWith('blob:')) return false;
    if (STATIC_RE.test(u)) return false;
    return true;
  }}

  function updateHudCount() {{
    const el = window.__asumiHudCountEl;
    if (el) el.textContent = '已捕获 ' + apiCapturedCount + ' 个接口';
  }}

  // Hook window.fetch
  const origFetch = window.fetch;
  if (typeof origFetch === 'function') {{
    window.fetch = function(input, init) {{
      const reqUrl = typeof input === 'string' ? input : (input && input.url) || '';
      const method = ((init && init.method) || (input && input.method) || 'GET').toUpperCase();
      const hdrSplit = splitHeaders((init && init.headers) || (input && input.headers));
      const reqHeaders = hdrSplit.safe;
      const rawAuthHeaders = hdrSplit.auth;
      const hasAuthHeader = Object.keys(rawAuthHeaders).length > 0;
      let reqBody = '';
      if (init && typeof init.body === 'string') reqBody = init.body.slice(0, 4000);
      const absUrl = (() => {{ try {{ return new URL(reqUrl, location.href).href; }} catch (_) {{ return reqUrl; }} }})();
      const p = origFetch.apply(this, arguments);
      if (shouldRecordUrl(absUrl)) {{
        p.then((resp) => {{
          try {{
            const ct = (resp.headers && resp.headers.get('content-type')) || '';
            if (!/(json|xml|rss|atom|html|text)/i.test(ct) && ct !== '') return;
            resp.clone().text().then((txt) => {{
              if (!txt || txt.length > 262144) return;
              apiCapturedCount += 1;
              updateHudCount();
              pushApiEvent({{
                url: absUrl,
                method,
                pageUrl: location.href,
                requestHeaders: reqHeaders,
                hasAuthHeader,
                rawAuthHeaders,
                requestBody: reqBody,
                status: resp.status || 200,
                contentType: ct,
                responsePreview: txt.slice(0, 16000)
              }});
            }}).catch(() => {{}});
          }} catch (_) {{}}
        }}).catch(() => {{}});
      }}
      return p;
    }};
  }}

  // Hook XMLHttpRequest
  const origOpen = XMLHttpRequest.prototype.open;
  const origSetHeader = XMLHttpRequest.prototype.setRequestHeader;
  const origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function(method, url) {{
    this.__asumiMeta = {{
      method: String(method || 'GET').toUpperCase(),
      url: (() => {{ try {{ return new URL(String(url || ''), location.href).href; }} catch (_) {{ return String(url || ''); }} }})(),
      headers: {{}},
      authHeaders: {{}}
    }};
    return origOpen.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{
    if (this.__asumiMeta) {{
      const kl = String(k || '').toLowerCase();
      if (kl === 'cookie' || kl === 'x-asumi-token') {{
        // ignore
      }} else if (isSensitiveAuthHeader(kl)) {{
        const val = String(v || '').slice(0, 4096);
        if (val) this.__asumiMeta.authHeaders[k] = val;
      }} else {{
        this.__asumiMeta.headers[k] = String(v || '').slice(0, 200);
      }}
    }}
    return origSetHeader.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.send = function(body) {{
    const meta = this.__asumiMeta;
    if (meta && shouldRecordUrl(meta.url)) {{
      const reqBody = typeof body === 'string' ? body.slice(0, 4000) : '';
      this.addEventListener('load', () => {{
        try {{
          const ct = this.getResponseHeader('content-type') || '';
          if (!/(json|xml|rss|atom|html|text)/i.test(ct) && ct !== '') return;
          const txt = typeof this.responseText === 'string' ? this.responseText : '';
          if (!txt || txt.length > 262144) return;
          apiCapturedCount += 1;
          updateHudCount();
          const hasAuthHeader = Object.keys(meta.authHeaders || {{}}).length > 0;
          pushApiEvent({{
            url: meta.url,
            method: meta.method,
            pageUrl: location.href,
            requestHeaders: meta.headers,
            hasAuthHeader,
            rawAuthHeaders: meta.authHeaders || {{}},
            requestBody: reqBody,
            status: this.status || 200,
            contentType: ct,
            responsePreview: txt.slice(0, 16000)
          }});
        }} catch (_) {{}}
      }});
    }}
    return origSend.apply(this, arguments);
  }};

  if (!IS_TOP) return;

  // Keep target="_blank" and window.open inside the proxy browser so portal links work naturally
  const origWinOpen = window.open;
  window.open = function(url) {{
    if (typeof url === 'string' && /^https?:\/\//i.test(url)) {{
      location.assign(url);
      return window;
    }}
    if (typeof url === 'string' && url.trim() && !url.startsWith('javascript:')) {{
      try {{
        location.assign(new URL(url, location.href).href);
        return window;
      }} catch (_) {{}}
    }}
    return origWinOpen ? origWinOpen.apply(this, arguments) : null;
  }};

  document.addEventListener('click', (e) => {{
    if (pickingMode) return;
    const a = e.target && e.target.closest ? e.target.closest('a[href]') : null;
    if (!a) return;
    const tgt = (a.getAttribute('target') || '').toLowerCase();
    const href = a.getAttribute('href') || '';
    if (tgt === '_blank' && href && !href.startsWith('javascript:') && !href.startsWith('#')) {{
      e.preventDefault();
      try {{ location.assign(new URL(href, location.href).href); }} catch (_) {{}}
    }}
  }}, true);

  function buildShortSelector(el) {{
    if (!el || !el.tagName) return '';
    const tag = el.tagName.toLowerCase();
    if (el.id && /^[a-zA-Z][\w-]*$/.test(el.id)) return tag + '#' + el.id;
    const cls = Array.from(el.classList || [])
      .filter((c) => c && /^[a-zA-Z][\w-]*$/.test(c) && !c.startsWith('active') && !c.startsWith('hover'))
      .slice(0, 2);
    return cls.length ? tag + '.' + cls.join('.') : tag;
  }}

  function buildPathSelector(el) {{
    const parts = [];
    let cur = el;
    let depth = 0;
    while (cur && cur.nodeType === 1 && depth < 4) {{
      const s = buildShortSelector(cur);
      parts.unshift(s);
      if (s.includes('#')) break;
      cur = cur.parentElement;
      depth += 1;
    }}
    return parts.join(' > ');
  }}

  function isVisible(el) {{
    if (!el || el.nodeType !== 1) return false;
    try {{
      if (el.hasAttribute('hidden') || el.hasAttribute('ng-cloak') || el.classList.contains('ng-hide')) return false;
      const st = window.getComputedStyle(el);
      if (!st || st.display === 'none' || st.visibility === 'hidden') return false;
      return true;
    }} catch (_) {{
      return true;
    }}
  }}

  function scanCandidateLists() {{
    const candidates = [];
    const containers = document.querySelectorAll('ul, ol, tbody, div, section');
    for (const box of containers) {{
      if (box.id === '__asumi_recorder_host' || !isVisible(box)) continue;
      const children = Array.from(box.children).filter((c) => c.tagName && !/^(SCRIPT|STYLE|TEMPLATE)$/i.test(c.tagName) && isVisible(c));
      if (children.length < 2 || children.length > 200) continue;
      const renderedChildren = children.filter((c) => {{
        const marker = ((c.className && typeof c.className === 'string' ? c.className : '') + ' ' + (c.id || '')).trim();
        if (/\b(pagination|paginator|pager|laypage)\b/i.test(marker)) return false;
        const txt = (c.innerText || '').replace(/\s+/g, ' ').trim();
        return txt.length > 4 && !TPL_RE.test(txt);
      }});
      if (renderedChildren.length < 2) continue;
      const itemTag = renderedChildren[0].tagName.toLowerCase();
      const selector = buildPathSelector(box) + ' > ' + itemTag;
      const sampleLimit = candidates.length === 0 ? 12 : 4;
      const samples = renderedChildren.slice(0, sampleLimit).map((c) => {{
        const a = c.querySelector('a[href]');
        return {{
          text: (c.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 240),
          linkText: a ? (a.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 120) : '',
          href: a ? a.getAttribute('href') : ''
        }};
      }});
      candidates.push({{
        selector,
        count: renderedChildren.length,
        samples
      }});
      if (candidates.length >= 8) break;
    }}
    return candidates;
  }}

  function cloneVisibleHtml(root) {{
    if (!root) return '';
    const hiddenMarked = [];
    try {{
      root.querySelectorAll('*').forEach((el) => {{
        if (!isVisible(el)) {{
          el.setAttribute('data-asumi-skip', '1');
          hiddenMarked.push(el);
        }}
      }});
      const clone = root.cloneNode(true);
      clone.querySelectorAll('script, style, svg, template, noscript, iframe, [data-asumi-skip], #__asumi_recorder_host').forEach((n) => n.remove());
      return (clone.innerHTML || '').replace(/\s+/g, ' ').slice(0, 20000);
    }} finally {{
      for (const el of hiddenMarked) el.removeAttribute('data-asumi-skip');
    }}
  }}

  function collectDomSnapshot() {{
    recordTemplateHintsFromDom();
    const rssLinks = Array.from(document.querySelectorAll('link[rel~="alternate"]'))
      .filter((l) => /rss|atom|xml/i.test(l.getAttribute('type') || ''))
      .map((l) => ({{
        title: l.getAttribute('title') || '',
        type: l.getAttribute('type') || '',
        href: (() => {{ try {{ return new URL(l.getAttribute('href') || '', location.href).href; }} catch (_) {{ return l.getAttribute('href') || ''; }} }})()
      }}));

    const root = document.querySelector('main, #main, .main, article') || document.body;
    const cleanedHtml = cloneVisibleHtml(root);
    const frontendTemplateHints = Array.from(templateHintsSet).slice(0, 45);

    return {{
      pageUrl: location.href,
      pageTitle: document.title || '',
      rssLinks,
      pickedElement,
      candidateLists: scanCandidateLists(),
      frontendTemplateHints,
      cleanedHtmlSnippet: cleanedHtml
    }};
  }}

  window.__asumiCollectSnapshot = () => JSON.stringify(collectDomSnapshot());

  // Mount closed Shadow-DOM HUD capsule
  function mountHud() {{
    if (document.getElementById('__asumi_recorder_host') || !document.body) return;
    const host = document.createElement('div');
    host.id = '__asumi_recorder_host';
    host.style.cssText = 'position:fixed;right:16px;bottom:16px;z-index:2147483647;font-family:-apple-system,BlinkMacSystemFont,PingFang SC,sans-serif;';
    const shadow = host.attachShadow({{ mode: 'closed' }});
    const style = document.createElement('style');
    style.textContent = `
      .bar {{
        display:flex;align-items:center;gap:8px;padding:8px 12px;border-radius:999px;
        background:rgba(20,25,38,0.94);color:#e6ebf5;border:1px solid rgba(148,163,184,0.32);
        box-shadow:0 8px 24px rgba(0,0,0,0.35);font-size:12px;backdrop-filter:blur(10px);
        user-select:none;
      }}
      .dot {{ width:8px;height:8px;border-radius:50%;background:#f87171;display:inline-block; }}
      .count {{ color:#94a3b8;font-size:11.5px; }}
      button {{
        border:1px solid rgba(148,163,184,0.28);background:#1f2940;color:#e6ebf5;
        border-radius:999px;padding:4px 10px;font-size:12px;cursor:pointer;font-family:inherit;
      }}
      button:hover {{ background:#2b3856; }}
      button.active {{ background:#d97706;border-color:transparent;color:#fff; }}
      button.primary {{ background:#4c8bf5;border-color:transparent;color:#fff;font-weight:600; }}
      button.primary:hover {{ filter:brightness(1.08); }}
    `;
    const bar = document.createElement('div');
    bar.className = 'bar';
    const dot = document.createElement('span');
    dot.className = 'dot';
    const label = document.createElement('span');
    label.textContent = REAUTH_MODE ? 'Asumi 登录续期' : 'Asumi 录制中';
    const countEl = document.createElement('span');
    countEl.className = 'count';
    countEl.textContent = REAUTH_MODE ? '请完成登录后点击右侧保存' : ('已捕获 ' + apiCapturedCount + ' 个接口');
    if (!REAUTH_MODE) window.__asumiHudCountEl = countEl;

    const backBtn = document.createElement('button');
    backBtn.textContent = '←';
    backBtn.title = '后退';
    backBtn.onclick = () => history.back();

    const reloadBtn = document.createElement('button');
    reloadBtn.textContent = '↻';
    reloadBtn.title = '刷新';
    reloadBtn.onclick = () => location.reload();

    const pickBtn = document.createElement('button');
    pickBtn.textContent = '点选通知区域';

    const doneBtn = document.createElement('button');
    doneBtn.className = 'primary';
    doneBtn.textContent = REAUTH_MODE ? '已完成登录，更新会话并关闭' : '就抓这页，生成爬取对象';

    // Element picker hover highlight
    let lastHover = null;
    let lastOutline = '';
    const onMove = (e) => {{
      if (!pickingMode) return;
      const el = e.target;
      if (!el || el === host || host.contains(el)) return;
      if (lastHover && lastHover !== el) lastHover.style.outline = lastOutline;
      lastHover = el;
      lastOutline = el.style.outline || '';
      el.style.outline = '2px solid #4c8bf5';
    }};
    const onPickClick = (e) => {{
      if (!pickingMode) return;
      const el = e.target;
      if (!el || el === host || host.contains(el)) return;
      e.preventDefault();
      e.stopPropagation();
      if (lastHover) lastHover.style.outline = lastOutline;
      pickingMode = false;
      pickBtn.classList.remove('active');
      const listItem = el.closest('li, tr, article, .item, .notice-item, .news-item') || el;
      const listContainer = listItem.parentElement;
      const itemSelector = listContainer
        ? buildPathSelector(listContainer) + ' > ' + listItem.tagName.toLowerCase()
        : buildPathSelector(listItem);
      pickedElement = {{
        clickedSelector: buildPathSelector(el),
        listItemSelector: itemSelector,
        sampleText: (listItem.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 240),
        outerHtmlSnippet: (listItem.outerHTML || '').replace(/\s+/g, ' ').slice(0, 1500)
      }};
      pickBtn.textContent = '已标记目标区域';
    }};
    document.addEventListener('mouseover', onMove, true);
    document.addEventListener('click', onPickClick, true);

    pickBtn.onclick = () => {{
      pickingMode = !pickingMode;
      pickBtn.classList.toggle('active', pickingMode);
      pickBtn.textContent = pickingMode ? '请点击一条通知…' : (pickedElement ? '已标记目标区域' : '点选通知区域');
      if (!pickingMode && lastHover) lastHover.style.outline = lastOutline;
    }};

    doneBtn.onclick = () => {{
      doneBtn.disabled = true;
      doneBtn.textContent = REAUTH_MODE ? '正在保存最新会话…' : '正在采集流量与页面…';
      try {{
        location.href = (REAUTH_MODE ? 'asumicmd://finish-reauth?token=' : 'asumicmd://finish?token=') + encodeURIComponent(TOKEN);
      }} catch (_) {{}}
      setTimeout(() => {{
        doneBtn.disabled = false;
        doneBtn.textContent = REAUTH_MODE ? '已完成登录，更新会话并关闭' : '就抓这页，生成爬取对象';
      }}, 2500);
    }};

    if (REAUTH_MODE) {{
      bar.append(dot, label, countEl, backBtn, reloadBtn, doneBtn);
    }} else {{
      bar.append(dot, label, countEl, backBtn, reloadBtn, pickBtn, doneBtn);
    }}
    shadow.append(style, bar);
    document.body.append(host);
  }}

  if (document.readyState === 'loading') {{
    document.addEventListener('DOMContentLoaded', () => {{
      recordTemplateHintsFromDom();
      mountHud();
    }});
  }} else {{
    recordTemplateHintsFromDom();
    mountHud();
  }}
}})();
"#
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Cookie Export Helpers (`WKHTTPCookieStore` -> Netscape Cookie Jar + Header)
// ─────────────────────────────────────────────────────────────────────────────

fn is_ip_or_single_label_host(host: &str) -> bool {
    let clean = host.trim().trim_start_matches('.');
    if clean.is_empty() || !clean.contains('.') {
        return true;
    }
    clean.parse::<std::net::IpAddr>().is_ok()
}

fn format_netscape_cookie_jar(cookies: &[(String, String, String, String, i64, bool, bool)]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n# Exported by Asumi Proxy Browser\n\n");
    let now_ts = now_unix() as i64;
    for (name, value, domain, path, expires_ts, http_only, secure) in cookies {
        let clean_dom = domain.trim().trim_start_matches('.');
        if name.trim().is_empty() || clean_dom.is_empty() {
            continue;
        }
        // Skip already-expired persistent cookies
        if *expires_ts > 0 && *expires_ts < now_ts {
            continue;
        }
        // In Rust's `cookie` crate (used by Tauri/wry), `Cookie::domain()` strips any leading `.`.
        // For multi-label DNS domains (e.g. `zju.edu.cn`, `zdbk.zju.edu.cn`), emitting `.domain` + `TRUE`
        // ensures `curl` sends parent-domain SSO cookies (e.g. `iPlanetDirectoryPro`, `CASTGC`)
        // to subdomains, while IP literals and `localhost` stay host-only (`FALSE`).
        let (norm_dom, include_subdomains) = if is_ip_or_single_label_host(clean_dom) {
            (clean_dom.to_string(), "FALSE")
        } else {
            (format!(".{clean_dom}"), "TRUE")
        };
        let dom_field = if *http_only {
            format!("#HttpOnly_{norm_dom}")
        } else {
            norm_dom
        };
        let secure_flag = if *secure { "TRUE" } else { "FALSE" };
        let path_val = if path.trim().is_empty() { "/" } else { path.as_str() };
        let exp = (*expires_ts).max(0);
        out.push_str(&format!(
            "{dom_field}\t{include_subdomains}\t{path_val}\t{secure_flag}\t{exp}\t{name}\t{value}\n"
        ));
    }
    out
}

fn format_auth_headers_text(auth_headers: &BTreeMap<String, String>) -> String {
    auth_headers
        .iter()
        .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
        .map(|(k, v)| format!("{}: {}", k.trim(), v.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Export all cookies (with Netscape subdomain normalization) and optional auth headers
/// from any Tauri WebviewWindow (`crawler-browser` or hidden renewal WebView).
pub(crate) fn export_window_session(
    win: &tauri::WebviewWindow,
    target_url: &str,
    auth_headers: &BTreeMap<String, String>,
) -> StagedBrowserSession {
    let all_cookies = win.cookies().unwrap_or_default();
    let mut jar_rows = Vec::new();
    let mut names = Vec::new();
    let mut domains = Vec::new();
    for c in &all_cookies {
        let name = c.name().to_string();
        let value = c.value().to_string();
        let domain = c.domain().unwrap_or("").to_string();
        let path = c.path().unwrap_or("/").to_string();
        let expires_ts = c
            .expires_datetime()
            .map(|dt| dt.unix_timestamp())
            .unwrap_or(0);
        let http_only = c.http_only().unwrap_or(false);
        let secure = c.secure().unwrap_or(false);
        if !names.contains(&name) {
            names.push(name.clone());
        }
        let clean_dom = domain.trim().trim_start_matches('.').to_ascii_lowercase();
        if !clean_dom.is_empty() && !domains.contains(&clean_dom) {
            domains.push(clean_dom);
        }
        jar_rows.push((name, value, domain, path, expires_ts, http_only, secure));
    }

    let cookie_header = if let Ok(parsed_url) = Url::parse(target_url) {
        win.cookies_for_url(parsed_url)
            .unwrap_or_default()
            .into_iter()
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect::<Vec<_>>()
            .join("; ")
    } else {
        String::new()
    };

    let detected_cas_url = RECORDER_STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.detected_cas_url.clone()))
        .unwrap_or_default();

    StagedBrowserSession {
        cookie_jar_netscape: format_netscape_cookie_jar(&jar_rows),
        cookie_header,
        auth_header: format_auth_headers_text(auth_headers),
        cookie_names: names,
        cookie_domains: domains,
        detected_cas_url,
    }
}

fn collect_browser_cookies(
    app: &AppHandle,
    target_url: &str,
    auth_headers: &BTreeMap<String, String>,
) -> StagedBrowserSession {
    let Some(win) = app.get_webview_window(LABEL) else {
        return StagedBrowserSession::default();
    };
    export_window_session(&win, target_url, auth_headers)
}

fn infer_cas_url_from_cookie_domains(domains: &[String], target_url: &str) -> String {
    let target_host = Url::parse(target_url)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default();
    for dom in domains {
        if dom.starts_with("zjuam.") {
            return format!("https://{dom}/cas/login");
        }
    }
    for dom in domains {
        if dom.starts_with("authserver.") || dom.starts_with("cas.") || dom.starts_with("ids.") {
            // Only infer if same organizational suffix or target is a campus IP
            let is_ip = target_host.parse::<std::net::IpAddr>().is_ok();
            let same_org = dom
                .split_once('.')
                .map(|(_, suf)| target_host.ends_with(suf))
                .unwrap_or(false);
            if is_ip || same_org {
                let path = if dom.starts_with("authserver.") {
                    "/authserver/login"
                } else {
                    "/cas/login"
                };
                return format!("https://{dom}{path}");
            }
        }
    }
    String::new()
}

// ─────────────────────────────────────────────────────────────────────────────
// AI Synthesizer + Deterministic Heuristic Fallback + Self-Repair Loop
// ─────────────────────────────────────────────────────────────────────────────

fn extract_json_block(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    // Strip ```json ... ``` fences
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body = after
            .strip_prefix("json")
            .or_else(|| after.strip_prefix("JSON"))
            .unwrap_or(after);
        if let Some(end) = body.find("```") {
            if let Ok(v) = serde_json::from_str::<Value>(body[..end].trim()) {
                return Some(v);
            }
        }
    }
    // Fallback: slice from first '{' to last '}'
    let first = trimmed.find('{')?;
    let last = trimmed.rfind('}')?;
    if last > first {
        serde_json::from_str::<Value>(&trimmed[first..=last]).ok()
    } else {
        None
    }
}

fn heuristic_synthesize(
    goal: &str,
    current_url: &str,
    page_title: &str,
    detected_cas_url: &str,
    has_cookies: bool,
    api_calls: &[CapturedApiCall],
    dom: Option<&Value>,
) -> Value {
    let name = if !page_title.trim().is_empty() {
        truncate_str(page_title.trim(), 32)
    } else {
        "浏览器录制通知源".to_string()
    };

    // 1. Prefer discovered RSS/Atom link
    if let Some(rss_href) = dom
        .and_then(|d| d.get("rssLinks"))
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|r| r.get("href"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return json!({
            "explanation": format!("检测到页面内置了标准 RSS/Atom 订阅地址（{rss_href}），已自动组装为免认证订阅爬取对象。"),
            "target": {
                "name": name,
                "url": rss_href,
                "note": goal,
                "enabled": true,
                "fetcher": { "componentId": "builtin:http_public", "params": { "useCookieJar": has_cookies } },
                "processors": [{ "componentId": "builtin:rss_atom", "params": { "maxItems": 30 } }],
                "schedule": { "mode": "interval", "intervalMins": 30, "dailyTimes": ["09:00", "18:00"] },
                "notifySystem": true,
                "notifyPet": true,
                "maxKeepItems": 100
            }
        });
    }

    // 2. Prefer high-scoring JSON XHR API call
    if let Some(best_api) = api_calls.iter().max_by_key(|c| c.score).filter(|c| c.score >= 45) {
        let headers_str = best_api
            .request_headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let service_url = if !best_api.page_url.trim().is_empty() {
            best_api.page_url.as_str()
        } else {
            current_url
        };
        let needs_cas = !detected_cas_url.is_empty() || best_api.has_auth_header;
        let fetcher = if needs_cas {
            json!({
                "componentId": "builtin:cas_sso",
                "params": {
                    "casLoginUrl": detected_cas_url,
                    "serviceUrl": service_url,
                    "method": best_api.method,
                    "headers": headers_str,
                    "body": best_api.request_body,
                    "autoWebviewRenew": true,
                    "timeoutSecs": 30
                }
            })
        } else {
            json!({
                "componentId": "builtin:http_public",
                "params": {
                    "method": best_api.method,
                    "headers": headers_str,
                    "body": best_api.request_body,
                    "useCookieJar": has_cookies
                }
            })
        };
        return json!({
            "explanation": format!(
                "在浏览器流量中捕获到高置信度异步数据接口（{} {}），已自动配置 JSON 解析{}。",
                best_api.method,
                best_api.url,
                if needs_cas {
                    "与「CAS / 统一身份认证抓取」（凭证失效时将自动续期会话）"
                } else {
                    "并继承浏览器会话"
                }
            ),
            "target": {
                "name": name,
                "url": best_api.url,
                "note": goal,
                "enabled": true,
                "fetcher": fetcher,
                "processors": [{ "componentId": "builtin:json_extract", "params": { "maxItems": 30 } }],
                "schedule": { "mode": "interval", "intervalMins": 30, "dailyTimes": ["09:00", "18:00"] },
                "notifySystem": true,
                "notifyPet": true,
                "maxKeepItems": 100
            }
        });
    }

    // 3. Fall back to picked DOM selector or top repeating link list
    let item_selector = dom
        .and_then(|d| d.get("pickedElement"))
        .and_then(|p| p.get("listItemSelector"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            dom.and_then(|d| d.get("candidateLists"))
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("selector"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("article, .news-list li, .notice-list li, ul li");

    let fetcher = if !detected_cas_url.is_empty() {
        json!({
            "componentId": "builtin:cas_sso",
            "params": { "casLoginUrl": detected_cas_url, "timeoutSecs": 30 }
        })
    } else {
        json!({
            "componentId": "builtin:http_public",
            "params": { "useCookieJar": has_cookies }
        })
    };

    json!({
        "explanation": format!(
            "已根据当前页面 DOM 结构（选择器 `{item_selector}`）{}自动生成爬取对象。",
            if !detected_cas_url.is_empty() {
                "与检测到的 CAS 统一认证跳转记录"
            } else if has_cookies {
                "并继承浏览器登录会话 Cookie "
            } else {
                ""
            }
        ),
        "target": {
            "name": name,
            "url": current_url,
            "note": goal,
            "enabled": true,
            "fetcher": fetcher,
            "processors": [{
                "componentId": "builtin:html_selector",
                "params": {
                    "itemSelector": item_selector,
                    "titleSelector": "a",
                    "urlSelector": "a",
                    "urlAttr": "href",
                    "maxItems": 30
                }
            }],
            "schedule": { "mode": "interval", "intervalMins": 30, "dailyTimes": ["09:00", "18:00"] },
            "notifySystem": true,
            "notifyPet": true,
            "maxKeepItems": 100
        }
    })
}

fn build_synthesizer_system_prompt() -> &'static str {
    r##"你是 Asumi Desktop 的「流量分析与爬取组件自主编写专家」。
用户在内嵌浏览器中自然点击并到达了目标通知页面，你需要结合捕获的 XHR/Fetch 流量、导航跳转（是否经过 CAS 认证）、Cookie 会话存在性、页面真实渲染内容（`domSnapshot.candidateLists`）以及前端模板/国际化字典（`domSnapshot.frontendTemplateHints` / `i18nHints`），自主组装出最准确、最稳定且**对人类自然可读**的「爬取对象（CrawlerTarget）」配置。

【核心原则：数据层 + 表现层双上下文对齐（适用于所有现代 SPA）】
许多现代网站（项目平台、OA、GitLab、Discourse、监控系统等）的 XHR JSON 接口只返回结构化字段与机器枚举（例如 `type: "task_due_soon"` / `"status_updated"` 与多态 `payload`），而把「转译为自然语言句子」的逻辑放在前端模板或渲染 DOM 中。
当你选用 JSON 接口作为数据源时，**必须同时参考 `topCapturedApiCalls` 与 `domSnapshot.frontendTemplateHints` / `domSnapshot.candidateLists` / `i18nHints`**：
- 严禁把原始 snake_case 枚举（如 `task_due_soon`、`status_updated`）直接作为给用户看的标题或摘要！
- 严禁把 JSON 内部路径（如 `{{payload.project}}`）放进 `builtin:template_formatter` 而不在 `builtin:json_extract` 中处理！
- 优先在 `builtin:json_extract` 中使用 `typeField` + `typeTemplates` + `enumMap` + `|` 多字段回退 + `| datetime` 时间本地化，把每一种通知 `type` 和多态 `payload` 直接渲染成流畅的自然语言中文句子！

【可用内置抓取组件（Fetcher）】
1. `builtin:cas_sso`（**统一身份认证 / 登录态保护网站首选**）：
   params = { casLoginUrl: "...", serviceUrl: "前端页面或入口地址", method: "GET"|"POST", headers: "Key: Value\n...", body: "...", autoWebviewRenew: true, usernameField: "username", passwordField: "password", timeoutSecs: 30 }
   - **只要导航链经过 CAS / OIDC / Keycloak 统一身份认证（`detectedCasLoginUrl` 非空），或目标接口需要登录态 / `hasAuthHeader: true`**：无论是 HTML 页面还是异步 JSON/XHR 接口，**必须选用 `builtin:cas_sso`（切勿误选 `builtin:http_public`）**！
   - 当数据源是异步 XHR/Fetch 接口时，将 `target.url` 设为接口 URL，`params.serviceUrl` 设为当前前端页面 `currentUrl`（用于凭证过期时自动续期会话），保留 `method`/`headers`/`body`，设置 `autoWebviewRenew: true`，并搭配 `builtin:json_extract`！
2. `builtin:http_public`: params = { method: "GET"|"POST", headers: "Key: Value\n...", body: "...", useCookieJar: true|false, timeoutSecs: 25 }
   - **仅用于无需统一身份认证的公开网页、公开 RSS/Atom 或免登录 JSON 接口**。
3. `builtin:webview_dom`: params = { waitForSelector: ".notification-item", waitMs: 4000 }
   - 当无法直接找到稳定 JSON 接口、或页面高度依赖复杂前端计算时使用：在隐藏 WebKit 中执行页面 JS 并输出真实渲染后的 DOM HTML，必须搭配 `builtin:html_selector` 使用（切勿搭配 `builtin:json_extract`）。

【可用内置处理组件（Processor，可多步串联）】
1. `builtin:rss_atom`: params = { maxItems: 30 }
2. `builtin:json_extract`（支持多态模板与枚举转译）:
   params = {
     itemsPath: "notifications",
     typeField: "type",
     typeTemplates: {
       "task_due_soon": "【{{payload.project}}】「{{payload.title}}」将于 {{payload.due_at | datetime}} 截止",
       "status_updated": "【{{payload.project}}】「{{payload.title}}」状态已更新",
       "*": "【{{payload.project | category}}】{{payload.title | payload.subject | payload.name | type | map}}"
     },
     titleTemplate: "",
     titleField: "payload.title | payload.subject | title",
     summaryTemplate: "{{type | map}} · {{payload.project}} · {{payload.due_at | timestamp | datetime}}",
     summaryField: "",
     enumMap: {
       "task_due_soon": "即将截止",
       "status_updated": "状态已更新"
     },
     urlTemplate: "https://example.com/projects/{{payload.project_id}}/items",
     urlField: "url",
     idField: "id",
     dateField: "timestamp | created_at",
     maxItems: 30
   }
   - 模板语法：`{{ a | b | c }}` 按顺序取第一个非空字段；`| datetime` 把 UTC ISO-8601 或时间戳转为本地 `YYYY-MM-DD HH:MM`；`| map` 通过 `enumMap` 转译枚举；支持 `.length`（如 `payload.uploads.length`）。
   - 若 JSON 接口只有 id 而无完整链接，务必利用 `urlTemplate` 拼接可访问的原文链接！
3. `builtin:html_selector`: params = { itemSelector: "...", titleSelector: "", urlSelector: "a", urlAttr: "href", summarySelector: "", dateSelector: "", maxItems: 30 }
4. `builtin:regex_extract`: params = { pattern: "(?P<title>...)...", maxItems: 30 }
5. `builtin:page_diff`: params = { focusSelector: "...", ignoreRegex: "" }（适用于公告正文变更监控）
6. `builtin:keyword_filter`: params = { includeKeywords: "选课, 奖学金", excludeKeywords: "", caseSensitive: false }
7. `builtin:template_formatter`: params = { titleTemplate: "", summaryTemplate: "", summaryMaxChars: 180, stripHtml: true }（仅做二次修饰，变量为 `{{title}}`/`{{summary}}`/`{{target}}`/`{{author}}`/`{{category}}`/`{{url}}`）

【可选：自主编写纯标准库 Python 处理组件（仅当内置 `typeTemplates` 无法表达复杂逻辑时使用）】
若数据结构需要复杂条件分支或数组聚合，可在输出 JSON 中给出 `customComponent`（仅允许纯数据处理标准库 `json`/`sys`/`re`/`datetime`/`html`/`urllib.parse`，禁止 `os`/`subprocess`/`socket`/`open`）：
{
  "slug": "auto-xxx-parser",
  "name": "专属解析器名称",
  "kind": "processor",
  "description": "说明",
  "pythonCode": "#!/usr/bin/env python3\nimport json, sys\n# 读取 stdin JSON {raw, items, target, params}，输出 {\"items\": [{\"id\",\"title\",\"summary\",\"content\",\"url\",\"publishedAt\"}]}\n..."
}
并在 `target.processors` 中引用 `"componentId": "custom:auto-xxx-parser"`。优先用 `builtin:json_extract` 的 `typeTemplates` + `enumMap` 声明式解决！

【严格输出格式】
只输出一个合法 JSON 对象，不要包含额外解释文字：
{
  "explanation": "用简体中文 1-3 句向用户说明你发现了哪个数据源/认证方式以及如何还原自然语言通知的",
  "target": {
    "name": "简短清晰的名称",
    "url": "最终抓取目标 URL（页面 URL 或捕获到的真实 XHR/RSS 接口 URL）",
    "note": "关注重点",
    "enabled": true,
    "fetcher": { "componentId": "...", "params": {} },
    "processors": [{ "componentId": "...", "params": {} }],
    "schedule": { "mode": "interval", "intervalMins": 30, "dailyTimes": ["09:00", "18:00"] },
    "notifySystem": true,
    "notifyPet": true,
    "maxKeepItems": 100
  },
  "customComponent": null
}"##
}

fn extract_i18n_hints(api_calls: &[CapturedApiCall]) -> BTreeMap<String, String> {
    let mut hints = BTreeMap::new();
    for call in api_calls {
        let lower_url = call.url.to_ascii_lowercase();
        let is_locale_url = lower_url.contains("i18n")
            || lower_url.contains("locale")
            || lower_url.contains("lang")
            || lower_url.contains("zh-cn")
            || lower_url.contains("zh_cn")
            || lower_url.contains("messages");
        if !is_locale_url {
            continue;
        }
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&call.response_preview) else {
            continue;
        };
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                let st = s.trim();
                if !st.is_empty() && st.len() <= 160 && hints.len() < 40 {
                    hints.insert(k, st.to_string());
                }
            } else if let Some(inner) = v.as_object() {
                for (ik, iv) in inner {
                    if let Some(s) = iv.as_str() {
                        let st = s.trim();
                        if !st.is_empty() && st.len() <= 160 && hints.len() < 40 {
                            hints.insert(format!("{k}.{ik}"), st.to_string());
                        }
                    }
                }
            }
        }
    }
    hints
}

/// Static allowlist check for AI-generated pure-stdlib Python data formatters
/// so they can be safely executed during closed-loop preview testing.
pub(crate) fn validate_safe_python_processor(code: &str) -> Result<(), String> {
    const ALLOWED_IMPORTS: &[&str] = &[
        "json",
        "sys",
        "re",
        "datetime",
        "time",
        "html",
        "urllib",
        "urllib.parse",
        "collections",
        "math",
        "typing",
        "itertools",
        "functools",
        "unicodedata",
        "hashlib",
        "base64",
    ];
    const FORBIDDEN_TOKENS: &[&str] = &[
        "subprocess",
        "socket",
        "shutil",
        "ctypes",
        "pathlib",
        "urllib.request",
        "http.client",
        "__import__",
        "eval(",
        "exec(",
        "compile(",
        "open(",
        "os.",
        "import os",
        "from os",
    ];
    for tok in FORBIDDEN_TOKENS {
        if code.contains(tok) {
            return Err(format!("自定义脚本包含受限调用 `{tok}`，已跳过自动试跑"));
        }
    }
    for line in code.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("import ") {
            for part in rest.split(',') {
                let module = part
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim();
                if !module.is_empty() && !ALLOWED_IMPORTS.contains(&module) {
                    return Err(format!("自定义脚本导入了非白名单模块 `{module}`"));
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("from ") {
            let module = rest.split_whitespace().next().unwrap_or("").trim();
            if !module.is_empty() && !ALLOWED_IMPORTS.contains(&module) {
                return Err(format!("自定义脚本从非白名单模块 `{module}` 导入"));
            }
        }
    }
    Ok(())
}

fn eval_candidate_pipeline(
    app: &AppHandle,
    target: &CrawlerTarget,
    custom_comp: Option<&ProposedCustomComponent>,
    secrets: &SecretOverride,
    temp_jar: Option<&std::path::Path>,
) -> Value {
    if let Some(comp) = custom_comp {
        if let Err(reason) = validate_safe_python_processor(&comp.python_code) {
            return json!({
                "ok": false,
                "error": reason,
                "items": []
            });
        }
        let slug: String = comp
            .slug
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        if slug.is_empty() {
            return json!({ "ok": false, "error": "自定义组件标识为空", "items": [] });
        }
        let comp_id = format!("custom:{slug}");
        let temp_dir = std::env::temp_dir().join(format!(
            "asumi-synth-comp-{}-{}",
            std::process::id(),
            RECORDER_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::create_dir_all(&temp_dir).is_err() {
            return json!({ "ok": false, "error": "无法创建临时组件测试目录", "items": [] });
        }
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&temp_dir, std::fs::Permissions::from_mode(0o700));
        let script_path = temp_dir.join("run.py");
        let write_ok = std::fs::write(&script_path, &comp.python_code).is_ok();
        #[cfg(unix)]
        if write_ok {
            let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
        }
        let report = if write_ok {
            crawler::run_test_detailed_with_extra(
                app,
                target,
                secrets,
                temp_jar,
                Some((&comp_id, &temp_dir, &script_path)),
            )
        } else {
            json!({ "ok": false, "error": "写入临时测试脚本失败", "items": [] })
        };
        let _ = std::fs::remove_dir_all(&temp_dir);
        return report;
    }

    crawler::run_test_detailed(app, target, secrets, temp_jar)
}

fn parse_target_and_custom(v: &Value) -> Option<(String, CrawlerTarget, Option<ProposedCustomComponent>)> {
    let explanation = v
        .get("explanation")
        .and_then(|s| s.as_str())
        .unwrap_or("已自动分析流量并生成爬取对象配置。")
        .to_string();
    let target_val = v.get("target")?;
    let target: CrawlerTarget = serde_json::from_value(target_val.clone()).ok()?;
    let custom = v
        .get("customComponent")
        .filter(|c| c.is_object())
        .and_then(|c| serde_json::from_value::<ProposedCustomComponent>(c.clone()).ok())
        .filter(|c| !c.slug.trim().is_empty() && !c.python_code.trim().is_empty());
    Some((explanation, target, custom))
}

fn find_matching_api_call<'a>(
    api_calls: &'a [CapturedApiCall],
    target_url: &str,
) -> Option<&'a CapturedApiCall> {
    if target_url.trim().is_empty() {
        return None;
    }
    if let Some(exact) = api_calls.iter().find(|c| c.url == target_url) {
        return Some(exact);
    }
    let parsed_tgt = Url::parse(target_url).ok();
    api_calls.iter().find(|c| {
        if let (Some(ref t), Ok(cu)) = (&parsed_tgt, Url::parse(&c.url)) {
            t.origin() == cu.origin() && t.path() == cu.path()
        } else {
            false
        }
    })
}

fn upgrade_target_to_cas_if_needed(
    target: &mut CrawlerTarget,
    explanation: &mut String,
    requires_auth: bool,
    cas_login_url: &str,
    service_url: &str,
) {
    if !requires_auth {
        return;
    }
    if target.fetcher.component_id == "builtin:http_public" {
        let old = target.fetcher.params.clone();
        let method = old
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .to_string();
        let headers = old
            .get("headers")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let body = old
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        target.fetcher.component_id = "builtin:cas_sso".to_string();
        target.fetcher.params = json!({
            "casLoginUrl": cas_login_url,
            "serviceUrl": service_url,
            "method": method,
            "headers": headers,
            "body": body,
            "autoWebviewRenew": true,
            "timeoutSecs": 30
        });
        if !explanation.contains("统一身份认证") && !explanation.contains("CAS") {
            *explanation = format!(
                "检测到目标受统一身份认证 / 登录态保护，已自动配置为「CAS / 统一身份认证抓取」并绑定入口页自动续期会话。{explanation}"
            );
        }
    } else if target.fetcher.component_id == "builtin:cas_sso" {
        if let Some(obj) = target.fetcher.params.as_object_mut() {
            if !cas_login_url.is_empty()
                && obj
                    .get("casLoginUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                obj.insert(
                    "casLoginUrl".to_string(),
                    Value::String(cas_login_url.to_string()),
                );
            }
            if !service_url.is_empty()
                && obj
                    .get("serviceUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                obj.insert(
                    "serviceUrl".to_string(),
                    Value::String(service_url.to_string()),
                );
            }
            obj.entry("autoWebviewRenew".to_string())
                .or_insert(Value::Bool(true));
        }
    }
}

fn synthesize_internal(app: &AppHandle, goal_override: Option<String>) -> Value {
    // 1. Pull remaining XHR/fetch calls and the live rendered DOM snapshot directly
    //    via native WKWebView evaluateJavaScript (100% immune to CORS/CSP).
    if let Some(win) = app.get_webview_window(LABEL) {
        drain_browser_apis(app, &win);
        pull_browser_dom_snapshot(app, &win);
    }

    // 2. Snapshot recorder state (query WebView URL before locking to avoid
    // holding RECORDER_STATE across a synchronous main-thread dispatch).
    let live_win_url = app
        .get_webview_window(LABEL)
        .and_then(|win| win.url().ok())
        .map(|u| u.to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"));

    let (session_id, goal, current_url, page_title, mut detected_cas_url, navigations, mut api_calls, dom) = {
        let Ok(mut guard) = RECORDER_STATE.lock() else {
            return json!({ "ok": false, "error": "录制状态不可用" });
        };
        let Some(st) = guard.as_mut() else {
            return json!({ "ok": false, "error": "请先启动内嵌浏览器并访问目标网页" });
        };
        if let Some(g) = goal_override.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            st.goal = g.to_string();
        }
        st.synthesizing = true;
        if let Some(s) = live_win_url {
            st.current_url = s;
        }
        (
            st.session_id.clone(),
            st.goal.clone(),
            st.current_url.clone(),
            st.page_title.clone(),
            st.detected_cas_url.clone(),
            st.navigations.clone(),
            st.api_calls.clone(),
            st.dom_snapshot.clone(),
        )
    };
    push_status_event(app);

    if current_url.trim().is_empty() {
        if let Ok(mut guard) = RECORDER_STATE.lock() {
            if let Some(st) = guard.as_mut() {
                st.synthesizing = false;
            }
        }
        push_status_event(app);
        return json!({ "ok": false, "error": "内嵌浏览器尚未加载有效网页" });
    }

    // 3. Export WKHTTPCookieStore / WebView2 cookies (including HttpOnly) into local staging
    let empty_auth = BTreeMap::new();
    let mut staged = collect_browser_cookies(app, &current_url, &empty_auth);
    let has_cookies = !staged.cookie_names.is_empty();
    let cookie_count = staged.cookie_names.len();

    // 3b. Deterministic auth/CAS detection even if user already had a live SSO cookie before recording
    let saw_sso_callback = navigations.iter().any(|n| has_sso_callback_params(&n.url));
    let mut probe_requires_auth = false;
    if detected_cas_url.is_empty() {
        if let Some((req_auth, discovered_cas)) = crawler::probe_url_requires_auth(&current_url) {
            if req_auth {
                probe_requires_auth = true;
                if !discovered_cas.is_empty() {
                    detected_cas_url = discovered_cas;
                }
            }
        }
    }
    if detected_cas_url.is_empty() && (probe_requires_auth || saw_sso_callback) {
        detected_cas_url = infer_cas_url_from_cookie_domains(&staged.cookie_domains, &current_url);
    }
    staged.detected_cas_url = detected_cas_url.clone();
    put_staged_session(&session_id, staged.clone());

    // 4. Rank top API calls & extract any captured i18n/locale hints
    let i18n_hints = extract_i18n_hints(&api_calls);
    api_calls.sort_by(|a, b| b.score.cmp(&a.score));
    let top_apis: Vec<&CapturedApiCall> = api_calls.iter().take(8).collect();

    let context_json = json!({
        "userGoal": goal,
        "currentUrl": current_url,
        "pageTitle": page_title,
        "detectedCasLoginUrl": detected_cas_url,
        "unauthenticatedProbeRequiresAuth": probe_requires_auth,
        "sawSsoCallbackNavigation": saw_sso_callback,
        "hasAuthenticatedBrowserCookies": has_cookies,
        "browserCookieNames": staged.cookie_names.iter().take(25).collect::<Vec<_>>(),
        "recentNavigations": navigations.iter().rev().take(8).rev().collect::<Vec<_>>(),
        "topCapturedApiCalls": top_apis,
        "i18nHints": i18n_hints,
        "domSnapshot": dom,
    });
    let user_prompt = format!(
        "以下是内嵌浏览器录制的流量与页面上下文（敏感 Cookie 值与认证 Token 已脱敏，程序会在运行时自动注入）：\n{}",
        serde_json::to_string_pretty(&context_json).unwrap_or_default()
    );

    // 5. Call LLM synthesizer (with heuristic fallback if LLM is unconfigured)
    let mut provider_label = "本地启发式分析".to_string();
    let mut used_llm = false;
    let synthesized_val = match chat::complete_text_oneshot(
        build_synthesizer_system_prompt(),
        &user_prompt,
        2400,
    ) {
        Ok((reply, prov)) => {
            if let Some(parsed) = extract_json_block(&reply) {
                provider_label = prov;
                used_llm = true;
                parsed
            } else {
                heuristic_synthesize(
                    &goal,
                    &current_url,
                    &page_title,
                    &detected_cas_url,
                    has_cookies,
                    &api_calls,
                    dom.as_ref(),
                )
            }
        }
        Err(_) => heuristic_synthesize(
            &goal,
            &current_url,
            &page_title,
            &detected_cas_url,
            has_cookies,
            &api_calls,
            dom.as_ref(),
        ),
    };

    let Some((mut explanation, mut target, mut custom_comp)) =
        parse_target_and_custom(&synthesized_val)
    else {
        if let Ok(mut guard) = RECORDER_STATE.lock() {
            if let Some(st) = guard.as_mut() {
                st.synthesizing = false;
            }
        }
        push_status_event(app);
        return json!({ "ok": false, "error": "未能解析生成的爬取对象配置" });
    };

    // Check chosen API call for auth headers, page_url, and unauthenticated GET probe
    let matched_api = find_matching_api_call(&api_calls, &target.url);
    let api_has_auth_hdr = matched_api.map(|c| c.has_auth_header).unwrap_or(false);
    let api_auth_headers = matched_api
        .map(|c| c.raw_auth_headers.clone())
        .unwrap_or_default();
    let service_url_for_target = matched_api
        .map(|c| c.page_url.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&current_url)
        .to_string();

    if !probe_requires_auth
        && target.url != current_url
        && target
            .fetcher
            .params
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("GET")
            .eq_ignore_ascii_case("GET")
    {
        if let Some((req_auth, discovered_cas)) = crawler::probe_url_requires_auth(&target.url) {
            if req_auth {
                probe_requires_auth = true;
                if detected_cas_url.is_empty() && !discovered_cas.is_empty() {
                    detected_cas_url = discovered_cas;
                }
            }
        }
    }
    if detected_cas_url.is_empty() && (probe_requires_auth || saw_sso_callback || api_has_auth_hdr) {
        detected_cas_url = infer_cas_url_from_cookie_domains(&staged.cookie_domains, &target.url);
    }

    let requires_auth =
        !detected_cas_url.is_empty() || probe_requires_auth || saw_sso_callback || api_has_auth_hdr;

    // Re-stage cookies & auth headers specifically for the final `target.url`
    staged = collect_browser_cookies(app, &target.url, &api_auth_headers);
    staged.detected_cas_url = detected_cas_url.clone();
    put_staged_session(&session_id, staged.clone());

    // Enforce deterministic CAS upgrade when target is auth-protected; otherwise keep http_public with cookie jar
    upgrade_target_to_cas_if_needed(
        &mut target,
        &mut explanation,
        requires_auth,
        &detected_cas_url,
        &service_url_for_target,
    );
    if has_cookies && target.fetcher.component_id == "builtin:http_public" {
        if let Some(obj) = target.fetcher.params.as_object_mut() {
            obj.insert("useCookieJar".to_string(), Value::Bool(true));
        }
    }

    // 6. Closed-loop live test verification (built-in pipelines AND validated custom Python
    //    formatters) + 1 automatic self-repair round + fixed `webview_dom` fallback.
    let temp_jar = if !staged.cookie_jar_netscape.is_empty() {
        let p = std::env::temp_dir().join(format!(
            "asumi-synth-jar-{}-{}.cookies",
            std::process::id(),
            RECORDER_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::write(&p, &staged.cookie_jar_netscape).is_ok() {
            #[cfg(unix)]
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            Some(p)
        } else {
            None
        }
    } else {
        None
    };
    let secrets = SecretOverride {
        password: None,
        cookie: if staged.cookie_header.is_empty() {
            None
        } else {
            Some(staged.cookie_header.clone())
        },
        auth_header: if staged.auth_header.is_empty() {
            None
        } else {
            Some(staged.auth_header.clone())
        },
        webhook_secret: None,
    };

    let mut test_report = eval_candidate_pipeline(
        app,
        &target,
        custom_comp.as_ref(),
        &secrets,
        temp_jar.as_deref(),
    );
    let extracted_items: Vec<crawler::FeedItem> = test_report
        .get("items")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let extracted_count = extracted_items.len();
    let quality_issue = crawler::diagnose_extraction_quality(&extracted_items);
    let test_ok = test_report
        .get("ok")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && quality_issue.is_none();

    if used_llm && (!test_ok || extracted_count == 0) {
        let diag_hint = if let Some(ref issue) = quality_issue {
            format!("【重要质量诊断】{issue}\n\n")
        } else {
            String::new()
        };
        let repair_prompt = format!(
            "{diag_hint}你刚才生成的爬取对象在实测中未达到「清晰、自然语言可读」的标准，请根据实测反馈修正配置并只输出修正后的 JSON。\n\n\
             【上一次配置】\n{}\n\n\
             【实测结果】\n{}\n\n\
             【原始流量与页面摘要】\n{}",
            serde_json::to_string_pretty(&target).unwrap_or_default(),
            serde_json::to_string_pretty(&test_report).unwrap_or_default(),
            truncate_str(&user_prompt, 10000)
        );
        if let Ok((reply2, _)) =
            chat::complete_text_oneshot(build_synthesizer_system_prompt(), &repair_prompt, 2800)
        {
            if let Some(parsed2) = extract_json_block(&reply2) {
                if let Some((mut exp2, mut tgt2, comp2)) = parse_target_and_custom(&parsed2) {
                    upgrade_target_to_cas_if_needed(
                        &mut tgt2,
                        &mut exp2,
                        requires_auth,
                        &detected_cas_url,
                        &service_url_for_target,
                    );
                    if has_cookies && tgt2.fetcher.component_id == "builtin:http_public" {
                        if let Some(obj) = tgt2.fetcher.params.as_object_mut() {
                            obj.insert("useCookieJar".to_string(), Value::Bool(true));
                        }
                    }
                    let rep2 = eval_candidate_pipeline(
                        app,
                        &tgt2,
                        comp2.as_ref(),
                        &secrets,
                        temp_jar.as_deref(),
                    );
                    let items2: Vec<crawler::FeedItem> = rep2
                        .get("items")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let q2 = crawler::diagnose_extraction_quality(&items2);
                    let ok2 = rep2.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if (ok2 && q2.is_none() && !items2.is_empty())
                        || (quality_issue.is_some() && q2.is_none() && !items2.is_empty())
                    {
                        explanation = exp2;
                        target = tgt2;
                        custom_comp = comp2;
                        test_report = rep2;
                    }
                }
            }
        }
    }

    // Deterministic SPA fallback: if extraction still yields template/raw-enum artifacts or 0 items,
    // switch to `builtin:webview_dom` paired cleanly with `builtin:html_selector` (NEVER leaving
    // `builtin:json_extract` attached to an HTML webview fetcher!).
    let final_items: Vec<crawler::FeedItem> = test_report
        .get("items")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if target.fetcher.component_id != "builtin:webview_dom"
        && (crawler::diagnose_extraction_quality(&final_items).is_some() || final_items.is_empty())
    {
        let best_dom_selector = dom
            .as_ref()
            .and_then(|d| d.get("pickedElement"))
            .and_then(|p| p.get("listItemSelector"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                dom.as_ref()
                    .and_then(|d| d.get("candidateLists"))
                    .and_then(|v| v.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("selector"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                target
                    .processors
                    .first()
                    .filter(|p| p.component_id == "builtin:html_selector")
                    .and_then(|p| p.params.get("itemSelector"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("article, .notification-item, .notice-list li, .news-list li, ul li")
            .to_string();

        let mut webview_target = target.clone();
        webview_target.url = current_url.clone();
        webview_target.fetcher.component_id = "builtin:webview_dom".to_string();
        webview_target.fetcher.params = json!({
            "waitForSelector": best_dom_selector,
            "waitMs": 4500
        });
        let starts_with_html_sel = webview_target
            .processors
            .first()
            .map(|p| p.component_id == "builtin:html_selector")
            .unwrap_or(false);
        if !starts_with_html_sel {
            webview_target.processors = vec![crawler::ComponentStep {
                component_id: "builtin:html_selector".to_string(),
                params: json!({
                    "itemSelector": best_dom_selector,
                    "titleSelector": "",
                    "urlSelector": "a",
                    "urlAttr": "href",
                    "maxItems": 30
                }),
            }];
        }

        let rep_wv = crawler::run_test_detailed(app, &webview_target, &secrets, temp_jar.as_deref());
        let items_wv: Vec<crawler::FeedItem> = rep_wv
            .get("items")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if !items_wv.is_empty() && crawler::diagnose_extraction_quality(&items_wv).is_none() {
            target = webview_target;
            custom_comp = None;
            test_report = rep_wv;
            explanation = format!(
                "{explanation}（检测到接口结果含未转译枚举或模板占位符，已自动切换为「浏览器动态渲染抓取」以直接提取页面自然语言内容。）"
            );
        }
    }

    if let Some(p) = temp_jar {
        let _ = std::fs::remove_file(p);
    }

    if let Ok(mut guard) = RECORDER_STATE.lock() {
        if let Some(st) = guard.as_mut() {
            st.synthesizing = false;
        }
    }
    push_status_event(app);

    json!({
        "ok": true,
        "provider": provider_label,
        "explanation": explanation,
        "sessionId": session_id,
        "hasBrowserSession": has_cookies,
        "cookieCount": cookie_count,
        "detectedCasUrl": detected_cas_url,
        "target": target,
        "pendingCustomComponent": custom_comp,
        "testReport": test_report,
    })
}

fn trigger_synthesize_and_notify(app: &AppHandle, goal_override: Option<String>) {
    // Focus Settings window on the crawler tab and show progress
    prefs::open_tab(app, Some("crawler"));
    emit_recorder_event(app, &json!({ "type": "synthesizing" }));
    let result = synthesize_internal(app, goal_override);
    emit_recorder_event(app, &json!({ "type": "synthesized", "result": result }));
}

// ─────────────────────────────────────────────────────────────────────────────
// Tauri Commands
// ─────────────────────────────────────────────────────────────────────────────

fn open_proxy_browser_window(
    app: &AppHandle,
    normalized_url: String,
    goal_str: String,
    reauth_target: Option<(String, String)>,
) -> Result<Value, String> {
    let parsed_url = Url::parse(&normalized_url).map_err(|e| format!("无效的起始网址：{e}"))?;
    let is_reauth = reauth_target.is_some();
    let (reauth_id, reauth_name) = match reauth_target {
        Some((id, name)) => (Some(id), name),
        None => (None, String::new()),
    };

    let token = random_hex("tok", 32);
    let session_id = format!("brs-{}", random_hex("sid", 16));

    // Close any previous proxy browser window so the new session gets a clean token & init script.
    if let Some(existing) = app.get_webview_window(LABEL) {
        let _ = existing.close();
        std::thread::sleep(Duration::from_millis(120));
    }

    {
        let mut guard = RECORDER_STATE
            .lock()
            .map_err(|_| "录制状态锁定失败".to_string())?;
        *guard = Some(RecorderState {
            active: true,
            token: token.clone(),
            session_id: session_id.clone(),
            goal: goal_str,
            current_url: normalized_url.clone(),
            page_title: String::new(),
            detected_cas_url: if looks_like_cas_url(&normalized_url) {
                normalized_url.split('?').next().unwrap_or(&normalized_url).to_string()
            } else {
                String::new()
            },
            reauth_target_id: reauth_id,
            reauth_target_name: reauth_name.clone(),
            navigations: vec![NavRecord {
                url: normalized_url.clone(),
                ts: now_unix(),
                is_cas_like: looks_like_cas_url(&normalized_url),
            }],
            api_calls: Vec::new(),
            dom_snapshot: None,
            dom_snapshot_seq: 0,
            synthesizing: false,
        });
    }

    let init_script = build_recorder_init_script(&token, is_reauth);
    let nav_app = app.clone();
    let nav_token = token.clone();
    let load_app = app.clone();
    let title = if is_reauth {
        format!("Asumi 登录续期 — 请完成「{reauth_name}」登录并点击右下角保存")
    } else {
        "Asumi 内嵌浏览器 — 请自然点击进入目标通知页".to_string()
    };

    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(parsed_url))
        .title(&title)
        .inner_size(1120.0, 760.0)
        .min_inner_size(760.0, 520.0)
        .resizable(true)
        .center()
        .initialization_script_for_all_frames(&init_script)
        .on_navigation(move |url| {
            let s = url.as_str();
            if s.starts_with("asumicmd://") {
                let q_tok = url
                    .query_pairs()
                    .find(|(k, _)| k == "token")
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_default();
                if q_tok == nav_token {
                    match url.host_str() {
                        Some("finish") => {
                            let already = RECORDER_STATE
                                .lock()
                                .ok()
                                .and_then(|g| g.as_ref().map(|st| st.synthesizing))
                                .unwrap_or(false);
                            if !already {
                                let h = nav_app.clone();
                                std::thread::spawn(move || trigger_synthesize_and_notify(&h, None));
                            }
                        }
                        Some("finish-reauth") => {
                            let h = nav_app.clone();
                            std::thread::spawn(move || {
                                let _ = finish_reauth_internal(&h, None);
                            });
                        }
                        _ => {}
                    }
                }
                return false;
            }
            if s.starts_with("http://") || s.starts_with("https://") {
                let is_cas = looks_like_cas_url(s);
                if let Ok(mut guard) = RECORDER_STATE.lock() {
                    if let Some(st) = guard.as_mut() {
                        st.current_url = s.to_string();
                        if is_cas && st.detected_cas_url.is_empty() {
                            st.detected_cas_url = s.split('?').next().unwrap_or(s).to_string();
                        }
                        if st.navigations.last().map(|n| n.url.as_str()) != Some(s) {
                            st.navigations.push(NavRecord {
                                url: s.to_string(),
                                ts: now_unix(),
                                is_cas_like: is_cas,
                            });
                            if st.navigations.len() > MAX_NAVIGATIONS {
                                let overflow = st.navigations.len() - MAX_NAVIGATIONS;
                                st.navigations.drain(0..overflow);
                            }
                        }
                    }
                }
                push_status_event(&nav_app);
            }
            true
        })
        .on_page_load(move |win, _payload| {
            if let Ok(u) = win.url() {
                let s = u.to_string();
                if s.starts_with("http://") || s.starts_with("https://") {
                    if let Ok(mut guard) = RECORDER_STATE.lock() {
                        if let Some(st) = guard.as_mut() {
                            st.current_url = s;
                        }
                    }
                    push_status_event(&load_app);
                }
            }
        })
        .build()
        .map_err(|e| format!("无法打开内嵌浏览器窗口：{e}"))?;

    // Background poller: drains captured fetch/XHR calls directly from WKWebView every 700ms
    let poll_app = app.clone();
    let poll_token = token.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(700));
            let still_active = RECORDER_STATE
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.active && s.token == poll_token))
                .unwrap_or(false);
            if !still_active {
                break;
            }
            let Some(win) = poll_app.get_webview_window(LABEL) else {
                break;
            };
            drain_browser_apis(&poll_app, &win);
        }
    });

    push_status_event(app);
    Ok(snapshot_status_json(app))
}

fn finish_reauth_internal(app: &AppHandle, target_id_override: Option<String>) -> Result<Value, String> {
    if let Some(win) = app.get_webview_window(LABEL) {
        drain_browser_apis(app, &win);
    }
    let live_url = app
        .get_webview_window(LABEL)
        .and_then(|w| w.url().ok())
        .map(|u| u.to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"));

    let (target_id, current_url, mut detected_cas_url, api_calls) = {
        let guard = RECORDER_STATE
            .lock()
            .map_err(|_| "录制状态锁定失败".to_string())?;
        let st = guard.as_ref();
        let tid = target_id_override
            .filter(|s| !s.trim().is_empty())
            .or_else(|| st.and_then(|s| s.reauth_target_id.clone()))
            .ok_or_else(|| "当前没有正在续期登录的爬取对象".to_string())?;
        let cur = live_url
            .or_else(|| st.map(|s| s.current_url.clone()))
            .unwrap_or_default();
        let cas = st.map(|s| s.detected_cas_url.clone()).unwrap_or_default();
        let apis = st.map(|s| s.api_calls.clone()).unwrap_or_default();
        (tid, cur, cas, apis)
    };

    let Some(mut target) = crawler::get_target_by_id(app, &target_id) else {
        return Err("未找到对应的爬取对象".to_string());
    };

    // Match fresh auth headers (e.g. Authorization: Bearer ...) from captured XHR/fetch traffic
    let mut auth_headers = BTreeMap::new();
    if let Some(matched) = find_matching_api_call(&api_calls, &target.url) {
        auth_headers = matched.raw_auth_headers.clone();
    } else if let Some(any_auth) = api_calls.iter().rev().find(|c| !c.raw_auth_headers.is_empty()) {
        auth_headers = any_auth.raw_auth_headers.clone();
    }

    let staged = collect_browser_cookies(app, &target.url, &auth_headers);
    if detected_cas_url.is_empty() {
        detected_cas_url = infer_cas_url_from_cookie_domains(&staged.cookie_domains, &target.url);
    }

    crawler::persist_browser_session_full(
        app,
        &target.id,
        &staged.cookie_jar_netscape,
        &staged.cookie_header,
        &staged.auth_header,
    );

    // Upgrade legacy `builtin:http_public` targets behind SSO/auth to `builtin:cas_sso`
    // while keeping `serviceUrl` pointing to the authenticated web page for future auto-renewal.
    let mut dummy_exp = String::new();
    let service_url = if !current_url.trim().is_empty() && !looks_like_cas_url(&current_url) {
        current_url.as_str()
    } else {
        ""
    };
    if target.fetcher.component_id == "builtin:http_public"
        && (!detected_cas_url.is_empty() || !staged.auth_header.is_empty())
    {
        upgrade_target_to_cas_if_needed(
            &mut target,
            &mut dummy_exp,
            true,
            &detected_cas_url,
            service_url,
        );
        let _ = crawler::save_target_internal(app, target.clone());
    } else if target.fetcher.component_id == "builtin:cas_sso" {
        let mut changed = false;
        if let Some(obj) = target.fetcher.params.as_object_mut() {
            if !service_url.is_empty()
                && obj
                    .get("serviceUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                obj.insert("serviceUrl".to_string(), Value::String(service_url.to_string()));
                changed = true;
            }
            if !detected_cas_url.is_empty()
                && obj
                    .get("casLoginUrl")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            {
                obj.insert("casLoginUrl".to_string(), Value::String(detected_cas_url.clone()));
                changed = true;
            }
        }
        if changed {
            let _ = crawler::save_target_internal(app, target.clone());
        }
    }

    crawler::clear_target_auth_error(app, &target.id);

    if let Some(win) = app.get_webview_window(LABEL) {
        let _ = win.close();
    }
    if let Ok(mut guard) = RECORDER_STATE.lock() {
        if let Some(st) = guard.as_mut() {
            st.active = false;
            st.synthesizing = false;
            st.reauth_target_id = None;
            st.reauth_target_name.clear();
        }
    }
    push_status_event(app);
    prefs::open_tab(app, Some("crawler"));
    emit_recorder_event(
        app,
        &json!({
            "type": "reauth-finished",
            "targetId": target.id,
            "targetName": target.name,
            "cookieCount": staged.cookie_names.len(),
            "hasAuthHeader": !staged.auth_header.is_empty(),
        }),
    );

    Ok(json!({
        "ok": true,
        "targetId": target.id,
        "targetName": target.name,
        "cookieCount": staged.cookie_names.len(),
        "hasAuthHeader": !staged.auth_header.is_empty(),
    }))
}

#[tauri::command]
pub async fn recorder_open_browser(
    app: AppHandle,
    start_url: String,
    goal: Option<String>,
) -> Result<Value, String> {
    let raw_url = start_url.trim();
    let normalized_url = if raw_url.is_empty() {
        "https://news.ycombinator.com".to_string()
    } else if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
        raw_url.to_string()
    } else {
        format!("https://{raw_url}")
    };
    let goal_str = goal.unwrap_or_default().trim().to_string();
    open_proxy_browser_window(&app, normalized_url, goal_str, None)
}

#[tauri::command]
pub async fn recorder_open_reauth(app: AppHandle, target_id: String) -> Result<Value, String> {
    let Some(target) = crawler::get_target_by_id(&app, &target_id) else {
        return Err("未找到对应的爬取对象".to_string());
    };
    let entry_url = crawler::infer_entry_url(&target);
    if entry_url.trim().is_empty() {
        return Err("该爬取对象未配置有效网址，无法打开续期登录".to_string());
    }
    open_proxy_browser_window(
        &app,
        entry_url,
        String::new(),
        Some((target.id, target.name)),
    )
}

#[tauri::command]
pub async fn recorder_finish_reauth(
    app: AppHandle,
    target_id: Option<String>,
) -> Result<Value, String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || finish_reauth_internal(&handle, target_id))
        .await
        .map_err(|e| format!("会话续期任务异常：{e}"))?
}

#[tauri::command]
pub fn recorder_status(app: AppHandle) -> Value {
    snapshot_status_json(&app)
}

#[tauri::command]
pub fn recorder_close_browser(app: AppHandle) -> Value {
    if let Some(win) = app.get_webview_window(LABEL) {
        let _ = win.close();
    }
    if let Ok(mut guard) = RECORDER_STATE.lock() {
        if let Some(st) = guard.as_mut() {
            st.active = false;
            st.synthesizing = false;
        }
    }
    push_status_event(&app);
    json!({ "ok": true })
}

#[tauri::command]
pub async fn recorder_synthesize(app: AppHandle, goal: Option<String>) -> Value {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || synthesize_internal(&handle, goal))
        .await
        .unwrap_or_else(|e| json!({ "ok": false, "error": format!("分析任务异常：{e}") }))
}

#[tauri::command]
pub fn recorder_apply_and_save(
    app: AppHandle,
    target: CrawlerTarget,
    session_id: Option<String>,
    custom_component: Option<ProposedCustomComponent>,
    secret_password: Option<String>,
    secret_cookie: Option<String>,
) -> Result<Value, String> {
    // 1. If a custom Python processor component was approved by the user, write it cleanly
    if let Some(comp) = custom_component {
        let slug: String = comp
            .slug
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        if slug.is_empty() {
            return Err("自定义组件标识不能为空".to_string());
        }
        let dir = crawler::primary_components_dir(&app).join(&slug);
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建组件目录失败：{e}"))?;
        let kind = if comp.kind.eq_ignore_ascii_case("fetcher") {
            "fetcher"
        } else {
            "processor"
        };
        let manifest = json!({
            "id": slug,
            "name": if comp.name.trim().is_empty() { slug.clone() } else { comp.name.trim().to_string() },
            "kind": kind,
            "stageHint": if kind == "fetcher" { "fetch" } else { "transform" },
            "description": comp.description,
            "entry": "run.py",
            "timeoutSecs": 30,
            "params": []
        });
        std::fs::write(
            dir.join("component.json"),
            serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n",
        )
        .map_err(|e| format!("写入 component.json 失败：{e}"))?;
        let script_path = dir.join("run.py");
        std::fs::write(&script_path, &comp.python_code)
            .map_err(|e| format!("写入 run.py 失败：{e}"))?;
        #[cfg(unix)]
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
        let skill_md = format!(
            "---\nname: {slug}\ndescription: {}\n---\n\n# {}\n\n由 Asumi 内嵌浏览器录制并自动生成的爬取组件。\n",
            comp.description, comp.name
        );
        let _ = std::fs::write(dir.join("SKILL.md"), skill_md);
    }

    // 2. Save the crawler target
    let saved = crawler::save_target_internal(&app, target);

    // 3. Persist staged browser cookies & auth headers (Netscape Cookie Jar + Keychain)
    if let Some(sid) = session_id.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Some(staged) = get_staged_session(sid) {
            crawler::persist_browser_session_full(
                &app,
                &saved.id,
                &staged.cookie_jar_netscape,
                &staged.cookie_header,
                &staged.auth_header,
            );
        }
    }
    if secret_password.is_some() || secret_cookie.is_some() {
        crawler::save_target_secrets(
            &saved.id,
            secret_password.as_deref(),
            secret_cookie.as_deref(),
        )?;
    }

    // 4. Close the proxy browser window cleanly
    if let Some(win) = app.get_webview_window(LABEL) {
        let _ = win.close();
    }
    if let Ok(mut guard) = RECORDER_STATE.lock() {
        if let Some(st) = guard.as_mut() {
            st.active = false;
            st.synthesizing = false;
        }
    }
    push_status_event(&app);

    Ok(json!({ "ok": true, "target": saved }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_from_fenced_and_raw_llm_output() {
        let fenced = "好的，分析结果如下：\n```json\n{\"explanation\":\"ok\",\"target\":{\"name\":\"测试\"}}\n```";
        let v = extract_json_block(fenced).expect("fenced json");
        assert_eq!(v["explanation"], "ok");
        assert_eq!(v["target"]["name"], "测试");

        let raw = r#"{"explanation":"raw","target":{"name":"A"}}"#;
        let v2 = extract_json_block(raw).expect("raw json");
        assert_eq!(v2["target"]["name"], "A");
    }

    #[test]
    fn formats_netscape_cookie_jar_with_httponly_and_subdomain_normalization() {
        let jar = format_netscape_cookie_jar(&[
            (
                "CASTGC".to_string(),
                "TGT-123".to_string(),
                ".example.edu.cn".to_string(),
                "/cas".to_string(),
                0,
                true,
                true,
            ),
            (
                "iPlanetDirectoryPro".to_string(),
                "SSO-TOKEN".to_string(),
                "zju.edu.cn".to_string(),
                "/".to_string(),
                0,
                false,
                false,
            ),
            (
                "molink_sid".to_string(),
                "IP-SID".to_string(),
                "10.130.151.13".to_string(),
                "/".to_string(),
                0,
                true,
                false,
            ),
            (
                "local_sid".to_string(),
                "LOC".to_string(),
                "localhost".to_string(),
                "/".to_string(),
                0,
                false,
                false,
            ),
        ]);
        assert!(jar.contains("#HttpOnly_.example.edu.cn\tTRUE\t/cas\tTRUE\t0\tCASTGC\tTGT-123"));
        assert!(jar.contains(".zju.edu.cn\tTRUE\t/\tFALSE\t0\tiPlanetDirectoryPro\tSSO-TOKEN"));
        assert!(jar.contains("#HttpOnly_10.130.151.13\tFALSE\t/\tFALSE\t0\tmolink_sid\tIP-SID"));
        assert!(jar.contains("localhost\tFALSE\t/\tFALSE\t0\tlocal_sid\tLOC"));
    }

    #[test]
    fn captured_api_call_deserializes_raw_auth_headers_but_never_serializes_them() {
        let long_jwt = format!("Bearer {}", "a".repeat(600));
        let raw_json = json!({
            "url": "http://10.130.151.13:36003/api/notifications",
            "method": "GET",
            "pageUrl": "http://10.130.151.13:36004/app/notifications",
            "requestHeaders": { "Accept": "application/json" },
            "hasAuthHeader": true,
            "rawAuthHeaders": { "Authorization": long_jwt },
            "status": 200,
            "contentType": "application/json",
            "responsePreview": "{\"items\":[]}"
        });
        let call: CapturedApiCall = serde_json::from_value(raw_json).expect("deserialize");
        assert!(call.has_auth_header);
        assert_eq!(call.raw_auth_headers.get("Authorization").map(|s| s.len()), Some(607));

        let serialized = serde_json::to_string(&call).expect("serialize");
        assert!(serialized.contains("\"hasAuthHeader\":true"));
        assert!(!serialized.contains("Bearer "));
        assert!(!serialized.contains("rawAuthHeaders"));
    }

    #[test]
    fn heuristic_synthesizes_cas_sso_for_authenticated_xhr_api() {
        let api = CapturedApiCall {
            url: "http://10.130.151.13:36003/api/notifications".to_string(),
            method: "GET".to_string(),
            page_url: "http://10.130.151.13:36004/app/notifications".to_string(),
            has_auth_header: true,
            status: 200,
            content_type: "application/json".to_string(),
            response_preview: r#"{"items":[{"id":1,"title":"系统通知"}]}"#.to_string(),
            score: 85,
            ..Default::default()
        };
        let res = heuristic_synthesize(
            "通知",
            "http://10.130.151.13:36004/app/notifications",
            "MoLink 通知中心",
            "https://zjuam.zju.edu.cn/cas/login",
            true,
            &[api],
            None,
        );
        assert_eq!(res["target"]["fetcher"]["componentId"], "builtin:cas_sso");
        assert_eq!(
            res["target"]["fetcher"]["params"]["casLoginUrl"],
            "https://zjuam.zju.edu.cn/cas/login"
        );
        assert_eq!(
            res["target"]["fetcher"]["params"]["serviceUrl"],
            "http://10.130.151.13:36004/app/notifications"
        );
        assert_eq!(res["target"]["fetcher"]["params"]["autoWebviewRenew"], true);
    }

    #[test]
    fn scores_json_notice_api_above_analytics_noise() {
        let good = CapturedApiCall {
            url: "https://jwc.edu.cn/api/notice/list".to_string(),
            status: 200,
            content_type: "application/json".to_string(),
            response_preview: r#"{"data":{"list":[{"id":1,"title":"选课通知","publishDate":"2026-12-01"}]}}"#.to_string(),
            ..Default::default()
        };
        let noise = CapturedApiCall {
            url: "https://jwc.edu.cn/analytics/ping".to_string(),
            status: 200,
            content_type: "text/plain".to_string(),
            response_preview: "ok".to_string(),
            ..Default::default()
        };
        assert!(score_api_call(&good) > score_api_call(&noise));
        assert!(score_api_call(&good) >= 45);
    }

    #[test]
    fn heuristic_prefers_rss_then_api_then_dom() {
        let dom_rss = json!({
            "rssLinks": [{ "href": "https://blog.example.com/feed.xml" }]
        });
        let r1 = heuristic_synthesize("博客更新", "https://blog.example.com", "My Blog", "", false, &[], Some(&dom_rss));
        assert_eq!(r1["target"]["url"], "https://blog.example.com/feed.xml");
        assert_eq!(r1["target"]["processors"][0]["componentId"], "builtin:rss_atom");

        let api = CapturedApiCall {
            url: "https://oa.edu.cn/api/notice/list".to_string(),
            method: "POST".to_string(),
            status: 200,
            content_type: "application/json".to_string(),
            response_preview: r#"{"items":[{"id":1,"title":"奖学金通知"}]}"#.to_string(),
            score: 80,
            ..Default::default()
        };
        let r2 = heuristic_synthesize("奖学金", "https://oa.edu.cn/home", "OA", "", true, &[api], None);
        assert_eq!(r2["target"]["url"], "https://oa.edu.cn/api/notice/list");
        assert_eq!(r2["target"]["fetcher"]["params"]["useCookieJar"], true);
        assert_eq!(r2["target"]["processors"][0]["componentId"], "builtin:json_extract");
    }

    #[test]
    fn init_script_escapes_token_cleanly() {
        let js = build_recorder_init_script("abc123", false);
        assert!(js.contains("const TOKEN = \"abc123\";"));
        assert!(js.contains("__asumiDrainApis"));
        assert!(js.contains("frontendTemplateHints"));
        assert!(js.contains("asumicmd://finish"));

        let js_reauth = build_recorder_init_script("xyz789", true);
        assert!(js_reauth.contains("const REAUTH_MODE = true;"));
        assert!(js_reauth.contains("asumicmd://finish-reauth?token="));
    }

    #[test]
    fn safe_python_validator_blocks_io_and_allows_pure_stdlib() {
        let safe_code = "#!/usr/bin/env python3\nimport json, sys, re\nfrom datetime import datetime\nprint(json.dumps({'items': []}))\n";
        assert!(validate_safe_python_processor(safe_code).is_ok());

        let bad_os = "import os, json\nos.system('id')\n";
        assert!(validate_safe_python_processor(bad_os).is_err());

        let bad_open = "import json\nopen('/etc/passwd').read()\n";
        assert!(validate_safe_python_processor(bad_open).is_err());

        let bad_net = "import urllib.request\nurllib.request.urlopen('https://example.com')\n";
        assert!(validate_safe_python_processor(bad_net).is_err());
    }
}

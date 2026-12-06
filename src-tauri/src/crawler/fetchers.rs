//! Crawler fetchers: HTTP/curl, CAS SSO, inbound Webhook queue, hidden WebView DOM, and external scripts.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dom_query::{Document, Matcher};
use regex::Regex;
use serde_json::{json, Value};
use tauri::{AppHandle, WebviewUrl, WebviewWindowBuilder};
use url::Url;

use super::processors::{parse_script_items, run_processors};
use super::types::*;
use super::{ingest_items_and_notify, update_target_status_error, update_target_status_success};

static WEBVIEW_AUTH_COOLDOWN: Mutex<Option<BTreeMap<String, u64>>> = Mutex::new(None);
const WEBVIEW_AUTH_COOLDOWN_SECS: u64 = 600;

pub(crate) fn clear_webview_auth_cooldown(target_id: &str) {
    if let Ok(mut guard) = WEBVIEW_AUTH_COOLDOWN.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(target_id);
        }
    }
}

fn is_webview_auth_cooling_down(target_id: &str) -> bool {
    let now = now_unix();
    WEBVIEW_AUTH_COOLDOWN
        .lock()
        .ok()
        .and_then(|g| g.as_ref().and_then(|m| m.get(target_id).copied()))
        .map(|ts| now.saturating_sub(ts) < WEBVIEW_AUTH_COOLDOWN_SECS)
        .unwrap_or(false)
}

fn mark_webview_auth_cooldown(target_id: &str) {
    if let Ok(mut guard) = WEBVIEW_AUTH_COOLDOWN.lock() {
        let map = guard.get_or_insert_with(BTreeMap::new);
        map.insert(target_id.to_string(), now_unix());
    }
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

    let enc = encoding_rs::Encoding::for_label(charset.as_bytes()).unwrap_or(encoding_rs::GB18030);
    let (decoded, _, _) = enc.decode(bytes);
    decoded.into_owned()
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

    let mut cmd = crate::paths::curl_command();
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
pub(super) struct CasFormInfo {
    pub(super) action_url: String,
    pub(super) hidden_fields: Vec<(String, String)>,
    pub(super) salt: String,
}

pub(crate) fn is_sso_login_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains("/cas/login")
        || lower.contains("/cas/oauth2")
        || lower.contains("/authserver/login")
        || lower.contains("/sso/login")
        || lower.contains("/sso/auth")
        || lower.contains("/oauth2/authorize")
        || lower.contains("/oauth/authorize")
        || lower.contains("/connect/authorize")
        || lower.contains("/idp/profile/")
        || lower.contains("/adfs/ls")
    {
        return true;
    }
    if lower.contains("/auth/realms/")
        && (lower.contains("/protocol/openid-connect/auth")
            || lower.contains("/login-actions/")
            || lower.contains("/broker/"))
    {
        return true;
    }
    if let Ok(parsed) = Url::parse(url.trim()) {
        let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
        let path = parsed.path().to_ascii_lowercase();
        if host.starts_with("zjuam.") {
            return true;
        }
        if (host.starts_with("ids.")
            || host.starts_with("uis.")
            || host.starts_with("pass.")
            || host.starts_with("iam.")
            || host.starts_with("sso.")
            || host.starts_with("cas.")
            || host.starts_with("authserver."))
            && (path.contains("login") || path.contains("auth") || path.contains("cas") || path.contains("sso"))
        {
            return true;
        }
    }
    false
}

pub(super) fn looks_like_cas_login(url_effective: &str, cas_login_url: &str, html: &str) -> bool {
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
    if is_sso_login_url(url_effective) {
        return true;
    }
    let has_pwd = html.contains("type=\"password\"") || html.contains("type='password'");
    let has_cas_token = html.contains("name=\"execution\"")
        || html.contains("name='execution'")
        || html.contains("name=\"lt\"")
        || html.contains("name='lt'")
        || html.contains("pwdDefaultEncryptSalt")
        || html.contains("kc-form-login")
        || html.contains("id=\"fm1\"");
    has_pwd && has_cas_token
}

fn extract_json_error_message(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') || trimmed.len() > 16_384 {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let obj = val.as_object()?;
    for key in ["message", "msg", "error", "errMsg", "detail", "error_description"] {
        if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
            let clean = s.trim();
            if !clean.is_empty() {
                return Some(truncate_chars(clean, 120));
            }
        }
    }
    None
}

/// Detect HTTP 401/403, SSO/CAS login redirects, or soft-401 JSON error responses
/// without false positives on normal announcement/news lists.
pub(crate) fn detect_auth_expired_response(payload: &RawPayload, cas_login_url: &str) -> Option<String> {
    if payload.status_code == 401 || payload.status_code == 403 {
        if let Some(msg) = extract_json_error_message(&payload.body) {
            return Some(format!("HTTP {}：{msg}", payload.status_code));
        }
        return Some(format!(
            "HTTP {} 登录凭证已失效或无访问权限，请重新登录认证",
            payload.status_code
        ));
    }

    if !is_sso_login_url(&payload.source_url)
        && looks_like_cas_login(&payload.final_url, cas_login_url, &payload.body)
    {
        return Some("会话已过期，请求被重定向至统一身份认证登录页".to_string());
    }

    let trimmed = payload.body.trim();
    if payload.status_code >= 200
        && payload.status_code < 300
        && trimmed.starts_with('{')
        && trimmed.len() <= 16_384
    {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            for code_key in ["code", "status", "errcode", "errorCode"] {
                if let Some(cv) = map.get(code_key) {
                    let is_unauth_code = match cv {
                        Value::Number(n) => matches!(n.as_i64(), Some(401 | 403)),
                        Value::String(s) => {
                            let up = s.trim().to_ascii_uppercase();
                            matches!(
                                up.as_str(),
                                "401"
                                    | "403"
                                    | "UNAUTHORIZED"
                                    | "UNAUTHENTICATED"
                                    | "NOT_LOGIN"
                                    | "NO_LOGIN"
                                    | "LOGIN_EXPIRED"
                                    | "TOKEN_EXPIRED"
                                    | "SESSION_EXPIRED"
                            )
                        }
                        _ => false,
                    };
                    if is_unauth_code {
                        let msg = extract_json_error_message(trimmed)
                            .unwrap_or_else(|| "登录状态已失效，请重新登录".to_string());
                        return Some(format!("接口返回认证失效：{msg}"));
                    }
                }
            }

            if map.get("needLogin").and_then(|v| v.as_bool()) == Some(true)
                || map.get("loggedIn").and_then(|v| v.as_bool()) == Some(false)
            {
                let msg = extract_json_error_message(trimmed)
                    .unwrap_or_else(|| "需要重新登录".to_string());
                return Some(format!("接口返回认证失效：{msg}"));
            }

            let has_non_empty_list = ["data", "items", "list", "records", "rows", "notifications"]
                .iter()
                .any(|k| {
                    map.get(*k)
                        .and_then(|v| v.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(false)
                });
            let explicit_fail = map.get("success").and_then(|v| v.as_bool()) == Some(false);
            if explicit_fail || !has_non_empty_list {
                if let Some(msg) = extract_json_error_message(trimmed) {
                    let lower = msg.to_ascii_lowercase();
                    let auth_phrase = msg.contains("登录状态已失效")
                        || msg.contains("登录已失效")
                        || msg.contains("登录已过期")
                        || msg.contains("请重新登录")
                        || msg.contains("请先登录")
                        || msg.contains("未登录")
                        || msg.contains("会话已过期")
                        || lower.contains("token expired")
                        || lower.contains("jwt expired")
                        || lower.contains("unauthorized");
                    if auth_phrase {
                        return Some(format!("接口返回认证失效：{msg}"));
                    }
                }
            }
        }
    }

    None
}

pub(super) fn detect_captcha_challenge(html: &str) -> Option<String> {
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
                    "CAS 登录页要求输入图形或滑动验证码，程序不会自动绕过验证码。请点击「更新登录态」在内置浏览器中手动完成登录。"
                        .to_string(),
                );
            }
        }
    }
    let lower = html.to_ascii_lowercase();
    if html.contains("\"needCaptcha\":true")
        || html.contains("needCaptcha = true")
        || html.contains("请输入验证码")
        || html.contains("滑动验证")
        || html.contains("请完成安全验证")
        || lower.contains("cf-turnstile")
        || lower.contains("g-recaptcha")
        || lower.contains("h-captcha")
        || lower.contains("geetest")
    {
        return Some(
            "CAS 登录触发了验证码或安全校验，程序不会自动绕过验证码。请点击「更新登录态」在内置浏览器中手动完成登录。"
                .to_string(),
        );
    }
    None
}

fn has_js_password_encryption(html: &str) -> bool {
    html.contains("getPubKey")
        || html.contains("RSAUtils")
        || html.contains("pwdDefaultEncryptSalt")
        || html.contains("encryptPassword")
        || html.contains("JSEncrypt")
        || html.contains("CryptoJS")
}

/// Infer the best web page entry URL for silent SSO renewal or one-click browser re-auth.
pub(crate) fn infer_entry_url(target: &CrawlerTarget) -> String {
    for key in ["serviceUrl", "entryUrl"] {
        if let Some(u) = target
            .fetcher
            .params
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            return u.to_string();
        }
    }
    for step in &target.processors {
        if let Some(tpl) = step
            .params
            .get("urlTemplate")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        {
            if let Some(idx) = tpl.find("{{") {
                let prefix = &tpl[..idx];
                if let Some(slash) = prefix.rfind('/') {
                    let candidate = &prefix[..=slash];
                    if candidate.len() > "https://".len() {
                        return candidate.to_string();
                    }
                }
            } else {
                return tpl.to_string();
            }
        }
    }
    target.url.trim().to_string()
}

/// Unauthenticated quick GET probe used by browser recorder synthesis to verify
/// whether an endpoint actually requires authentication and discover CAS redirects.
pub(crate) fn probe_url_requires_auth(url: &str) -> Option<(bool, String)> {
    let u = url.trim();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return None;
    }
    let raw = execute_curl(
        "auth-probe",
        CurlRequest {
            url: u,
            method: "GET",
            headers: &[],
            body: None,
            timeout_secs: 5,
            proxy: None,
            cookie_jar: None,
        },
    )
    .ok()?;
    if detect_auth_expired_response(&raw, "").is_some() {
        let cas = if is_sso_login_url(&raw.final_url) {
            raw.final_url
                .split('?')
                .next()
                .unwrap_or(&raw.final_url)
                .to_string()
        } else {
            String::new()
        };
        return Some((true, cas));
    }
    if raw.status_code >= 200 && raw.status_code < 400 {
        return Some((false, String::new()));
    }
    None
}

fn merge_target_headers(target: &CrawlerTarget, secrets: &SecretOverride) -> Vec<(String, String)> {
    let mut headers = parse_headers_param(target.fetcher.params.get("headers"));

    let auth_hdr_raw = secrets
        .auth_header
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| keychain_get(&secret_account(&target.id, "auth_header")));
    if let Some(raw_auth) = auth_hdr_raw {
        for (k, v) in parse_headers_param(Some(&Value::String(raw_auth))) {
            if !headers.iter().any(|(ek, _)| ek.eq_ignore_ascii_case(&k)) {
                headers.push((k, v));
            }
        }
    }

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
    headers
}

/// Run curl against a temporary copy of `jar` so an expired 401 `Set-Cookie: Max-Age=0`
/// response never wipes long-lived SSO cookies from disk; writes the jar back only on
/// a valid non-auth-expired 2xx/3xx response.
fn execute_curl_preserving_jar(
    target_id: &str,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout_secs: u64,
    proxy: Option<&str>,
    jar: Option<&Path>,
    cas_login_url: &str,
) -> Result<RawPayload, String> {
    let Some(jar_path) = jar else {
        return execute_curl(
            target_id,
            CurlRequest {
                url,
                method,
                headers,
                body,
                timeout_secs,
                proxy,
                cookie_jar: None,
            },
        );
    };

    let tmp_jar = std::env::temp_dir().join(format!(
        "asumi-probe-jar-{}-{}.cookies",
        std::process::id(),
        ID_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if jar_path.is_file() {
        let _ = std::fs::copy(jar_path, &tmp_jar);
        set_private_file_mode(&tmp_jar);
    }

    let res = execute_curl(
        target_id,
        CurlRequest {
            url,
            method,
            headers,
            body,
            timeout_secs,
            proxy,
            cookie_jar: Some(&tmp_jar),
        },
    );

    if let Ok(ref payload) = res {
        if payload.status_code >= 200
            && payload.status_code < 400
            && detect_auth_expired_response(payload, cas_login_url).is_none()
            && tmp_jar.is_file()
        {
            if let Some(parent) = jar_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&tmp_jar, jar_path).is_ok() {
                set_private_file_mode(jar_path);
            }
        }
    }
    let _ = std::fs::remove_file(&tmp_jar);
    res
}

pub(super) fn extract_cas_form(login_page_url: &str, html: &str) -> CasFormInfo {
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

fn build_silent_renew_init_script(target_url: &str) -> String {
    let target_url_json = serde_json::to_string(target_url).unwrap_or_else(|_| "\"\"".to_string());
    let target_path = Url::parse(target_url)
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    let target_path_json = serde_json::to_string(&target_path).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  if (window.__asumiRenewBooted) return;
  window.__asumiRenewBooted = true;
  const TARGET_URL = {target_url_json};
  const TARGET_PATH = {target_path_json};
  window.__asumiRenewCapture = null;
  window.__asumiRenewAuthHeaders = {{}};

  function isAuthKey(k) {{
    const kl = String(k || '').toLowerCase();
    return kl === 'authorization' || kl === 'x-auth-token' || kl === 'x-access-token' || kl === 'token' || kl === 'satoken' || kl === 'authentication';
  }}
  function extractAuthHeaders(hdrs) {{
    const out = {{}};
    if (!hdrs) return out;
    const entries = hdrs instanceof Headers ? Array.from(hdrs.entries())
      : Array.isArray(hdrs) ? hdrs : Object.entries(hdrs);
    for (const [k, v] of entries) {{
      if (isAuthKey(k) && v) {{
        const val = String(v).slice(0, 4096);
        out[k] = val;
        window.__asumiRenewAuthHeaders[k] = val;
      }}
    }}
    return out;
  }}
  function matchesTarget(absUrl) {{
    if (!absUrl || !TARGET_URL) return false;
    if (absUrl === TARGET_URL) return true;
    try {{
      const a = new URL(absUrl);
      const b = new URL(TARGET_URL);
      return a.origin === b.origin && a.pathname === b.pathname;
    }} catch (_) {{
      return TARGET_PATH.length > 3 && absUrl.includes(TARGET_PATH);
    }}
  }}

  const origFetch = window.fetch;
  if (typeof origFetch === 'function') {{
    window.fetch = function(input, init) {{
      const reqUrl = typeof input === 'string' ? input : (input && input.url) || '';
      const absUrl = (() => {{ try {{ return new URL(reqUrl, location.href).href; }} catch (_) {{ return reqUrl; }} }})();
      const authHdrs = extractAuthHeaders((init && init.headers) || (input && input.headers));
      const p = origFetch.apply(this, arguments);
      if (matchesTarget(absUrl)) {{
        p.then((resp) => {{
          if (resp.status >= 200 && resp.status < 300) {{
            const ct = (resp.headers && resp.headers.get('content-type')) || '';
            resp.clone().text().then((txt) => {{
              if (txt && txt.length <= 262144) {{
                window.__asumiRenewCapture = {{
                  url: absUrl,
                  status: resp.status,
                  contentType: ct,
                  body: txt,
                  authHeaders: Object.assign({{}}, window.__asumiRenewAuthHeaders, authHdrs)
                }};
              }}
            }}).catch(() => {{}});
          }}
        }}).catch(() => {{}});
      }}
      return p;
    }};
  }}

  const origOpen = XMLHttpRequest.prototype.open;
  const origSetHeader = XMLHttpRequest.prototype.setRequestHeader;
  const origSend = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function(method, url) {{
    this.__asumiRenewMeta = {{
      url: (() => {{ try {{ return new URL(String(url || ''), location.href).href; }} catch (_) {{ return String(url || ''); }} }})(),
      authHeaders: {{}}
    }};
    return origOpen.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.setRequestHeader = function(k, v) {{
    if (this.__asumiRenewMeta && isAuthKey(k) && v) {{
      const val = String(v).slice(0, 4096);
      this.__asumiRenewMeta.authHeaders[k] = val;
      window.__asumiRenewAuthHeaders[k] = val;
    }}
    return origSetHeader.apply(this, arguments);
  }};
  XMLHttpRequest.prototype.send = function() {{
    const meta = this.__asumiRenewMeta;
    if (meta && matchesTarget(meta.url)) {{
      this.addEventListener('load', () => {{
        try {{
          if (this.status >= 200 && this.status < 300) {{
            const txt = typeof this.responseText === 'string' ? this.responseText : '';
            if (txt && txt.length <= 262144) {{
              window.__asumiRenewCapture = {{
                url: meta.url,
                status: this.status,
                contentType: this.getResponseHeader('content-type') || '',
                body: txt,
                authHeaders: Object.assign({{}}, window.__asumiRenewAuthHeaders, meta.authHeaders)
              }};
            }}
          }}
        }} catch (_) {{}}
      }});
    }}
    return origSend.apply(this, arguments);
  }};
}})();"#
    )
}

fn parse_auth_headers_map(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if !k.trim().is_empty() && !s.trim().is_empty() {
                    out.insert(k.trim().to_string(), s.trim().to_string());
                }
            }
        }
    }
    out
}

fn is_trusted_sso_origin(current_url: &str, cas_login_url: &str) -> bool {
    let Ok(cur) = Url::parse(current_url.trim()) else {
        return false;
    };
    let Some(cur_host) = cur.host_str() else {
        return false;
    };
    if !cas_login_url.trim().is_empty() {
        if let Ok(cas) = Url::parse(cas_login_url.trim()) {
            if let Some(cas_host) = cas.host_str() {
                return cur_host.eq_ignore_ascii_case(cas_host);
            }
        }
    }
    is_sso_login_url(current_url)
}

/// Silently renew an expired SSO / SPA session using a hidden background WebView
/// that shares the persistent WebView cookie store (WKWebsiteDataStore / WebView2).
///
/// * If the hidden WebView captures a fresh 2xx response for `target.url`, persists
///   refreshed cookies + auth headers and returns `Ok(Some(payload))`.
/// * If the hidden WebView settles on the authenticated entry page without intercepting
///   `target.url` (e.g. separate POST endpoint), persists refreshed cookies + auth headers
///   and returns `Ok(None)` so the caller can re-run `curl`.
/// * Strictly never solves or bypasses CAPTCHAs or 2FA challenges.
#[allow(clippy::too_many_arguments)]
fn renew_via_hidden_webview(
    app: &AppHandle,
    target: &CrawlerTarget,
    entry_url: &str,
    cas_login_url: &str,
    username: &str,
    password: Option<&str>,
    username_field: &str,
    password_field: &str,
    dry_run: bool,
) -> Result<Option<RawPayload>, CrawlError> {
    if !dry_run && is_webview_auth_cooling_down(&target.id) {
        return Err(CrawlError::AuthRequired(
            "登录凭证已过期，请点击「更新登录态」在内置浏览器中重新登录一次，或配置统一身份认证账号密码。"
                .to_string(),
        ));
    }
    let parsed_entry = Url::parse(entry_url.trim())
        .map_err(|e| CrawlError::Failed(format!("无法解析续期入口地址：{e}")))?;

    let _bg_guard = BG_WEBVIEW_LOCK.lock();
    let label = format!("crawler-renew-{}", ID_SEQ.fetch_add(1, Ordering::Relaxed));
    let init_script = build_silent_renew_init_script(&target.url);

    let bg_win = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed_entry))
        .title("Asumi Silent Session Renew")
        .inner_size(1200.0, 760.0)
        .visible(false)
        .focused(false)
        .skip_taskbar(true)
        .initialization_script_for_all_frames(&init_script)
        .build()
        .map_err(|e| CrawlError::Failed(format!("无法启动后台会话续期浏览器：{e}")))?;

    let state_js = r#"(() => {
  try {
    const isVis = (el) => {
      if (!el || el.nodeType !== 1) return false;
      const st = window.getComputedStyle(el);
      return st && st.display !== 'none' && st.visibility !== 'hidden' && el.offsetWidth > 0 && el.offsetHeight > 0;
    };
    const pwdInputs = Array.from(document.querySelectorAll('input[type="password"]')).filter(isVis);
    const captchaNodes = Array.from(document.querySelectorAll(
      'input[name*="captcha" i], input[id*="captcha" i], input[name*="verifycode" i], .geetest_widget, .cf-turnstile, .g-recaptcha, .h-captcha, [id*="captcha" i] img'
    )).filter(isVis);
    const bodyTxt = (document.body ? (document.body.innerText || '') : '').slice(0, 6000);
    const hasCaptchaText = /请输入验证码|滑动验证|安全验证|短信验证码|动态口令|二次验证/.test(bodyTxt);
    return JSON.stringify({
      url: location.href,
      readyState: document.readyState,
      hasPasswordInput: pwdInputs.length > 0,
      hasCaptcha: captchaNodes.length > 0 || hasCaptchaText,
      htmlHead: (document.documentElement ? document.documentElement.innerHTML : '').slice(0, 12000),
      capture: window.__asumiRenewCapture || null,
      authHeaders: window.__asumiRenewAuthHeaders || {}
    });
  } catch (_) {
    return '{}';
  }
})()"#;

    let mut deadline = Instant::now() + Duration::from_secs(12);
    let mut attempted_login = false;
    let mut login_seen_at: Option<Instant> = None;
    let mut authed_ready_at: Option<Instant> = None;

    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(400));

        let Some(raw_state) =
            crate::browser_recorder::eval_webview_js_string(&bg_win, state_js, Duration::from_secs(2))
        else {
            continue;
        };
        let Ok(st) = serde_json::from_str::<Value>(&raw_state) else {
            continue;
        };

        // 1. Direct API capture succeeded!
        if let Some(cap) = st.get("capture").filter(|v| v.is_object()) {
            let status = cap.get("status").and_then(|v| v.as_u64()).unwrap_or(200) as u16;
            let body = cap
                .get("body")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let ct = cap
                .get("contentType")
                .and_then(|v| v.as_str())
                .unwrap_or("application/json")
                .to_string();
            let cap_url = cap
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or(&target.url)
                .to_string();
            let payload = RawPayload {
                target_id: target.id.clone(),
                source_url: target.url.clone(),
                final_url: cap_url,
                status_code: status,
                content_type: ct,
                body,
                headers: BTreeMap::new(),
                fetched_at: now_unix(),
                meta: json!({ "renewedByWebview": true }),
            };
            if detect_auth_expired_response(&payload, cas_login_url).is_none() {
                let auth_hdrs = parse_auth_headers_map(cap.get("authHeaders"));
                let session = crate::browser_recorder::export_window_session(
                    &bg_win,
                    &target.url,
                    &auth_hdrs,
                );
                let _ = bg_win.close();
                if !target.id.trim().is_empty() {
                    super::persist_browser_session_full(
                        app,
                        &target.id,
                        &session.cookie_jar_netscape,
                        &session.cookie_header,
                        &session.auth_header,
                    );
                }
                return Ok(Some(payload));
            }
        }

        let cur_url = bg_win
            .url()
            .ok()
            .map(|u| u.to_string())
            .or_else(|| st.get("url").and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_default();
        let ready_state = st
            .get("readyState")
            .and_then(|v| v.as_str())
            .unwrap_or("loading");
        let has_pwd = st
            .get("hasPasswordInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_captcha = st
            .get("hasCaptcha")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let html_head = st.get("htmlHead").and_then(|v| v.as_str()).unwrap_or("");

        let on_login_page = is_sso_login_url(&cur_url)
            || looks_like_cas_login(&cur_url, cas_login_url, html_head)
            || has_pwd;

        if on_login_page {
            authed_ready_at = None;
            if ready_state != "complete" {
                continue;
            }
            if has_captcha || detect_captcha_challenge(html_head).is_some() {
                let _ = bg_win.close();
                if !dry_run {
                    mark_webview_auth_cooldown(&target.id);
                }
                return Err(CrawlError::AuthRequired(
                    "统一身份认证页面要求验证码或二次验证，程序不会自动绕过，请点击「更新登录态」手动完成登录。"
                        .to_string(),
                ));
            }

            let seen_since = *login_seen_at.get_or_insert_with(Instant::now);

            if !attempted_login
                && !username.is_empty()
                && password.is_some()
                && is_trusted_sso_origin(&cur_url, cas_login_url)
            {
                attempted_login = true;
                let u_json = serde_json::to_string(username).unwrap_or_else(|_| "\"\"".to_string());
                let p_json = serde_json::to_string(password.unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_string());
                let uf_json =
                    serde_json::to_string(username_field).unwrap_or_else(|_| "\"username\"".to_string());
                let pf_json =
                    serde_json::to_string(password_field).unwrap_or_else(|_| "\"password\"".to_string());
                let fill_js = format!(
                    r#"(() => {{
  try {{
    const setVal = (el, val) => {{
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
      setter.call(el, val);
      el.dispatchEvent(new Event('input', {{ bubbles: true }}));
      el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    }};
    const uEl = document.querySelector('input[name=' + JSON.stringify({uf_json}) + ']')
      || document.querySelector('#username, input[name="username"], input[name="user"], input[type="text"]');
    const pEl = document.querySelector('input[name=' + JSON.stringify({pf_json}) + ']')
      || document.querySelector('#password, input[type="password"]');
    if (!uEl || !pEl) return 'no-inputs';
    setVal(uEl, {u_json});
    setVal(pEl, {p_json});
    const form = pEl.closest('form') || uEl.closest('form');
    const btn = (form && form.querySelector('button[type="submit"], input[type="submit"], #dl, .login-btn, .submit-btn, button.btn-primary'))
      || document.querySelector('button[type="submit"], input[type="submit"], #dl');
    if (btn) {{ btn.click(); return 'clicked'; }}
    if (form) {{ form.submit(); return 'submitted'; }}
    return 'no-submit';
  }} catch (_) {{ return 'err'; }}
}})()"#
                );
                let _ = crate::browser_recorder::eval_webview_js_string(
                    &bg_win,
                    &fill_js,
                    Duration::from_secs(2),
                );
                login_seen_at = Some(Instant::now());
                deadline = Instant::now() + Duration::from_secs(9);
                continue;
            }

            let wait_limit = if attempted_login {
                Duration::from_millis(4200)
            } else {
                Duration::from_millis(2400)
            };
            if seen_since.elapsed() >= wait_limit {
                let _ = bg_win.close();
                if !dry_run {
                    mark_webview_auth_cooldown(&target.id);
                }
                let msg = if attempted_login {
                    "自动填充统一身份认证凭据后仍停留在登录页（可能密码有误或需要二次验证），请点击「更新登录态」手动登录。"
                } else {
                    "登录凭证已过期，请点击卡片上的「更新登录态」在内置浏览器中重新登录一次，或在编辑中配置统一身份认证账号密码。"
                };
                return Err(CrawlError::AuthRequired(msg.to_string()));
            }
        } else if ready_state == "complete" {
            login_seen_at = None;
            let settled_since = *authed_ready_at.get_or_insert_with(Instant::now);
            if settled_since.elapsed() >= Duration::from_millis(1800) {
                let auth_hdrs = parse_auth_headers_map(st.get("authHeaders"));
                let session = crate::browser_recorder::export_window_session(
                    &bg_win,
                    &target.url,
                    &auth_hdrs,
                );
                let _ = bg_win.close();
                if !target.id.trim().is_empty() {
                    super::persist_browser_session_full(
                        app,
                        &target.id,
                        &session.cookie_jar_netscape,
                        &session.cookie_header,
                        &session.auth_header,
                    );
                }
                return Ok(None);
            }
        }
    }

    // Timeout: still export any refreshed cookies we gathered if we weren't stuck on login
    let auth_hdrs = crate::browser_recorder::eval_webview_js_string(
        &bg_win,
        "JSON.stringify(window.__asumiRenewAuthHeaders || {})",
        Duration::from_secs(1),
    )
    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    .map(|v| parse_auth_headers_map(Some(&v)))
    .unwrap_or_default();
    let final_url = bg_win.url().ok().map(|u| u.to_string()).unwrap_or_default();
    if !is_sso_login_url(&final_url) {
        let session =
            crate::browser_recorder::export_window_session(&bg_win, &target.url, &auth_hdrs);
        let _ = bg_win.close();
        if !target.id.trim().is_empty()
            && (!session.cookie_jar_netscape.is_empty() || !session.auth_header.is_empty())
        {
            super::persist_browser_session_full(
                app,
                &target.id,
                &session.cookie_jar_netscape,
                &session.cookie_header,
                &session.auth_header,
            );
            return Ok(None);
        }
    } else {
        let _ = bg_win.close();
    }

    if !dry_run {
        mark_webview_auth_cooldown(&target.id);
    }
    Err(CrawlError::AuthRequired(
        "登录凭证已过期且后台自动续期超时，请点击「更新登录态」在内置浏览器中重新登录一次。"
            .to_string(),
    ))
}

fn fetch_cas_sso(
    app: &AppHandle,
    target: &CrawlerTarget,
    secrets: &SecretOverride,
    temp_cookie_jar: Option<&Path>,
    dry_run: bool,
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
    let entry_url = infer_entry_url(target);
    let service_url = if entry_url.is_empty() {
        target.url.as_str()
    } else {
        entry_url.as_str()
    };
    let method = params
        .get("method")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("GET");
    let body = params
        .get("body")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let auto_webview_renew = params
        .get("autoWebviewRenew")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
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

    // Step 1: Non-destructive fast HTTP probe with existing cookie jar + Keychain auth headers
    let probe_headers = merge_target_headers(target, secrets);
    let probe = execute_curl_preserving_jar(
        &target.id,
        &target.url,
        method,
        &probe_headers,
        body,
        timeout_secs,
        None,
        Some(jar),
        cas_login_url,
    )
    .map_err(CrawlError::Failed)?;

    let probe_auth_err = detect_auth_expired_response(&probe, cas_login_url);
    if probe_auth_err.is_none() && probe.status_code >= 200 && probe.status_code < 400 {
        return Ok(probe);
    }
    if probe_auth_err.is_none() && probe.status_code >= 400 {
        return Err(CrawlError::Failed(format!(
            "HTTP {} 请求失败（{}）",
            probe.status_code, probe.final_url
        )));
    }

    // Step 2: Silent HTTP SSO ticket renewal via `serviceUrl` using existing SSO cookies in jar
    if service_url != target.url && jar.is_file() {
        let tmp_renew = std::env::temp_dir().join(format!(
            "asumi-sso-renew-{}-{}.cookies",
            std::process::id(),
            ID_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::copy(jar, &tmp_renew);
        set_private_file_mode(&tmp_renew);
        if let Ok(svc_res) = execute_curl(
            &target.id,
            CurlRequest {
                url: service_url,
                method: "GET",
                headers: &[],
                body: None,
                timeout_secs,
                proxy: None,
                cookie_jar: Some(&tmp_renew),
            },
        ) {
            if !looks_like_cas_login(&svc_res.final_url, cas_login_url, &svc_res.body) {
                if let Ok(retried) = execute_curl(
                    &target.id,
                    CurlRequest {
                        url: &target.url,
                        method,
                        headers: &probe_headers,
                        body,
                        timeout_secs,
                        proxy: None,
                        cookie_jar: Some(&tmp_renew),
                    },
                ) {
                    if detect_auth_expired_response(&retried, cas_login_url).is_none()
                        && retried.status_code >= 200
                        && retried.status_code < 400
                    {
                        if std::fs::copy(&tmp_renew, jar).is_ok() {
                            set_private_file_mode(jar);
                        }
                        let _ = std::fs::remove_file(&tmp_renew);
                        return Ok(retried);
                    }
                }
            }
        }
        let _ = std::fs::remove_file(&tmp_renew);
    }

    // Resolve Keychain or draft CAS password
    let raw_password = secrets
        .password
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| keychain_get(&secret_account(&target.id, "password")));

    // Step 3: Pure-HTTP CAS form login (only when username + password are provided AND
    // login HTML does not require unconfigured client-side JS password encryption).
    if !username.is_empty() && raw_password.is_some() {
        let pwd = raw_password.as_deref().unwrap_or("");
        let login_page_opt = if looks_like_cas_login(&probe.final_url, cas_login_url, &probe.body) {
            Some(probe.clone())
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
                    cookie_jar: Some(jar),
                },
            )
            .ok()
        } else {
            None
        };

        if let Some(login_page) = login_page_opt {
            if let Some(captcha_msg) = detect_captcha_challenge(&login_page.body) {
                return Err(CrawlError::AuthRequired(captcha_msg));
            }
            let needs_js_enc = encrypt_script.is_empty() && has_js_password_encryption(&login_page.body);
            if !needs_js_enc {
                let form = extract_cas_form(&login_page.final_url, &login_page.body);
                let final_password = if !encrypt_script.is_empty() {
                    let script_path = PathBuf::from(encrypt_script);
                    let input = json!({
                        "password": pwd,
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
                                CrawlError::Failed(
                                    "密码加密脚本 JSON 输出缺少 encryptedPassword 字段".to_string(),
                                )
                            })?
                    } else {
                        out.trim().to_string()
                    }
                } else {
                    pwd.to_string()
                };

                let mut fields: BTreeMap<String, String> = BTreeMap::new();
                for (k, v) in form.hidden_fields {
                    fields.insert(k, v);
                }
                fields
                    .entry("_eventId".to_string())
                    .or_insert_with(|| "submit".to_string());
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
                if let Ok(login_res) = execute_curl(
                    &target.id,
                    CurlRequest {
                        url: &form.action_url,
                        method: "POST",
                        headers: &post_headers,
                        body: Some(&encoded_body),
                        timeout_secs,
                        proxy: None,
                        cookie_jar: Some(jar),
                    },
                ) {
                    if let Some(captcha_msg) = detect_captcha_challenge(&login_res.body) {
                        return Err(CrawlError::AuthRequired(captcha_msg));
                    }
                    if !looks_like_cas_login(&login_res.final_url, cas_login_url, &login_res.body) {
                        if (login_res.final_url == target.url || service_url == target.url)
                            && method.eq_ignore_ascii_case("GET")
                            && detect_auth_expired_response(&login_res, cas_login_url).is_none()
                            && login_res.status_code >= 200
                            && login_res.status_code < 400
                        {
                            return Ok(login_res);
                        }
                        if let Ok(final_res) = execute_curl_preserving_jar(
                            &target.id,
                            &target.url,
                            method,
                            &probe_headers,
                            body,
                            timeout_secs,
                            None,
                            Some(jar),
                            cas_login_url,
                        ) {
                            if detect_auth_expired_response(&final_res, cas_login_url).is_none()
                                && final_res.status_code >= 200
                                && final_res.status_code < 400
                            {
                                return Ok(final_res);
                            }
                        }
                    }
                }
            }
        }
    }

    // Step 4: Silent persistent-WebView SSO & SPA token renewal
    if auto_webview_renew && temp_cookie_jar.is_none() {
        match renew_via_hidden_webview(
            app,
            target,
            service_url,
            cas_login_url,
            username,
            raw_password.as_deref(),
            username_field,
            password_field,
            dry_run,
        ) {
            Ok(Some(captured)) => return Ok(captured),
            Ok(None) => {
                let refreshed_headers = merge_target_headers(target, secrets);
                let final_res = execute_curl_preserving_jar(
                    &target.id,
                    &target.url,
                    method,
                    &refreshed_headers,
                    body,
                    timeout_secs,
                    None,
                    Some(jar),
                    cas_login_url,
                )
                .map_err(CrawlError::Failed)?;
                if let Some(auth_err) = detect_auth_expired_response(&final_res, cas_login_url) {
                    return Err(CrawlError::AuthRequired(format!(
                        "{auth_err}（已尝试静默续期仍未恢复，请点击「更新登录态」在内置浏览器中重新登录）"
                    )));
                }
                if final_res.status_code >= 400 {
                    return Err(CrawlError::Failed(format!(
                        "HTTP {} 请求失败",
                        final_res.status_code
                    )));
                }
                return Ok(final_res);
            }
            Err(err) => return Err(err),
        }
    }

    Err(CrawlError::AuthRequired(probe_auth_err.unwrap_or_else(|| {
        "统一身份认证会话已过期，请点击「更新登录态」重新登录，或在编辑中配置账号密码。"
            .to_string()
    })))
}

// ─────────────────────────────────────────────────────────────────────────────
// Webhook Queue & Inbound Handler
// ─────────────────────────────────────────────────────────────────────────────

pub(super) fn webhook_queue_path(app: &AppHandle, target_id: &str) -> PathBuf {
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

pub(super) fn run_external_script(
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
            let py = crate::paths::resolve_python_bin("");
            let mut c = Command::new(py);
            c.arg(entry_path);
            c
        }
        "js" | "mjs" | "cjs" => {
            let mut c = Command::new("node");
            c.arg(entry_path);
            c
        }
        #[cfg(target_os = "windows")]
        "ps1" => {
            let mut c = crate::paths::powershell_command();
            c.args(["-ExecutionPolicy", "Bypass", "-File"]).arg(entry_path);
            c
        }
        #[cfg(target_os = "windows")]
        "bat" | "cmd" => {
            let mut c = Command::new("cmd.exe");
            c.arg("/C").arg(entry_path);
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

pub(super) fn run_fetcher(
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
            let headers = merge_target_headers(target, secrets);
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
            let raw = execute_curl_preserving_jar(
                &target.id,
                &target.url,
                method,
                &headers,
                body,
                timeout,
                proxy,
                cookie_jar,
                "",
            )
            .map_err(CrawlError::Failed)?;

            if let Some(auth_err) = detect_auth_expired_response(&raw, "") {
                if use_jar && temp_cookie_jar.is_none() {
                    let entry_url = infer_entry_url(target);
                    if !entry_url.is_empty() {
                        match renew_via_hidden_webview(
                            app,
                            target,
                            &entry_url,
                            "",
                            "",
                            None,
                            "username",
                            "password",
                            dry_run,
                        ) {
                            Ok(Some(captured)) => return Ok((captured, None)),
                            Ok(None) => {
                                let refreshed_headers = merge_target_headers(target, secrets);
                                let retried = execute_curl_preserving_jar(
                                    &target.id,
                                    &target.url,
                                    method,
                                    &refreshed_headers,
                                    body,
                                    timeout,
                                    proxy,
                                    cookie_jar,
                                    "",
                                )
                                .map_err(CrawlError::Failed)?;
                                if let Some(err2) = detect_auth_expired_response(&retried, "") {
                                    return Err(CrawlError::AuthRequired(err2));
                                }
                                if retried.status_code >= 400 {
                                    return Err(CrawlError::Failed(format!(
                                        "HTTP {} 请求失败",
                                        retried.status_code
                                    )));
                                }
                                return Ok((retried, None));
                            }
                            Err(_) => {}
                        }
                    }
                }
                return Err(CrawlError::AuthRequired(auth_err));
            }
            if raw.status_code >= 400 {
                return Err(CrawlError::Failed(format!(
                    "HTTP {} 请求失败（{}）",
                    raw.status_code, raw.final_url
                )));
            }
            Ok((raw, None))
        }
        "builtin:webview_dom" => {
            let raw = fetch_webview_dom(app, target)?;
            Ok((raw, None))
        }
        "builtin:cas_sso" => {
            let raw = fetch_cas_sso(app, target, secrets, temp_cookie_jar, dry_run)?;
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

//! Crawler fetchers: HTTP/curl, CAS SSO, inbound Webhook queue, hidden WebView DOM, and external scripts.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use dom_query::{Document, Matcher};
use regex::Regex;
use serde_json::{json, Value};
use tauri::{AppHandle, WebviewUrl, WebviewWindowBuilder};
use url::Url;

use super::processors::{parse_script_items, run_processors};
use super::types::*;
use super::{ingest_items_and_notify, update_target_status_error, update_target_status_success};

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
pub(super) struct CasFormInfo {
    pub(super) action_url: String,
    pub(super) hidden_fields: Vec<(String, String)>,
    pub(super) salt: String,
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

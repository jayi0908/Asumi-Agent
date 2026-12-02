//! WebDAV / 坚果云 (Nutstore) cloud sync & local `.tar.gz` backup/restore.
//!
//! Inspired by Cherry Studio's `WebDav.ts`, `NutstoreService.ts`, and
//! `BackupManager`, implemented natively in Rust with zero Node runtime:
//! * Password stored securely in macOS Keychain (`com.asumi.agent.webdav`)
//! * `curl --config` (`0600` temp file) so credentials never leak into `ps` argv
//! * `quick-xml` `207 Multi-Status` PROPFIND parser with `max_backups` rotation
//! * Path-traversal & symlink verification before extracting any `.tar.gz` archive
//! * Live runtime reload after restore via `prefs::apply_runtime_settings`

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Local;
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager};

use crate::{crawler, keychain, paths, prefs, settings};

const WEBDAV_SERVICE: &str = "com.asumi.agent.webdav";
const WEBDAV_ACCOUNT: &str = "default";
const BACKUP_PREFIX: &str = "asumi-backup-";
const BACKUP_EXT: &str = ".tar.gz";

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_AUTO_BACKUP_AT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteBackupEntry {
    pub file_name: String,
    pub size_bytes: u64,
    pub last_modified: String,
}

#[derive(Debug, Clone)]
struct WebDavConn {
    base_url: String,
    remote_path: String,
    user: String,
    password: String,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn next_temp_path(label: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("asumi-{label}-{}-{seq}", std::process::id()))
}

fn set_private_mode(path: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn memory_file_path() -> Option<PathBuf> {
    let home = paths::home_dir()?;
    let dshu = home.join(".dsh-uncensored").join("asumi-memory.md");
    if dshu.is_file() || home.join(".dsh-uncensored").is_dir() {
        return Some(dshu);
    }
    Some(home.join(".dsh").join("asumi-memory.md"))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<usize, String> {
    let mut count = 0usize;
    std::fs::create_dir_all(dst)
        .map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    let entries = std::fs::read_dir(src)
        .map_err(|e| format!("无法读取目录 {}：{e}", src.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".DS_Store" || name_str.starts_with('.') {
            continue;
        }
        let target = dst.join(&name);
        if p.is_dir() {
            count += copy_dir_recursive(&p, &target)?;
        } else if p.is_file() {
            std::fs::copy(&p, &target)
                .map_err(|e| format!("复制文件失败 {}：{e}", p.display()))?;
            count += 1;
        }
    }
    Ok(count)
}

/// Build a `.tar.gz` archive containing Asumi's settings, Quick Chat sessions,
/// companion memory, music listening notes, crawler targets & custom components,
/// and optionally custom theme wallpapers.
pub fn create_backup_archive(app: &AppHandle, out_tar_gz: &Path) -> Result<Value, String> {
    let cfg_dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("无法定位应用配置目录：{e}"))?;
    let shell = settings::get();

    let stage = next_temp_path("backup-stage");
    let stage_cfg = stage.join("config");
    let stage_mem = stage.join("memory");
    std::fs::create_dir_all(&stage_cfg).map_err(|e| format!("创建临时备份目录失败：{e}"))?;

    let mut included: Vec<String> = Vec::new();
    for file_name in [
        "shell-settings.json",
        "quick-chat-sessions.json",
        "music-memory.json",
        "crawler-targets.json",
    ] {
        let src = cfg_dir.join(file_name);
        if src.is_file() {
            std::fs::copy(&src, stage_cfg.join(file_name))
                .map_err(|e| format!("复制 {file_name} 失败：{e}"))?;
            included.push(format!("config/{file_name}"));
        }
    }

    let comp_dir = cfg_dir.join("crawler-components");
    if comp_dir.is_dir() {
        let n = copy_dir_recursive(&comp_dir, &stage_cfg.join("crawler-components"))?;
        if n > 0 {
            included.push(format!("config/crawler-components/ ({n} files)"));
        }
    }

    if shell.backup_include_wallpapers {
        let bg_dir = cfg_dir.join("backgrounds");
        if bg_dir.is_dir() {
            let n = copy_dir_recursive(&bg_dir, &stage_cfg.join("backgrounds"))?;
            if n > 0 {
                included.push(format!("config/backgrounds/ ({n} files)"));
            }
        }
    }

    if let Some(mem_path) = memory_file_path() {
        if mem_path.is_file() {
            std::fs::create_dir_all(&stage_mem)
                .map_err(|e| format!("创建记忆备份目录失败：{e}"))?;
            std::fs::copy(&mem_path, stage_mem.join("asumi-memory.md"))
                .map_err(|e| format!("复制跨会话记忆失败：{e}"))?;
            included.push("memory/asumi-memory.md".to_string());
        }
    }

    let manifest = json!({
        "version": 1,
        "appVersion": env!("CARGO_PKG_VERSION"),
        "createdAt": now_unix(),
        "included": included,
    });
    std::fs::write(
        stage.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_string()),
    )
    .map_err(|e| format!("写入备份清单失败：{e}"))?;

    if let Some(parent) = out_tar_gz.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let out = Command::new("/usr/bin/tar")
        .arg("-czf")
        .arg(out_tar_gz)
        .arg("-C")
        .arg(&stage)
        .arg(".")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法执行 tar 打包：{e}"))?;
    let _ = std::fs::remove_dir_all(&stage);

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(format!("生成备份压缩包失败：{err}"));
    }

    let size_bytes = std::fs::metadata(out_tar_gz).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "ok": true,
        "path": out_tar_gz.to_string_lossy(),
        "sizeBytes": size_bytes,
        "included": included,
    }))
}

fn validate_tar_listing(verbose_listing: &str) -> Result<(), String> {
    let mut has_entries = false;
    for line in verbose_listing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        has_entries = true;
        // Reject symlinks ('l') and hardlinks ('h') in `tar -tvzf` mode column.
        if trimmed.starts_with('l') || trimmed.starts_with('h') {
            return Err("备份包包含不安全的符号链接或硬链接，已拒绝恢复。".to_string());
        }
        if let Some(path_part) = trimmed.split_whitespace().last() {
            let clean = path_part.trim_start_matches("./");
            if path_part.starts_with('/')
                || clean.split('/').any(|seg| seg == "..")
            {
                return Err(format!("备份包包含非法路径 `{path_part}`，已拒绝恢复。"));
            }
        }
    }
    if !has_entries {
        return Err("备份压缩包为空或格式无效。".to_string());
    }
    Ok(())
}

/// Safely verify and restore an Asumi `.tar.gz` backup archive, then live-reload
/// settings, crawler targets, pet appearance, wallpapers, hotkeys, and Quick Chat.
pub fn restore_backup_archive(app: &AppHandle, archive_path: &Path) -> Result<Value, String> {
    if !archive_path.is_file() {
        return Err(format!("备份文件不存在：{}", archive_path.display()));
    }

    let list_out = Command::new("/usr/bin/tar")
        .arg("-tvzf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法校验备份包：{e}"))?;
    if !list_out.status.success() {
        return Err("无法读取备份包内容（请确认是合法的 .tar.gz 备份文件）".to_string());
    }
    validate_tar_listing(&String::from_utf8_lossy(&list_out.stdout))?;

    let stage = next_temp_path("restore-stage");
    std::fs::create_dir_all(&stage).map_err(|e| format!("创建临时解压目录失败：{e}"))?;

    let extract_out = Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(&stage)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("解压备份包失败：{e}"))?;
    if !extract_out.status.success() {
        let _ = std::fs::remove_dir_all(&stage);
        let err = String::from_utf8_lossy(&extract_out.stderr).trim().to_string();
        return Err(format!("解压备份包失败：{err}"));
    }

    let manifest_text = std::fs::read_to_string(stage.join("manifest.json")).map_err(|_| {
        let _ = std::fs::remove_dir_all(&stage);
        "备份包缺少 manifest.json，不是有效的 Asumi 备份文件。".to_string()
    })?;
    let manifest: Value = serde_json::from_str(&manifest_text).map_err(|e| {
        let _ = std::fs::remove_dir_all(&stage);
        format!("备份清单格式错误：{e}")
    })?;
    if manifest.get("version").and_then(|v| v.as_u64()) != Some(1) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err("不支持的备份清单版本。".to_string());
    }

    let cfg_dir = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("无法定位应用配置目录：{e}"))?;
    let _ = std::fs::create_dir_all(&cfg_dir);

    let prev_settings = settings::get();
    let mut restored: Vec<String> = Vec::new();
    let stage_cfg = stage.join("config");

    for file_name in [
        "shell-settings.json",
        "quick-chat-sessions.json",
        "music-memory.json",
        "crawler-targets.json",
    ] {
        let src = stage_cfg.join(file_name);
        if src.is_file() {
            if file_name == "shell-settings.json" {
                // Preserve current machine's WebDAV connection if the restored backup had none.
                if let Ok(raw) = std::fs::read_to_string(&src) {
                    if let Ok(mut parsed) = serde_json::from_str::<settings::ShellSettings>(&raw) {
                        if parsed.webdav_url.trim().is_empty() && !prev_settings.webdav_url.is_empty() {
                            parsed.webdav_url = prev_settings.webdav_url.clone();
                            parsed.webdav_user = prev_settings.webdav_user.clone();
                            parsed.webdav_path = prev_settings.webdav_path.clone();
                        }
                        settings::put(app, parsed);
                        restored.push(file_name.to_string());
                        continue;
                    }
                }
            }
            std::fs::copy(&src, cfg_dir.join(file_name))
                .map_err(|e| format!("恢复 {file_name} 失败：{e}"))?;
            restored.push(file_name.to_string());
        }
    }

    let stage_comps = stage_cfg.join("crawler-components");
    if stage_comps.is_dir() {
        let n = copy_dir_recursive(&stage_comps, &cfg_dir.join("crawler-components"))?;
        if n > 0 {
            restored.push(format!("crawler-components ({n} files)"));
        }
    }

    let stage_bgs = stage_cfg.join("backgrounds");
    if stage_bgs.is_dir() {
        let n = copy_dir_recursive(&stage_bgs, &cfg_dir.join("backgrounds"))?;
        if n > 0 {
            restored.push(format!("backgrounds ({n} files)"));
        }
    }

    let stage_mem = stage.join("memory").join("asumi-memory.md");
    if stage_mem.is_file() {
        if let Some(mem_dest) = memory_file_path() {
            if let Some(parent) = mem_dest.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::copy(&stage_mem, &mem_dest)
                .map_err(|e| format!("恢复跨会话记忆失败：{e}"))?;
            restored.push("asumi-memory.md".to_string());
        }
    }

    let _ = std::fs::remove_dir_all(&stage);

    // Live-reload settings & subsystems so restored state takes effect immediately.
    let loaded = settings::load(app);
    crawler::init(app);
    prefs::apply_runtime_settings(app, &loaded);

    Ok(json!({
        "ok": true,
        "restored": restored,
        "settings": loaded,
    }))
}

fn resolve_webdav_conn(
    url_override: Option<String>,
    user_override: Option<String>,
    pass_override: Option<String>,
    path_override: Option<String>,
) -> Result<WebDavConn, String> {
    let s = settings::get();
    let base_url = url_override
        .unwrap_or(s.webdav_url)
        .trim()
        .trim_end_matches('/')
        .to_string();
    if base_url.is_empty() {
        return Err("请先填写 WebDAV 服务器地址（如坚果云 https://dav.jianguoyun.com/dav/）。".to_string());
    }
    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return Err("WebDAV 服务器地址需以 https:// 或 http:// 开头。".to_string());
    }
    let user = user_override.unwrap_or(s.webdav_user).trim().to_string();
    if user.is_empty() {
        return Err("请填写 WebDAV 账号 / 邮箱。".to_string());
    }
    let password = pass_override
        .filter(|p| !p.is_empty())
        .or_else(|| keychain::get(WEBDAV_SERVICE, WEBDAV_ACCOUNT))
        .unwrap_or_default();
    if password.is_empty() {
        return Err("请填写 WebDAV 应用密码并保存。".to_string());
    }
    let raw_path = path_override.unwrap_or(s.webdav_path).trim().to_string();
    let remote_path = if raw_path.is_empty() || raw_path == "/" {
        "/Asumi-Agent".to_string()
    } else if raw_path.starts_with('/') {
        raw_path.trim_end_matches('/').to_string()
    } else {
        format!("/{}", raw_path.trim_end_matches('/'))
    };
    Ok(WebDavConn {
        base_url,
        remote_path,
        user,
        password,
    })
}

fn escape_curl_config_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_curl_auth_config(user: &str, pass: &str) -> Result<PathBuf, String> {
    let cfg = next_temp_path("dav-cfg");
    let line = format!(
        "user = \"{}:{}\"\n",
        escape_curl_config_str(user),
        escape_curl_config_str(pass)
    );
    std::fs::write(&cfg, line).map_err(|e| format!("无法写入临时认证配置：{e}"))?;
    set_private_mode(&cfg);
    Ok(cfg)
}

fn webdav_request(
    conn: &WebDavConn,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body_text: Option<&str>,
    upload_file: Option<&Path>,
    download_file: Option<&Path>,
    timeout_secs: u64,
) -> Result<(u16, String), String> {
    let cfg_path = write_curl_auth_config(&conn.user, &conn.password)?;
    let out_body = next_temp_path("dav-body");
    let timeout_str = timeout_secs.to_string();

    let mut cmd = Command::new("/usr/bin/curl");
    cmd.args([
        "-sS",
        "--max-time",
        &timeout_str,
        "--config",
    ])
    .arg(&cfg_path)
    .arg("-X")
    .arg(method);

    for (k, v) in headers {
        cmd.arg("-H").arg(format!("{k}: {v}"));
    }
    if let Some(txt) = body_text {
        cmd.arg("--data-binary").arg(txt);
    }
    if let Some(up) = upload_file {
        cmd.arg("-T").arg(up);
    }
    if let Some(dl) = download_file {
        cmd.arg("-o").arg(dl);
    } else {
        cmd.arg("-o").arg(&out_body);
    }
    cmd.args(["-w", "%{http_code}"])
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let res = cmd.output();
    let _ = std::fs::remove_file(&cfg_path);

    let out = match res {
        Ok(o) => o,
        Err(e) => {
            let _ = std::fs::remove_file(&out_body);
            return Err(format!("无法启动 curl：{e}"));
        }
    };

    let status_code = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u16>()
        .unwrap_or(0);
    let body = if download_file.is_some() {
        String::new()
    } else {
        std::fs::read_to_string(&out_body).unwrap_or_default()
    };
    let _ = std::fs::remove_file(&out_body);

    if !out.status.success() && status_code == 0 {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "WebDAV 网络连接失败，请检查服务器地址与网络环境。".to_string()
        } else {
            format!("WebDAV 网络请求失败：{err}")
        });
    }

    if status_code == 401 {
        return Err(
            "WebDAV 认证失败（HTTP 401）：请检查账号与密码；若使用坚果云，请在「坚果云网页版 → 账户信息 → 安全选项」中生成第三方应用密码。"
                .to_string(),
        );
    }
    if status_code == 403 {
        return Err(
            "WebDAV 拒绝访问（HTTP 403）：请检查远端目录权限或坚果云应用目录配置。".to_string(),
        );
    }
    Ok((status_code, body))
}

fn ensure_remote_dir(conn: &WebDavConn) -> Result<String, String> {
    let mut current = conn.base_url.clone();
    for seg in conn.remote_path.split('/').filter(|s| !s.is_empty()) {
        current.push('/');
        current.push_str(seg);
        let dir_url = format!("{current}/");
        let (code, _) = webdav_request(
            conn,
            "PROPFIND",
            &dir_url,
            &[("Depth", "0")],
            None,
            None,
            None,
            20,
        )?;
        if code == 404 || code == 409 {
            let (mk_code, _) = webdav_request(
                conn,
                "MKCOL",
                &dir_url,
                &[],
                None,
                None,
                None,
                20,
            )?;
            if !(200..=299).contains(&mk_code) && mk_code != 405 {
                return Err(format!(
                    "无法在 WebDAV 创建目录 `{dir_url}`（HTTP {mk_code}）"
                ));
            }
        } else if !(200..=299).contains(&code) {
            return Err(format!(
                "无法访问 WebDAV 目录 `{dir_url}`（HTTP {code}）"
            ));
        }
    }
    Ok(format!("{current}/"))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Parse a WebDAV `207 Multi-Status` XML response (`Depth: 1`) into sorted
/// `asumi-backup-*.tar.gz` entries (newest first).
fn parse_propfind_backups(xml: &str) -> Vec<RemoteBackupEntry> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().allow_dangling_amp = true;

    let mut entries: Vec<RemoteBackupEntry> = Vec::new();
    let mut in_response = false;
    let mut is_collection = false;
    let mut current_tag = String::new();
    let mut buf = String::new();

    let mut href = String::new();
    let mut display_name = String::new();
    let mut last_modified = String::new();
    let mut size_bytes: u64 = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "response" {
                    in_response = true;
                    is_collection = false;
                    href.clear();
                    display_name.clear();
                    last_modified.clear();
                    size_bytes = 0;
                } else if in_response {
                    if name == "collection" {
                        is_collection = true;
                    }
                    current_tag = name;
                    buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_response {
                    let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                    if name == "collection" {
                        is_collection = true;
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_response && !current_tag.is_empty() {
                    if let Ok(s) = t.xml_content() {
                        buf.push_str(&s);
                    } else {
                        buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if in_response {
                    if name == "response" {
                        in_response = false;
                        if !is_collection {
                            let from_href = href
                                .trim_end_matches('/')
                                .rsplit('/')
                                .next()
                                .map(percent_decode)
                                .unwrap_or_default();
                            let candidate = if display_name.starts_with(BACKUP_PREFIX)
                                && display_name.ends_with(BACKUP_EXT)
                            {
                                display_name.clone()
                            } else {
                                from_href
                            };
                            if candidate.starts_with(BACKUP_PREFIX)
                                && candidate.ends_with(BACKUP_EXT)
                                && !candidate.contains('/')
                                && !candidate.contains("..")
                            {
                                entries.push(RemoteBackupEntry {
                                    file_name: candidate,
                                    size_bytes,
                                    last_modified: last_modified.clone(),
                                });
                            }
                        }
                    } else if name == current_tag {
                        let val = buf.trim().to_string();
                        match name.as_str() {
                            "href" => href = val,
                            "displayname" => display_name = val,
                            "getlastmodified" => last_modified = val,
                            "getcontentlength" => {
                                size_bytes = val.parse::<u64>().unwrap_or(0);
                            }
                            _ => {}
                        }
                        current_tag.clear();
                        buf.clear();
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    entries.sort_by(|a, b| b.file_name.cmp(&a.file_name));
    entries
}

fn list_remote_backups(conn: &WebDavConn) -> Result<Vec<RemoteBackupEntry>, String> {
    let dir_url = ensure_remote_dir(conn)?;
    let propfind_body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:">
  <d:prop>
    <d:displayname/>
    <d:resourcetype/>
    <d:getlastmodified/>
    <d:getcontentlength/>
  </d:prop>
</d:propfind>"#;
    let (code, xml) = webdav_request(
        conn,
        "PROPFIND",
        &dir_url,
        &[("Depth", "1"), ("Content-Type", "application/xml; charset=utf-8")],
        Some(propfind_body),
        None,
        None,
        25,
    )?;
    if !(200..=299).contains(&code) {
        return Err(format!("读取 WebDAV 备份列表失败（HTTP {code}）"));
    }
    Ok(parse_propfind_backups(&xml))
}

fn run_webdav_backup_sync(app: &AppHandle) -> Result<Value, String> {
    let conn = resolve_webdav_conn(None, None, None, None)?;
    let dir_url = ensure_remote_dir(&conn)?;

    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let file_name = format!("{BACKUP_PREFIX}{stamp}{BACKUP_EXT}");
    let tmp_archive = next_temp_path("dav-upload").with_extension("tar.gz");
    let built = create_backup_archive(app, &tmp_archive)?;

    let upload_url = format!("{dir_url}{file_name}");
    let upload_res = webdav_request(
        &conn,
        "PUT",
        &upload_url,
        &[("Content-Type", "application/gzip")],
        None,
        Some(&tmp_archive),
        None,
        90,
    );
    let _ = std::fs::remove_file(&tmp_archive);

    let (code, _) = upload_res?;
    if !(200..=299).contains(&code) {
        return Err(format!("上传备份到 WebDAV 失败（HTTP {code}）"));
    }

    LAST_AUTO_BACKUP_AT.store(now_unix(), Ordering::Relaxed);

    // Enforce retention limit (`webdav_max_backups`), deleting oldest excess archives.
    let max_keep = settings::get().webdav_max_backups as usize;
    let mut backups = list_remote_backups(&conn).unwrap_or_default();
    if max_keep > 0 && backups.len() > max_keep {
        for stale in backups.drain(max_keep..) {
            let del_url = format!("{dir_url}{}", stale.file_name);
            let _ = webdav_request(&conn, "DELETE", &del_url, &[], None, None, None, 20);
        }
    }

    Ok(json!({
        "ok": true,
        "fileName": file_name,
        "sizeBytes": built.get("sizeBytes").and_then(|v| v.as_u64()).unwrap_or(0),
        "included": built.get("included").cloned().unwrap_or_else(|| json!([])),
        "backups": backups,
    }))
}

#[tauri::command]
pub fn backup_status() -> Value {
    json!({
        "hasPassword": keychain::get(WEBDAV_SERVICE, WEBDAV_ACCOUNT).is_some(),
        "lastAutoBackupAt": LAST_AUTO_BACKUP_AT.load(Ordering::Relaxed),
    })
}

#[tauri::command]
pub fn backup_set_password(password: String, clear: Option<bool>) -> Result<Value, String> {
    if clear.unwrap_or(false) || password.is_empty() {
        keychain::delete(WEBDAV_SERVICE, WEBDAV_ACCOUNT);
        return Ok(json!({ "ok": true, "hasPassword": false }));
    }
    keychain::set(WEBDAV_SERVICE, WEBDAV_ACCOUNT, &password)?;
    Ok(json!({ "ok": true, "hasPassword": true }))
}

#[tauri::command]
pub async fn backup_webdav_test(
    url: Option<String>,
    user: Option<String>,
    password: Option<String>,
    remote_path: Option<String>,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = resolve_webdav_conn(url, user, password, remote_path)?;
        let backups = list_remote_backups(&conn)?;
        Ok(json!({
            "ok": true,
            "count": backups.len(),
            "backups": backups,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn backup_webdav_list() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = resolve_webdav_conn(None, None, None, None)?;
        let backups = list_remote_backups(&conn)?;
        Ok(json!({ "ok": true, "backups": backups }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn backup_webdav_now(app: AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || run_webdav_backup_sync(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn backup_webdav_restore(app: AppHandle, file_name: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let clean = file_name.trim();
        if !clean.starts_with(BACKUP_PREFIX)
            || !clean.ends_with(BACKUP_EXT)
            || clean.contains('/')
            || clean.contains('\\')
            || clean.contains("..")
        {
            return Err("非法的备份文件名。".to_string());
        }
        let conn = resolve_webdav_conn(None, None, None, None)?;
        let dir_url = ensure_remote_dir(&conn)?;
        let dl_url = format!("{dir_url}{clean}");
        let tmp_archive = next_temp_path("dav-download").with_extension("tar.gz");
        let (code, _) = webdav_request(
            &conn,
            "GET",
            &dl_url,
            &[],
            None,
            None,
            Some(&tmp_archive),
            90,
        )?;
        if !(200..=299).contains(&code) {
            let _ = std::fs::remove_file(&tmp_archive);
            return Err(format!("从 WebDAV 下载备份失败（HTTP {code}）"));
        }
        let res = restore_backup_archive(&app, &tmp_archive);
        let _ = std::fs::remove_file(&tmp_archive);
        res
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn backup_webdav_delete(file_name: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let clean = file_name.trim();
        if !clean.starts_with(BACKUP_PREFIX)
            || !clean.ends_with(BACKUP_EXT)
            || clean.contains('/')
            || clean.contains('\\')
            || clean.contains("..")
        {
            return Err("非法的备份文件名。".to_string());
        }
        let conn = resolve_webdav_conn(None, None, None, None)?;
        let dir_url = ensure_remote_dir(&conn)?;
        let del_url = format!("{dir_url}{clean}");
        let (code, _) = webdav_request(&conn, "DELETE", &del_url, &[], None, None, None, 25)?;
        if !(200..=299).contains(&code) && code != 404 {
            return Err(format!("删除云端备份失败（HTTP {code}）"));
        }
        let backups = list_remote_backups(&conn).unwrap_or_default();
        Ok(json!({ "ok": true, "backups": backups }))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn backup_export_local(app: AppHandle) -> Result<Value, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        return Err("本地文件保存弹窗目前仅支持 macOS".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let default_name = format!("{BACKUP_PREFIX}{}{BACKUP_EXT}", Local::now().format("%Y%m%d-%H%M%S"));
            let script = format!(
                r#"POSIX path of (choose file name with prompt "导出 Asumi 备份包" default name "{default_name}")"#
            );
            let out = Command::new("/usr/bin/osascript")
                .args(["-e", &script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("无法打开保存窗口：{e}"))?;
            if !out.status.success() {
                return Ok(json!({ "ok": false, "cancelled": true }));
            }
            let raw_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if raw_path.is_empty() {
                return Ok(json!({ "ok": false, "cancelled": true }));
            }
            let dest = if raw_path.ends_with(".tar.gz") || raw_path.ends_with(".tgz") {
                PathBuf::from(raw_path)
            } else {
                PathBuf::from(format!("{raw_path}.tar.gz"))
            };
            create_backup_archive(&app, &dest)
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[tauri::command]
pub async fn backup_import_local(app: AppHandle) -> Result<Value, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        return Err("本地文件选择弹窗目前仅支持 macOS".to_string());
    }
    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(move || {
            let script = r#"POSIX path of (choose file with prompt "选择要恢复的 Asumi 备份包（.tar.gz）")"#;
            let out = Command::new("/usr/bin/osascript")
                .args(["-e", script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| format!("无法打开文件选择窗口：{e}"))?;
            if !out.status.success() {
                return Ok(json!({ "ok": false, "cancelled": true }));
            }
            let raw_path = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if raw_path.is_empty() {
                return Ok(json!({ "ok": false, "cancelled": true }));
            }
            restore_backup_archive(&app, Path::new(&raw_path))
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

/// Lightweight background timer that periodically uploads a WebDAV backup when
/// `webdav_auto_interval_mins > 0` and WebDAV credentials are configured.
pub fn spawn_auto_backup(app: AppHandle) {
    std::thread::spawn(move || {
        let mut last_run = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(60));
            let s = settings::get();
            if s.webdav_auto_interval_mins == 0
                || s.webdav_url.trim().is_empty()
                || s.webdav_user.trim().is_empty()
            {
                continue;
            }
            let interval = Duration::from_secs(s.webdav_auto_interval_mins.saturating_mul(60));
            if last_run.elapsed() < interval {
                continue;
            }
            last_run = Instant::now();
            if let Err(err) = run_webdav_backup_sync(&app) {
                eprintln!("[asumi] scheduled WebDAV backup skipped/failed: {err}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_propfind_xml_with_different_namespaces_and_filters_dirs() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/Asumi-Agent/</D:href>
    <D:propstat>
      <D:prop>
        <D:displayname>Asumi-Agent</D:displayname>
        <D:resourcetype><D:collection/></D:resourcetype>
      </D:prop>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/Asumi-Agent/asumi-backup-20261201-090000.tar.gz</D:href>
    <D:propstat>
      <D:prop>
        <D:displayname>asumi-backup-20261201-090000.tar.gz</D:displayname>
        <D:resourcetype/>
        <D:getlastmodified>Tue, 01 Dec 2026 01:00:00 GMT</D:getlastmodified>
        <D:getcontentlength>12345</D:getcontentlength>
      </D:prop>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/Asumi-Agent/asumi-backup-20261203-010000.tar.gz</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype/>
        <D:getlastmodified>Thu, 03 Dec 2026 01:00:00 GMT</D:getlastmodified>
        <D:getcontentlength>54321</D:getcontentlength>
      </D:prop>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/Asumi-Agent/unrelated.txt</D:href>
    <D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat>
  </D:response>
</D:multistatus>"#;
        let list = parse_propfind_backups(xml);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].file_name, "asumi-backup-20261203-010000.tar.gz");
        assert_eq!(list[0].size_bytes, 54321);
        assert_eq!(list[1].file_name, "asumi-backup-20261201-090000.tar.gz");
        assert_eq!(list[1].size_bytes, 12345);
    }

    #[test]
    fn rejects_unsafe_tar_entries() {
        assert!(validate_tar_listing("-rw-r--r-- 0 user staff 120 Dec 3 01:00 ./manifest.json\n").is_ok());
        assert!(validate_tar_listing("lrwxr-xr-x 0 user staff 0 Dec 3 01:00 ./evil -> /etc/passwd\n").is_err());
        assert!(validate_tar_listing("-rw-r--r-- 0 user staff 120 Dec 3 01:00 ../outside.json\n").is_err());
        assert!(validate_tar_listing("-rw-r--r-- 0 user staff 120 Dec 3 01:00 /etc/hosts\n").is_err());
    }
}

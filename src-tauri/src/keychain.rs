//! Shared macOS Keychain credential store helper.
//!
//! Used by both `crawler` (`com.asumi.agent.crawler`) and `backup`
//! (`com.asumi.agent.webdav`) so sensitive passwords and tokens never get
//! written to plaintext JSON files.

#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

#[cfg(target_os = "macos")]
pub fn set(service: &str, account: &str, value: &str) -> Result<(), String> {
    let out = Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            service,
            "-a",
            account,
            "-w",
            value,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法访问 macOS 钥匙串：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("写入钥匙串失败：{err}"))
    }
}

#[cfg(not(target_os = "macos"))]
pub fn set(_service: &str, _account: &str, _value: &str) -> Result<(), String> {
    Err("钥匙串存储仅支持 macOS".to_string())
}

#[cfg(target_os = "macos")]
pub fn get(service: &str, account: &str) -> Option<String> {
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn get(_service: &str, _account: &str) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
pub fn delete(service: &str, account: &str) {
    let _ = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .output();
}

#[cfg(not(target_os = "macos"))]
pub fn delete(_service: &str, _account: &str) {}

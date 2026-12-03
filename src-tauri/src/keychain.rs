//! Shared OS credential store helper.
//!
//! * macOS: Keychain Services (`/usr/bin/security`)
//! * Windows: Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`)
//!
//! Used by both `crawler` (`com.asumi.agent.crawler`) and `backup`
//! (`com.asumi.agent.webdav`) so sensitive passwords and tokens never get
//! written to plaintext JSON files.

#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

#[cfg(target_os = "windows")]
fn win_target_wide(service: &str, account: &str) -> Vec<u16> {
    format!("{service}:{account}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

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

#[cfg(target_os = "windows")]
pub fn set(service: &str, account: &str, value: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::{
        CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
    };

    let mut target = win_target_wide(service, account);
    let mut user: Vec<u16> = account.encode_utf16().chain(std::iter::once(0)).collect();
    let mut blob = value.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Flags: 0,
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        Comment: std::ptr::null_mut(),
        LastWritten: unsafe { std::mem::zeroed() },
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: if blob.is_empty() {
            std::ptr::null_mut()
        } else {
            blob.as_mut_ptr()
        },
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: std::ptr::null_mut(),
        UserName: user.as_mut_ptr(),
    };
    let ok = unsafe { CredWriteW(&cred, 0) };
    if ok != 0 {
        Ok(())
    } else {
        Err(format!(
            "写入 Windows 凭据管理器失败：{}",
            std::io::Error::last_os_error()
        ))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn set(_service: &str, _account: &str, _value: &str) -> Result<(), String> {
    Err("钥匙串存储暂不支持当前平台".to_string())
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

#[cfg(target_os = "windows")]
pub fn get(service: &str, account: &str) -> Option<String> {
    use windows_sys::Win32::Security::Credentials::{
        CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC,
    };

    let target = win_target_wide(service, account);
    let mut ptr: *mut CREDENTIALW = std::ptr::null_mut();
    let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) };
    if ok == 0 || ptr.is_null() {
        return None;
    }
    let res = unsafe {
        let cred = &*ptr;
        if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
            None
        } else {
            let slice =
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
            let text = String::from_utf8_lossy(slice).trim().to_string();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
    };
    unsafe { CredFree(ptr as _) };
    res
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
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

#[cfg(target_os = "windows")]
pub fn delete(service: &str, account: &str) {
    use windows_sys::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};

    let target = win_target_wide(service, account);
    unsafe {
        let _ = CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0);
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn delete(_service: &str, _account: &str) {}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    #[test]
    fn windows_credential_manager_roundtrip() {
        let svc = "com.asumi.agent.test";
        let acct = "win_unit_test";
        delete(svc, acct);
        match set(svc, acct, "s3cr3t-asumi-令牌") {
            Ok(()) => {
                assert_eq!(get(svc, acct).as_deref(), Some("s3cr3t-asumi-令牌"));
                delete(svc, acct);
                assert_eq!(get(svc, acct), None);
            }
            // Non-interactive OpenSSH pubkey sessions lack a DPAPI logon session (ERROR_NO_SUCH_LOGON_SESSION = 1312).
            Err(err) if err.contains("1312") => {}
            Err(err) => panic!("CredWriteW failed unexpectedly: {err}"),
        }
    }
}

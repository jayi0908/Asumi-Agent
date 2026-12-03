//! Cross-platform native file open/save dialogs (macOS `osascript`, Windows WinForms).

use std::path::PathBuf;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::process::Stdio;

#[cfg(target_os = "macos")]
fn escape_applescript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Multi-file open picker (returns empty `Vec` if cancelled).
pub fn pick_files(prompt: &str) -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let p = escape_applescript(prompt);
        let script = format!(
            r#"set chosen to choose file with prompt "{p}" with multiple selections allowed
set out to ""
repeat with f in chosen
    set out to out & (POSIX path of f) & linefeed
end repeat
return out"#
        );
        let output = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法打开文件选择器：{e}"))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            if err.contains("-128") || err.to_ascii_lowercase().contains("cancel") {
                return Ok(Vec::new());
            }
            return Err(format!("文件选择失败：{}", err.trim()));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect())
    }
    #[cfg(target_os = "windows")]
    {
        windows_open_dialog(prompt, "所有文件 (*.*)|*.*", true)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = prompt;
        Err("原生文件选择器暂不支持当前平台".to_string())
    }
}

/// Multi-image open picker (returns empty `Vec` if cancelled).
pub fn pick_images(prompt: &str) -> Result<Vec<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let p = escape_applescript(prompt);
        let script = format!(
            r#"try
    set picked to choose file of type {{"public.image"}} with prompt "{p}" with multiple selections allowed
    set out to ""
    repeat with f in picked
        set out to out & (POSIX path of f) & linefeed
    end repeat
    return out
on error number -128
    return ""
end try"#
        );
        let out = std::process::Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(&script)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("无法打开文件选择器：{e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if err.contains("-128") || err.is_empty() {
                return Ok(Vec::new());
            }
            return Err(err);
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect())
    }
    #[cfg(target_os = "windows")]
    {
        windows_open_dialog(
            prompt,
            "图片文件 (*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.tif;*.tiff)|*.png;*.jpg;*.jpeg;*.webp;*.bmp;*.tif;*.tiff|所有文件 (*.*)|*.*",
            true,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = prompt;
        Err("原生图片选择器暂不支持当前平台".to_string())
    }
}

/// Single-file open picker (returns `Ok(None)` if cancelled).
pub fn pick_open_file(prompt: &str, filter_win: &str) -> Result<Option<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = filter_win;
        let p = escape_applescript(prompt);
        let script = format!(r#"POSIX path of (choose file with prompt "{p}")"#);
        let out = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法打开文件选择窗口：{e}"))?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if raw.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(raw)))
        }
    }
    #[cfg(target_os = "windows")]
    {
        Ok(windows_open_dialog(prompt, filter_win, false)?.into_iter().next())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (prompt, filter_win);
        Err("本地文件选择弹窗暂不支持当前平台".to_string())
    }
}

/// Save-file picker (returns `Ok(None)` if cancelled).
pub fn pick_save_file(
    prompt: &str,
    default_name: &str,
    filter_win: &str,
) -> Result<Option<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let _ = filter_win;
        let p = escape_applescript(prompt);
        let d = escape_applescript(default_name);
        let script = format!(r#"POSIX path of (choose file name with prompt "{p}" default name "{d}")"#);
        let out = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法打开保存窗口：{e}"))?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if raw.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(raw)))
        }
    }
    #[cfg(target_os = "windows")]
    {
        let script = r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.SaveFileDialog
$dlg.Title = $env:ASUMI_DLG_TITLE
$dlg.FileName = $env:ASUMI_DLG_DEFAULT
if ($env:ASUMI_DLG_FILTER) { $dlg.Filter = $env:ASUMI_DLG_FILTER }
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    Write-Output $dlg.FileName
}
"#;
        let out = crate::paths::powershell_command()
            .args(["-Sta", "-Command", script])
            .env("ASUMI_DLG_TITLE", prompt)
            .env("ASUMI_DLG_DEFAULT", default_name)
            .env("ASUMI_DLG_FILTER", filter_win)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法打开保存窗口：{e}"))?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if raw.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(raw)))
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (prompt, default_name, filter_win);
        Err("本地文件保存弹窗暂不支持当前平台".to_string())
    }
}

/// Pick an executable / application bundle for the external workbench (`触发的工作台`).
pub fn pick_workbench_app(prompt: &str) -> Result<Option<PathBuf>, String> {
    #[cfg(target_os = "macos")]
    {
        let p = escape_applescript(prompt);
        let script = format!(
            r#"POSIX path of (choose file of type {{"com.apple.application-bundle", "public.unix-executable"}} with prompt "{p}" default location (POSIX file "/Applications"))"#
        );
        let out = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("无法打开应用程序选择器：{e}"))?;
        if !out.status.success() {
            return Ok(None);
        }
        let raw = String::from_utf8_lossy(&out.stdout)
            .trim()
            .trim_end_matches('/')
            .to_string();
        if raw.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(raw)))
        }
    }
    #[cfg(target_os = "windows")]
    {
        let picked = windows_open_dialog(
            prompt,
            "应用程序 (*.exe;*.lnk;*.cmd;*.bat)|*.exe;*.lnk;*.cmd;*.bat|所有文件 (*.*)|*.*",
            false,
        )?
        .into_iter()
        .next();
        Ok(picked.and_then(|p| {
            crate::settings::resolve_windows_shortcut_or_path(&p).or(Some(p))
        }))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = prompt;
        Err("应用程序选择器暂不支持当前平台".to_string())
    }
}

#[cfg(target_os = "windows")]
fn windows_open_dialog(prompt: &str, filter: &str, multi: bool) -> Result<Vec<PathBuf>, String> {
    let script = if multi {
        r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = $env:ASUMI_DLG_TITLE
$dlg.Multiselect = $true
if ($env:ASUMI_DLG_FILTER) { $dlg.Filter = $env:ASUMI_DLG_FILTER }
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    foreach ($f in $dlg.FileNames) { Write-Output $f }
}
"#
    } else {
        r#"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = $env:ASUMI_DLG_TITLE
$dlg.Multiselect = $false
if ($env:ASUMI_DLG_FILTER) { $dlg.Filter = $env:ASUMI_DLG_FILTER }
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    Write-Output $dlg.FileName
}
"#
    };
    let out = crate::paths::powershell_command()
        .args(["-Sta", "-Command", script])
        .env("ASUMI_DLG_TITLE", prompt)
        .env("ASUMI_DLG_FILTER", filter)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法打开文件选择器：{e}"))?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect())
}

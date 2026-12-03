//! Quick command execution.
//!
//! Two kinds of thing the user already owns: macOS Shortcuts (read with the
//! `shortcuts` CLI) and shell scripts. The agent never gets free rein — the
//! shell only runs what is in `settings.shortcuts` / `settings.scripts`, and
//! both the list the agent sees and the execution path go through that
//! allowlist.
//!
//! Execution runs on a worker so a slow shortcut cannot stall the desktop
//! bridge (which a spoken line also travels over), and every command is killed
//! after [`RUN_TIMEOUT`] so a shortcut waiting on a dialog cannot hang forever.

use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use crate::settings;

/// Where the Shortcuts CLI lives on macOS.
const SHORTCUTS_CLI: &str = "/usr/bin/shortcuts";

/// How long a command may run before it is killed.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// How much output is kept before the agent is told it was cut.
const MAX_OUTPUT: usize = 8_000;

/// The result of one command, shaped for the bridge and the model.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandOutput {
    /// Whether the command exited successfully.
    pub ok: bool,
    /// The process exit code, when it exited on its own.
    pub code: Option<i32>,
    /// Merged stdout and stderr, capped at [`MAX_OUTPUT`].
    pub output: String,
}

/// Whether this platform has the Shortcuts CLI at all.
fn shortcuts_supported() -> bool {
    Path::new(SHORTCUTS_CLI).exists()
}

/// Every Shortcut the user has in the Shortcuts app, by name.
pub fn available_shortcuts() -> Vec<String> {
    if !shortcuts_supported() {
        return Vec::new();
    }
    match Command::new(SHORTCUTS_CLI).arg("list").output() {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// The commands the agent may run, with the key it uses to ask for one.
pub fn enabled_commands() -> Vec<Value> {
    let current = settings::get();
    let mut commands = Vec::new();
    for name in &current.shortcuts {
        commands.push(json!({
            "key": format!("shortcut:{name}"),
            "name": name,
            "kind": "shortcut",
        }));
    }
    for path in &current.scripts {
        let name = Path::new(path)
            .file_name()
            .and_then(|stem| stem.to_str())
            .unwrap_or(path.as_str());
        commands.push(json!({
            "key": format!("script:{path}"),
            "name": name,
            "kind": "script",
            "path": path,
        }));
    }
    commands
}

/// Run one allowlisted command by its key (`shortcut:<name>` / `script:<path>`).
pub fn run(key: &str) -> Result<CommandOutput, String> {
    let current = settings::get();
    if let Some(name) = key.strip_prefix("shortcut:") {
        if !current.shortcuts.iter().any(|enabled| enabled == name) {
            return Err(format!("快捷指令「{name}」没有启用"));
        }
        run_shortcut(name)
    } else if let Some(path) = key.strip_prefix("script:") {
        if !current.scripts.iter().any(|enabled| enabled == path) {
            return Err(format!("脚本「{path}」没有启用"));
        }
        run_script(path)
    } else {
        Err(format!("无法识别的命令：{key}"))
    }
}

/// Run one Shortcut by name through the CLI.
fn run_shortcut(name: &str) -> Result<CommandOutput, String> {
    if !shortcuts_supported() {
        return Err("这个平台没有 macOS 快捷指令".to_string());
    }
    let mut command = Command::new(SHORTCUTS_CLI);
    command.arg("run").arg(name);
    run_process(command)
}

/// Run one script file, honoring its executable bit and shebang.
fn run_script(path: &str) -> Result<CommandOutput, String> {
    let file = Path::new(path);
    if !file.is_file() {
        return Err(format!("脚本不存在：{path}"));
    }
    let directory = file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf);
    #[cfg(unix)]
    let executable = std::fs::metadata(file)
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    #[cfg(not(unix))]
    let executable = true;

    let ext = file
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut command = {
        #[cfg(target_os = "windows")]
        {
            match ext.as_str() {
                "ps1" => {
                    let mut ps = crate::paths::powershell_command();
                    ps.args(["-ExecutionPolicy", "Bypass", "-File"]).arg(file);
                    ps
                }
                "bat" | "cmd" => {
                    let mut c = Command::new("cmd.exe");
                    c.arg("/C").arg(file);
                    c
                }
                "py" => {
                    let mut c = Command::new(crate::paths::resolve_python_bin(""));
                    c.arg(file);
                    c
                }
                _ => Command::new(file),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = ext;
            if executable {
                Command::new(file)
            } else {
                // Not executable (a plain `.sh` the user pointed at): run it with the
                // system shell rather than failing on the permission bit.
                let mut shell = Command::new("/bin/sh");
                shell.arg(file);
                shell
            }
        }
    };
    if let Some(directory) = directory {
        command.current_dir(directory);
    }
    crate::paths::apply_gui_safe_env(&mut command);
    run_process(command)
}

/// Spawn a process, capture its output, and enforce the timeout.
fn run_process(mut command: Command) -> Result<CommandOutput, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动命令：{error}"))?;

    let stdout = child.stdout.take().map(spawn_reader);
    let stderr = child.stderr.take().map(spawn_reader);
    let started = Instant::now();

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() > RUN_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("等待命令失败：{error}")),
        }
    };

    let mut output = stdout.and_then(|handle| handle.join().ok()).unwrap_or_default();
    if let Some(stderr) = stderr.and_then(|handle| handle.join().ok()) {
        if !stderr.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&stderr);
        }
    }

    Ok(match status {
        Some(status) => CommandOutput {
            ok: status.success(),
            code: status.code(),
            output: cap(output),
        },
        None => {
            let note = format!("命令超时（{} 秒）已被终止", RUN_TIMEOUT.as_secs());
            if output.is_empty() {
                output = note;
            } else {
                output = format!("{note}\n{output}");
            }
            CommandOutput {
                ok: false,
                code: None,
                output: cap(output),
            }
        }
    })
}

/// Read a child's pipe to the end on its own thread, so a full pipe buffer can
/// never deadlock the wait.
fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buffer = String::new();
        let _ = pipe.read_to_string(&mut buffer);
        buffer
    })
}

/// Keep output to a size the model can read without flooding the context.
fn cap(mut output: String) -> String {
    if output.len() > MAX_OUTPUT {
        // Cut on a character boundary: `String::truncate` panics mid-character.
        let mut end = MAX_OUTPUT;
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        output.truncate(end);
        output.push_str("\n…（输出过长已截断）");
    }
    output
}

/// Everything the settings page needs to render the quick-command section.
#[tauri::command]
pub fn shortcut_catalog() -> Value {
    let current = settings::get();
    json!({
        "supported": shortcuts_supported(),
        "available": available_shortcuts(),
        "shortcuts": current.shortcuts,
        "scripts": current.scripts,
    })
}

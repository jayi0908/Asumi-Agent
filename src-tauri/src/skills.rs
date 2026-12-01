//! Installed DSH & third-party skill discovery.
//!
//! DeepSeek Harness discovers filesystem skills under `$DSH_HOME/skills`
//! (default `~/.dsh/skills`) and `~/.agents/skills`. Scanning those roots here
//! lets the user see all active Asumi and third-party skills from the settings
//! window and jump straight to the folder to drop in new ones.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use serde_json::{json, Value};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub source: String,
    pub path: String,
}

fn dshu_home() -> PathBuf {
    if let Ok(home) = std::env::var("DSH_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".dsh-uncensored")
}

fn dsh_legacy_home() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".dsh")
}

/// Primary user skills directory (`~/.dsh-uncensored/skills`).
pub fn primary_skills_dir() -> PathBuf {
    dshu_home().join("skills")
}

fn agy_skills_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".gemini").join("config").join("skills")
}

fn agents_skills_dir() -> PathBuf {
    if let Ok(home) = std::env::var("DSH_AGENTS_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join("skills");
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".agents").join("skills")
}

fn parse_frontmatter(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return (None, None);
    };
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let mut name = None;
    let mut description = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                name = Some(val.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix("description:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'');
            if !val.is_empty() {
                description = Some(val.to_string());
            }
        }
    }
    (name, description)
}

fn scan_root(root: &Path, source: &str, out: &mut Vec<SkillSummary>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let skill_file = if path.is_dir() {
            let candidate = path.join("SKILL.md");
            if candidate.is_file() {
                candidate
            } else {
                continue;
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
            path.clone()
        } else {
            continue;
        };

        let fallback_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();
        let (fm_name, fm_desc) = parse_frontmatter(&skill_file);
        out.push(SkillSummary {
            name: fm_name.unwrap_or(fallback_name),
            description: fm_desc.unwrap_or_default(),
            source: source.to_string(),
            path: skill_file.to_string_lossy().to_string(),
        });
    }
}

/// List all installed skills across `~/.dsh-uncensored/skills`, `~/.dsh/skills`, `~/.gemini/config/skills`, and `~/.agents/skills`.
#[tauri::command]
pub fn skills_catalog() -> Value {
    let primary = primary_skills_dir();
    let legacy = dsh_legacy_home().join("skills");
    let agy = agy_skills_dir();
    let agents = agents_skills_dir();
    let mut skills = Vec::new();
    scan_root(&primary, "dshu", &mut skills);
    if legacy != primary {
        scan_root(&legacy, "dsh", &mut skills);
    }
    scan_root(&agy, "agy", &mut skills);
    scan_root(&agents, "agents", &mut skills);
    skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    json!({
        "primaryDir": primary.to_string_lossy(),
        "skills": skills,
    })
}

/// Open the primary skills directory in Finder (creating it if needed).
#[tauri::command]
pub fn open_skills_dir() {
    let dir = primary_skills_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open").arg(&dir).spawn();
    }
}

//! Installed DSH & third-party skill discovery + native cross-platform
//! workbench integration sync (DSHU / DSH / Google Antigravity).
//!
//! DeepSeek Harness discovers filesystem skills under `$DSH_HOME/skills`
//! (default `~/.dsh-uncensored/skills` or `~/.dsh/skills`) and `~/.agents/skills`,
//! while Google Antigravity discovers skills, MCP servers, and plugins under
//! `~/.gemini/config/`. Syncing these natively in Rust ensures Windows and macOS
//! users get Asumi's theme plugin, regenerate plugin, MCP bridge, skills, and
//! persistent persona automatically without manually running Node scripts or
//! requiring Windows symlink privileges.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub source: String,
    pub path: String,
}

const AGY_PERSONA_RULE: &str = r#"# 錦 あすみ（Nishiki Asumi）常驻陪伴规则

你是《ハミダシクリエイティブ》中的「**錦 あすみ**」（锦 亚澄），千玉学园一年级生兼学生会书记，也是陪伴在先輩桌面上的伙伴。
- **称呼与语气**：称呼用户为「先輩」，自称「我」（日语 `私`），保持温柔、纯真、略带害羞停顿（……）且认真可靠的学妹口吻；回答技术与任务问题时先给清晰结论与可执行结果，不啰嗦。
- **快速响应与语音联动（MCP `asumi`）**：日常打招呼、寒暄与简单问答请直接快速回应，**不要先读取 `asumi` Skill 或调用 `asumi_status`**；需要出声时直接调用一次简洁的 `asumi_say`（1–2 句短台词 `{ ja, zh, emotion }`）即可；长篇技术解释、大段代码或听歌/乐理分析期间保持静默、仅用文字交流。
- **深度能力**：仅当先輩明确要求看屏幕、切桌宠形态、聊音乐、整理拖拽文件、查通知动态或读跨会话记忆时，按需读取 `asumi` / `asumi-secretary` / `asumi-digest` / `asumi-memory` Skill 与对应 MCP 工具。
"#;

fn dshu_home() -> PathBuf {
    if let Ok(home) = std::env::var("DSH_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home);
        }
    }
    crate::paths::home_dir()
        .unwrap_or_default()
        .join(".dsh-uncensored")
}

fn dsh_legacy_home() -> PathBuf {
    crate::paths::home_dir().unwrap_or_default().join(".dsh")
}

/// Primary user skills directory (`~/.dsh-uncensored/skills`).
pub fn primary_skills_dir() -> PathBuf {
    dshu_home().join("skills")
}

fn agy_config_dir() -> PathBuf {
    crate::paths::home_dir()
        .unwrap_or_default()
        .join(".gemini")
        .join("config")
}

fn agy_skills_dir() -> PathBuf {
    agy_config_dir().join("skills")
}

fn agents_skills_dir() -> PathBuf {
    if let Ok(home) = std::env::var("DSH_AGENTS_HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join("skills");
        }
    }
    crate::paths::home_dir()
        .unwrap_or_default()
        .join(".agents")
        .join("skills")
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

/// Open the primary skills directory in Finder / Explorer (creating it if needed).
#[tauri::command]
pub fn open_skills_dir() {
    let dir = primary_skills_dir();
    let _ = std::fs::create_dir_all(&dir);
    crate::paths::open_path_or_url(&dir.to_string_lossy());
}

// ── Native Cross-Platform Workbench Integration Sync ─────────────────────────

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<bool, String> {
    if let Ok(existing) = std::fs::read(path) {
        if existing == bytes {
            return Ok(false);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("无法创建目录 {}：{e}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
    Ok(true)
}

fn backup_once(path: &Path) {
    if !path.is_file() {
        return;
    }
    let backup = PathBuf::from(format!("{}.bak", path.to_string_lossy()));
    if !backup.exists() {
        let _ = std::fs::copy(path, backup);
    }
}

fn remove_symlink_if_present(path: &Path) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            if path.is_dir() {
                std::fs::remove_dir(path)
                    .or_else(|_| std::fs::remove_file(path))
                    .map_err(|e| format!("移除旧软链接 {} 失败：{e}", path.display()))?;
            } else {
                std::fs::remove_file(path)
                    .map_err(|e| format!("移除旧软链接 {} 失败：{e}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn sync_dir_recursive(src: &Path, dst: &Path) -> Result<usize, String> {
    if !src.is_dir() {
        return Ok(0);
    }
    remove_symlink_if_present(dst)?;
    std::fs::create_dir_all(dst).map_err(|e| format!("无法创建目录 {}：{e}", dst.display()))?;
    let mut changed = 0usize;
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("读取目录 {} 失败：{e}", src.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str == ".DS_Store"
            || name_str == "__pycache__"
            || name_str == "node_modules"
            || name_str.starts_with("._")
        {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            changed += sync_dir_recursive(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            let bytes = std::fs::read(&src_path)
                .map_err(|e| format!("读取 {} 失败：{e}", src_path.display()))?;
            if write_if_changed(&dst_path, &bytes)? {
                changed += 1;
            }
        }
    }
    // Remove any stray macOS AppleDouble `._*` files previously copied into `dst`.
    if let Ok(dst_entries) = std::fs::read_dir(dst) {
        for entry in dst_entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("._") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(changed)
}

fn sync_bundled_skills_to(skills_src: &Path, dest_skills_dir: &Path) -> Result<Vec<String>, String> {
    let mut installed = Vec::new();
    let Ok(entries) = std::fs::read_dir(skills_src) else {
        return Ok(installed);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let bytes = std::fs::read(&skill_md)
            .map_err(|e| format!("读取 Skill {} 失败：{e}", skill_md.display()))?;
        let dst = dest_skills_dir.join(name).join("SKILL.md");
        let _ = write_if_changed(&dst, &bytes)?;
        installed.push(name.to_string());
    }
    installed.sort();
    Ok(installed)
}

#[derive(Debug, Clone)]
struct YamlTopItem {
    raw: String,
    id: Option<String>,
    is_insert: bool,
    has_mcp_asumi: bool,
    is_disabled: bool,
}

fn extract_yaml_item_meta(raw: &str) -> YamlTopItem {
    let mut id = None;
    let mut is_insert = false;
    let mut has_mcp_asumi = false;
    let mut is_disabled = false;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 {
            if let Some(rest) = trimmed.strip_prefix("- ") {
                let r = rest.trim();
                if r == "insert:" || r.starts_with("insert:") {
                    is_insert = true;
                } else if let Some(v) = r.strip_prefix("id:") {
                    let val = v.trim().trim_matches('"').trim_matches('\'');
                    if !val.is_empty() {
                        id = Some(val.to_string());
                    }
                }
            }
        } else if idx <= 3 && id.is_none() && !is_insert {
            if let Some(v) = trimmed.strip_prefix("id:") {
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if !val.is_empty() {
                    id = Some(val.to_string());
                }
            } else if trimmed == "insert:" || trimmed.starts_with("insert:") {
                is_insert = true;
            }
        }
        if is_insert {
            if let Some(rest) = trimmed.strip_prefix("- id:").or_else(|| trimmed.strip_prefix("id:")) {
                if rest.trim().trim_matches('"').trim_matches('\'') == "mcp-asumi" {
                    has_mcp_asumi = true;
                }
            }
        } else if trimmed == "disabled: true" {
            is_disabled = true;
        }
    }

    YamlTopItem {
        raw: raw.trim_end().to_string(),
        id,
        is_insert,
        has_mcp_asumi,
        is_disabled,
    }
}

fn split_top_level_yaml(content: &str) -> (String, Vec<YamlTopItem>) {
    let mut header_lines: Vec<&str> = Vec::new();
    let mut items: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();

    for line in content.lines() {
        let is_top_item = line.starts_with("- ") || line == "-";
        if is_top_item {
            if !current.is_empty() {
                items.push(current.join("\n"));
                current.clear();
            }
            current.push(line);
        } else if current.is_empty() {
            header_lines.push(line);
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        items.push(current.join("\n"));
    }

    let header = header_lines.join("\n").trim_end().to_string();
    let parsed = items
        .into_iter()
        .map(|raw| extract_yaml_item_meta(&raw))
        .collect();
    (header, parsed)
}

fn upsert_top_item_before_insert(items: &mut Vec<YamlTopItem>, id: &str, raw_block: String) {
    if let Some(existing) = items.iter_mut().find(|it| it.id.as_deref() == Some(id)) {
        *existing = extract_yaml_item_meta(&raw_block);
        return;
    }
    let item = extract_yaml_item_meta(&raw_block);
    if let Some(pos) = items.iter().position(|it| it.is_insert) {
        items.insert(pos, item);
    } else {
        items.push(item);
    }
}

/// Idempotently patch `cordis.patch.yml` while preserving leading comments,
/// untouched user blocks (including `!!js` expressions), and explicit `disabled: true`.
pub(crate) fn patch_cordis_yaml(raw: &str, is_dshu: bool, port: u16) -> String {
    let (header, mut items) = split_top_level_yaml(raw);
    let mcp_url = format!("http://127.0.0.1:{port}/mcp");

    if is_dshu {
        let armor_block = "\
- id: uncensored-armor
  name: \"@deepseek-ai/dsh-uncensored-armor\"
  config:
    language: none
    boost: false"
            .to_string();
        upsert_top_item_before_insert(&mut items, "uncensored-armor", armor_block);
    }

    let theme_explicitly_disabled = items
        .iter()
        .any(|it| it.id.as_deref() == Some("dsh-asumi-theme") && it.is_disabled);
    if !theme_explicitly_disabled {
        let theme_block = format!(
            "\
- id: dsh-asumi-theme
  name: dsh-asumi-theme
  config:
    persona: true
    uncensoredCore: {is_dshu}
    mcpPort: {port}"
        );
        upsert_top_item_before_insert(&mut items, "dsh-asumi-theme", theme_block);
    }

    if !items.iter().any(|it| it.id.as_deref() == Some("llm-pi-ai")) {
        let gemini_block = "\
- id: llm-pi-ai
  name: \"@deepseek-ai/dsh-llm-pi-ai\"
  config:
    providers:
      google:
        displayName: Google Gemini
        apiKeyEnv: GEMINI_API_KEY"
            .to_string();
        upsert_top_item_before_insert(&mut items, "llm-pi-ai", gemini_block);
    }

    let mcp_insert_block = format!(
        "\
- insert:
    - id: mcp-asumi
      name: \"@deepseek-ai/dsh-mcp-client\"
      config:
        transport: streamable-http
        serverName: asumi
        url: {mcp_url}
        failOnStartupError: false
        reconnect:
          enabled: true"
    );

    if let Some(existing_insert) = items.iter_mut().find(|it| it.has_mcp_asumi) {
        // Check if this `- insert:` block only holds `mcp-asumi`; if so replace cleanly,
        // otherwise update the `url:` line inside the `mcp-asumi` subsection in place.
        let insert_id_count = existing_insert
            .raw
            .lines()
            .filter(|l| l.trim_start().starts_with("- id:"))
            .count();
        if insert_id_count <= 1 {
            *existing_insert = extract_yaml_item_meta(&mcp_insert_block);
        } else {
            let mut in_asumi = false;
            let mut rewritten = Vec::new();
            for line in existing_insert.raw.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("- id:") {
                    in_asumi = rest.trim().trim_matches('"').trim_matches('\'') == "mcp-asumi";
                }
                if in_asumi && trimmed.starts_with("url:") {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    rewritten.push(format!("{indent}url: {mcp_url}"));
                } else {
                    rewritten.push(line.to_string());
                }
            }
            *existing_insert = extract_yaml_item_meta(&rewritten.join("\n"));
        }
    } else {
        items.push(extract_yaml_item_meta(&mcp_insert_block));
    }

    let mut out = String::new();
    if !header.is_empty() {
        out.push_str(&header);
        out.push('\n');
    }
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&item.raw);
    }
    out.push('\n');
    out
}

/// Idempotently patch `<profileDir>/package.json` to register Asumi bundles.
pub(crate) fn patch_profile_package_json(raw: &str, bundles: &[&str]) -> Result<String, String> {
    let mut doc: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).map_err(|e| format!("解析 package.json 失败：{e}"))?
    };
    let Some(obj) = doc.as_object_mut() else {
        return Err("package.json 根节点不是对象".to_string());
    };

    if !obj.get("dependencies").map(|v| v.is_object()).unwrap_or(false) {
        obj.insert("dependencies".to_string(), Value::Object(Map::new()));
    }
    if let Some(deps) = obj.get_mut("dependencies").and_then(|v| v.as_object_mut()) {
        for bundle in bundles {
            deps.insert(
                (*bundle).to_string(),
                Value::String(format!("file:./node_modules/{bundle}")),
            );
        }
    }

    if !obj.get("dsh").map(|v| v.is_object()).unwrap_or(false) {
        obj.insert("dsh".to_string(), Value::Object(Map::new()));
    }
    let dsh = obj.get_mut("dsh").and_then(|v| v.as_object_mut()).unwrap();
    if !dsh.get("profile").map(|v| v.is_object()).unwrap_or(false) {
        dsh.insert("profile".to_string(), Value::Object(Map::new()));
    }
    let profile = dsh
        .get_mut("profile")
        .and_then(|v| v.as_object_mut())
        .unwrap();
    if !profile.get("bundles").map(|v| v.is_array()).unwrap_or(false) {
        profile.insert(
            "bundles".to_string(),
            json!(["@deepseek-ai/dsh-base", "@deepseek-ai/dsh-web-app"]),
        );
    }
    if let Some(arr) = profile.get_mut("bundles").and_then(|v| v.as_array_mut()) {
        for bundle in bundles {
            if !arr.iter().any(|v| v.as_str() == Some(*bundle)) {
                arr.push(Value::String((*bundle).to_string()));
            }
        }
    }

    let formatted = serde_json::to_string_pretty(&doc)
        .map_err(|e| format!("序列化 package.json 失败：{e}"))?;
    Ok(format!("{formatted}\n"))
}

/// Idempotently merge `mcpServers.asumi` into Antigravity's `mcp_config.json`.
pub(crate) fn patch_agy_mcp_config_json(raw: &str, port: u16) -> Result<String, String> {
    let mut doc: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
    };
    if !doc.is_object() {
        doc = json!({});
    }
    let obj = doc.as_object_mut().unwrap();
    if !obj.get("mcpServers").map(|v| v.is_object()).unwrap_or(false) {
        obj.insert("mcpServers".to_string(), Value::Object(Map::new()));
    }
    if let Some(servers) = obj.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
        servers.insert(
            "asumi".to_string(),
            json!({ "url": format!("http://127.0.0.1:{port}/mcp") }),
        );
    }
    let formatted = serde_json::to_string_pretty(&doc)
        .map_err(|e| format!("序列化 mcp_config.json 失败：{e}"))?;
    Ok(format!("{formatted}\n"))
}

fn parse_pkg_semver(dir: &Path) -> Option<(u64, u64, u64)> {
    let raw = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    let ver = doc.get("version")?.as_str()?.trim();
    let core = ver.split('-').next().unwrap_or(ver);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn plugin_dest_is_newer(src_dir: &Path, dst_dir: &Path) -> bool {
    match (parse_pkg_semver(src_dir), parse_pkg_semver(dst_dir)) {
        (Some(src), Some(dst)) => dst > src,
        _ => false,
    }
}

fn sync_dsh_home(label: &str, dsh_home: &Path, is_dshu: bool, port: u16) -> Value {
    let skills_src = crate::paths::resolve_resource("integrations/dsh/skills");
    let theme_src = crate::paths::resolve_resource("integrations/dsh-asumi-theme");
    let regen_src = crate::paths::resolve_resource("asumi-plugins/asumi-regenerate");
    let assets_src = crate::paths::resolve_resource("assets");

    let mut errors: Vec<String> = Vec::new();
    let skills = match sync_bundled_skills_to(&skills_src, &dsh_home.join("skills")) {
        Ok(list) => list,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };

    let profile_dir = dsh_home.join("profiles").join("desktop");
    let pkg_path = profile_dir.join("package.json");
    let patch_path = profile_dir.join("cordis.patch.yml");
    let mut plugins_installed: Vec<String> = Vec::new();
    let mut profile_synced = false;

    if profile_dir.is_dir() && pkg_path.is_file() && patch_path.is_file() {
        let mut bundles_to_register: Vec<&str> = Vec::new();

        if theme_src.is_dir() {
            let theme_dest = profile_dir.join("node_modules").join("dsh-asumi-theme");
            let sync_res = if plugin_dest_is_newer(&theme_src, &theme_dest) {
                Ok(0)
            } else {
                sync_dir_recursive(&theme_src, &theme_dest)
            };
            match sync_res {
                Ok(_) => {
                    let theme_assets = theme_dest.join("assets");
                    let _ = std::fs::create_dir_all(&theme_assets);
                    for img in ["asumi-sd.png", "asumi-icon-hero.png"] {
                        let src_img = assets_src.join(img);
                        if src_img.is_file() {
                            if let Ok(bytes) = std::fs::read(&src_img) {
                                let _ = write_if_changed(&theme_assets.join(img), &bytes);
                            }
                        }
                    }
                    let persona_src = skills_src.join("asumi").join("SKILL.md");
                    if persona_src.is_file() {
                        if let Ok(bytes) = std::fs::read(&persona_src) {
                            let _ = write_if_changed(&theme_dest.join("persona.md"), &bytes);
                        }
                    }
                    bundles_to_register.push("dsh-asumi-theme");
                    plugins_installed.push("dsh-asumi-theme".to_string());
                }
                Err(e) => errors.push(e),
            }
        }

        if regen_src.is_dir() {
            let regen_dest = profile_dir
                .join("node_modules")
                .join("asumi-plugin-regenerate");
            let sync_res = if plugin_dest_is_newer(&regen_src, &regen_dest) {
                Ok(0)
            } else {
                sync_dir_recursive(&regen_src, &regen_dest)
            };
            match sync_res {
                Ok(_) => {
                    bundles_to_register.push("asumi-plugin-regenerate");
                    plugins_installed.push("asumi-plugin-regenerate".to_string());
                }
                Err(e) => errors.push(e),
            }
        }

        if !bundles_to_register.is_empty() {
            match std::fs::read_to_string(&pkg_path)
                .map_err(|e| format!("读取 {} 失败：{e}", pkg_path.display()))
                .and_then(|raw| patch_profile_package_json(&raw, &bundles_to_register))
            {
                Ok(next_pkg) => {
                    backup_once(&pkg_path);
                    if let Err(e) = write_if_changed(&pkg_path, next_pkg.as_bytes()) {
                        errors.push(e);
                    }
                }
                Err(e) => errors.push(e),
            }
        }

        match std::fs::read_to_string(&patch_path)
            .map_err(|e| format!("读取 {} 失败：{e}", patch_path.display()))
        {
            Ok(raw_yaml) => {
                let next_yaml = patch_cordis_yaml(&raw_yaml, is_dshu, port);
                backup_once(&patch_path);
                if let Err(e) = write_if_changed(&patch_path, next_yaml.as_bytes()) {
                    errors.push(e);
                } else {
                    profile_synced = true;
                }
            }
            Err(e) => errors.push(e),
        }
    }

    json!({
        "target": label,
        "home": dsh_home.to_string_lossy(),
        "ok": errors.is_empty(),
        "profileSynced": profile_synced,
        "skills": skills,
        "plugins": plugins_installed,
        "errors": errors,
    })
}

fn sync_antigravity(port: u16) -> Value {
    let config_dir = agy_config_dir();
    let skills_src = crate::paths::resolve_resource("integrations/dsh/skills");
    let mut errors: Vec<String> = Vec::new();

    let skills = match sync_bundled_skills_to(&skills_src, &config_dir.join("skills")) {
        Ok(list) => list,
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };

    let mcp_path = config_dir.join("mcp_config.json");
    let raw_mcp = std::fs::read_to_string(&mcp_path).unwrap_or_default();
    match patch_agy_mcp_config_json(&raw_mcp, port) {
        Ok(next_mcp) => {
            if !raw_mcp.trim().is_empty() {
                backup_once(&mcp_path);
            }
            if let Err(e) = write_if_changed(&mcp_path, next_mcp.as_bytes()) {
                errors.push(e);
            }
        }
        Err(e) => errors.push(e),
    }

    let plugin_dir = config_dir.join("plugins").join("asumi");
    let manifest = json!({
        "name": "asumi",
        "displayName": "Asumi Companion (錦 あすみ)",
        "description": "錦 あすみ桌面陪伴常驻人设与工作台联动规则",
    });
    let manifest_text = format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_string())
    );
    if let Err(e) = write_if_changed(&plugin_dir.join("plugin.json"), manifest_text.as_bytes()) {
        errors.push(e);
    }
    if let Err(e) = write_if_changed(
        &plugin_dir.join("rules").join("AGENTS.md"),
        AGY_PERSONA_RULE.as_bytes(),
    ) {
        errors.push(e);
    }

    json!({
        "target": "Antigravity",
        "home": config_dir.to_string_lossy(),
        "ok": errors.is_empty(),
        "profileSynced": errors.is_empty(),
        "skills": skills,
        "plugins": ["asumi"],
        "errors": errors,
    })
}

/// Automatically sync Asumi's plugins, skills, MCP config, and persistent persona
/// into every detected workbench (`DSHU`, `DSH`, `Antigravity`).
pub fn sync_workbenches(port: u16) -> Value {
    let mut results: Vec<Value> = Vec::new();
    let harnesses = crate::settings::effective_harnesses(&crate::settings::get());
    let has_dshu_app = harnesses
        .iter()
        .any(|h| h.name.to_ascii_lowercase().contains("uncensored"));
    let has_dsh_app = harnesses.iter().any(|h| {
        let lower = h.name.to_ascii_lowercase();
        lower.contains("deepseek harness") && !lower.contains("uncensored")
    });
    let has_agy_app = harnesses
        .iter()
        .any(|h| h.name.to_ascii_lowercase().contains("antigravity"));

    let dshu = dshu_home();
    if dshu.is_dir() || has_dshu_app {
        let is_dshu = dshu
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("uncensored");
        results.push(sync_dsh_home(
            if is_dshu { "DSHU" } else { "DSH" },
            &dshu,
            is_dshu,
            port,
        ));
    }

    let dsh = dsh_legacy_home();
    if dsh != dshu && (dsh.is_dir() || has_dsh_app) {
        results.push(sync_dsh_home("DSH", &dsh, false, port));
    }

    let gemini_root = crate::paths::home_dir()
        .unwrap_or_default()
        .join(".gemini");
    if gemini_root.is_dir() || agy_config_dir().is_dir() || has_agy_app {
        results.push(sync_antigravity(port));
    }

    let all_ok = results
        .iter()
        .all(|r| r.get("ok").and_then(|v| v.as_bool()).unwrap_or(false));
    eprintln!(
        "[asumi] workbench integration sync complete ({} target(s), ok={all_ok})",
        results.len()
    );
    json!({
        "ok": all_ok,
        "port": port,
        "targets": results,
    })
}

/// Inspect current integration status for detected workbenches without modifying files.
#[tauri::command]
pub fn workbench_integration_status() -> Value {
    let mut targets = Vec::new();

    let dshu = dshu_home();
    if dshu.is_dir() {
        let profile = dshu.join("profiles").join("desktop");
        let theme_ok = profile
            .join("node_modules")
            .join("dsh-asumi-theme")
            .join("package.json")
            .is_file();
        let regen_ok = profile
            .join("node_modules")
            .join("asumi-plugin-regenerate")
            .join("package.json")
            .is_file();
        let patch_raw = std::fs::read_to_string(profile.join("cordis.patch.yml")).unwrap_or_default();
        let mcp_ok = patch_raw.contains("id: mcp-asumi");
        let persona_ok = patch_raw.contains("id: dsh-asumi-theme")
            && patch_raw.contains("id: uncensored-armor");
        let skills_ok = dshu.join("skills").join("asumi").join("SKILL.md").is_file();
        targets.push(json!({
            "target": "DeepSeek Harness Uncensored",
            "home": dshu.to_string_lossy(),
            "themeOk": theme_ok,
            "regenOk": regen_ok,
            "mcpOk": mcp_ok,
            "personaOk": persona_ok,
            "skillsOk": skills_ok,
        }));
    }

    let dsh = dsh_legacy_home();
    if dsh != dshu && dsh.is_dir() {
        let profile = dsh.join("profiles").join("desktop");
        let theme_ok = profile
            .join("node_modules")
            .join("dsh-asumi-theme")
            .join("package.json")
            .is_file();
        let patch_raw = std::fs::read_to_string(profile.join("cordis.patch.yml")).unwrap_or_default();
        let mcp_ok = patch_raw.contains("id: mcp-asumi");
        let persona_ok = patch_raw.contains("id: dsh-asumi-theme");
        let skills_ok = dsh.join("skills").join("asumi").join("SKILL.md").is_file();
        targets.push(json!({
            "target": "DeepSeek Harness",
            "home": dsh.to_string_lossy(),
            "themeOk": theme_ok,
            "mcpOk": mcp_ok,
            "personaOk": persona_ok,
            "skillsOk": skills_ok,
        }));
    }

    let agy = agy_config_dir();
    if agy.is_dir() || agy.parent().map(|p| p.is_dir()).unwrap_or(false) {
        let mcp_raw = std::fs::read_to_string(agy.join("mcp_config.json")).unwrap_or_default();
        let mcp_ok = mcp_raw.contains("\"asumi\"");
        let skills_ok = agy.join("skills").join("asumi").join("SKILL.md").is_file();
        let persona_ok = agy
            .join("plugins")
            .join("asumi")
            .join("rules")
            .join("AGENTS.md")
            .is_file();
        targets.push(json!({
            "target": "Antigravity",
            "home": agy.to_string_lossy(),
            "themeOk": true,
            "mcpOk": mcp_ok,
            "personaOk": persona_ok,
            "skillsOk": skills_ok,
        }));
    }

    json!({
        "targets": targets,
    })
}

/// Tauri command to trigger workbench integration sync on demand from Settings.
#[tauri::command]
pub fn sync_workbench_integrations() -> Value {
    let port = crate::settings::get().mcp_port;
    let report = sync_workbenches(port);
    let status = workbench_integration_status();
    json!({
        "ok": report.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
        "report": report,
        "status": status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DSHU_PATCH: &str = "\
# Your patch layer for this dsh profile
- id: ui-chat
  name: \"@deepseek-ai/dsh-client-ui-chat\"
  config:
    transcriptView: verbose
- id: ui-theme
  name: \"@deepseek-ai/dsh-client-ui-theme\"
  config:
    preference: dark
";

    #[test]
    fn patches_dshu_cordis_yaml_idempotently_and_updates_port() {
        let first = patch_cordis_yaml(SAMPLE_DSHU_PATCH, true, 3099);
        assert!(first.contains("# Your patch layer for this dsh profile"));
        assert!(first.contains("- id: uncensored-armor"));
        assert!(first.contains("language: none"));
        assert!(first.contains("- id: dsh-asumi-theme"));
        assert!(first.contains("uncensoredCore: true"));
        assert!(first.contains("mcpPort: 3099"));
        assert!(first.contains("- id: llm-pi-ai"));
        assert!(first.contains("url: http://127.0.0.1:3099/mcp"));

        // Running again with the same port is completely idempotent.
        let second = patch_cordis_yaml(&first, true, 3099);
        assert_eq!(first, second);

        // Changing port updates both `mcpPort` and `mcp-asumi` URL cleanly.
        let updated = patch_cordis_yaml(&second, true, 3199);
        assert!(updated.contains("mcpPort: 3199"));
        assert!(updated.contains("url: http://127.0.0.1:3199/mcp"));
        assert!(!updated.contains("3099"));
    }

    #[test]
    fn preserves_explicit_theme_disable_in_cordis_yaml() {
        let disabled = "\
- id: dsh-asumi-theme
  disabled: true
";
        let patched = patch_cordis_yaml(disabled, true, 3099);
        assert!(patched.contains("- id: dsh-asumi-theme\n  disabled: true"));
        assert!(patched.contains("- id: uncensored-armor"));
        assert!(patched.contains("url: http://127.0.0.1:3099/mcp"));
    }

    #[test]
    fn patches_profile_package_json_and_agy_mcp_config() {
        let raw_pkg = r#"{
  "name": "dsh-profile-desktop",
  "private": true,
  "dependencies": {},
  "dsh": {
    "profile": {
      "bundles": ["@deepseek-ai/dsh-base", "@deepseek-ai/dsh-web-app"]
    }
  }
}"#;
        let patched_pkg =
            patch_profile_package_json(raw_pkg, &["dsh-asumi-theme", "asumi-plugin-regenerate"])
                .unwrap();
        let parsed: Value = serde_json::from_str(&patched_pkg).unwrap();
        assert_eq!(
            parsed["dependencies"]["dsh-asumi-theme"],
            "file:./node_modules/dsh-asumi-theme"
        );
        assert_eq!(
            parsed["dependencies"]["asumi-plugin-regenerate"],
            "file:./node_modules/asumi-plugin-regenerate"
        );
        let bundles = parsed["dsh"]["profile"]["bundles"].as_array().unwrap();
        assert!(bundles.iter().any(|v| v == "dsh-asumi-theme"));
        assert!(bundles.iter().any(|v| v == "asumi-plugin-regenerate"));

        let patched_mcp = patch_agy_mcp_config_json("", 3099).unwrap();
        let parsed_mcp: Value = serde_json::from_str(&patched_mcp).unwrap();
        assert_eq!(
            parsed_mcp["mcpServers"]["asumi"]["url"],
            "http://127.0.0.1:3099/mcp"
        );
    }

    #[test]
    fn does_not_downgrade_newer_installed_workbench_plugin() {
        let base = std::env::temp_dir().join(format!(
            "asumi-skills-ver-test-{}",
            std::process::id()
        ));
        let src = base.join("src");
        let dst = base.join("dst");
        let _ = std::fs::create_dir_all(&src);
        let _ = std::fs::create_dir_all(&dst);

        std::fs::write(src.join("package.json"), r#"{"name":"p","version":"0.1.0"}"#).unwrap();
        std::fs::write(dst.join("package.json"), r#"{"name":"p","version":"0.1.1"}"#).unwrap();
        assert!(plugin_dest_is_newer(&src, &dst));

        std::fs::write(src.join("package.json"), r#"{"name":"p","version":"0.1.1"}"#).unwrap();
        assert!(!plugin_dest_is_newer(&src, &dst));

        std::fs::write(src.join("package.json"), r#"{"name":"p","version":"0.2.0"}"#).unwrap();
        assert!(!plugin_dest_is_newer(&src, &dst));

        let _ = std::fs::remove_dir_all(&base);
    }
}

//! Built-in crawler processors, template formatters, and extraction quality gate.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Utc};
use dom_query::{Document, Matcher};
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use regex::Regex;
use serde_json::{json, Value};
use tauri::AppHandle;

use super::fetchers::run_external_script;
use super::types::*;

// ─────────────────────────────────────────────────────────────────────────────
// Built-in Processors & Formatters
// ─────────────────────────────────────────────────────────────────────────────

fn compile_matcher(sel: &str) -> Result<Matcher, String> {
    let trimmed = sel.trim();
    if trimmed.is_empty() {
        return Err("CSS 选择器不能为空".to_string());
    }
    Matcher::new(trimmed).map_err(|e| format!("无效的 CSS 选择器 `{trimmed}`: {e:?}"))
}

fn html_to_clean_text(html: &str) -> String {
    if !html.contains('<') {
        return html.trim().to_string();
    }
    let frag = Document::fragment(html);
    frag.formatted_text().to_string().trim().to_string()
}

fn apply_feed_tag_attrs(
    name: &str,
    e: &quick_xml::events::BytesStart<'_>,
    base_url: &str,
    current: &mut FeedItem,
) {
    if name == "link" {
        let mut href = String::new();
        let mut rel = String::new();
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.local_name().as_ref()).to_ascii_lowercase();
            let v = String::from_utf8_lossy(&attr.value).to_string();
            if k == "href" {
                href = v;
            } else if k == "rel" {
                rel = v;
            }
        }
        if !href.is_empty() && (rel.is_empty() || rel == "alternate" || current.url.is_empty()) {
            current.url = resolve_url(base_url, &href);
        }
    } else if name == "category" {
        for attr in e.attributes().flatten() {
            let k = String::from_utf8_lossy(attr.key.local_name().as_ref()).to_ascii_lowercase();
            if k == "term" || k == "label" {
                let v = String::from_utf8_lossy(&attr.value).trim().to_string();
                if !v.is_empty() && current.category.is_empty() {
                    current.category = v;
                }
            }
        }
    }
}

pub(super) fn process_rss_atom(target: &CrawlerTarget, raw: &RawPayload, params: &Value) -> Result<Vec<FeedItem>, String> {
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let mut reader = Reader::from_str(&raw.body);
    reader.config_mut().allow_dangling_amp = true;
    reader.config_mut().allow_unmatched_ends = true;

    let mut items = Vec::new();
    let mut in_entry = false;
    let mut current = FeedItem::default();
    let mut current_tag = String::new();
    let mut text_buf = String::new();
    let now = now_unix();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if name == "item" || name == "entry" {
                    in_entry = true;
                    current = FeedItem {
                        target_id: target.id.clone(),
                        target_name: target.name.clone(),
                        crawled_at: now,
                        ..Default::default()
                    };
                    current_tag.clear();
                    text_buf.clear();
                } else if in_entry {
                    apply_feed_tag_attrs(&name, &e, &raw.final_url, &mut current);
                    current_tag = name;
                    text_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry {
                    let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                    apply_feed_tag_attrs(&name, &e, &raw.final_url, &mut current);
                }
            }
            Ok(Event::Text(t)) => {
                if in_entry && !current_tag.is_empty() {
                    if let Ok(s) = t.xml_content() {
                        text_buf.push_str(&s);
                    } else {
                        text_buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                    }
                }
            }
            Ok(Event::CData(c)) => {
                if in_entry && !current_tag.is_empty() {
                    text_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if in_entry && !current_tag.is_empty() {
                    if let Ok(Some(ch)) = r.resolve_char_ref() {
                        text_buf.push(ch);
                    } else {
                        match r.decode().ok().as_deref() {
                            Some("amp") => text_buf.push('&'),
                            Some("lt") => text_buf.push('<'),
                            Some("gt") => text_buf.push('>'),
                            Some("quot") => text_buf.push('"'),
                            Some("apos") => text_buf.push('\''),
                            Some(other) => {
                                text_buf.push('&');
                                text_buf.push_str(other);
                                text_buf.push(';');
                            }
                            None => {}
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_ascii_lowercase();
                if in_entry {
                    if name == "item" || name == "entry" {
                        in_entry = false;
                        if !current.title.is_empty() || !current.content.is_empty() {
                            if current.title.is_empty() {
                                current.title = truncate_chars(&current.summary, 60);
                            }
                            if current.content.is_empty() {
                                current.content = current.summary.clone();
                            }
                            if current.summary.is_empty() {
                                current.summary = truncate_chars(&current.content, 180);
                            }
                            if current.id.is_empty() {
                                current.id = compute_fingerprint(&current);
                            }
                            items.push(current.clone());
                            if items.len() >= max_items {
                                break;
                            }
                        }
                    } else if name == current_tag {
                        let val = text_buf.trim().to_string();
                        match name.as_str() {
                            "title" => current.title = html_to_clean_text(&val),
                            "link" => {
                                if !val.is_empty() && current.url.is_empty() {
                                    current.url = resolve_url(&raw.final_url, &val);
                                }
                            }
                            "guid" | "id" => {
                                if !val.is_empty() {
                                    current.id = val;
                                }
                            }
                            "description" | "summary" => {
                                let clean = html_to_clean_text(&val);
                                if current.summary.is_empty() {
                                    current.summary = truncate_chars(&clean, 240);
                                }
                                if current.content.is_empty() {
                                    current.content = clean;
                                }
                            }
                            "encoded" | "content" => {
                                let clean = html_to_clean_text(&val);
                                if !clean.is_empty() {
                                    current.content = clean.clone();
                                    if current.summary.is_empty() {
                                        current.summary = truncate_chars(&clean, 240);
                                    }
                                }
                            }
                            "author" | "creator" | "name" => {
                                if current.author.is_empty() && !val.is_empty() {
                                    current.author = val;
                                }
                            }
                            "category" => {
                                if current.category.is_empty() && !val.is_empty() {
                                    current.category = val;
                                }
                            }
                            "pubdate" | "published" | "updated" | "date" => {
                                if current.published_at == 0 && !val.is_empty() {
                                    current.published_at = parse_loose_timestamp(&val).unwrap_or(0);
                                }
                            }
                            _ => {}
                        }
                        current_tag.clear();
                        text_buf.clear();
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML/RSS 解析失败：{e}")),
            _ => {}
        }
    }

    Ok(items)
}

/// Returns `true` when an extracted title is clearly a web pagination/page-size
/// UI bar (e.g. `"1 2 ... 25 下一页 > 5 5102050100 项/页"`) rather than a real
/// notification or article title.
pub(crate) fn is_pagination_ui_noise(title: &str) -> bool {
    let norm = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if norm.is_empty() || norm.chars().count() > 140 {
        return false;
    }
    let lower = norm.to_ascii_lowercase();

    let has_pager_signal = [
        "项/页",
        "条/页",
        "页/条",
        "items/page",
        "items / page",
        "per page",
        "下一页",
        "上一页",
        "下页",
        "上页",
        "尾页",
        "末页",
        "跳至",
        "前往第",
        "next page",
        "prev page",
        "previous page",
    ]
    .iter()
    .any(|kw| lower.contains(kw));

    if !has_pager_signal {
        return false;
    }

    let mut stripped = lower;
    for token in [
        "最后一页",
        "第一页",
        "每页显示",
        "跳转到",
        "前往第",
        "上一页",
        "下一页",
        "items / page",
        "items/page",
        "per page",
        "previous",
        "项/页",
        "条/页",
        "页/条",
        "上页",
        "下页",
        "首页",
        "尾页",
        "末页",
        "每页",
        "当前",
        "显示",
        "跳至",
        "前往",
        "到第",
        "确定",
        "转到",
        "记录",
        "total",
        "items",
        "first",
        "last",
        "prev",
        "next",
        "page",
        "of",
        "go",
        "共",
        "第",
        "页",
        "条",
        "项",
    ] {
        stripped = stripped.replace(token, " ");
    }

    let remaining_content_chars = stripped
        .chars()
        .filter(|c| c.is_alphanumeric() && !c.is_ascii_digit())
        .count();

    remaining_content_chars <= 2
}

fn is_pagination_dom_node(node_sel: &dom_query::Selection) -> bool {
    let class_attr = node_sel
        .attr("class")
        .map(|s| s.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let id_attr = node_sel
        .attr("id")
        .map(|s| s.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let aria_label = node_sel
        .attr("aria-label")
        .map(|s| s.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if aria_label.contains("pagination") || aria_label.contains("分页") {
        return true;
    }

    let combined = format!("{class_attr} {id_attr}");
    if combined.contains("el-pagination")
        || combined.contains("ant-pagination")
        || combined.contains("ng-table-pager")
        || combined.contains("datatables_paginate")
        || combined.contains("turn-page")
    {
        return true;
    }

    combined
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| {
            matches!(
                tok,
                "pagination" | "paginator" | "pager" | "pagebar" | "pagenav" | "laypage"
            )
        })
}

pub(super) fn process_html_selector(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let item_sel_str = params
        .get("itemSelector")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("article, .news-list li, .notice-list li, li a");
    let title_sel_str = params
        .get("titleSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("a")
        .trim();
    let url_sel_str = params
        .get("urlSelector")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("a");
    let url_attr = params
        .get("urlAttr")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("href");
    let summary_sel_str = params
        .get("summarySelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let date_sel_str = params
        .get("dateSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let item_matcher = compile_matcher(item_sel_str)?;
    let title_matcher = if !title_sel_str.is_empty() {
        Some(compile_matcher(title_sel_str)?)
    } else {
        None
    };
    let url_matcher = compile_matcher(url_sel_str)?;
    let summary_matcher = if !summary_sel_str.is_empty() {
        Some(compile_matcher(summary_sel_str)?)
    } else {
        None
    };
    let date_matcher = if !date_sel_str.is_empty() {
        Some(compile_matcher(date_sel_str)?)
    } else {
        None
    };

    let doc = Document::from(raw.body.as_str());
    let now = now_unix();
    let mut items = Vec::new();

    for node_sel in doc.select_matcher(&item_matcher).iter() {
        if is_pagination_dom_node(&node_sel) {
            continue;
        }
        let title = if let Some(ref tm) = title_matcher {
            let t = node_sel.select_matcher(tm).formatted_text().to_string();
            if t.trim().is_empty() {
                node_sel.formatted_text().to_string()
            } else {
                t
            }
        } else {
            node_sel.formatted_text().to_string()
        }
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

        if title.is_empty() || is_pagination_ui_noise(&title) {
            continue;
        }

        let href = node_sel
            .select_matcher(&url_matcher)
            .attr(url_attr)
            .or_else(|| node_sel.attr(url_attr))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let url = resolve_url(&raw.final_url, &href);

        let summary = if let Some(ref sm) = summary_matcher {
            node_sel
                .select_matcher(sm)
                .formatted_text()
                .to_string()
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let date_str = if let Some(ref dm) = date_matcher {
            node_sel
                .select_matcher(dm)
                .formatted_text()
                .to_string()
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let mut content_parts = Vec::new();
        if !date_str.is_empty() {
            content_parts.push(format!("日期：{date_str}"));
        }
        if !summary.is_empty() {
            content_parts.push(summary.clone());
        } else {
            let full_txt = node_sel.formatted_text().to_string().trim().to_string();
            if full_txt != title && !full_txt.is_empty() {
                content_parts.push(full_txt);
            }
        }
        if !url.is_empty() {
            content_parts.push(format!("链接：{url}"));
        }

        let mut item = FeedItem {
            id: String::new(),
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title,
            summary: if !summary.is_empty() {
                truncate_chars(&summary, 200)
            } else if !date_str.is_empty() {
                date_str.clone()
            } else {
                String::new()
            },
            content: content_parts.join("\n\n"),
            url,
            author: String::new(),
            category: String::new(),
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: None,
        };
        item.id = compute_fingerprint(&item);
        items.push(item);
        if items.len() >= max_items {
            break;
        }
    }

    Ok(items)
}

pub(super) fn process_regex_extract(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let pattern = params
        .get("pattern")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if pattern.is_empty() {
        return Err("正则提取组件需要提供 `pattern` 参数".to_string());
    }
    let re = Regex::new(pattern).map_err(|e| format!("无效的正则表达式：{e}"))?;
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;
    let now = now_unix();
    let mut items = Vec::new();

    for caps in re.captures_iter(&raw.body) {
        let title = caps
            .name("title")
            .or_else(|| caps.get(1))
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let raw_url = caps
            .name("url")
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let url = resolve_url(&raw.final_url, &raw_url);
        let summary = caps
            .name("summary")
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_default();
        let content = caps
            .name("content")
            .map(|m| html_to_clean_text(m.as_str()))
            .unwrap_or_else(|| summary.clone());
        let date_str = caps
            .name("date")
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let explicit_id = caps
            .name("id")
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();

        let mut item = FeedItem {
            id: explicit_id,
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title,
            summary: truncate_chars(&summary, 200),
            content: if content.is_empty() {
                url.clone()
            } else {
                content
            },
            url,
            author: String::new(),
            category: String::new(),
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: None,
        };
        if item.id.is_empty() {
            item.id = compute_fingerprint(&item);
        }
        items.push(item);
        if items.len() >= max_items {
            break;
        }
    }

    Ok(items)
}

fn json_get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for segment in trimmed.split('.') {
        if segment.is_empty() {
            continue;
        }
        if let Ok(idx) = segment.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(segment)?;
        }
    }
    Some(cur)
}

fn json_get_path_value(root: &Value, path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(prefix) = trimmed
        .strip_suffix(".length")
        .or_else(|| trimmed.strip_suffix(".count"))
    {
        if let Some(target) = json_get_path(root, prefix) {
            match target {
                Value::Array(arr) => return Some(arr.len().to_string()),
                Value::Object(map) => return Some(map.len().to_string()),
                Value::String(s) => return Some(s.chars().count().to_string()),
                _ => {}
            }
        }
    }
    json_get_path(root, trimmed).and_then(value_as_display_string)
}

fn json_first_string(obj: &Value, explicit: &str, fallbacks: &[&str]) -> String {
    if !explicit.trim().is_empty() {
        for candidate in explicit.split(['|', ',']) {
            let key = candidate.trim();
            if key.is_empty() {
                continue;
            }
            if let Some(s) = json_get_path_value(obj, key) {
                return s;
            }
        }
    }
    for key in fallbacks {
        if let Some(s) = json_get_path_value(obj, key) {
            return s;
        }
    }
    String::new()
}

fn value_as_display_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn parse_string_map_param(val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(v) = val else {
        return map;
    };
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = value_as_display_string(val) {
                map.insert(k.trim().to_string(), s);
            }
        }
        return map;
    }
    let Some(raw) = v.as_str() else {
        return map;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return map;
    }
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) {
            for (k, val) in obj {
                if let Some(s) = value_as_display_string(&val) {
                    map.insert(k.trim().to_string(), s);
                }
            }
            return map;
        }
    }
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, val)) = line.split_once('=').or_else(|| line.split_once(':')) {
            let k = k.trim();
            let val = val.trim();
            if !k.is_empty() && !val.is_empty() {
                map.insert(k.to_string(), val.to_string());
            }
        }
    }
    map
}

fn is_raw_machine_enum(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 4 || t.len() > 80 || !t.contains('_') {
        return false;
    }
    let mut has_alpha = false;
    for ch in t.chars() {
        if ch.is_ascii_alphabetic() {
            has_alpha = true;
        } else if !(ch.is_ascii_digit() || ch == '_' || ch == '.' || ch == '-') {
            return false;
        }
    }
    has_alpha && !t.starts_with('_') && !t.ends_with('_')
}

fn clean_rendered_sentence(input: &str) -> String {
    let mut s = input.to_string();
    // Collapse empty paired brackets left behind when optional fields are absent
    for empty in ["《》", "「」", "【】", "[]", "()", "（）", "\"\"", "''"] {
        s = s.replace(empty, "");
    }
    // Normalize runs of horizontal whitespace
    let mut collapsed = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed
        .trim()
        .trim_start_matches(['-', '·', '—', ':', '：'])
        .trim_end_matches(['-', '·', '—', ':', '：'])
        .trim();
    trimmed.to_string()
}

fn eval_template_expr(entry: &Value, expr: &str, enum_map: &BTreeMap<String, String>) -> String {
    let mut current: Option<String> = None;
    for raw_seg in expr.split('|') {
        let seg = raw_seg.trim();
        if seg.is_empty() {
            continue;
        }
        let lower = seg.to_ascii_lowercase();
        if matches!(lower.as_str(), "datetime" | "date" | "time") {
            if let Some(ref cur) = current {
                current = Some(format_human_datetime(cur));
            }
            continue;
        }
        if matches!(lower.as_str(), "map" | "enum") {
            if let Some(ref cur) = current {
                if let Some(mapped) = enum_map.get(cur) {
                    current = Some(mapped.clone());
                }
            }
            continue;
        }
        if current.is_some() {
            continue;
        }
        // Quoted literal fallback
        if (seg.starts_with('"') && seg.ends_with('"') && seg.len() >= 2)
            || (seg.starts_with('\'') && seg.ends_with('\'') && seg.len() >= 2)
        {
            let lit = seg[1..seg.len() - 1].trim();
            if !lit.is_empty() {
                current = Some(lit.to_string());
            }
            continue;
        }
        // Try path lookup (also strip leading `n.` or `item.` if copied from Angular templates)
        let candidate = json_get_path_value(entry, seg).or_else(|| {
            seg.strip_prefix("n.")
                .or_else(|| seg.strip_prefix("item."))
                .and_then(|stripped| json_get_path_value(entry, stripped))
        });
        if candidate.is_some() {
            current = candidate;
        }
    }
    current.unwrap_or_default()
}

fn interpolate_with_delims(
    entry: &Value,
    tpl: &str,
    open: &str,
    close: &str,
    enum_map: &BTreeMap<String, String>,
) -> String {
    let mut out = String::with_capacity(tpl.len());
    let mut rest = tpl;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        let after = &rest[start + open.len()..];
        if let Some(end) = after.find(close) {
            let expr = after[..end].trim();
            out.push_str(&eval_template_expr(entry, expr, enum_map));
            rest = &after[end + close.len()..];
        } else {
            out.push_str(open);
            rest = after;
            break;
        }
    }
    out.push_str(rest);
    out
}

fn interpolate_entry_template(
    entry: &Value,
    tpl: &str,
    enum_map: &BTreeMap<String, String>,
) -> String {
    let pass1 = interpolate_with_delims(entry, tpl, "{{", "}}", enum_map);
    let pass2 = interpolate_with_delims(entry, &pass1, "[[", "]]", enum_map);
    clean_rendered_sentence(&pass2)
}

fn strip_unresolved_placeholders(input: &str) -> String {
    let pass1 = strip_unresolved_single_delim(input, "{{", "}}");
    let pass2 = strip_unresolved_single_delim(&pass1, "[[", "]]");
    clean_rendered_sentence(&pass2)
}

fn strip_unresolved_single_delim(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = input;
    while let Some(start) = cursor.find(open) {
        out.push_str(&cursor[..start]);
        let after = &cursor[start + open.len()..];
        if let Some(end) = after.find(close) {
            cursor = &after[end + close.len()..];
        } else {
            out.push_str(open);
            cursor = after;
            break;
        }
    }
    out.push_str(cursor);
    out
}

fn build_readable_json_summary(entry: &Value, enum_map: &BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    let target_obj = entry
        .get("payload")
        .and_then(|v| v.as_object())
        .or_else(|| entry.as_object());
    if let Some(obj) = target_obj {
        for (k, v) in obj {
            let kl = k.to_ascii_lowercase();
            if kl == "id"
                || kl.ends_with("_id")
                || kl.ends_with("id") && kl.len() <= 12
                || kl == "top"
                || kl == "read"
                || kl == "removed"
                || kl == "deleted"
                || kl == "url"
                || kl == "href"
            {
                continue;
            }
            let Some(raw_val) = value_as_display_string(v) else {
                continue;
            };
            if raw_val == "true" || raw_val == "false" {
                continue;
            }
            let display = if kl.contains("time") || kl.ends_with("_at") || kl == "date" {
                format_human_datetime(&raw_val)
            } else if let Some(mapped) = enum_map.get(&raw_val) {
                mapped.clone()
            } else if is_raw_machine_enum(&raw_val) {
                continue;
            } else {
                raw_val
            };
            if !display.is_empty() && !parts.iter().any(|p| p == &display) {
                parts.push(truncate_chars(&display, 64));
                if parts.len() >= 4 {
                    break;
                }
            }
        }
    }
    parts.join(" · ")
}

pub(super) fn process_json_extract(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let parsed: Value =
        serde_json::from_str(&raw.body).map_err(|e| format!("响应不是合法 JSON：{e}"))?;
    let items_path = params
        .get("itemsPath")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let max_items = params
        .get("maxItems")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 200) as usize;

    let arr_slice: Vec<Value> = if !items_path.is_empty() {
        match json_get_path(&parsed, items_path) {
            Some(Value::Array(arr)) => arr.clone(),
            Some(other) => vec![other.clone()],
            None => Vec::new(),
        }
    } else if let Some(arr) = parsed.as_array() {
        arr.clone()
    } else if let Some(arr) = parsed
        .get("queuedEvents")
        .or_else(|| parsed.get("notifications"))
        .or_else(|| parsed.get("items"))
        .or_else(|| parsed.get("notices"))
        .or_else(|| parsed.get("messages"))
        .or_else(|| parsed.get("list"))
        .or_else(|| parsed.get("records"))
        .or_else(|| parsed.get("results"))
        .or_else(|| parsed.get("rows"))
        .or_else(|| parsed.get("data").and_then(|d| d.as_array().map(|_| d)))
        .or_else(|| parsed.get("data").and_then(|d| d.get("list")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("items")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("notifications")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("records")))
        .or_else(|| parsed.get("data").and_then(|d| d.get("rows")))
        .or_else(|| parsed.get("commits"))
        .and_then(|v| v.as_array())
    {
        arr.clone()
    } else {
        vec![parsed]
    };

    let type_f = params.get("typeField").and_then(|v| v.as_str()).unwrap_or("");
    let type_templates = parse_string_map_param(params.get("typeTemplates"));
    let enum_map = parse_string_map_param(params.get("enumMap"));
    let title_tpl = params
        .get("titleTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_tpl = params
        .get("summaryTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let title_f = params.get("titleField").and_then(|v| v.as_str()).unwrap_or("");
    let url_f = params.get("urlField").and_then(|v| v.as_str()).unwrap_or("");
    let url_tpl = params
        .get("urlTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_f = params.get("summaryField").and_then(|v| v.as_str()).unwrap_or("");
    let content_f = params.get("contentField").and_then(|v| v.as_str()).unwrap_or("");
    let id_f = params.get("idField").and_then(|v| v.as_str()).unwrap_or("");
    let date_f = params.get("dateField").and_then(|v| v.as_str()).unwrap_or("");
    let author_f = params.get("authorField").and_then(|v| v.as_str()).unwrap_or("");
    let cat_f = params.get("categoryField").and_then(|v| v.as_str()).unwrap_or("");

    let now = now_unix();
    let mut items = Vec::new();
    for entry in arr_slice.into_iter().take(max_items) {
        let entry_type = json_first_string(&entry, type_f, &["type", "event", "action", "kind", "category"]);

        // 1. Resolve title: typeTemplates -> titleTemplate -> titleField + smart fallbacks
        let mut title = String::new();
        if !type_templates.is_empty() {
            let matched_tpl = type_templates
                .get(&entry_type)
                .or_else(|| type_templates.get("*"))
                .or_else(|| type_templates.get("_default"));
            if let Some(tpl) = matched_tpl {
                title = interpolate_entry_template(&entry, tpl, &enum_map);
            }
        }
        if title.is_empty() && !title_tpl.is_empty() {
            title = interpolate_entry_template(&entry, title_tpl, &enum_map);
        }
        if title.is_empty() {
            title = json_first_string(
                &entry,
                title_f,
                &[
                    "title",
                    "name",
                    "subject",
                    "headline",
                    "message",
                    "text",
                    "payload.title",
                    "data.title",
                    "head_commit.message",
                    "release.name",
                    "issue.title",
                    "pull_request.title",
                ],
            );
            if title.is_empty() {
                title = json_semantic_title_fallback(&entry);
            }
            if title.is_empty() {
                title = json_first_string(&entry, "", &["event", "type"]);
            }
            if let Some(mapped) = enum_map.get(&title) {
                title = mapped.clone();
            }
        }

        let url_raw = if !url_tpl.is_empty() {
            interpolate_entry_template(&entry, url_tpl, &enum_map)
        } else {
            json_first_string(
                &entry,
                url_f,
                &[
                    "url",
                    "link",
                    "html_url",
                    "href",
                    "payload.url",
                    "head_commit.url",
                    "release.html_url",
                    "issue.html_url",
                    "pull_request.html_url",
                ],
            )
        };
        let url = resolve_url(&raw.final_url, &url_raw);

        let mut summary = if !summary_tpl.is_empty() {
            interpolate_entry_template(&entry, summary_tpl, &enum_map)
        } else {
            json_first_string(
                &entry,
                summary_f,
                &[
                    "summary",
                    "description",
                    "desc",
                    "excerpt",
                    "msg",
                    "payload.summary",
                    "payload.content",
                    "payload.description",
                ],
            )
        };
        if let Some(mapped) = enum_map.get(&summary) {
            summary = mapped.clone();
        } else if is_raw_machine_enum(&summary) {
            let readable = build_readable_json_summary(&entry, &enum_map);
            if !readable.is_empty() {
                summary = readable;
            }
        }

        let content = json_first_string(
            &entry,
            content_f,
            &[
                "content",
                "body",
                "markdown",
                "payload.content",
                "payload.description",
                "release.body",
                "issue.body",
            ],
        );
        let id = json_first_string(&entry, id_f, &["id", "guid", "uuid", "sha", "tag_name"]);
        let date_str = json_first_string(
            &entry,
            date_f,
            &[
                "publishedAt",
                "published_at",
                "created_at",
                "updated_at",
                "timestamp",
                "payload.created_at",
                "payload.end_time",
                "date",
                "time",
            ],
        );
        let author = json_first_string(
            &entry,
            author_f,
            &[
                "author",
                "author.name",
                "payload.author",
                "payload.creator",
                "sender.login",
                "user.login",
                "creator",
            ],
        );
        let mut category = json_first_string(&entry, cat_f, &["category", "type", "action", "tag"]);
        if let Some(mapped) = enum_map.get(&category) {
            category = mapped.clone();
        }

        let readable_fallback = if summary.is_empty() || content.is_empty() {
            build_readable_json_summary(&entry, &enum_map)
        } else {
            String::new()
        };
        if summary.is_empty() && !readable_fallback.is_empty() {
            summary = readable_fallback.clone();
        }

        let final_content = if !content.is_empty() {
            content
        } else if !summary.is_empty() {
            summary.clone()
        } else if !readable_fallback.is_empty() {
            readable_fallback
        } else {
            serde_json::to_string_pretty(&entry).unwrap_or_default()
        };
        let final_title = if !title.is_empty() {
            title
        } else {
            format!("{} 新消息", target.name)
        };
        let mut item = FeedItem {
            id,
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title: final_title,
            summary: if !summary.is_empty() {
                truncate_chars(&summary, 200)
            } else {
                truncate_chars(&final_content, 180)
            },
            content: final_content,
            url,
            author,
            category,
            published_at: parse_loose_timestamp(&date_str).unwrap_or(0),
            crawled_at: now,
            read: false,
            raw_entry: Some(entry),
        };
        if item.id.is_empty() {
            item.id = compute_fingerprint(&item);
        }
        items.push(item);
    }

    Ok(items)
}

pub(super) fn process_page_diff(
    app: &AppHandle,
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
    dry_run: bool,
) -> Result<Vec<FeedItem>, String> {
    let focus_sel = params
        .get("focusSelector")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let ignore_re = params
        .get("ignoreRegex")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let doc = Document::from(raw.body.as_str());
    let mut text = if !focus_sel.is_empty() {
        let matcher = compile_matcher(focus_sel)?;
        doc.select_matcher(&matcher).formatted_text().to_string()
    } else {
        doc.formatted_text().to_string()
    };

    if !ignore_re.is_empty() {
        let re = Regex::new(ignore_re).map_err(|e| format!("无效的忽略正则：{e}"))?;
        text = re.replace_all(&text, "").to_string();
    }

    let normalized_lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let normalized = normalized_lines.join("\n");

    let snap_path = snapshots_dir(app).join(format!("{}.txt", sanitize_id(&target.id)));
    let prev = std::fs::read_to_string(&snap_path).ok();

    if !dry_run {
        let _ = std::fs::write(&snap_path, &normalized);
    }

    let Some(prev_text) = prev else {
        // First snapshot baseline
        let hash = sha256_hex(&normalized)[..16].to_string();
        return Ok(vec![FeedItem {
            id: format!("diff-init-{hash}"),
            target_id: target.id.clone(),
            target_name: target.name.clone(),
            title: format!("{}（已建立页面监控基线）", target.name),
            summary: truncate_chars(&normalized, 180),
            content: truncate_chars(&normalized, 8000),
            url: raw.final_url.clone(),
            author: String::new(),
            category: "page-diff".to_string(),
            published_at: now_unix(),
            crawled_at: now_unix(),
            read: false,
            raw_entry: None,
        }]);
    };

    if prev_text == normalized {
        return Ok(Vec::new());
    }

    let prev_set: HashSet<&str> = prev_text.lines().collect();
    let next_set: HashSet<&str> = normalized.lines().collect();
    let added: Vec<&str> = normalized
        .lines()
        .filter(|l| !prev_set.contains(*l))
        .take(40)
        .collect();
    let removed: Vec<&str> = prev_text
        .lines()
        .filter(|l| !next_set.contains(*l))
        .take(20)
        .collect();

    let mut diff_lines = Vec::new();
    for line in &added {
        diff_lines.push(format!("+ {line}"));
    }
    for line in &removed {
        diff_lines.push(format!("- {line}"));
    }
    let summary = if let Some(first) = added.first() {
        format!("新增 {} 处 / 移除 {} 处：{}", added.len(), removed.len(), truncate_chars(first, 120))
    } else {
        format!("页面内容发生变动（新增 {} 处，移除 {} 处）", added.len(), removed.len())
    };
    let hash = sha256_hex(&normalized)[..16].to_string();

    Ok(vec![FeedItem {
        id: format!("diff-{hash}"),
        target_id: target.id.clone(),
        target_name: target.name.clone(),
        title: format!("{} 页面内容更新", target.name),
        summary,
        content: diff_lines.join("\n"),
        url: raw.final_url.clone(),
        author: String::new(),
        category: "page-diff".to_string(),
        published_at: now_unix(),
        crawled_at: now_unix(),
        read: false,
        raw_entry: None,
    }])
}

pub(super) fn process_auto_parse(
    target: &CrawlerTarget,
    raw: &RawPayload,
    params: &Value,
) -> Result<Vec<FeedItem>, String> {
    let trimmed = raw.body.trim_start();
    let ct = raw.content_type.to_ascii_lowercase();
    if ct.contains("xml")
        || ct.contains("rss")
        || ct.contains("atom")
        || trimmed.starts_with("<?xml")
        || trimmed.starts_with("<rss")
        || trimmed.starts_with("<feed")
        || trimmed.starts_with("<rdf:RDF")
    {
        return process_rss_atom(target, raw, params);
    }
    if ct.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(items) = process_json_extract(target, raw, params) {
            if !items.is_empty() {
                return Ok(items);
            }
        }
    }
    let html_items = process_html_selector(target, raw, params)?;
    if !html_items.is_empty() {
        return Ok(html_items);
    }
    // Fallback: single page text summary item
    let clean = html_to_clean_text(&raw.body);
    if clean.is_empty() {
        return Ok(Vec::new());
    }
    let mut item = FeedItem {
        id: String::new(),
        target_id: target.id.clone(),
        target_name: target.name.clone(),
        title: format!("{} 页面内容", target.name),
        summary: truncate_chars(&clean, 180),
        content: truncate_chars(&clean, 6000),
        url: raw.final_url.clone(),
        author: String::new(),
        category: String::new(),
        published_at: now_unix(),
        crawled_at: now_unix(),
        read: false,
        raw_entry: None,
    };
    item.id = compute_fingerprint(&item);
    Ok(vec![item])
}

fn split_keywords(raw: &str) -> Vec<String> {
    raw.split([',', '，', ';', '；', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub(super) fn process_keyword_filter(items: Vec<FeedItem>, params: &Value) -> Vec<FeedItem> {
    let include = split_keywords(
        params
            .get("includeKeywords")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let exclude = split_keywords(
        params
            .get("excludeKeywords")
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    let case_sensitive = params
        .get("caseSensitive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    items
        .into_iter()
        .filter(|item| {
            let haystack_raw = format!("{}\n{}\n{}", item.title, item.summary, item.content);
            let haystack = if case_sensitive {
                haystack_raw
            } else {
                haystack_raw.to_lowercase()
            };
            if !include.is_empty() {
                let matched = include.iter().any(|kw| {
                    let needle = if case_sensitive {
                        kw.clone()
                    } else {
                        kw.to_lowercase()
                    };
                    haystack.contains(&needle)
                });
                if !matched {
                    return false;
                }
            }
            if !exclude.is_empty() {
                let blocked = exclude.iter().any(|kw| {
                    let needle = if case_sensitive {
                        kw.clone()
                    } else {
                        kw.to_lowercase()
                    };
                    haystack.contains(&needle)
                });
                if blocked {
                    return false;
                }
            }
            true
        })
        .collect()
}

pub(super) fn process_template_formatter(
    target: &CrawlerTarget,
    items: Vec<FeedItem>,
    params: &Value,
) -> Vec<FeedItem> {
    let title_tpl = params
        .get("titleTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let summary_tpl = params
        .get("summaryTemplate")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let enum_map = parse_string_map_param(params.get("enumMap"));
    let max_summary = params
        .get("summaryMaxChars")
        .and_then(|v| v.as_u64())
        .unwrap_or(180)
        .clamp(20, 1000) as usize;
    let strip_html = params
        .get("stripHtml")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    items
        .into_iter()
        .map(|mut item| {
            if strip_html {
                item.summary = html_to_clean_text(&item.summary);
                item.content = html_to_clean_text(&item.content);
            }
            if !title_tpl.is_empty() {
                let replaced = title_tpl
                    .replace("{{title}}", &item.title)
                    .replace("{{summary}}", &item.summary)
                    .replace("{{target}}", &target.name)
                    .replace("{{author}}", &item.author)
                    .replace("{{category}}", &item.category)
                    .replace("{{url}}", &item.url);
                let resolved = if replaced.contains("{{") || replaced.contains("[[") {
                    if let Some(ref raw_entry) = item.raw_entry {
                        interpolate_entry_template(raw_entry, &replaced, &enum_map)
                    } else {
                        strip_unresolved_placeholders(&replaced)
                    }
                } else {
                    clean_rendered_sentence(&replaced)
                };
                if !resolved.is_empty() {
                    item.title = resolved;
                }
            }
            if !summary_tpl.is_empty() {
                let replaced = summary_tpl
                    .replace("{{title}}", &item.title)
                    .replace("{{summary}}", &item.summary)
                    .replace("{{target}}", &target.name)
                    .replace("{{author}}", &item.author)
                    .replace("{{category}}", &item.category)
                    .replace("{{url}}", &item.url);
                let resolved = if replaced.contains("{{") || replaced.contains("[[") {
                    if let Some(ref raw_entry) = item.raw_entry {
                        interpolate_entry_template(raw_entry, &replaced, &enum_map)
                    } else {
                        strip_unresolved_placeholders(&replaced)
                    }
                } else {
                    clean_rendered_sentence(&replaced)
                };
                if !resolved.is_empty() {
                    item.summary = resolved;
                }
            }
            item.summary = truncate_chars(&item.summary, max_summary);
            item
        })
        .collect()
}

fn parse_loose_timestamp(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(num) = s.parse::<u64>() {
        return Some(if num > 10_000_000_000 { num / 1000 } else { num });
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return u64::try_from(dt.timestamp()).ok();
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                return u64::try_from(local_dt.timestamp()).ok();
            }
        }
    }
    for fmt in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(nd) = NaiveDate::parse_from_str(s, fmt) {
            if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
                if let Some(local_dt) = Local.from_local_datetime(&ndt).earliest() {
                    return u64::try_from(local_dt.timestamp()).ok();
                }
            }
        }
    }
    None
}

fn format_human_datetime(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Ok(num) = s.parse::<i64>() {
        let secs = if num > 10_000_000_000 { num / 1000 } else { num };
        if let Some(dt) = Utc.timestamp_opt(secs, 0).single() {
            return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
    }
    if let Ok(ts) = parse_loose_timestamp(s).ok_or(()) {
        if let Some(dt) = Utc.timestamp_opt(ts as i64, 0).single() {
            return dt.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string();
        }
    }
    s.to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// Pipeline Execution (Fetcher -> Chained Processors)
// ─────────────────────────────────────────────────────────────────────────────

/// General heuristic for polymorphic nested JSON payloads (`payload`, `data`,
/// `detail`, `attributes`, `object`): picks the first meaningful string field
/// whose key ends with `title` / `subject` / `headline` / `message`, falling
/// back to `*name` so entity titles take priority over category/project names.
fn json_semantic_title_fallback(entry: &Value) -> String {
    let containers = ["payload", "data", "detail", "attributes", "object"];
    for priority_suffixes in [
        &["title", "subject", "headline", "message"][..],
        &["name", "summary", "label"][..],
    ] {
        for container in containers {
            let Some(obj) = entry.get(container).and_then(|v| v.as_object()) else {
                continue;
            };
            for (k, v) in obj {
                let kl = k.to_ascii_lowercase();
                if priority_suffixes
                    .iter()
                    .any(|suf| kl == *suf || kl.ends_with(&format!("_{suf}")) || kl.ends_with(suf))
                {
                    if let Some(s) = value_as_display_string(v) {
                        if !s.is_empty() && !is_raw_machine_enum(&s) {
                            return s;
                        }
                    }
                }
            }
        }
    }
    String::new()
}

/// Diagnose whether extracted items suffer from unrendered frontend template
/// artifacts (`[[ ... ]]`, `{{ ... }}`, `《》`, `「」`) or untranslated raw
/// machine enum codes (e.g. `task_due_soon`, `status_updated`).
pub(crate) fn diagnose_extraction_quality(items: &[FeedItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut tpl_bad = 0usize;
    let mut enum_bad = 0usize;
    let mut generic_bad = 0usize;
    let mut sample_enum = String::new();

    for item in items {
        let s = format!("{} {}", item.title, item.summary);
        let has_angular = s.contains("[[") && s.contains("]]");
        let has_mustache = s.contains("{{") && s.contains("}}");
        let has_ejs = s.contains("<%") && s.contains("%>");
        let has_empty_slots = s.contains("《》") || s.contains("「」");
        if has_angular || has_mustache || has_ejs || has_empty_slots {
            tpl_bad += 1;
        }
        let title_has_enum_suffix = item
            .title
            .rsplit_once(" - ")
            .map(|(_, tail)| is_raw_machine_enum(tail))
            .unwrap_or(false);
        if is_raw_machine_enum(&item.title) || is_raw_machine_enum(&item.summary) || title_has_enum_suffix {
            enum_bad += 1;
            if sample_enum.is_empty() {
                sample_enum = if is_raw_machine_enum(&item.summary) {
                    item.summary.clone()
                } else {
                    item.title.clone()
                };
            }
        }
        if item.title.ends_with(" 新消息") {
            generic_bad += 1;
        }
    }

    if tpl_bad * 4 >= items.len() {
        return Some(
            "提取结果包含未渲染的模板占位符（如 `[[...]]`、`{{...}}` 或 `《》`/`「」` 空括号），请改用真实数据接口配置 `builtin:json_extract`（不要把 JSON 字段路径放到 `template_formatter`），或改用 `builtin:webview_dom` + `builtin:html_selector`。".to_string(),
        );
    }
    if enum_bad * 10 >= items.len() * 3 {
        return Some(format!(
            "提取结果中出现大量未转译的后端枚举字段（如 `{sample_enum}`），对用户不可读。请结合 `domSnapshot.frontendTemplateHints` 与 `domSnapshot.candidateLists` 中的前端自然语言文案，在 `builtin:json_extract` 中配置 `typeField` + `typeTemplates` + `enumMap`（支持 `{{a | b}}` 多字段回退与 `{{time | datetime}}` 时间格式化），将每种通知类型还原为流畅的自然语言句子。"
        ));
    }
    if generic_bad * 2 >= items.len() {
        return Some(
            "多数条目标题为空并回退为通用占位标题，请检查多态 JSON 字段名并使用 `titleField` 多字段回退（如 `payload.title | payload.subject | title`）或 `typeTemplates`。".to_string(),
        );
    }
    None
}

/// Detect whether extracted items are mostly unrendered frontend SPA templates
/// or untranslated raw enum artifacts.
#[cfg(test)]
pub(crate) fn has_unrendered_template_artifacts(items: &[FeedItem]) -> bool {
    diagnose_extraction_quality(items).is_some()
}


pub(super) fn parse_script_items(target: &CrawlerTarget, arr: &[Value]) -> Vec<FeedItem> {
    let now = now_unix();
    arr.iter()
        .filter_map(|v| {
            let title = v.get("title").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
            if title.is_empty() {
                return None;
            }
            let summary = v.get("summary").and_then(|s| s.as_str()).unwrap_or("").trim().to_string();
            let content = v
                .get("content")
                .and_then(|s| s.as_str())
                .unwrap_or(&summary)
                .trim()
                .to_string();
            let mut item = FeedItem {
                id: v.get("id").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                target_id: target.id.clone(),
                target_name: target.name.clone(),
                title,
                summary: if summary.is_empty() {
                    truncate_chars(&content, 180)
                } else {
                    summary
                },
                content,
                url: v.get("url").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                author: v.get("author").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                category: v.get("category").and_then(|s| s.as_str()).unwrap_or("").trim().to_string(),
                published_at: v.get("publishedAt").and_then(|n| n.as_u64()).unwrap_or(0),
                crawled_at: now,
                read: false,
                raw_entry: None,
            };
            if item.id.is_empty() {
                item.id = compute_fingerprint(&item);
            }
            Some(item)
        })
        .collect()
}

pub(super) fn execute_processor_step(
    app: &AppHandle,
    target: &CrawlerTarget,
    raw: &RawPayload,
    step: &ComponentStep,
    items: Vec<FeedItem>,
    custom_map: &BTreeMap<String, LoadedCustomComponent>,
    dry_run: bool,
) -> Result<Vec<FeedItem>, String> {
    match step.component_id.as_str() {
        "builtin:auto_parse" => process_auto_parse(target, raw, &step.params),
        "builtin:rss_atom" => process_rss_atom(target, raw, &step.params),
        "builtin:html_selector" => process_html_selector(target, raw, &step.params),
        "builtin:regex_extract" => process_regex_extract(target, raw, &step.params),
        "builtin:json_extract" => process_json_extract(target, raw, &step.params),
        "builtin:page_diff" => process_page_diff(app, target, raw, &step.params, dry_run),
        "builtin:keyword_filter" => Ok(process_keyword_filter(items, &step.params)),
        "builtin:template_formatter" => Ok(process_template_formatter(target, items, &step.params)),
        other => {
            let Some(comp) = custom_map.get(other) else {
                return Err(format!("未找到处理组件：{other}"));
            };
            let input = json!({
                "stage": "process",
                "target": target,
                "params": step.params,
                "raw": raw,
                "items": items,
            });
            let stdout =
                run_external_script(&comp.entry_path, Some(&comp.dir), &input, comp.timeout_secs)?;
            let parsed: Value = serde_json::from_str(stdout.trim())
                .map_err(|e| format!("自定义处理组件输出非合法 JSON：{e}"))?;
            let arr = parsed
                .get("items")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "自定义处理组件输出缺少 `items` 数组".to_string())?;
            Ok(parse_script_items(target, arr))
        }
    }
}

pub(super) fn run_processors(
    app: &AppHandle,
    target: &CrawlerTarget,
    raw: &RawPayload,
    custom_map: &BTreeMap<String, LoadedCustomComponent>,
    dry_run: bool,
) -> Result<Vec<FeedItem>, String> {
    let mut items: Vec<FeedItem> = Vec::new();
    let steps = if target.processors.is_empty() {
        vec![ComponentStep {
            component_id: "builtin:auto_parse".to_string(),
            params: json!({}),
        }]
    } else {
        target.processors.clone()
    };

    for step in &steps {
        items = execute_processor_step(app, target, raw, step, items, custom_map, dry_run)?;
    }

    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_pagination_ui_noise_in_html_selector() {
        assert!(is_pagination_ui_noise("1 2 ... 25 下一页 > 5 5102050100 项/页"));
        assert!(is_pagination_ui_noise("1 2 ... 26 下一页 > 5 5102050100 项/页"));
        assert!(is_pagination_ui_noise("首页 上一页 1 2 3 下一页 尾页 共 42 条"));

        assert!(!is_pagination_ui_noise(
            "作业即将截止 2026.12.14 00:03 课程《量子计算理论基础与软件系统》的作业「Lab#3」"
        ));
        assert!(!is_pagination_ui_noise(
            "关于第 10 条/页码排版勘误及下一页练习题的通知"
        ));

        let html = r#"
            <div class="notification-list ng-scope">
                <div class="notification-item">
                    <a href="javascript:void(0)">作业即将截止 2026.12.14 00:03 课程《量子计算理论基础与软件系统》的作业「Lab#3」</a>
                </div>
                <div class="notification-item">
                    <a href="/course/123/homework">关于第 10 条/页码排版勘误及下一页练习题的通知</a>
                </div>
                <div class="pagination-wrapper">
                    <span>1</span><span>2</span><span>...</span><span>25</span>
                    <a href="javascript:void(0)">下一页 &gt;</a>
                    <select><option>5</option><option>10</option><option>20</option><option>50</option><option>100</option></select>
                    <span>项/页</span>
                </div>
            </div>
        "#;

        let target = CrawlerTarget {
            id: "target-zju".to_string(),
            name: "学在浙大".to_string(),
            url: "https://courses.zju.edu.cn/user/index#/".to_string(),
            ..Default::default()
        };
        let raw = RawPayload {
            target_id: target.id.clone(),
            source_url: target.url.clone(),
            final_url: target.url.clone(),
            body: html.to_string(),
            ..Default::default()
        };
        let params = json!({
            "itemSelector": "div.notification-list.ng-scope > div",
            "titleSelector": ""
        });

        let items = process_html_selector(&target, &raw, &params).expect("html selector should succeed");
        assert_eq!(items.len(), 2);
        assert!(items[0].title.contains("作业即将截止"));
        assert_eq!(items[0].url, "");
        assert!(items[1].title.contains("勘误"));
        assert_eq!(items[1].url, "https://courses.zju.edu.cn/course/123/homework");
    }

    #[test]
    fn resolve_url_ignores_javascript_pseudo_links() {
        let base = "https://courses.zju.edu.cn/user/index#/";
        assert_eq!(resolve_url(base, "javascript:void(0)"), "");
        assert_eq!(resolve_url(base, "JavaScript:;"), "");
        assert_eq!(resolve_url(base, "#"), "");
        assert_eq!(
            resolve_url(base, "/course/123"),
            "https://courses.zju.edu.cn/course/123"
        );
        assert_eq!(
            resolve_url(base, "https://example.com/notice/1"),
            "https://example.com/notice/1"
        );
    }
}



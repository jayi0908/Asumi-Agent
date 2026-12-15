//! Local Streamable HTTP MCP server & lightweight hook endpoint.
//!
//! Instead of embedding DeepSeek Harness or coupling to its internal Cordis
//! APIs, Asumi Desktop runs as a standalone companion app and exposes its
//! capabilities over the standard Model Context Protocol (Streamable HTTP,
//! `POST /mcp`). Any MCP-compatible agent — official DeepSeek Harness Desktop,
//! Claude Code, etc. — can connect directly without breaking on engine updates.
//!
//! Endpoints on `127.0.0.1:<port>` (default `3099`):
//!
//! * `POST /mcp`   — JSON-RPC 2.0 MCP Streamable HTTP endpoint
//! * `GET /mcp`    — `405 Method Not Allowed` (no standalone SSE stream)
//! * `DELETE /mcp` — `200 OK` (stateless session cleanup)
//! * `GET /health` — health & active configuration probe
//! * `POST /event` — fire-and-forget local hook endpoint (`pet-state`,
//!                   `pet-mode`, `notify`, `say`)

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};

use serde_json::{json, Value};
use tauri::AppHandle;

use crate::{audio, commands, companion, crawler, inbox, music, pet, settings, tts};

/// Default local port for the MCP server.
pub const DEFAULT_PORT: u16 = 3099;

/// Maximum Japanese characters spoken automatically when `force_speak` is off.
const SPOKEN_CAP: usize = 150;

/// Maximum HTTP request body size (4 MiB) to guard against malformed clients.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Expressions Asumi can wear, mirroring the game's expression diffs.
const EMOTIONS: [&str; 20] = [
    "default",
    "doubt",
    "serious",
    "helpless",
    "confident",
    "reproach",
    "surprised",
    "glad",
    "pout",
    "sad",
    "sigh",
    "relieved",
    "angry",
    "agitated",
    "stunned",
    "grin",
    "embarrassed",
    "cry",
    "disgust",
    "excited",
];

const EMOTION_LABELS: &str = "default 平静、doubt 疑惑、serious 认真、helpless 无奈、confident 自信、\
reproach 责备、surprised 惊讶、glad 欣慰、pout 嗔怪、sad 伤心、sigh 叹气、\
relieved 安心、angry 生气、agitated 激动、stunned 惊呆、grin 傻笑、\
embarrassed 窘迫、cry 急哭、disgust 嫌弃、excited 兴奋";

static BOUND_PORT: AtomicU16 = AtomicU16::new(DEFAULT_PORT);
static SCREENSHOT_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_AGENT_VOICE_TS: AtomicU64 = AtomicU64::new(0);

/// Resolve the port to listen on: `ASUMI_MCP_PORT` env var overrides settings.
pub fn configured_port() -> u16 {
    if let Ok(raw) = std::env::var("ASUMI_MCP_PORT") {
        if let Ok(port) = raw.parse::<u16>() {
            if port > 0 {
                return port;
            }
        }
    }
    let port = settings::get().mcp_port;
    if port == 0 {
        DEFAULT_PORT
    } else {
        port
    }
}

/// The live MCP endpoint URL currently being served.
pub fn endpoint_url() -> String {
    let port = BOUND_PORT.load(Ordering::Relaxed);
    format!("http://127.0.0.1:{port}/mcp")
}

/// Start the MCP HTTP server in a background thread.
pub fn spawn_server(app: AppHandle) {
    let port = configured_port();
    std::thread::spawn(move || {
        let addr = format!("127.0.0.1:{port}");
        let listener = match TcpListener::bind(&addr) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("[asumi] MCP server failed to bind {addr}: {error}");
                return;
            }
        };
        let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        BOUND_PORT.store(actual_port, Ordering::Relaxed);
        eprintln!("[asumi] MCP server listening on http://127.0.0.1:{actual_port}/mcp");

        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { continue };
            let handle = app.clone();
            std::thread::spawn(move || handle_connection(handle, stream));
        }
    });
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn handle_connection(app: AppHandle, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    // Handle one request per connection and send `Connection: close` so
    // standard HTTP clients cleanly complete reads without stalling.
    let Some(req) = read_http_request(&mut reader) else {
        return;
    };

    let path = req.path.split('?').next().unwrap_or(req.path.as_str());
    match (req.method.as_str(), path) {
        ("POST", "/mcp") | ("POST", "/") => handle_mcp_post(&app, &req.body, &mut writer),
        ("GET", "/mcp") | ("GET", "/") => {
            write_response(
                &mut writer,
                405,
                "Method Not Allowed",
                &[("Allow", "POST, DELETE")],
                "application/json",
                b"{\"error\":\"GET SSE stream is not offered; use POST /mcp\"}",
            );
        }
        ("DELETE", "/mcp") | ("DELETE", "/") => {
            write_response(&mut writer, 200, "OK", &[], "application/json", b"{}");
        }
        ("OPTIONS", _) => {
            write_response(
                &mut writer,
                204,
                "No Content",
                &[
                    ("Access-Control-Allow-Origin", "*"),
                    ("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS"),
                    (
                        "Access-Control-Allow-Headers",
                        "Content-Type, Accept, Mcp-Session-Id, MCP-Protocol-Version",
                    ),
                ],
                "text/plain",
                b"",
            );
        }
        ("GET", "/health") => {
            let current = settings::get();
            let body = serde_json::to_vec(&json!({
                "ok": true,
                "service": "asumi-desktop",
                "version": env!("CARGO_PKG_VERSION"),
                "mcpUrl": endpoint_url(),
                "forceSpeak": current.force_speak,
                "presence": current.presence,
                "companionshipDays": companion::companionship_days(),
                "nowPlaying": music::brief_now_playing_hint(),
            }))
            .unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut writer,
                200,
                "OK",
                &[("Access-Control-Allow-Origin", "*")],
                "application/json",
                &body,
            );
        }
        ("GET", "/backgrounds") => {
            let body = serde_json::to_vec(&crate::backgrounds::snapshot(&app))
                .unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut writer,
                200,
                "OK",
                &[
                    ("Access-Control-Allow-Origin", "*"),
                    ("Cache-Control", "no-store"),
                ],
                "application/json",
                &body,
            );
        }
        ("POST", "/backgrounds/next") => {
            let body = serde_json::to_vec(&crate::backgrounds::next(&app))
                .unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut writer,
                200,
                "OK",
                &[
                    ("Access-Control-Allow-Origin", "*"),
                    ("Cache-Control", "no-store"),
                ],
                "application/json",
                &body,
            );
        }
        ("GET", p) if p.starts_with("/backgrounds/file/") => {
            let raw_id = p.trim_start_matches("/backgrounds/file/");
            let decoded = decode_uri_component(raw_id);
            if let Some((mime, bytes)) = crate::backgrounds::read_image_bytes(&app, &decoded) {
                write_response(
                    &mut writer,
                    200,
                    "OK",
                    &[
                        ("Access-Control-Allow-Origin", "*"),
                        ("Cache-Control", "public, max-age=3600"),
                    ],
                    mime,
                    &bytes,
                );
            } else {
                write_response(
                    &mut writer,
                    404,
                    "Not Found",
                    &[("Access-Control-Allow-Origin", "*")],
                    "application/json",
                    b"{\"error\":\"background not found\"}",
                );
            }
        }
        ("POST", "/event") => handle_event_post(&app, &req.body, &mut writer),
        ("POST", p) if p.starts_with("/webhook/") => {
            let token = decode_uri_component(p.trim_start_matches("/webhook/"));
            let (status, resp) = crawler::handle_inbound_webhook(&app, &token, &req.headers, &req.body);
            let reason = match status {
                200 => "OK",
                202 => "Accepted",
                400 => "Bad Request",
                401 => "Unauthorized",
                404 => "Not Found",
                _ => "Internal Server Error",
            };
            let bytes = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut writer,
                status,
                reason,
                &[("Access-Control-Allow-Origin", "*")],
                "application/json",
                &bytes,
            );
        }
        ("GET", p) if p.starts_with("/webhook/") => {
            write_response(
                &mut writer,
                200,
                "OK",
                &[("Access-Control-Allow-Origin", "*")],
                "application/json",
                b"{\"ok\":true,\"endpoint\":\"asumi-crawler-webhook\"}",
            );
        }
        _ => {
            write_response(
                &mut writer,
                404,
                "Not Found",
                &[],
                "application/json",
                b"{\"error\":\"not found\"}",
            );
        }
    }
}

fn read_http_request(reader: &mut BufReader<TcpStream>) -> Option<HttpRequest> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut parts = request_line.trim().split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let path = parts.next()?.to_string();

    let mut content_length: usize = 0;
    let mut chunked = false;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim();
            if lower == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0);
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.push((lower, val.to_string()));
        }
    }

    let body = if chunked {
        read_chunked_body(reader)?
    } else if content_length > 0 {
        if content_length > MAX_BODY_BYTES {
            return None;
        }
        let mut buf = vec![0u8; content_length];
        reader.read_exact(&mut buf).ok()?;
        buf
    } else {
        Vec::new()
    };

    Some(HttpRequest { method, path, headers, body })
}

fn read_chunked_body(reader: &mut BufReader<TcpStream>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).ok()? == 0 {
            break;
        }
        let hex = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(hex, 16).ok()?;
        if size == 0 {
            // Consume trailing CRLF after last chunk.
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer);
            break;
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return None;
        }
        let start = out.len();
        out.resize(start + size, 0);
        reader.read_exact(&mut out[start..]).ok()?;
        // Consume CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Some(out)
}

fn write_response(
    writer: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    content_type: &str,
    body: &[u8],
) {
    let mut header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(&format!("{k}: {v}\r\n"));
    }
    header.push_str("\r\n");
    let _ = writer.write_all(header.as_bytes());
    if !body.is_empty() {
        let _ = writer.write_all(body);
    }
    let _ = writer.flush();
}

/// Handle a JSON-RPC 2.0 MCP request or notification.
fn handle_mcp_post(app: &AppHandle, body: &[u8], writer: &mut TcpStream) {
    let payload: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(error) => {
            let err = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {error}") }
            });
            let bytes = serde_json::to_vec(&err).unwrap_or_default();
            write_response(writer, 400, "Bad Request", &[], "application/json", &bytes);
            return;
        }
    };

    // Support both single JSON-RPC messages and JSON-RPC batches.
    if let Some(batch) = payload.as_array() {
        let mut responses = Vec::new();
        for item in batch {
            if let Some(resp) = dispatch_jsonrpc(app, item) {
                responses.push(resp);
            }
        }
        if responses.is_empty() {
            write_response(writer, 202, "Accepted", &[], "application/json", b"");
        } else {
            let bytes = serde_json::to_vec(&responses).unwrap_or_default();
            write_response(
                writer,
                200,
                "OK",
                &[("Mcp-Session-Id", "asumi-desktop")],
                "application/json",
                &bytes,
            );
        }
        return;
    }

    match dispatch_jsonrpc(app, &payload) {
        Some(response) => {
            let bytes = serde_json::to_vec(&response).unwrap_or_default();
            write_response(
                writer,
                200,
                "OK",
                &[("Mcp-Session-Id", "asumi-desktop")],
                "application/json",
                &bytes,
            );
        }
        None => {
            // JSON-RPC notification (no `id`): per MCP Streamable HTTP spec,
            // return 202 Accepted with no body.
            write_response(writer, 202, "Accepted", &[], "application/json", b"");
        }
    }
}

fn decode_uri_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn dispatch_jsonrpc(app: &AppHandle, message: &Value) -> Option<Value> {
    let method = message.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = message.get("id").cloned();

    // No `id` => notification (e.g. `notifications/initialized`).
    let id = id?;
    let params = message.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-03-26");
            let version = match requested {
                "2024-11-05" | "2025-03-26" | "2025-06-18" => requested,
                _ => "2025-03-26",
            };
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "asumi-desktop",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }))
        }
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": tool_definitions()
            }
        })),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = call_tool(app, name, &args);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("Method not found: {method}")
            }
        })),
    }
}

/// Handle lightweight fire-and-forget local events from external hooks or CLI.
fn handle_event_post(app: &AppHandle, body: &[u8], writer: &mut TcpStream) {
    let Ok(message) = serde_json::from_slice::<Value>(body) else {
        write_response(
            writer,
            400,
            "Bad Request",
            &[],
            "application/json",
            b"{\"ok\":false,\"error\":\"invalid json\"}",
        );
        return;
    };

    let kind = message.get("type").and_then(|v| v.as_str()).unwrap_or("");
    eprintln!("[asumi] hook event <- {kind}");
    match kind {
        "pet-state" => {
            let state = message
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("default");
            pet::set_state(app, state);
        }
        "pet-mode" => {
            let mode = message
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("always");
            pet::set_presence(app, mode);
        }
        "notify" => {
            let title = message
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("Asumi");
            let body = message.get("body").and_then(|v| v.as_str()).unwrap_or("");
            let _ = crate::notify::send(app, title, body);
        }
        "say" => {
            let lines = parse_lines(&message);
            if !lines.is_empty() {
                let handle = app.clone();
                std::thread::spawn(move || tts::say(&handle, &lines));
            }
        }
        "audio" => {
            if message.get("stop").and_then(|v| v.as_bool()).unwrap_or(false) {
                audio::stop();
            } else if let Some(name) = message.get("name").and_then(|v| v.as_str()) {
                let volume = message
                    .get("volume")
                    .and_then(|v| v.as_f64())
                    .map(|v| v as f32);
                let looping = message.get("loop").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Err(error) = audio::play(name, volume, looping) {
                    eprintln!("[asumi] event audio failed: {error}");
                }
            }
        }
        "agent-event" => {
            handle_agent_event(app, &message);
        }
        "appearance" => {
            let outfit = message.get("outfit").and_then(|v| v.as_str());
            let group = message.get("group").and_then(|v| v.as_str());
            let action = message.get("action").and_then(|v| v.as_str());
            let emotion = message.get("emotion").and_then(|v| v.as_str());
            let blush = message.get("blush").and_then(|v| v.as_bool());
            pet::set_differential(app, outfit, group, action, emotion, blush);
        }
        _ => {
            write_response(
                writer,
                400,
                "Bad Request",
                &[],
                "application/json",
                b"{\"ok\":false,\"error\":\"unknown event type\"}",
            );
            return;
        }
    }

    write_response(
        writer,
        200,
        "OK",
        &[],
        "application/json",
        b"{\"ok\":true}",
    );
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "asumi_say",
            "description": format!(
                "对先輩说话。**只接受 `lines` 数组**（不要用顶层的 `ja` / `zh`，那是旧格式）：\
                 把要说的内容拆成若干句短台词，每句一个 `{{ ja, zh, emotion }}` —— `ja` 是要朗读的日语（纯日语），\
                 `zh` 是这句的中文（和正文对应），`emotion` 是这句的表情（**逐句给**，同步切换桌宠表情与 TTS 语音语调情绪；请按真实情绪精准选择，例如轻笑「えへ」用 glad/grin 而非 embarrassed，并在 ja 中搭配匹配的日语标点如 ！/？/……/っ）：\
                 {EMOTION_LABELS}。她会一句一句地念出来（像 galgame 逐句播放），句与句之间停顿约一两秒。\
                 方便朗读时才用它 —— 只写中文不会发出声音。"
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "array",
                        "description": "这次要说的台词，按播放顺序排列；每句一个 `{ ja, zh, emotion }`，尽量短（≤ 30 字），最多 6 句",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "ja": {
                                    "type": "string",
                                    "description": "这句要朗读的日语，纯日语，不要混中文；请搭配与情绪相符的日语标点与语气词（如 ！/？/……/っ）以呈现自然语调"
                                },
                                "zh": {
                                    "type": "string",
                                    "description": "这句的中文，和正文对应，作为桌宠字幕"
                                },
                                "emotion": {
                                    "type": "string",
                                    "enum": EMOTIONS,
                                    "description": format!("这句的表情（逐句给）：{EMOTION_LABELS}")
                                }
                            },
                            "required": ["ja", "zh"]
                        }
                    },
                    "emotion": {
                        "type": "string",
                        "enum": EMOTIONS,
                        "description": format!("（可选）某句没写 emotion 时用它当默认：{EMOTION_LABELS}")
                    }
                },
                "required": ["lines"]
            }
        },
        {
            "name": "asumi_presence",
            "description": "切换あすみ在桌面上的存在方式。always：常驻，一直留在屏幕上；ghost：透明，只在开口时短暂出现；hidden：暂时从桌面消失。先輩说「先别出来」「安静一点」时用 ghost 或 hidden，说「出来吧」时用 always。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["always", "ghost", "hidden"],
                        "description": "always / ghost / hidden"
                    }
                },
                "required": ["mode"]
            }
        },
        {
            "name": "asumi_look",
            "description": "看先輩的屏幕。截取当前桌面画面，并以图片的形式附在这次结果里，用于回答和屏幕有关的问题、读屏幕上的文字、或陪着先輩一起看。返回后直接根据看到的画面作答。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "想从屏幕上了解什么，例如「这段报错是什么」"
                    },
                    "display": {
                        "type": "integer",
                        "description": "（可选）多显示器时的屏幕序号"
                    },
                    "region": {
                        "type": "string",
                        "description": "（可选）截取区域 x,y,w,h"
                    }
                }
            }
        },
        {
            "name": "asumi_commands",
            "description": "列出先輩已经交给你的快捷指令（macOS 快捷指令）和 shell 脚本。每个命令都有一个 `key`。先輩说「帮我运行 XX」而 XX 不在正文里时，先调用它看清可用命令，再决定调不调 `asumi_run`。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_run",
            "description": "运行先輩启用的一条快捷指令或 shell 脚本。先用 `asumi_commands` 得到命令的 `key`，把 key 原样传进来。只在先輩明确要求运行时调用，不要自作主张。返回命令的合并输出和结束状态。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "`asumi_commands` 给出的命令 key，例如 shortcut:番茄钟 或 script:/Users/me/bin/backup.sh"
                    }
                },
                "required": ["key"]
            }
        },
        {
            "name": "asumi_audio_list",
            "description": "列出本地音频素材目录中可播放的 BGM、语音片段或音效。先輩想听音乐、换氛围或播放角色音频时先调用它查看曲目名。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_audio_play",
            "description": "播放一条本地音频素材，或停止当前播放。传 `stop: true` 即可停止；否则传 `name`（来自 `asumi_audio_list`），可选 `volume`（0.05–2.0）和 `loop`（是否循环播放 BGM）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "要播放的音频名称（来自 asumi_audio_list）"
                    },
                    "volume": {
                        "type": "number",
                        "description": "（可选）音量倍率，默认使用设置值（0.05–2.0）"
                    },
                    "loop": {
                        "type": "boolean",
                        "description": "（可选）是否循环播放，默认 false"
                    },
                    "stop": {
                        "type": "boolean",
                        "description": "（可选）为 true 时停止当前播放"
                    }
                }
            }
        },
        {
            "name": "asumi_inbox",
            "description": "查看先輩刚刚拖拽到桌宠あすみ身上的待处理文件/文件夹列表（含完整路径、扩展名和大小）。先輩说「帮我整理刚拖给你的文件」时先调用它。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_inbox_clear",
            "description": "清空已处理完成的桌宠文件收件箱。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_feeds",
            "description": "列出先輩在 Asumi「通知爬取」中配置的所有爬取对象（含免认证、CAS 统一认证、Webhook 与自定义组件组装实例、定时策略、未读数与关注重点）。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_feed_items",
            "description": "查询 Asumi 本地爬取并持久化保存的通知动态详情（含 CAS 认证内网通知与 Webhook 推送消息）。支持按爬取对象过滤、仅看未读或自动标为已读。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targetId": {
                        "type": "string",
                        "description": "（可选）指定爬取对象 ID（来自 asumi_feeds）"
                    },
                    "unreadOnly": {
                        "type": "boolean",
                        "description": "（可选）是否只返回未读条目，默认 false"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "（可选）返回条数上限（1–100，默认 20）"
                    },
                    "markRead": {
                        "type": "boolean",
                        "description": "（可选）查询后是否将这些条目标记为已读，默认 false"
                    }
                }
            }
        },
        {
            "name": "asumi_crawl_now",
            "description": "立即触发 Asumi 本地爬取引擎抓取指定爬取对象或全部已启用的爬取对象，并返回本次新增条数与状态。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "targetId": {
                        "type": "string",
                        "description": "（可选）要立即抓取的爬取对象 ID；省略或传 all: true 时抓取全部已启用对象"
                    },
                    "all": {
                        "type": "boolean",
                        "description": "（可选）为 true 时抓取全部已启用的爬取对象"
                    }
                }
            }
        },
        {
            "name": "asumi_notify",
            "description": "发送一条 macOS 桌面系统通知，适合定时信息汇总完成、长任务结束或提醒先輩休息时使用。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "通知标题，默认「錦 あすみ」"
                    },
                    "body": {
                        "type": "string",
                        "description": "通知正文内容"
                    }
                },
                "required": ["body"]
            }
        },
        {
            "name": "asumi_context",
            "description": "轻量获取先輩当前正在使用的前台应用名与窗口标题（不截屏、极快、省 Token）。适合感知先輩正在做什么（写代码/看网页/看文档）并自然陪伴；需要看具体画面或报错文字时再用 asumi_look。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_focus",
            "description": "控制あすみ的番茄钟/专注陪伴模式。支持 `action: \"start\"`（开启专注，可选 `minutes` 默认 25、`label`、`bgm` 曲目名）、`\"stop\"`（结束专注）和 `\"status\"`（查询剩余时间）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["start", "stop", "status"],
                        "description": "start / stop / status"
                    },
                    "minutes": {
                        "type": "integer",
                        "description": "专注分钟数（1–180，默认 25）"
                    },
                    "label": {
                        "type": "string",
                        "description": "专注任务名，例如「写论文」「刷题」「番茄钟」"
                    },
                    "bgm": {
                        "type": "string",
                        "description": "（可选）同步循环播放的音频素材名（来自 asumi_audio_list）"
                    }
                },
                "required": ["action"]
            }
        },
        {
            "name": "asumi_status",
            "description": "查询あすみ当前的陪伴状态：与先輩相识的陪伴天数、特别日期提示（如 12 月 1 日生日）、桌宠存在方式、专注倒计时与收件箱文件数。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_music",
            "description": "查询先輩当前在 Apple Music、Spotify 或 Asumi 本地播放器正在播放的曲目（含专辑、流派、当前播放进度及实时同步歌词）。注意：分析音乐或陪先輩听歌时请保持静默、不要调用 asumi_say，仅用文字自然交流。",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "asumi_music_analyze",
            "description": "对本地音频文件（或当前正在播放的本地素材）进行纯本地乐理 MIR 分析（BPM、调性、和声/打击乐占比、频段音色质感、6段情绪高潮走势、人声判断）、可选声纹识曲与歌词拉取，并读写听感记忆缓存。调用本工具分析音乐及向先輩分享听感时请保持静默，不要调用 asumi_say。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "（可选）本地曲目名（来自 asumi_audio_list，支持日文 NFC/NFD）或音频绝对路径；省略时自动分析当前正在播放的本地音频"
                    },
                    "note": {
                        "type": "string",
                        "description": "（可选）顺便记录一句关于这首歌的听感或先輩的偏好到听歌记忆缓存"
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "（可选）是否忽略缓存重新分析，默认 false"
                    }
                }
            }
        },
        {
            "name": "asumi_music_note",
            "description": "记录一句关于某首歌的听感印象或先輩的偏好（如喜欢的前奏、氛围、作曲共鸣），下次再听到同一首歌时会自动回忆起。支持本地曲名/路径或「歌名 — 歌手」。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "track": {
                        "type": "string",
                        "description": "本地曲目名/路径，或「歌名 — 歌手」（如「上山岗 — ilem / 洛天依」）"
                    },
                    "note": {
                        "type": "string",
                        "description": "要记住的听歌印象、偏好或感想"
                    }
                },
                "required": ["track", "note"]
            }
        },
        {
            "name": "asumi_sing",
            "description": "让あすみ通过 Asumi-RVC 对本地歌曲进行 AI 翻唱、播放已完成的翻唱曲库、查询进度/后端状态或停止演唱。注意：あすみ演唱期间请保持静默、不要调用 asumi_say，避免 TTS 盖过歌声。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["sing", "play", "stop", "list", "status"],
                        "description": "操作类型：sing（转换并自动演唱，命中缓存时秒播）、play（播放翻唱曲库中的已有曲目）、stop（停止演唱）、list（列出已保存翻唱）、status（查看 Asumi-RVC 后端与当前任务/播放状态）"
                    },
                    "source": {
                        "type": "string",
                        "description": "（sing/play 时必填）音频绝对路径、asumi_audio_list 中的曲目名，或翻唱曲库中的封面 ID / 歌名"
                    },
                    "quality": {
                        "type": "string",
                        "enum": ["fast", "hq"],
                        "description": "（可选，sing 生效）fast 快速翻唱 或 hq 精修校准；省略则跟随设置默认值"
                    },
                    "pitch": {
                        "type": "integer",
                        "description": "（可选，sing 生效）手动升降半音（-24..24），需配合 auto_pitch=false"
                    },
                    "auto_pitch": {
                        "type": "boolean",
                        "description": "（可选，sing 生效）是否自动适配あすみ歌唱音域"
                    },
                    "vocal_only": {
                        "type": "boolean",
                        "description": "（可选，play 生效）是否仅播放纯人声轨，默认 false"
                    }
                },
                "required": ["action"]
            }
        },
        {
            "name": "asumi_appearance",
            "description": "切换あすみ桌宠的服装、姿态、表情或脸红差分。服装支持 uniform（千玉学园校服）、headphone（校服·猫耳耳机）、casual（连帽私服）、hoodie（猫耳兜帽私服）、auto（恢复时段自动换装）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "outfit": {
                        "type": "string",
                        "enum": ["uniform", "headphone", "casual", "hoodie", "auto"],
                        "description": "（可选）目标服装"
                    },
                    "group": {
                        "type": "string",
                        "enum": ["a", "b"],
                        "description": "（可选）姿态组：a 正面 / b 侧身"
                    },
                    "action": {
                        "type": "string",
                        "enum": ["action1", "action2"],
                        "description": "（可选）手势动作"
                    },
                    "emotion": {
                        "type": "string",
                        "enum": EMOTIONS,
                        "description": format!("（可选）表情差分：{EMOTION_LABELS}")
                    },
                    "blush": {
                        "type": "boolean",
                        "description": "（可选）是否叠加脸红差分"
                    }
                }
            }
        }
    ])
}

fn call_tool(app: &AppHandle, name: &str, args: &Value) -> Value {
    eprintln!("[asumi] mcp tools/call <- {name}");
    match name {
        "asumi_say" => tool_say(app, args),
        "asumi_presence" => tool_presence(app, args),
        "asumi_look" => tool_look(args),
        "asumi_commands" => tool_commands(),
        "asumi_run" => tool_run(args),
        "asumi_audio_list" => tool_audio_list(),
        "asumi_audio_play" => tool_audio_play(args),
        "asumi_inbox" => tool_inbox(),
        "asumi_inbox_clear" => tool_inbox_clear(),
        "asumi_feeds" => tool_feeds(app),
        "asumi_feed_items" => tool_feed_items(app, args),
        "asumi_crawl_now" => tool_crawl_now(app, args),
        "asumi_notify" => tool_notify(app, args),
        "asumi_context" => tool_context(),
        "asumi_focus" => tool_focus(app, args),
        "asumi_status" => tool_status(app),
        "asumi_music" => tool_music(app),
        "asumi_music_analyze" => tool_music_analyze(app, args),
        "asumi_music_note" => tool_music_note(app, args),
        "asumi_sing" => tool_sing(app, args),
        "asumi_appearance" => tool_appearance(app, args),
        other => json!({
            "isError": true,
            "content": [{ "type": "text", "text": format!("未知工具：{other}") }]
        }),
    }
}

fn tool_say(app: &AppHandle, args: &Value) -> Value {
    let rows = args.get("lines").and_then(|v| v.as_array());
    if rows.map(|r| r.is_empty()).unwrap_or(true)
        && (args.get("ja").and_then(|v| v.as_str()).is_some()
            || args.get("zh").and_then(|v| v.as_str()).is_some())
    {
        return text_result(
            "格式不对：`asumi_say` 只接受 `lines` 数组。请把要说的内容拆成若干短句，\
             用 `lines` 重新调用一次，每句形如 `{ \"ja\": …, \"zh\": …, \"emotion\": … }`；\
             不要使用顶层的 `ja` / `zh`。",
            false,
        );
    }

    let lines = parse_lines(args);
    if lines.is_empty() {
        return text_result(
            "没有可说的内容：请用 `lines` 给出至少 1 句 `{ ja, zh, emotion }`。",
            false,
        );
    }

    let spoken: usize = lines.iter().map(|(ja, _, _)| ja.chars().count()).sum();
    let force_speak = settings::get().force_speak;
    if !force_speak && spoken > SPOKEN_CAP {
        return text_result(
            &format!(
                "这段话有 {spoken} 字，按设定这种解释不出声，写在正文里就好。\
                 如果先輩想听长内容，可以在桌宠右键菜单或托盘里打开「强制出声」。"
            ),
            false,
        );
    }

    let said: String = lines.iter().map(|(_, zh, _)| zh.as_str()).collect();
    let count = lines.len();
    let handle = app.clone();
    std::thread::spawn(move || tts::say(&handle, &lines));

    text_result(&format!("已对先輩说（{count} 句）：{said}"), false)
}

fn tool_presence(app: &AppHandle, args: &Value) -> Value {
    let raw = args.get("mode").and_then(|v| v.as_str()).unwrap_or("always");
    let mode = match raw {
        "always" | "ghost" | "hidden" => raw,
        _ => "always",
    };
    pet::set_presence(app, mode);
    let label = match mode {
        "ghost" => "透明",
        "hidden" => "隐藏",
        _ => "常驻",
    };
    text_result(&format!("已把桌面上的あすみ切到{label}模式"), false)
}

fn tool_look(args: &Value) -> Value {
    let question = args.get("question").and_then(|v| v.as_str()).unwrap_or("").trim();
    match capture_screen_png(args) {
        Ok((bytes, width, height)) => {
            eprintln!("[asumi] capture-screen {width}x{height} ({} bytes)", bytes.len());
            let caption = if question.is_empty() {
                format!("这是先輩现在的屏幕（{width}x{height}）。")
            } else {
                format!("这是先輩现在的屏幕（{width}x{height}）。先輩想知道：{question}")
            };
            json!({
                "content": [
                    {
                        "type": "image",
                        "data": base64_encode(&bytes),
                        "mimeType": "image/png"
                    },
                    {
                        "type": "text",
                        "text": caption
                    }
                ]
            })
        }
        Err(error) => {
            eprintln!("[asumi] capture-screen failed: {error}");
            text_result(&format!("无法截取屏幕：{error}"), true)
        }
    }
}

fn tool_commands() -> Value {
    let list = commands::enabled_commands();
    if list.is_empty() {
        return text_result(
            "先輩还没有启用任何快捷指令或脚本（在 Asumi 设置 → 快捷指令里启用）。",
            false,
        );
    }
    let mut lines = Vec::with_capacity(list.len());
    for item in list {
        let kind = item.get("kind").and_then(|v| v.as_str()).unwrap_or("command");
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let key = item.get("key").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(format!("- [{kind}] {name}（key: {key}）"));
    }
    text_result(&format!("可运行的命令：\n{}", lines.join("\n")), false)
}

fn tool_run(args: &Value) -> Value {
    let key = args.get("key").and_then(|v| v.as_str()).unwrap_or("").trim();
    if key.is_empty() {
        return text_result("没有给 key：先用 asumi_commands 看有哪些命令。", false);
    }
    match commands::run(key) {
        Ok(result) => {
            let output = result.output.trim();
            let status = if result.ok { "成功" } else { "失败" };
            let code = result
                .code
                .map(|c| format!("（退出码 {c}）"))
                .unwrap_or_default();
            let body = if output.is_empty() {
                "（没有输出）"
            } else {
                output
            };
            text_result(&format!("命令 {key} 执行{status}{code}：\n{body}"), false)
        }
        Err(error) => text_result(&format!("命令 {key} 执行失败：{error}"), true),
    }
}

fn tool_audio_list() -> Value {
    let tracks = audio::list_tracks();
    if tracks.is_empty() {
        return text_result(
            &format!(
                "音频目录（{}）里还没有可用的音频素材。可以在 Asumi 设置 → 音频素材中指定目录。",
                audio::dir().display()
            ),
            false,
        );
    }
    let lines: Vec<String> = tracks
        .iter()
        .map(|t| format!("- {}（{}）", t.name, t.file))
        .collect();
    text_result(&format!("可播放的音频素材：\n{}", lines.join("\n")), false)
}

fn tool_audio_play(args: &Value) -> Value {
    if args.get("stop").and_then(|v| v.as_bool()).unwrap_or(false) {
        audio::stop();
        return text_result("已停止音频播放。", false);
    }
    let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("").trim();
    if name.is_empty() {
        return text_result("请提供要播放的音频 `name`，或传 `stop: true` 停止播放。", false);
    }
    let volume = args
        .get("volume")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32);
    let looping = args.get("loop").and_then(|v| v.as_bool()).unwrap_or(false);
    match audio::play(name, volume, looping) {
        Ok(track) => {
            let mode = if looping { "（循环）" } else { "" };
            text_result(&format!("开始播放音频：{}{mode}", track.name), false)
        }
        Err(error) => text_result(&error, true),
    }
}

fn tool_inbox() -> Value {
    let items = inbox::list();
    if items.is_empty() {
        return text_result(
            "收件箱目前是空的。先輩可以把文件或文件夹直接拖到桌宠あすみ身上。",
            false,
        );
    }
    let lines: Vec<String> = items
        .iter()
        .map(|f| {
            let kind = if !f.kind_label.is_empty() {
                f.kind_label.as_str()
            } else if f.is_dir {
                "文件夹"
            } else {
                "文件"
            };
            let mut block = format!("- [{kind}] {}（{} bytes）→ {}", f.name, f.size_bytes, f.path);
            if !f.key_facts.is_empty() {
                block.push_str(&format!("\n  关键信息：{}", f.key_facts.join(" | ")));
            }
            if !f.extracted_preview.trim().is_empty() {
                let preview: String = f.extracted_preview.chars().take(600).collect();
                block.push_str(&format!("\n  文本预览：\n  {}", preview.replace('\n', "\n  ")));
            }
            block
        })
        .collect();
    text_result(
        &format!("先輩拖给あすみ的待处理文件（共 {} 项，只读解析）：\n{}", items.len(), lines.join("\n")),
        false,
    )
}

fn tool_inbox_clear() -> Value {
    let removed = inbox::clear();
    text_result(&format!("已清空收件箱（共清理 {removed} 项）。"), false)
}

fn tool_feeds(app: &AppHandle) -> Value {
    let targets = crawler::list_targets_for_mcp(app);
    let legacy = settings::get().feeds;
    if targets.is_empty() && legacy.is_empty() {
        return text_result(
            "先輩还没有在 Asumi 设置 → 通知爬取里配置任何爬取对象。",
            false,
        );
    }
    let mut lines = Vec::new();
    for (t, st, unread) in targets {
        let state_label = if !t.enabled {
            "已暂停"
        } else if st.auth_required {
            "需重新认证"
        } else if !st.last_error.is_empty() {
            "上次异常"
        } else {
            "正常"
        };
        let procs: Vec<&str> = t.processors.iter().map(|p| p.component_id.as_str()).collect();
        let mut line = format!(
            "- [{}] {} (id: {}) | 抓取: {} -> {} | 未读: {} | 状态: {}",
            if t.enabled { "启用" } else { "停用" },
            t.name,
            t.id,
            t.fetcher.component_id,
            procs.join(" -> "),
            unread,
            state_label
        );
        if !t.url.is_empty() {
            line.push_str(&format!(" | URL: {}", t.url));
        }
        if !t.note.is_empty() {
            line.push_str(&format!("（关注重点：{}）", t.note));
        }
        lines.push(line);
    }
    if lines.is_empty() {
        for f in legacy {
            let title = if f.name.trim().is_empty() {
                f.url.as_str()
            } else {
                f.name.as_str()
            };
            lines.push(format!("- {title}: {}（备注：{}）", f.url, f.note));
        }
    }
    text_result(&format!("先輩配置的通知爬取对象：\n{}", lines.join("\n")), false)
}

fn tool_feed_items(app: &AppHandle, args: &Value) -> Value {
    let target_id = args.get("targetId").and_then(|v| v.as_str());
    let unread_only = args.get("unreadOnly").and_then(|v| v.as_bool()).unwrap_or(false);
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
    let mark_read = args.get("markRead").and_then(|v| v.as_bool()).unwrap_or(false);
    let items = crawler::query_items_for_mcp(app, target_id, unread_only, limit, mark_read);
    if items.is_empty() {
        return text_result("没有符合条件的通知动态记录。", false);
    }
    let lines: Vec<String> = items
        .iter()
        .map(|it| {
            let tag = if it.read { "已读" } else { "未读" };
            let url_part = if it.url.is_empty() {
                String::new()
            } else {
                format!("\n  链接：{}", it.url)
            };
            let summary = if it.summary.is_empty() {
                it.content.chars().take(160).collect::<String>()
            } else {
                it.summary.clone()
            };
            format!("- [{tag}][{}] {}{url_part}\n  摘要：{summary}", it.target_name, it.title)
        })
        .collect();
    text_result(
        &format!("通知动态（共 {} 条）：\n{}", items.len(), lines.join("\n")),
        false,
    )
}

fn tool_crawl_now(app: &AppHandle, args: &Value) -> Value {
    let target_id = args
        .get("targetId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let run_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) || target_id.is_none();

    if !run_all {
        let tid = target_id.unwrap();
        let rep = crawler::run_target_sync(app, tid);
        if rep.ok {
            return text_result(
                &format!(
                    "爬取「{}」完成：提取 {} 条，新增 {} 条。",
                    rep.target_name, rep.total_extracted, rep.new_count
                ),
                false,
            );
        } else {
            return text_result(
                &format!("爬取「{}」失败：{}", rep.target_name, rep.error),
                true,
            );
        }
    }

    let reports = crawler::run_all_sync(app);
    if reports.is_empty() {
        return text_result("没有已启用的爬取对象。", false);
    }
    let lines: Vec<String> = reports
        .iter()
        .map(|r| {
            if r.ok {
                format!("- {}：成功，新增 {} 条（共提取 {} 条）", r.target_name, r.new_count, r.total_extracted)
            } else {
                format!("- {}：失败（{}）", r.target_name, r.error)
            }
        })
        .collect();
    text_result(&format!("批量爬取结果：\n{}", lines.join("\n")), false)
}

fn tool_notify(app: &AppHandle, args: &Value) -> Value {
    let title = args
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("錦 あすみ");
    let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("").trim();
    if body.is_empty() {
        return text_result("通知正文 `body` 不能为空。", true);
    }
    match crate::notify::send(app, title, body) {
        Ok(_) => text_result(&format!("已发送桌面通知：{title} — {body}"), false),
        Err(error) => text_result(&format!("发送桌面通知失败：{error}"), true),
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn run_osascript(script: &str, timeout: std::time::Duration) -> Result<String, String> {
    use std::process::Stdio;
    let mut cmd = Command::new("/usr/bin/osascript");
    crate::paths::apply_gui_safe_env(&mut cmd);
    let mut child = cmd
        .arg("-e")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("无法执行 osascript：{e}"))?;

    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_string(&mut stdout);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut stderr);
                }
                if status.success() {
                    return Ok(stdout.trim().to_string());
                } else {
                    return Err(stderr.trim().to_string());
                }
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("等待 macOS 自动化权限超时".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            Err(e) => return Err(format!("等待 osascript 失败：{e}")),
        }
    }
}

/// In-process CoreGraphics fallback to get the topmost normal application & window name on macOS
/// without requiring System Events Automation TCC permission.
#[cfg(target_os = "macos")]
fn macos_cg_topmost_app_and_title() -> Option<String> {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowLayer,
        kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowName,
        kCGWindowOwnerName,
    };

    let array = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID,
    )?;

    let key_layer = unsafe { CFString::wrap_under_get_rule(kCGWindowLayer) };
    let key_alpha = unsafe { CFString::wrap_under_get_rule(kCGWindowAlpha) };
    let key_owner = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerName) };
    let key_name = unsafe { CFString::wrap_under_get_rule(kCGWindowName) };

    for idx in 0..array.len() {
        let Some(raw_item) = array.get(idx) else {
            continue;
        };
        let dict_ptr = *raw_item as CFDictionaryRef;
        if dict_ptr.is_null() {
            continue;
        }
        let dict: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(dict_ptr) };

        let layer = dict
            .find(&key_layer)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_i32())
            .unwrap_or(-1);
        if layer != 0 {
            continue;
        }
        let alpha = dict
            .find(&key_alpha)
            .and_then(|v| v.downcast::<CFNumber>())
            .and_then(|n| n.to_f64())
            .unwrap_or(1.0);
        if alpha < 0.05 {
            continue;
        }
        let owner = dict
            .find(&key_owner)
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let owner_trim = owner.trim();
        if owner_trim.is_empty()
            || matches!(
                owner_trim,
                "Window Server" | "Dock" | "Asumi Agent" | "asumi-agent" | "Asumi"
            )
        {
            continue;
        }
        let win_title = dict
            .find(&key_name)
            .and_then(|v| v.downcast::<CFString>())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let title_trim = win_title.trim();
        if title_trim.is_empty() {
            return Some(owner_trim.to_string());
        }
        return Some(format!("{owner_trim} · {title_trim}"));
    }
    None
}

/// Return the frontmost macOS app & window title as a concise string (shared with Quick Chat).
#[cfg(target_os = "macos")]
pub fn frontmost_context() -> Option<String> {
    let script = r#"tell application "System Events"
        set frontApp to first application process whose frontmost is true
        set appName to name of frontApp
        set winTitle to ""
        try
            set winTitle to name of front window of frontApp
        end try
        return appName & " || " & winTitle
    end tell"#;
    if let Ok(text) = run_osascript(script, std::time::Duration::from_secs(2)) {
        let (app_name, win_title) = text.split_once(" || ").unwrap_or((text.as_str(), ""));
        let app_name = app_name.trim();
        let win_title = win_title.trim();
        if !app_name.is_empty() {
            return Some(if win_title.is_empty() {
                app_name.to_string()
            } else {
                format!("{app_name} · {win_title}")
            });
        }
    }
    macos_cg_topmost_app_and_title()
}

#[cfg(target_os = "windows")]
fn windows_frontmost_app_and_title() -> Option<(String, String)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };

    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
        let win_title = if title_len > 0 {
            String::from_utf16_lossy(&title_buf[..title_len as usize])
                .trim()
                .to_string()
        } else {
            String::new()
        };

        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, &mut pid);
        let mut app_name = String::new();
        if pid != 0 {
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if !proc.is_null() {
                let mut path_buf = [0u16; 1024];
                let mut len = path_buf.len() as u32;
                if QueryFullProcessImageNameW(proc, 0, path_buf.as_mut_ptr(), &mut len) != 0
                    && len > 0
                {
                    let full = String::from_utf16_lossy(&path_buf[..len as usize]);
                    if let Some(stem) = std::path::Path::new(&full)
                        .file_stem()
                        .and_then(|s| s.to_str())
                    {
                        app_name = stem.to_string();
                    }
                }
                let _ = CloseHandle(proc);
            }
        }
        if app_name.is_empty() && win_title.is_empty() {
            return None;
        }
        if app_name.is_empty() {
            app_name = "Windows".to_string();
        }
        Some((app_name, win_title))
    }
}

#[cfg(target_os = "windows")]
pub fn frontmost_context() -> Option<String> {
    let (app_name, win_title) = windows_frontmost_app_and_title()?;
    if win_title.is_empty() {
        Some(app_name)
    } else {
        Some(format!("{app_name} · {win_title}"))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn frontmost_context() -> Option<String> {
    None
}

fn friendly_tool_label(tool: &str) -> String {
    let lower = tool.trim().to_ascii_lowercase();
    if lower.contains("bash") || lower.contains("shell") || lower.contains("command") || lower.contains("terminal") {
        "正在执行终端命令".to_string()
    } else if lower.contains("read") || lower.contains("grep") || lower.contains("glob") || lower.contains("search") {
        "正在查阅代码与资料".to_string()
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
        "正在编写与修改文件".to_string()
    } else if lower.contains("web") || lower.contains("fetch") || lower.contains("browser") {
        "正在检索网页信息".to_string()
    } else if lower.is_empty() {
        "正在处理任务".to_string()
    } else {
        format!("正在使用 {tool}")
    }
}

fn can_emit_agent_voice() -> bool {
    if companion::is_quiet() || tts::is_speaking() {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let prev = LAST_AGENT_VOICE_TS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) < 22 {
        return false;
    }
    LAST_AGENT_VOICE_TS.store(now, Ordering::Relaxed);
    true
}

fn handle_agent_event(app: &AppHandle, message: &Value) {
    if !settings::get().agent_link_enabled {
        return;
    }
    let state = message.get("state").and_then(|v| v.as_str()).unwrap_or("idle");
    let tool = message.get("tool").and_then(|v| v.as_str()).unwrap_or("");
    let turn_ms = message
        .get("turnDurationMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    match state {
        "thinking" => {
            if !tts::is_speaking() {
                pet::set_emotion(app, "serious");
            }
            pet::set_agent_status(app, &json!({ "text": "💭 正在思考中…", "tone": "info" }));
        }
        "working" => {
            if !tts::is_speaking() {
                pet::set_emotion(app, "serious");
            }
            let label = friendly_tool_label(tool);
            pet::set_agent_status(app, &json!({ "text": format!("🔧 {label}…"), "tone": "info" }));
        }
        "waiting_approval" => {
            pet::set_emotion(app, "surprised");
            pet::set_agent_status(
                app,
                &json!({ "text": "🙋 等待先輩审批权限", "tone": "warn" }),
            );
            if can_emit_agent_voice() {
                let handle = app.clone();
                let line = (
                    "あの、先輩……確認が必要な操作がありますよ。".to_string(),
                    "那个，先輩……工作台这里有需要您审批的操作哦。".to_string(),
                    "surprised".to_string(),
                );
                std::thread::spawn(move || tts::say(&handle, &[line]));
            }
        }
        "waiting_question" => {
            pet::set_emotion(app, "doubt");
            pet::set_agent_status(
                app,
                &json!({ "text": "💬 有问题请先輩确认", "tone": "warn" }),
            );
            if can_emit_agent_voice() {
                let handle = app.clone();
                let line = (
                    "先輩、ちょっと確認したいことがあります……".to_string(),
                    "先輩，工作台这里有个问题想请您确认一下……".to_string(),
                    "doubt".to_string(),
                );
                std::thread::spawn(move || tts::say(&handle, &[line]));
            }
        }
        "error" => {
            pet::set_emotion(app, "helpless");
            pet::set_agent_status(
                app,
                &json!({ "text": "⚠️ 任务似乎遇到了报错", "tone": "err", "ttlMs": 6000 }),
            );
            if can_emit_agent_voice() {
                let handle = app.clone();
                let line = (
                    "うう……すみません先輩、エラーが出ちゃいました……".to_string(),
                    "呜……抱歉先輩，工作台那边好像遇到报错了……".to_string(),
                    "helpless".to_string(),
                );
                std::thread::spawn(move || tts::say(&handle, &[line]));
            }
        }
        "completed" => {
            pet::set_agent_status(
                app,
                &json!({ "text": "✨ 任务完成啦", "tone": "info", "ttlMs": 3200 }),
            );
            if turn_ms >= 20_000 && can_emit_agent_voice() {
                let handle = app.clone();
                let line = (
                    "先輩、お待たせしました！作業が終わりましたよ。".to_string(),
                    "先輩久等啦！后台的任务已经完成了哦。".to_string(),
                    "glad".to_string(),
                );
                std::thread::spawn(move || tts::say(&handle, &[line]));
            } else if !tts::is_speaking() {
                pet::set_emotion(app, "relieved");
            }
        }
        _ => {
            pet::set_agent_status(app, &json!({ "text": "" }));
            if !tts::is_speaking() {
                pet::set_emotion(app, "default");
            }
        }
    }
}

fn tool_appearance(app: &AppHandle, args: &Value) -> Value {
    let outfit = args.get("outfit").and_then(|v| v.as_str());
    let group = args.get("group").and_then(|v| v.as_str());
    let action = args.get("action").and_then(|v| v.as_str());
    let emotion = args.get("emotion").and_then(|v| v.as_str());
    let blush = args.get("blush").and_then(|v| v.as_bool());
    pet::set_differential(app, outfit, group, action, emotion, blush);
    text_result("已切换あすみ的外观差分。", false)
}

#[cfg(target_os = "macos")]
fn tool_context() -> Value {
    let script = r#"tell application "System Events"
        set frontApp to first application process whose frontmost is true
        set appName to name of frontApp
        set winTitle to ""
        try
            set winTitle to name of front window of frontApp
        end try
        return appName & " || " & winTitle
    end tell"#;
    match run_osascript(script, std::time::Duration::from_secs(2)) {
        Ok(text) => {
            let (app_name, win_title) = text.split_once(" || ").unwrap_or((text.as_str(), ""));
            if win_title.trim().is_empty() {
                text_result(&format!("先輩当前前台应用：{app_name}"), false)
            } else {
                text_result(
                    &format!("先輩当前前台应用：{app_name}（窗口：{win_title}）"),
                    false,
                )
            }
        }
        Err(err) => text_result(&format!("无法读取前台窗口（请检查辅助功能/自动化权限）：{err}"), true),
    }
}

#[cfg(target_os = "windows")]
fn tool_context() -> Value {
    match windows_frontmost_app_and_title() {
        Some((app_name, win_title)) => {
            if win_title.is_empty() {
                text_result(&format!("先輩当前前台应用：{app_name}"), false)
            } else {
                text_result(
                    &format!("先輩当前前台应用：{app_name}（窗口：{win_title}）"),
                    false,
                )
            }
        }
        None => text_result("当前未能检测到前台活动窗口。", true),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn tool_context() -> Value {
    text_result("asumi_context 暂不支持当前平台。", true)
}

fn tool_focus(app: &AppHandle, args: &Value) -> Value {
    let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("status");
    match action {
        "start" => {
            let minutes = args.get("minutes").and_then(|v| v.as_u64()).unwrap_or(25);
            let label = args.get("label").and_then(|v| v.as_str());
            let bgm = args.get("bgm").and_then(|v| v.as_str());
            let status = companion::start_focus(app, minutes, label, bgm);
            text_result(
                &format!(
                    "已开启专注陪伴「{}」，共 {} 分钟。",
                    status.label,
                    status.total_secs / 60
                ),
                false,
            )
        }
        "stop" => {
            if companion::stop_focus(app) {
                text_result("已结束当前专注陪伴。", false)
            } else {
                text_result("当前没有进行中的专注会话。", false)
            }
        }
        _ => {
            let status = companion::focus_status();
            if status.active {
                let mins = status.remaining_secs / 60;
                let secs = status.remaining_secs % 60;
                text_result(
                    &format!("专注「{}」进行中，剩余 {mins} 分 {secs:02} 秒。", status.label),
                    false,
                )
            } else {
                text_result("当前没有进行中的专注陪伴。", false)
            }
        }
    }
}

fn tool_status(app: &AppHandle) -> Value {
    let current = settings::get();
    let focus = companion::focus_status();
    let days = companion::companionship_days();
    let birthday = companion::birthday_note();
    let inbox_count = inbox::list().len();
    let (unread_feeds, total_targets) = crawler::summary_counts(app);

    let mut lines = vec![
        format!("陪伴天数：第 {days} 天"),
        format!("桌宠存在方式：{} / 强制出声：{}", current.presence, if current.force_speak { "开" } else { "关" }),
        format!("收件箱待处理文件：{inbox_count} 项"),
        format!("通知动态未读：{unread_feeds} 条（共 {total_targets} 个爬取对象）"),
    ];
    if focus.active {
        lines.push(format!(
            "专注中：「{}」（剩余 {} 分 {:02} 秒）",
            focus.label,
            focus.remaining_secs / 60,
            focus.remaining_secs % 60
        ));
    }
    if let Some(note) = birthday {
        lines.push(format!("特别日期：{note}"));
    }
    text_result(&lines.join("\n"), false)
}

fn tool_music(app: &AppHandle) -> Value {
    text_result(&music::now_playing(app), false)
}

fn tool_music_analyze(app: &AppHandle, args: &Value) -> Value {
    let target = args.get("name").and_then(|v| v.as_str());
    let note = args.get("note").and_then(|v| v.as_str());
    let refresh = args.get("refresh").and_then(|v| v.as_bool()).unwrap_or(false);
    match music::analyze(app, target, note, refresh) {
        Ok(report) => text_result(&report, false),
        Err(error) => text_result(&error, true),
    }
}

fn tool_music_note(app: &AppHandle, args: &Value) -> Value {
    let track = args.get("track").and_then(|v| v.as_str()).unwrap_or("");
    let note = args.get("note").and_then(|v| v.as_str()).unwrap_or("");
    match music::remember_note(app, track, note) {
        Ok(msg) => text_result(&msg, false),
        Err(error) => text_result(&error, true),
    }
}

fn text_result(text: &str, is_error: bool) -> Value {
    if is_error {
        json!({
            "isError": true,
            "content": [{ "type": "text", "text": text }]
        })
    } else {
        json!({
            "content": [{ "type": "text", "text": text }]
        })
    }
}

/// Extract `(ja, zh, emotion)` tuples from a `say` payload.
fn parse_lines(message: &Value) -> Vec<(String, String, String)> {
    let fallback = message
        .get("emotion")
        .and_then(|v| v.as_str())
        .filter(|e| EMOTIONS.contains(e))
        .unwrap_or("default")
        .to_string();

    let Some(items) = message.get("lines").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for item in items {
        let ja = item
            .get("ja")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let zh = item
            .get("zh")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if ja.is_empty() && zh.is_empty() {
            continue;
        }
        let emotion = item
            .get("emotion")
            .and_then(|v| v.as_str())
            .filter(|e| EMOTIONS.contains(e))
            .map(str::to_string)
            .unwrap_or_else(|| fallback.clone());
        lines.push((ja.to_string(), zh.to_string(), emotion));
    }
    lines
}

/// Capture the screen as a PNG and report its bytes and dimensions.
#[cfg(target_os = "macos")]
fn capture_screen_png(args: &Value) -> Result<(Vec<u8>, u32, u32), String> {
    let seq = SCREENSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("asumi-shot-{}-{seq}.png", std::process::id()));

    let mut command = Command::new("/usr/sbin/screencapture");
    command.arg("-x").arg("-t").arg("png");
    if let Some(display) = args.get("display").and_then(|v| v.as_i64()) {
        command.arg("-D").arg(display.to_string());
    }
    if let Some(region) = args.get("region").and_then(|v| v.as_str()) {
        command.arg("-R").arg(region);
    }
    command.arg(&path);

    let status = command
        .status()
        .map_err(|e| format!("could not run screencapture: {e}"))?;
    if !status.success() {
        return Err(format!("screencapture exited with {status}"));
    }

    let bytes = std::fs::read(&path).map_err(|e| format!("could not read screenshot: {e}"))?;
    let _ = std::fs::remove_file(&path);
    if bytes.len() < 24 {
        return Err("screencapture produced no image (is Screen Recording allowed?)".into());
    }

    // PNG IHDR: width and height are big-endian u32 at offsets 16 and 20.
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((bytes, width, height))
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_capture_screen_to_png(
    out_path: &std::path::Path,
    region: Option<&str>,
    interactive: bool,
) -> Result<(), String> {
    use std::process::Stdio;

    if interactive {
        use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;

        let before = unsafe { GetClipboardSequenceNumber() };
        let _ = Command::new("explorer.exe")
            .arg("ms-screenclip:")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        let mut changed = false;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(150));
            if unsafe { GetClipboardSequenceNumber() } != before {
                changed = true;
                break;
            }
        }
        if !changed {
            return Err("cancelled".to_string());
        }
        let dump_script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
if ($null -eq $img) { exit 2 }
$img.Save($env:ASUMI_SHOT_OUT, [System.Drawing.Imaging.ImageFormat]::Png)
$img.Dispose()
"#;
        let status = crate::paths::powershell_command()
            .args(["-Sta", "-Command", dump_script])
            .env("ASUMI_SHOT_OUT", out_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("无法读取剪贴板截图：{e}"))?;
        if !status.success() || !out_path.is_file() {
            return Err("cancelled".to_string());
        }
        return Ok(());
    }

    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class AsumiDpi {
    [DllImport("user32.dll")]
    public static extern bool SetProcessDPIAware();
}
"@
[void][AsumiDpi]::SetProcessDPIAware()
$bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
$x = $bounds.X; $y = $bounds.Y; $w = $bounds.Width; $h = $bounds.Height
if ($env:ASUMI_SHOT_REGION) {
    $parts = $env:ASUMI_SHOT_REGION.Split(',')
    if ($parts.Length -eq 4) {
        $x = [int]$parts[0]; $y = [int]$parts[1]; $w = [int]$parts[2]; $h = [int]$parts[3]
    }
}
if ($w -le 0 -or $h -le 0) { exit 1 }
$bmp = New-Object System.Drawing.Bitmap($w, $h)
$gfx = [System.Drawing.Graphics]::FromImage($bmp)
$gfx.CopyFromScreen($x, $y, 0, 0, $bmp.Size)
$bmp.Save($env:ASUMI_SHOT_OUT, [System.Drawing.Imaging.ImageFormat]::Png)
$gfx.Dispose()
$bmp.Dispose()
"#;
    let mut cmd = crate::paths::powershell_command();
    cmd.args(["-Command", script])
        .env("ASUMI_SHOT_OUT", out_path)
        .env("ASUMI_SHOT_REGION", region.unwrap_or(""))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("无法执行 Windows 截屏：{e}"))?;
    if !output.status.success() || !out_path.is_file() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Windows 截屏失败".to_string()
        } else {
            format!("Windows 截屏失败：{err}")
        });
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn capture_screen_png(args: &Value) -> Result<(Vec<u8>, u32, u32), String> {
    let seq = SCREENSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("asumi-shot-{}-{seq}.png", std::process::id()));
    let region = args.get("region").and_then(|v| v.as_str());
    windows_capture_screen_to_png(&path, region, false)?;
    let bytes = std::fs::read(&path).map_err(|e| format!("could not read screenshot: {e}"))?;
    let _ = std::fs::remove_file(&path);
    if bytes.len() < 24 {
        return Err("screen capture produced an empty image".into());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((bytes, width, height))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn capture_screen_png(_args: &Value) -> Result<(Vec<u8>, u32, u32), String> {
    Err("screen capture is only implemented for macOS and Windows".into())
}

fn tool_sing(app: &AppHandle, args: &Value) -> Value {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("status")
        .trim();

    match action {
        "list" => {
            let covers = crate::sing::list_covers();
            if covers.is_empty() {
                return text_result(
                    "翻唱曲库目前为空。可以把本地音频路径传给 asumi_sing(action=\"sing\", source=...) 或在「あすみ翻唱台」中制作。",
                    false,
                );
            }
            let lines: Vec<String> = covers
                .iter()
                .map(|c| {
                    let mins = (c.duration_secs / 60.0).floor() as u64;
                    let secs = (c.duration_secs.round() as u64) % 60;
                    format!(
                        "- {} | id={} | {} | {} | {}:{:02}",
                        c.title, c.id, c.quality, c.model, mins, secs
                    )
                })
                .collect();
            text_result(
                &format!(
                    "あすみ翻唱曲库（共 {} 首）：\n{}",
                    covers.len(),
                    lines.join("\n")
                ),
                false,
            )
        }
        "status" => {
            let cfg = settings::get();
            let health = crate::sing::rvc_health(&cfg.rvc_url);
            let job = crate::sing::current_job_state();
            let pb = crate::sing::current_playback_state();
            let payload = json!({
                "backend": health,
                "job": job,
                "playback": pb,
                "coverCount": crate::sing::list_covers().len(),
            });
            text_result(&serde_json::to_string_pretty(&payload).unwrap_or_default(), false)
        }
        "stop" => {
            crate::sing::stop(app);
            text_result("已停止あすみ的翻唱演唱。", false)
        }
        "play" => {
            let source = args
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if source.is_empty() {
                return text_result("action=\"play\" 需要提供 source（翻唱曲库中的歌名或 id）", true);
            }
            let vocal_only = args
                .get("vocal_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match crate::sing::play_cover(app, source, vocal_only) {
                Ok(cover) => text_result(
                    &format!(
                        "正在桌宠上为先輩演唱「{}」{}。演唱期间请保持静默、不要调用 asumi_say。",
                        cover.title,
                        if vocal_only { "（纯人声）" } else { "" }
                    ),
                    false,
                ),
                Err(err) => text_result(&err, true),
            }
        }
        "sing" => {
            let source = args
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if source.is_empty() {
                return text_result(
                    "action=\"sing\" 需要提供 source（音频文件路径、本地曲目名或已有翻唱名）",
                    true,
                );
            }
            let expanded = crate::paths::expand_tilde(source);
            let resolved_path = if expanded.is_file() {
                Some(expanded.to_string_lossy().to_string())
            } else if let Some(track) = audio::resolve_track(source) {
                Some(track.path)
            } else if let Some(cover) = crate::sing::find_cover(source) {
                let vocal_only = args
                    .get("vocal_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return match crate::sing::play_cover(app, &cover.id, vocal_only) {
                    Ok(c) => text_result(
                        &format!(
                            "命中已有翻唱「{}」，已直接开始演唱。演唱期间请保持静默、不要调用 asumi_say。",
                            c.title
                        ),
                        false,
                    ),
                    Err(e) => text_result(&e, true),
                };
            } else {
                None
            };

            let Some(path_str) = resolved_path else {
                return text_result(&format!("找不到音频文件或曲目：「{source}」"), true);
            };

            let req = crate::sing::ConvertRequest {
                source_path: path_str,
                title: None,
                model: None,
                pitch: args.get("pitch").and_then(|v| v.as_f64()).map(|n| n as f32),
                auto_pitch: args.get("auto_pitch").and_then(|v| v.as_bool()),
                sync_bgm_pitch: args.get("sync_bgm_pitch").and_then(|v| v.as_bool()),
                max_f0_hz: args.get("max_f0_hz").and_then(|v| v.as_f64()).map(|n| n as f32),
                protect: args.get("protect").and_then(|v| v.as_f64()).map(|n| n as f32),
                index_rate: None,
                separate: None,
                quality: args
                    .get("quality")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                auto_play: true,
                force: false,
            };

            match crate::sing::start_cover_job(app.clone(), req) {
                Ok(res) => {
                    if res.get("status").and_then(|v| v.as_str()) == Some("cached") {
                        let title = res
                            .pointer("/cover/title")
                            .and_then(|v| v.as_str())
                            .unwrap_or(source);
                        text_result(
                            &format!(
                                "命中本地翻唱缓存「{title}」，あすみ已戴上耳机开始演唱！演唱期间请保持静默、不要调用 asumi_say。"
                            ),
                            false,
                        )
                    } else {
                        let title = res
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or(source);
                        text_result(
                            &format!(
                                "已提交「{title}」至 Asumi-RVC 后台制作翻唱，完成后会自动开始演唱（可用 asumi_sing(action=\"status\") 查询进度）。"
                            ),
                            false,
                        )
                    }
                }
                Err(err) => text_result(&err, true),
            }
        }
        other => text_result(&format!("不支持的 action：{other}"), true),
    }
}

/// Encode bytes as canonical RFC 4648 base64 (no whitespace).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

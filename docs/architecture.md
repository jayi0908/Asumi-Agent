# Asumi Desktop 架构（独立跨平台桌面宿主 + MCP 协议解耦）

## 架构概览

为了避免被上游 Agent 工作台高频破坏性更新打断，Asumi 不再内嵌工作台引擎，而是采用**独立轻量跨平台桌面宿主（macOS Apple Silicon / Intel & Windows x64 / ARM64） + 标准协议解耦接入 + 可选推理后端协同**的三层架构：

```text
┌─────────────────────────────────────────────────────────────────────────┐
│  Agent 工作台（独立安装、随时升级）                                       │
│   ├─ DeepSeek Harness / DSHU (~/.dsh | ~/.dsh-uncensored)              │
│   │   ├─ @deepseek-ai/dsh-mcp-client  ──►  POST http://127.0.0.1:3099/mcp│
│   │   ├─ skills/{asumi,asumi-secretary,asumi-digest,asumi-memory}/     │
│   │   └─ dsh-asumi-theme & asumi-plugin-regenerate（主题/壁纸/人设）     │
│   └─ Google Antigravity (~/.gemini/config)                             │
│       ├─ mcp_config.json (asumi)      ──►  POST http://127.0.0.1:3099/mcp│
│       ├─ skills/{asumi,asumi-secretary,asumi-digest,asumi-memory}/     │
│       └─ plugins/asumi/rules/AGENTS.md（常驻轻量人设规则）               │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │ Streamable HTTP MCP / Local HTTP
┌────────────────────────────────────▼────────────────────────────────────┐
│  Asumi Desktop（src-tauri/，独立轻量 Tauri 2 Rust 宿主）                  │
│   ├─ 桌宠与陪伴调度    pet.rs / sprite.rs / companion.rs                 │
│   ├─ 快速对话与模型池  chat.rs / providers.rs / hotkeys.rs               │
│   ├─ 语音与翻唱引擎    tts.rs / voice.rs / sing.rs / sing_win.rs         │
│   ├─ 听歌与氛围音频    music.rs / audio.rs                               │
│   ├─ 通知爬取与录制    crawler/ / feeds_win.rs / browser_recorder.rs     │
│   ├─ 文件/指令与同步   inbox.rs / file_inspect.rs / commands.rs          │
│   ├─ 壁纸与工作台联动  backgrounds.rs / agy_backdrop.rs / skills.rs      │
│   └─ 设置/备份/托盘    settings.rs / prefs.rs / backup.rs / keychain.rs  │
│                        tray.rs / menu.rs / mcp.rs                        │
└──────────────┬─────────────────────────┬─────────────────────────┬──────┘
               │ HTTP (本机 / 局域网)     │ HTTP (本机 / 局域网)     │ HTTPS
               ▼                         ▼                         ▼
   Asumi-TTS (:8077)          Asumi-RVC (:5050)          云端 / 本地 LLM API
   Style-Bert-VITS2           MDX-Net + RVC v2           OpenAI 兼容 / Gemini
   情感日语角色语音合成        整曲分轨 + AI 翻唱          快速对话 & 多模态分析
```

## 核心模块（`src-tauri/src/`）

- **桌宠渲染与陪伴调度**
  - `pet.rs`：透明无边框桌宠窗口、像素级 Alpha 命中蒙版与动态点击穿透、常驻（`always`）/ 透明（`ghost`）/ 隐藏（`hidden`）模式、中日双语字幕、状态胶囊与番茄钟显示。
  - `sprite.rs`：分层差分立绘（`assets/z1/` 等）扫描、服装与 20 种情绪表情合成、按需流式解码。
  - `companion.rs`：陪伴天数记录、早晚自动换装、久坐/整点提醒，以及带随机时间抖动的定时全屏截图互动。
- **快速对话与统一模型管理**
  - `chat.rs`：全局快捷键呼出的多会话小窗，支持框选/全屏截图与音频多模态问答，以及一键转交默认工作台。
  - `providers.rs`：统一的模型提供商与模型列表管理（支持 OpenAI 兼容接口与官方 Gemini 接口），供快速对话、视觉与音频分析复用。
  - `hotkeys.rs`：跨平台全局快捷键注册与回调分发。
- **角色语音与 AI 歌曲翻唱**
  - `tts.rs` / `voice.rs`：对接 [Asumi-TTS](https://github.com/jayi0908/Asumi-TTS)，支持按句映射情绪风格、并发预取、LRU 磁盘缓存与逐句字幕同步；服务不可用时平滑回退系统语音。
  - `sing.rs` / `sing_win.rs`：对接 [Asumi-RVC](https://github.com/jayi0908/Asumi-RVC) 的翻唱台窗口与异步任务流水线，支持快速/精修质量切换、整八度自适应 + 半音微调与伴奏同步变调、翻唱曲库自动压缩存储（默认 M4A AAC，可选 FLAC/WAV）、桌宠佩戴耳机演唱与歌词联动。
- **听歌感知与氛围音频**
  - `music.rs`：跨平台实时检测当前播放曲目、自动佩戴猫耳耳机、同步 `.lrc` / `.lrcx` 悬浮歌词，并可配合 [`scripts/analyze_music.py`](../scripts/analyze_music.py) 提取音频片段进行多模态赏析。
  - `audio.rs`：本地八音盒与氛围音频播放（与 `sing.rs` 翻唱播放互斥调度）。
- **模块化通知爬取与内嵌录制**
  - `crawler/` & `feeds_win.rs`：可组合的抓取器（公开 HTTP/RSS、CAS 统一身份认证、入站 Webhook）与解析器（JSON 路径、HTML CSS 选择器、正则、外部脚本），支持定时轮询、登录态失效检测与系统通知推送。
  - `browser_recorder.rs`：内嵌 WebView 浏览器，支持自然点击操作录制与抓取/解析配置自动合成。
- **书记收件箱、工作台美化与数据同步**
  - `inbox.rs` & `file_inspect.rs`：拖拽文件/文件夹到桌宠触发的收件箱队列与只读文件摘要提取。
  - `commands.rs`：白名单制 macOS 快捷指令与本地脚本执行。
  - `backgrounds.rs` & `agy_backdrop.rs`：内置插画与自定义壁纸轮播、面向工作台主题插件的本地图片服务，以及点击穿透工作台背景层。
  - `skills.rs`：在设置界面一键同步工作台插件、Skills、常驻人设与 MCP 配置，并自动发现第三方 Skills。
  - `backup.rs` & `keychain.rs`：本地备份包导入导出、WebDAV / 坚果云同步，以及通过系统钥匙串安全保存凭据。
  - `settings.rs` / `prefs.rs` / `tray.rs` / `menu.rs`：持久化配置、设置窗口、系统托盘图标与右键菜单（支持多工作台快速切换与唤起）。

## 本地 HTTP 与 MCP 服务（`src/mcp.rs`）

默认监听 `127.0.0.1:3099`（可在设置窗口修改，或通过环境变量 `ASUMI_MCP_PORT` 覆盖）：

### HTTP 端点

| 端点 | 方法 | 作用 |
|---|---|---|
| `/mcp` | `POST` | MCP Streamable HTTP（JSON-RPC 2.0，支持单条与批处理：`initialize` / `ping` / `tools/list` / `tools/call`） |
| `/mcp` | `GET` | 返回 `405 Method Not Allowed`（无独立 SSE 流） |
| `/mcp` | `DELETE` | 返回 `200 OK`（无状态会话清理） |
| `/health` | `GET` | 健康检查，返回版本、MCP 地址、`forceSpeak`、`presence`、陪伴天数与当前播放曲目 |
| `/event` | `POST` | 本地 Hook 入口（`pet-state` / `pet-mode` / `notify` / `say` / `audio` / `agent-event` / `appearance`） |
| `/backgrounds` | `GET` | 获取当前工作台壁纸状态与可用背景列表（供主题插件消费） |
| `/backgrounds/next` | `POST` | 切换到下一张壁纸 |
| `/backgrounds/file/<id>` | `GET` | 读取指定壁纸图片字节流 |
| `/webhook/<token>` | `GET` / `POST` | 通知爬取系统的入站 Webhook 接收端点 |

### MCP 工具清单（共 21 个）

所有工具在工作台中自动挂载为 `asumi` MCP 服务（例如在 DSH 中映射为 `mcp__asumi__<tool>`）：

| 类别 | 工具名 | 作用 |
|---|---|---|
| **桌宠与对话** | `asumi_say` | 逐句双语台词与情绪语音播报（`lines: [{ ja, zh, emotion }]`），内置自动朗读字数上限与全局「强制出声」开关 |
| | `asumi_presence` | 切换桌宠存在模式（`always` / `ghost` / `hidden`） |
| | `asumi_appearance` | 调整桌宠服装、表情差分与脸红状态 |
| | `asumi_status` | 查询桌宠当前状态、陪伴天数、工作台配置与系统摘要 |
| | `asumi_context` | 读取当前桌面上下文（前台应用、活跃状态等） |
| **屏幕理解** | `asumi_look` | 截取当前屏幕（支持区域或全屏），以标准 MCP `image` content block 返回给模型 |
| **音乐与翻唱** | `asumi_music` | 获取当前正在播放的曲目信息与歌词同步状态 |
| | `asumi_music_analyze` | 提取当前曲目片段供多模态模型进行乐理与听感赏析 |
| | `asumi_music_note` | 记录或读取关于歌曲的陪伴笔记 |
| | `asumi_sing` | 触发或控制 `Asumi-RVC` 翻唱任务与曲库演唱播放 |
| | `asumi_audio_list` | 列出本地氛围与八音盒音频素材 |
| | `asumi_audio_play` | 播放或停止指定的本地氛围音频 |
| **通知与订阅** | `asumi_feeds` | 列出已配置的订阅源与爬取目标 |
| | `asumi_feed_items` | 按订阅源读取已抓取的最新条目与摘要 |
| | `asumi_crawl_now` | 立即触发指定或全部爬取目标执行一次抓取 |
| | `asumi_notify` | 向系统发送桌面通知并联动桌宠提醒 |
| **收件箱与效率** | `asumi_inbox` | 查看用户拖拽到桌宠收件箱中的文件列表与只读结构摘要 |
| | `asumi_inbox_clear` | 清空已处理完成的收件箱队列 |
| | `asumi_focus` | 启动、查询或结束番茄钟专注计时 |
| | `asumi_commands` | 列出白名单内已启用的 macOS 快捷指令与本地脚本 |
| | `asumi_run` | 按 `key` 执行白名单内的快捷指令或脚本 |

## 声明式 Skills 与工作台接入

仓库在 [`integrations/dsh/skills/`](../integrations/dsh/skills/) 下内置了 4 个声明式 Skill：

- `asumi`：深度桌面控制、立绘差分、屏幕理解、音乐鉴赏与 AI 翻唱使用规范。
- `asumi-secretary`：拖拽文件收件箱审查、分类重命名与归档流程。
- `asumi-digest`：订阅源、CAS 通知与 Webhook 动态汇总简报流程。
- `asumi-memory`：跨会话陪伴记忆的读取与维护规范。

运行一键注册脚本（或在 Asumi Desktop「设置 → 扩展 → 立即同步」中点击同步）即可自动配置已安装的工作台：

```bash
pnpm setup:all        # 同时注册到已检测到的 DeepSeek Harness / DSHU 与 Google Antigravity
# 或单独指定：
pnpm setup:dsh        # 仅 DeepSeek Harness
pnpm setup:agy        # 仅 Google Antigravity
```

具体同步内容：

- **DeepSeek Harness / DSHU（`~/.dsh` / `~/.dsh-uncensored`）**：
  1. 复制全部内置 Skill 到 `skills/<name>/SKILL.md`。
  2. 备份并更新 `profiles/desktop/cordis.patch.yml`，注册 `mcp-asumi`（`transport: streamable-http`，支持自动重连）、`dsh-asumi-theme` 与官方 Gemini 模型路由。
  3. 将 [`integrations/dsh-asumi-theme/`](../integrations/dsh-asumi-theme/) 与 [`asumi-plugins/asumi-regenerate/`](../asumi-plugins/asumi-regenerate/) 以实体目录方式同步至 profile 的 `node_modules/`（兼容 Windows，无需管理员权限创建符号链接）。
- **Google Antigravity（`~/.gemini/config`）**：
  1. 复制全部内置 Skill 到 `~/.gemini/config/skills/<name>/SKILL.md`。
  2. 在 `~/.gemini/config/mcp_config.json` 中注册 `mcpServers.asumi` 指向 `http://127.0.0.1:3099/mcp`。
  3. 安装常驻轻量规则 `~/.gemini/config/plugins/asumi/rules/AGENTS.md`，确保日常寒暄低延迟响应，仅在需要深度桌面/音乐/文件能力时按需加载对应 Skill。

## 语音与翻唱后端协同

- **[Asumi-TTS](https://github.com/jayi0908/Asumi-TTS)**（默认端口 `8077`）：基于 Style-Bert-VITS2 提供日语角色语音合成（`/health`、`/tts`），结合多情绪参考音频实现自然语气控制。支持本机懒启动或局域网 GPU 主机部署。
- **[Asumi-RVC](https://github.com/jayi0908/Asumi-RVC)**（默认端口 `5050`）：基于 MDX-Net 人声分离与 RVC v2 声线转换（`/health`、`POST /convert`、`GET /status/<task_id>`、`GET /result/<file>`），支持 DirectML / CUDA 加速与伴奏同步变调。Asumi Desktop 下载成品后自动按配置转码压缩入库并驱动桌宠演唱。

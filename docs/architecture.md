# Asumi Desktop 架构（独立桌宠 + MCP 协议解耦）

## 架构概览

为了避免被 DeepSeek Harness（DSH）高频破坏性更新打断，Asumi 不再内嵌 DSH 引擎或编写耦合 Cordis 内部 API 的插件，而是拆分为**独立轻量桌面伴侣 + 跨生态标准协议接入**：

```text
官方 DeepSeek Harness Desktop（独立运行、随时升级）
  ├─ @deepseek-ai/dsh-mcp-client  ──►  POST http://127.0.0.1:3099/mcp
  └─ ~/.dsh/skills/asumi/SKILL.md      （声明式人设与工具规范）

Asumi Desktop（src-tauri/，独立轻量 Tauri 应用）
  ├─ src/mcp.rs       Streamable HTTP MCP 服务 + /health + /event Hook 入口
  ├─ src/pet.rs       透明桌宠窗口、SD 贴纸 / 游戏立绘、出现模组、点击穿透
  ├─ src/sprite.rs    分层立绘素材扫描与 asset 协议放行
  ├─ src/tts.rs       Style-Bert-VITS2 懒启动、逐句预取与字幕同步
  ├─ src/commands.rs  白名单 macOS 快捷指令 / Shell 脚本执行
  ├─ src/prefs.rs     设置窗口（桌宠、语音、MCP 端口、强制出声、快捷指令）
  └─ src/tray.rs      菜单栏雪花图标与右键菜单（含一键打开 DSH、强制出声）
```

## MCP 端点与工具

默认监听 `127.0.0.1:3099`（可在设置窗口修改，或通过 `ASUMI_MCP_PORT` 覆盖）：

| 端点 | 方法 | 作用 |
|---|---|---|
| `/mcp` | `POST` | MCP Streamable HTTP（JSON-RPC 2.0：`initialize` / `ping` / `tools/list` / `tools/call`） |
| `/mcp` | `GET` | 返回 `405 Method Not Allowed`（无独立 SSE 流） |
| `/mcp` | `DELETE` | 返回 `200 OK`（无状态会话清理） |
| `/health` | `GET` | 健康检查，返回当前版本、MCP 地址与 `forceSpeak` 状态 |
| `/event` | `POST` | 轻量本地 Hook 入口（`pet-state` / `pet-mode` / `notify` / `say`） |

暴露的 5 个 MCP 工具（在 DSH 中自动映射为 `mcp__asumi__<tool>`）：

1. `asumi_say`：逐句双语台词播放（`lines: [{ ja, zh, emotion }]`），内置 `SPOKEN_CAP`（150 字）与全局「强制出声」开关（替代原 `/asumi` 指令）。
2. `asumi_presence`：切换桌宠存在方式（`always` / `ghost` / `hidden`）。
3. `asumi_look`：截取当前 macOS 屏幕，直接以标准 MCP `image` content block（`image/png` + base64）返回给模型。
4. `asumi_commands`：列出白名单内已启用的 macOS 快捷指令与脚本。
5. `asumi_run`：按 `key` 执行白名单命令。

## 接入官方 DeepSeek Harness Desktop

运行一次初始化脚本即可同时安装 Skill 和注册 MCP 服务：

```bash
pnpm setup:dsh
```

它会做两件事：
1. 复制 [SKILL.md](file:///Users/jayi0908/codes/PULL/Asumi-Agent/integrations/dsh/skills/asumi/SKILL.md) 到 `~/.dsh/skills/asumi/SKILL.md`。
2. 备份并更新 `~/.dsh/profiles/desktop/cordis.patch.yml`，插入 `mcp-asumi`（`transport: streamable-http`，`failOnStartupError: false`，`reconnect.enabled: true`）。

启动 Asumi Desktop：

```bash
pnpm dev
```

打包独立轻量 `.app`（不再需要下载 Node 或打包 DSH 引擎）：

```bash
pnpm build
```

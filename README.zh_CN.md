<div align="center">
  <div style="width:200px">
    <a href="https://vndb.org/c87839">
      <img src="src-tauri/icons/icon.ico" alt="asumi">
    </a>
  </div>

<h1>Asumi Agent</h1>

<p align="center"><a href="./README.md">English</a> | 中文 | <a href="./README.ja_JP.md">日本語</a></p>

[![Status](https://img.shields.io/badge/status-active-brightgreen)](https://github.com/jayi0908/Asumi-Agent)
[![Platform](https://img.shields.io/badge/platform-macOS%20(Apple%20Silicon%20%7C%20Intel)-lightgrey)](https://github.com/jayi0908/Asumi-Agent/releases)
[![License](https://img.shields.io/badge/license-AGPL--3.0-blue)](./LICENSE)
[![Build Status](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml/badge.svg)](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml)

</div>

> 男性は少し苦手です。先輩からは、いやらしさを感じなかったので……。

一个融入 [锦亚澄 / 錦 あすみ](https://madosoft.net/hamidashi/character#asumi)（まどそふと『ハミダシクリエイティブ』）形象与性格的轻量级 macOS 桌面 AI 陪伴助手。基于 **Tauri 2（Rust）** 构建，通过标准 **Streamable HTTP MCP 服务**（`http://127.0.0.1:3099/mcp`）与声明式 **Skills**（`SKILL.md`）解耦，可同时接入 **DeepSeek Harness**、**Google Antigravity** 以及内置 **`⌘E` 快速对话**，在日常工作与听歌时提供陪伴与协助。

## 功能特性

- [x] **多工作台标准 MCP 接入**：对外暴露 **18 个标准 Streamable HTTP MCP 工具**（`127.0.0.1:3099/mcp`）与声明式 `SKILL.md`（`asumi` / `asumi-secretary` / `asumi-digest` / `asumi-memory`），运行 `pnpm setup:all` 即可一键接入 **DeepSeek Harness** 与 **Google Antigravity**。
- [x] **分层立绘差分与正交换装**：支持游戏原版分层 CG 立绘合成（`assets/z1/`、`z2/`、`no/`、`fa/`）与 SD 贴纸模式，内置 **20 种表情 × 脸红差分**；支持早晚自动换装（千玉校服 / 日常私服 / 猫耳连帽卫衣）、听歌自动佩戴猫耳耳机，并可在菜单栏勾选手动覆盖或一键恢复默认。
- [x] **`⌘E` 快速对话与 `⌘⇧E` 屏幕理解**：全局热键随时唤起单色线性快聊浮窗（支持桌宠旁停靠 `beside-pet` 与居中 `spotlight` 布局），支持框选/全屏截屏（`⌘⇧E`）与剪贴板贴图（`⌘V`）、流式 Markdown 渲染、同步触发语音与表情反应，并支持一键 **`↗` 转交**完整上下文至 DeepSeek Harness 或 Antigravity。
- [x] **角色语音播报**：通过 **Style-Bert-VITS2** 合成あすみ逐句日语语音（无本地 TTS 服务时自动回退 macOS 系统语音），配合同步双语字幕显示。
- [x] **灵动歌词同步与多模态听歌**：实时感知 macOS 当前播放曲目，直读 **灵动歌词（Dynamic Lyrics）** `.lrcx` 文件（支持 `[offset]` 校准与热重载）并在桌宠顶部展示悬浮歌词胶囊；支持 `ffmpeg` 音频片段提取 + 本地声学特征分析 + **Gemini** 多模态听歌赏析（`asumi_music_analyze`）。
- [x] **工作台主题与点击穿透背景**：内置 6 张 CG 壁纸（`assets/bg-1.png`–`bg-6.png`）并支持自定义导入及全部随机 / 子集随机 / 固定轮播与 60fps 飘雪；为 DeepSeek Harness 提供原生主题插件（`integrations/dsh-asumi-theme/`），为 Google Antigravity 提供基于 CoreGraphics 的工作窗口点击穿透背景（被其他窗口遮挡自动隐藏，空闲时自动销毁回收，几乎零内存驻留）。
- [x] **透明陪伴与菜单栏控制**：支持常驻、透明（仅开口浮现）和隐藏三种存在模式，搭配淡入淡出 / 角落探头动画与完整菜单栏托盘控制。
- [x] **书记收件箱、订阅简报、快捷指令与记忆本**：支持拖拽文件/文件夹到桌宠触发文件归档（`asumi-secretary`）、RSS/网站订阅汇总（`asumi-digest`）、番茄钟专注计时（`asumi_focus`）、白名单 macOS 快捷指令/脚本执行（`asumi_commands` / `asumi_run`）、本地氛围音频播放、跨会话陪伴记忆（`asumi-memory`）以及第三方 Skill 自动发现（`~/.dsh/skills/`、`~/.agents/skills/`）。

## 技术架构

- **Asumi Desktop（`src-tauri/`）**：独立轻量 Tauri 2（Rust）macOS 桌面宿主，负责分层立绘合成、`⌘E` 快速对话、Style-Bert-VITS2 语音流水线、听歌与 `.lrcx` 歌词同步、CoreGraphics 点击穿透背景、拖拽收件箱、设置界面与 `http://127.0.0.1:3099/mcp` Streamable HTTP MCP 服务（18 个工具）。
- **Agent 工作台接入（`integrations/` 与 `scripts/`）**：通过标准 MCP、声明式 `SKILL.md` 与主题插件接入官方 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) 和 Google Antigravity（`agy`），无需内嵌引擎，不受上游破坏性更新影响。

架构背景详见 [docs/architecture.md](./docs/architecture.md)。

## 快速开始与源码构建

### macOS（Apple Silicon & Intel）

```bash
# 1. 安装基础依赖
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
brew install node pnpm

# 可选：用于多模态听歌音频片段分析
brew install ffmpeg python

# 2. 克隆仓库并安装依赖
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent
pnpm install

# 3. 一键注册 MCP 与 Skills 到 DeepSeek Harness / Google Antigravity
pnpm setup:all
# 或单独指定目标工作台：
# pnpm setup:dsh      # 仅 DeepSeek Harness
# pnpm setup:agy      # 仅 Google Antigravity

# 4. 开发模式启动 Asumi Desktop
pnpm dev

# 5. 打包独立的 macOS .app 与 .dmg
pnpm build
```

> 快速对话的模型接口（支持 OpenAI 兼容接口与官方 Gemini）以及可选的 Style-Bert-VITS2 语音服务地址均可在 Asumi Desktop 的「设置」窗口中直接配置。

### 安装发布包

GitHub Actions 会自动为 Apple Silicon（`aarch64-apple-darwin`）与 Intel（`x86_64-apple-darwin`）构建 `.dmg` / `.app` 发布包。由于发布包采用 ad-hoc 签名且**未经 Apple 公证**，首次打开前请清除一次隔离属性：

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

使用屏幕理解功能还需授予屏幕录制权限（**系统设置 → 隐私与安全性 → 屏幕录制 → 勾选 Asumi Agent**）。

## 致谢

- [ハミダシクリエイティブ](https://madosoft.net/hamidashi) — あすみ的形象和性格设计灵感来源。
- [Cherry Studio](https://github.com/CherryHQ/cherry-studio) — 重合的部分桌面功能设计与灵感来源。
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — 日语角色语音合成引擎。

## License

本项目基于 [AGPL-3.0](./LICENSE) 许可证开源。

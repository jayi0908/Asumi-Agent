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

一个融入 [锦亚澄 / 錦 あすみ](https://madosoft.net/hamidashi/character#asumi)（まどそふと『ハミダシクリエイティブ』）形象与性格的桌面 AI 陪伴助手。基于 **Tauri 2（Rust）** 构建，通过 MCP 服务和声明式 Skill 让具备陪伴功能的桌宠可以接入常用 Agent 工作台，在日常工作与听歌时提供陪伴与协助。

## 功能特性

- [x] **多模型与多工作台接入**：支持接入多种云端或本地大模型，并可一键联动常用 Agent 工作台（目前支持 DeepSeek Harness 与 Google Antigravity）。
- [x] **差分立绘桌宠**：在桌面展示支持多表情差分、早晚自动换装与自由等比缩放的あすみ形象，提供轻触与文本互动。
- [x] **角色语音与双语字幕**：通过 TTS 合成あすみ的日语语音并同步显示中日双语字幕，说完后自然恢复日常神态。
- [x] **透明陪伴**：支持常驻、透明（仅在开口或互动时浮现）与隐藏模式，安静融入日常工作流。
- [x] **快捷呼出与屏幕理解**：通过全局快捷键随时呼出小窗快速对话，支持框选或全屏截图让あすみ理解屏幕内容并一键转交工作台。
- [x] **听歌陪伴与悬浮歌词**：实时感知当前播放曲目、自动佩戴猫耳耳机，并在桌宠上方同步展示悬浮歌词与多模态曲目赏析。
- [x] **工作台主题背景**：提供多张插画壁纸与自定义背景轮播，支持工作台主题美化与点击穿透背景叠加。
- [x] **信息获取与通知订阅**：支持自由组装抓取与解析组件，或通过内嵌浏览器自然点击录制生成爬取对象，定期获取网站动态并通过系统通知提醒。
- [x] **书记文件整理**：将文件或文件夹直接拖拽给作为书记的あすみ，配合脚本或 Skill 快速完成分类与归档。
- [x] **快捷指令与专注陪伴**：支持调用白名单内的 macOS 快捷指令与本地脚本，内置氛围音频播放、番茄钟专注计时与整点提醒。
- [x] **歌曲翻唱**：通过接入 RVC 模型让あすみ翻唱你想听的歌曲，增强陪伴感。
- [x] **Asumi Skill 与跨会话记忆**：保持あすみ标志性的语气与陪伴习惯，跨会话记住用户的偏好与日常约定。
- [x] **Third Party Skill 扩展**：自动发现并接入第三方 Skill 与自定义爬取组件，按需扩展あすみ的能力边界。

## 技术架构

- **Asumi Desktop**：独立轻量 Tauri 2 桌面宿主，负责立绘合成、快速对话、TTS 接入与播放、听歌与歌词同步、模块化通知爬取、文件处理、指令执行、RVC 接入与播放、设置界面与 Streamable HTTP MCP 服务。
- **Agent 工作台接入**：通过标准 MCP、声明式 `SKILL.md` 与主题插件接入官方 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) 和 Google Antigravity（`agy`），无需内嵌引擎，不受上游破坏性更新影响。
- **其余后端**：[Asumi-TTS](https://github.com/jayi0908/Asumi-TTS) 负责提供 TTS 服务，支持日常对话；[Asumi-RVC](https://github.com/jayi0908/Asumi-RVC) 负责提供 RVC 服务，允许用户使用あすみ的声音翻唱想听的歌曲。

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

### Windows

```powershell
# 1. 安装基础依赖（Windows 10/11 已内置 WebView2；需 C++ 生成工具、Rust、Node.js >= 22 与 pnpm）
winget install --id Microsoft.VisualStudio.2022.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install --id Rustlang.Rustup
winget install --id OpenJS.NodeJS.LTS
winget install --id pnpm.pnpm

# 可选：用于多模态听歌音频片段分析与翻唱音频压缩
winget install --id Gyan.FFmpeg
winget install --id Python.Python.3.12

# 2. 克隆仓库并安装依赖（首次装完依赖请重开终端以刷新 PATH）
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

# 5. 打包独立的 Windows 安装程序（NSIS .exe / MSI）
pnpm build
# 若仅打包 NSIS 安装程序（如 Windows on ARM 环境）：
# pnpm tauri build --bundles nsis
```

### 安装发布包

本仓库分发的 macOS `.dmg` / `.app` 发布包通过 GitHub Actions 构建，采用 ad-hoc 签名且**未经 Apple 公证**，首次打开前请清除一次隔离属性：

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

使用屏幕理解功能还需授予屏幕录制权限（**系统设置 → 隐私与安全性 → 屏幕录制 → 勾选 Asumi Agent**）。

## 致谢

- [ハミダシクリエイティブ](https://madosoft.net/hamidashi) — あすみ的形象和性格设计灵感来源。
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — 日语角色语音合成引擎。

## License

本项目基于 [AGPL-3.0](./LICENSE) 许可证开源。

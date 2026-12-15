<div align="center">
  <div style="width:200px">
    <a href="https://vndb.org/c87839">
      <img src="src-tauri/icons/icon.ico" alt="asumi">
    </a>
  </div>

<h1>Asumi Agent</h1>

<p align="center">English | <a href="./README.zh_CN.md">中文</a> | <a href="./README.ja_JP.md">日本語</a></p>

[![Status](https://img.shields.io/badge/status-active-brightgreen)](https://github.com/jayi0908/Asumi-Agent)
[![Platform](https://img.shields.io/badge/platform-macOS%20(Apple%20Silicon%20%7C%20Intel)-lightgrey)](https://github.com/jayi0908/Asumi-Agent/releases)
[![License](https://img.shields.io/badge/license-AGPL--3.0-blue)](./LICENSE)
[![Build Status](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml/badge.svg)](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml)

</div>

> 男性は少し苦手です。先輩からは、いやらしさを感じなかったので……。

A desktop AI companion inspired by [錦 あすみ (Asumi Nishiki)](https://madosoft.net/hamidashi/character#asumi) from Madosoft's *Hamidashi Creative*. Built with **Tauri 2 (Rust)**, Asumi connects an expressive desktop pet to popular agent workbenches via an MCP server and declarative Skills, keeping you company while you work and listen to music.

## Features

- [x] **Multi-Model & Multi-Workbench Support**: Connect to various cloud or local LLMs and integrate in one command with popular agent workbenches (currently supporting DeepSeek Harness and Google Antigravity).
- [x] **Differential Sprite Desktop Pet**: Display Asumi on the desktop with multi-expression differentials, automatic day/night outfits, free proportional scaling, and light touch or text interactions.
- [x] **Character Voice & Bilingual Subtitles**: Synthesize Asumi's Japanese voice via TTS with synchronized Chinese-Japanese bilingual subtitles, returning naturally to her everyday expression afterward.
- [x] **Transparent Companion**: Switch between always-on, ghost (appearing only when speaking or interacting), and hidden modes to blend quietly into your daily workflow.
- [x] **Quick Summon & Screen Understanding**: Summon a compact chat window anytime via global hotkey, capture screen regions or the full screen for Asumi to understand, and hand off to your workbench in one click.
- [x] **Music Companion & Floating Lyrics**: Detect the currently playing track in real time, put on cat-ear headphones automatically, and display synced floating lyrics above the pet with multimodal track appreciation.
- [x] **Workbench Theme & Backdrops**: Rotate multiple illustration wallpapers and custom backgrounds with workbench theme styling and a click-through backdrop overlay.
- [x] **Information Retrieval & Notification Subscription**: Freely assemble fetching and parsing components — or record targets naturally by clicking in the embedded browser — to poll website updates on a schedule and alert you via system notifications.
- [x] **Secretary File Organization**: Drag and drop files or folders directly onto Asumi as your student-council secretary to classify and archive them quickly with scripts or Skills.
- [x] **Shortcuts & Focus Companion**: Run whitelisted macOS Shortcuts and local scripts, with built-in ambient audio playback, a Pomodoro focus timer, and hourly reminders.
- [x] **Song Covers**: Let Asumi cover songs you want to hear by connecting to an RVC model for an even richer sense of companionship.
- [x] **Asumi Skill & Cross-Session Memory**: Maintain Asumi's signature tone and companion habits while remembering user preferences and daily routines across sessions.
- [x] **Third-Party Skill Extension**: Automatically discover and integrate third-party Skills and custom crawler components to extend Asumi's capabilities on demand.

## Architecture

- **Asumi Desktop**: Standalone lightweight Tauri 2 desktop host responsible for sprite compositing, quick chat, TTS integration and playback, music detection and lyric sync, modular notification crawling, file handling, command execution, RVC integration and playback, settings UI, and the Streamable HTTP MCP server.
- **Agent Workbench Integration**: Connects to official [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) and Google Antigravity (`agy`) via standard MCP, declarative `SKILL.md` files, and theme plugins — requiring no embedded engine and staying unaffected by upstream breaking updates.
- **Companion Backends**: [Asumi-TTS](https://github.com/jayi0908/Asumi-TTS) provides the TTS service for everyday dialogue; [Asumi-RVC](https://github.com/jayi0908/Asumi-RVC) provides the RVC singing voice conversion service so Asumi can cover songs you want to hear.

See [docs/architecture.md](./docs/architecture.md) for architecture details.

## Quick Start & Build from Source

### macOS (Apple Silicon & Intel)

```bash
# 1. Install prerequisites
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
brew install node pnpm

# Optional: for multimodal music snippet analysis
brew install ffmpeg python

# 2. Clone the repository and install dependencies
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent
pnpm install

# 3. Register MCP & Skills into DeepSeek Harness / Google Antigravity
pnpm setup:all
# Or target a single workbench:
# pnpm setup:dsh      # DeepSeek Harness
# pnpm setup:agy      # Google Antigravity

# 4. Run Asumi Desktop in development mode
pnpm dev

# 5. Build a standalone macOS .app & .dmg
pnpm build
```

### Windows

```powershell
# 1. Install prerequisites (WebView2 is preinstalled on Windows 10/11; requires C++ Build Tools, Rust, Node.js >= 22, and pnpm)
winget install --id Microsoft.VisualStudio.2022.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install --id Rustlang.Rustup
winget install --id OpenJS.NodeJS.LTS
winget install --id pnpm.pnpm

# Optional: for multimodal music snippet analysis and cover audio compression
winget install --id Gyan.FFmpeg
winget install --id Python.Python.3.12

# 2. Clone the repository and install dependencies (reopen terminal after installing tools to refresh PATH)
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent
pnpm install

# 3. Register MCP & Skills into DeepSeek Harness / Google Antigravity
pnpm setup:all
# Or target a single workbench:
# pnpm setup:dsh      # DeepSeek Harness only
# pnpm setup:agy      # Google Antigravity only

# 4. Run Asumi Desktop in development mode
pnpm dev

# 5. Build standalone Windows installers (NSIS .exe / MSI)
pnpm build
# To build only the NSIS installer (e.g. on Windows on ARM):
# pnpm tauri build --bundles nsis
```

### Installing a Released Build

The macOS `.dmg` / `.app` release packages distributed in this repository are built via GitHub Actions with ad-hoc signing and are **not notarized by Apple**; clear the quarantine attribute once before first launch:

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

Screen capture requires macOS permission (**System Settings → Privacy & Security → Screen Recording → enable Asumi Agent**).

## Acknowledgements

- [ハミダシクリエイティブ (Hamidashi Creative)](https://madosoft.net/hamidashi) — Inspiration for Asumi's character design and personality.
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — Expressive Japanese neural TTS engine.

## License

This project is open source under the [AGPL-3.0](./LICENSE) License.

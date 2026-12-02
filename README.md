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

A lightweight macOS desktop AI companion inspired by [錦 あすみ (Asumi Nishiki)](https://madosoft.net/hamidashi/character#asumi) from Madosoft's *Hamidashi Creative*. Built with **Tauri 2 (Rust)** and decoupled via a standard **Streamable HTTP MCP server** (`http://127.0.0.1:3099/mcp`) and declarative **Skills** (`SKILL.md`), Asumi works seamlessly alongside **DeepSeek Harness**, **Google Antigravity**, and a built-in **`⌘E` Quick Chat** window.

## Features

- [x] **Menu Bar Controls**: Display an Asumi icon in the macOS menu bar for quick access to pet states and everyday actions.
- [x] **Multi-Model & Workbench Support**: Connect to cloud or local LLMs and integrate seamlessly with DeepSeek Harness and Google Antigravity.
- [x] **Layered Desktop Pet**: Display Asumi on the desktop with multi-expression differentials, automatic day/night outfits, proportional resizing, and interactive touch/text reactions.
- [x] **Voice Output & Bilingual Subtitles**: Speak in Asumi's Japanese character voice via TTS with synchronized bilingual subtitles, returning naturally to her resting expression afterward.
- [x] **Transparent Companion**: Choose between always-on, ghost (appearing only when speaking or interacting), and hidden modes to blend quietly into your workflow.
- [x] **Quick Launch & Screen Understanding**: Summon a compact chat window via global hotkey, capture regions or the full screen for multimodal understanding, and hand off conversations to your workbench in one click.
- [x] **Music Companion & Floating Lyrics**: Detect what you are playing in real time, put on cat-ear headphones automatically, show synced floating lyrics, and chat about tracks with multimodal audio analysis.
- [x] **Workbench Themes & Backdrops**: Rotate built-in or custom wallpapers with native theme styling and a click-through working-window backdrop.
- [x] **Information Retrieval & Notification Crawler**: Assemble modular fetchers and parsers — or record flows naturally in the embedded browser — to check target sites on a schedule and alert you via system notifications.
- [x] **Secretary File Processing**: Drag and drop files or folders onto Asumi to sort and organize them with scripts or Skills.
- [x] **Shortcuts & Focus Companion**: Run whitelisted macOS Shortcuts and local scripts, play ambient audio, and stay on track with a Pomodoro focus timer and gentle reminders.
- [x] **Asumi Skill & Companion Memory**: Keep Asumi's authentic tone and habits while remembering your preferences and routines across sessions.
- [x] **Third-Party Skill Extension**: Automatically discover and integrate third-party Skills and custom crawler components to extend Asumi's capabilities.

## Architecture

- **Asumi Desktop (`src-tauri/`)**: Standalone lightweight Tauri 2 (Rust) macOS host — layered sprite compositor, `⌘E` Quick Chat, Style-Bert-VITS2 voice pipeline, Now Playing + `.lrcx` lyric sync, modular notification crawler with embedded browser recorder, CoreGraphics click-through backdrop, drag-and-drop file inbox, settings UI, and the `http://127.0.0.1:3099/mcp` Streamable HTTP server.
- **Agent Workbenches (`integrations/` & `scripts/`)**: Decoupled integration with [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) and Google Antigravity (`agy`) through standard MCP, filesystem `SKILL.md` bundles, and theme plugins — keeping Asumi independent of upstream engine updates.

See [docs/architecture.md](./docs/architecture.md) for architecture background.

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

> Configure your Quick Chat API provider (OpenAI-compatible or official Gemini) and optional Style-Bert-VITS2 TTS endpoint directly inside Asumi Desktop's Settings window.

### Installing a Released Build

Prebuilt `.dmg` and `.app` packages for Apple Silicon (`aarch64-apple-darwin`) and Intel (`x86_64-apple-darwin`) are built automatically via GitHub Actions. Release builds are ad-hoc signed and **not notarized**; clear the macOS quarantine attribute once before first launch:

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

Screen capture requires macOS permission (**System Settings → Privacy & Security → Screen Recording → enable Asumi Agent**).

## Acknowledgements

- [ハミダシクリエイティブ (Hamidashi Creative)](https://madosoft.net/hamidashi) — Inspiration for Asumi's character design and personality.
- [Cherry Studio](https://github.com/CherryHQ/cherry-studio) — Design inspiration for overlapping desktop features.
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — Expressive Japanese neural TTS engine.

## License

This project is open source under the [AGPL-3.0](./LICENSE) License.

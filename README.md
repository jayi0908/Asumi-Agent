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

- [x] **Multi-Workbench MCP Integration**: Exposes **18 standard Streamable HTTP MCP tools** (`127.0.0.1:3099/mcp`) plus declarative `SKILL.md` bundles (`asumi`, `asumi-secretary`, `asumi-digest`, `asumi-memory`), with one-command setup (`pnpm setup:all`) for **DeepSeek Harness** and **Google Antigravity**.
- [x] **Layered Sprite Differentials & Orthogonal Outfits**: Pixel-accurate layered CG sprite composition (`assets/z1/`, `z2/`, `no/`, `fa/`) and SD sticker mode, **20 expressions × blush layers**, automatic day/night outfits (Chitama school uniform / casual wear / cat-ear hoodie), automatic cat-ear headphones while music is playing, and menu bar checkmarks for manual override & one-click reset.
- [x] **`⌘E` Quick Chat & `⌘⇧E` Screen Understanding**: Global hotkeys summon a monochrome linear quick-chat card (`beside-pet` or centered `spotlight`) with region/fullscreen capture (`⌘⇧E`), clipboard image paste (`⌘V`), streaming Markdown, synchronized voice/emotion reactions, and one-click **`↗` Handoff** to DeepSeek Harness or Antigravity with full context.
- [x] **Character Voice Pipeline**: Sentence-level Japanese TTS via **Style-Bert-VITS2** (with automatic macOS system TTS fallback) paired with synchronized bilingual subtitles.
- [x] **Dynamic Lyrics & Multimodal Music Companion**: Real-time macOS Now Playing detection and **Dynamic Lyrics (`.lrcx`)** sync (`[offset]` calibration & hot-reload) rendered in a floating lyric pill above Asumi, plus `ffmpeg` audio-clip extraction + local MIR (BPM / key / energy) + **Gemini** multimodal music appreciation (`asumi_music_analyze`).
- [x] **Workbench Theme & Click-Through Backdrop**: Built-in 6 CG wallpapers (`assets/bg-1.png`–`bg-6.png`) and custom wallpaper import with all-random / subset-random / fixed rotation and 60fps winter snow; includes a native theme plugin for DeepSeek Harness (`integrations/dsh-asumi-theme/`) and a CoreGraphics click-through working-window backdrop for Google Antigravity (auto-occluded behind front windows and auto-destroyed when idle for near-zero memory overhead).
- [x] **Transparent Presence & Menu Bar**: Always-on, ghost (fade-in on speech), and hidden modes with corner-peek / fade transitions, plus full macOS menu bar tray controls.
- [x] **Secretary Inbox, Digest, Shortcuts & Memory**: Drag-and-drop files onto Asumi (`asumi-secretary`), RSS/web feed digests (`asumi-digest`), Pomodoro focus timer (`asumi_focus`), whitelisted macOS Shortcuts/scripts (`asumi_commands` / `asumi_run`), ambient audio playback, cross-session companion memory (`asumi-memory`), and automatic third-party Skill discovery (`~/.dsh/skills/`, `~/.agents/skills/`).

## Architecture

- **Asumi Desktop (`src-tauri/`)**: Standalone lightweight Tauri 2 (Rust) macOS host — layered sprite compositor, `⌘E` Quick Chat, Style-Bert-VITS2 voice pipeline, Now Playing + `.lrcx` lyric sync, CoreGraphics click-through backdrop, drag-and-drop file inbox, settings UI, and the `http://127.0.0.1:3099/mcp` Streamable HTTP server (18 tools).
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

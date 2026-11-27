<div align="center">
  <div style="width:200px">
    <a href="https://vndb.org/c87839">
      <img src="src-tauri/icons/icon.ico" alt="asumi">
    </a>
  </div>

<h1>Asumi Agent</h1>

<p align="center"><a href="./README.md">English</a> | 中文 | <a href="./README.ja_JP.md">日本語</a></p>

![Status](https://img.shields.io/badge/status-active-brightgreen) ![Stage](https://img.shields.io/badge/stage-pre--alpha-red) ![Build Status](https://github.com/huoshen80/ReinaManager/actions/workflows/build.yml/badge.svg)

</div>

> 男性は少し苦手です。先輩からは、いやらしさを感じなかったので……。

一个融入 [锦亚澄 / 錦 あすみ](https://madosoft.net/hamidashi/character#asumi) 的形象与性格的 AI Agent 桌面工具，可在用户的日常操作中提供帮助和陪伴。

## 功能

目前项目处于构思阶段，从 macOS 开始设计，计划实现以下功能：

- [x] **Menu Bar**：在菜单栏显示与あすみ有关的图标，点击后提供相关功能。
- [x] **模型接入**：由官方 DeepSeek Harness 统一管理多模型（API / 本地）。
- [x] **桌宠**：可在桌面上显示あすみ的形象（SD 贴纸 / 游戏分层立绘），提供表情与双语字幕互动。
- [x] **语音输出**：通过 Style-Bert-VITS2 本地 TTS 服务或系统语音实现あすみ的逐句语音输出。
- [x] **透明陪伴**：支持常驻、透明（仅开口浮现）和隐藏模式，搭配淡入淡出 / 右下角探头模组。
- [x] **屏幕理解**：截取当前屏幕并以标准 MCP 图像返回给多模态模型，供あすみ反馈与互动。
- [x] **快捷指令执行**：用户可在设置中启用白名单 macOS 快捷指令或脚本供あすみ执行。
- [x] **音频播放**：支持本地音频素材目录（BGM / 语音片段 / 音效），可通过托盘、设置页或 MCP 工具控制播放与循环。
- [x] **快捷呼出**：可从托盘 / 桌宠右键快速唤起 DeepSeek Harness。
- [x] **文件处理**：支持直接拖拽文件/文件夹到桌宠あすみ身上，进入书记收件箱后由 MCP（`asumi_inbox`）配合 `asumi-secretary` Skill 完成分类与整理。
- [x] **信息获取**：支持在设置中配置订阅信息源（网站 / RSS / 社交媒体），由 MCP（`asumi_feeds` + `asumi_notify`）配合 `asumi-digest` Skill 及 DSH `/schedule` 定期汇总。
- [x] **Asumi Skill**：声明式 `SKILL.md`（`asumi` / `asumi-secretary` / `asumi-digest`）定义人设、出声规范与工作流。
- [x] **Third Party Skill**：自动发现并展示 `~/.dsh/skills/` 与 `~/.agents/skills/` 中的所有第三方 Skill，一键打开目录即可扩展。

## 技术栈

- **桌面伴侣宿主（Asumi Desktop）**：Tauri 2（Rust）——独立轻量应用（~10MB），负责桌宠渲染、立绘合成、TTS 语音流水线、本地音频播放、拖拽文件收件箱、截图、快捷指令与标准 **Streamable HTTP MCP Server**（`http://127.0.0.1:3099/mcp`）
- **Agent 引擎**：官方 [DeepSeek Harness Desktop](https://github.com/deepseek-ai/deepseek-harness) ——通过标准 MCP 与声明式 `SKILL.md` 接入 Asumi，无需内嵌引擎，无惧 DSH 破坏性更新

详细设计见 [docs/architecture.md](./docs/architecture.md)。

## 从源码构建

### macOS

```bash
# 安装 Xcode 命令行工具（如果尚未安装）
xcode-select --install

# 安装 Homebrew（如果尚未安装）
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"

# 安装 Rust 依赖
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh # 安装过程中 Enter 选择默认选项，安装后重启终端或运行 source $HOME/.cargo/env

# 安装 node 和 pnpm
# node 可以使用 Homebrew 安装，也可以使用 nvm 安装
brew install node pnpm

# 克隆仓库
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent

# 安装依赖；postinstall 会链接仓库内插件要 import 的 DSH 宿主包
pnpm install

# 创建引擎 profile（仅首次）
pnpm dsh --profile asumi --from-default-profile web

# 把 Asumi 插件装进 profile。不加的话应用就是原版 DSH —— 人设、桌面桥、
# 「重新生成」都在插件里，新 profile 一个都没有。
pnpm dsh plugin --profile asumi add ./asumi-plugins/asumi-persona ./asumi-plugins/asumi-desktop ./asumi-plugins/asumi-fallback ./asumi-plugins/asumi-regenerate

# 开发模式运行 —— 桌面壳自己启动引擎
pnpm dev

# 构建完全自带的 .app（内置引擎与 Node 运行时）
pnpm build
```

引擎状态保存在 `$DSH_HOME`（默认 `~/Library/Application Support/AsumiAgent`）。
想直接复用之前在 Cherry Studio 里配置的模型服务商，见
[`scripts/configure-asumi-model.mjs`](./scripts/configure-asumi-model.mjs)。

### 安装发布包

发布包是 ad-hoc 签名的，**没有公证**：公证需要付费的 Apple Developer Program，
因此 macOS 会隔离下载的 app。清一次隔离属性即可正常打开：

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

屏幕理解还需要授权（系统设置 → 隐私与安全性 → 屏幕录制 → 勾选 Asumi Agent）。

## 致谢

- [ハミダシクリエイティブ](https://madosoft.net/hamidashi) — あすみ的形象和性格设计灵感来源。
- [Cherry Studio](https://github.com/CherryHQ/cherry-studio) — 重合的部分功能设计和灵感来源。

## License

本项目基于 [GPL-2.0](./LICENSE) 许可证开源。

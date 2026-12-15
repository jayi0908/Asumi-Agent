<div align="center">
  <div style="width:200px">
    <a href="https://vndb.org/c87839">
      <img src="src-tauri/icons/icon.ico" alt="asumi">
    </a>
  </div>

<h1>Asumi Agent</h1>

<p align="center"><a href="./README.md">English</a> | <a href="./README.zh_CN.md">中文</a> | 日本語</p>

[![Status](https://img.shields.io/badge/status-active-brightgreen)](https://github.com/jayi0908/Asumi-Agent)
[![Platform](https://img.shields.io/badge/platform-macOS%20(Apple%20Silicon%20%7C%20Intel)-lightgrey)](https://github.com/jayi0908/Asumi-Agent/releases)
[![License](https://img.shields.io/badge/license-AGPL--3.0-blue)](./LICENSE)
[![Build Status](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml/badge.svg)](https://github.com/jayi0908/Asumi-Agent/actions/workflows/build.yml)

</div>

> 男性は少し苦手です。先輩からは、いやらしさを感じなかったので……。

[錦 あすみ](https://madosoft.net/hamidashi/character#asumi)（まどそふと『ハミダシクリエイティブ』）のイメージと性格を取り入れたデスクトップ AI コンパニオンです。**Tauri 2（Rust）** で構築され、MCP サーバーと宣言的 Skill を通じてコンパニオン機能を備えたデスクトップペットを主要なエージェントワークベンチへ接続し、日々の作業や音楽鑑賞に寄り添います。

## 機能

- [x] **マルチモデル＆マルチワークベンチ連携**：クラウドやローカルの多様な LLM に対応し、主要なエージェントワークベンチ（現在は DeepSeek Harness と Google Antigravity に対応）とワンコマンドで連携できます。
- [x] **差分立ち絵デスクトップペット**：多彩な表情差分、昼夜の自動お着替え、自由な等比リサイズに対応したあすみをデスクトップに表示し、クリックやテキストでふれあえます。
- [x] **キャラクター音声＆バイリンガル字幕**：TTS によるあすみの日本語音声と中日バイリンガル字幕を同期表示し、話し終えると自然に普段の表情へ戻ります。
- [x] **透過コンパニオン**：常駐・透過（発話やふれあい時のみ浮上）・非表示の 3 モードを切り替え、日々の作業に静かに寄り添います。
- [x] **クイック起動＆画面理解**：グローバルホットキーでミニチャットをいつでも呼び出し、範囲・全画面キャプチャで画面内容を理解させたり、ワンクリックでワークベンチへ引き継げます。
- [x] **音楽鑑賞＆フローティング歌詞**：再生中の楽曲をリアルタイムに感知して猫耳ヘッドホンを自動装着し、ペット上部の歌詞表示やマルチモーダルな楽曲感想を楽しめます。
- [x] **ワークベンチテーマ＆背景**：複数のイラスト壁紙やカスタム背景のローテーションに対応し、ワークベンチのテーマ装飾やクリックスルー背景を重ねられます。
- [x] **情報取得＆通知購読**：取得・解析コンポーネントを自由に組み立てたり、内蔵ブラウザの自然なクリック操作から巡回対象を自動生成し、サイトの更新を定期取得してシステム通知でお知らせします。
- [x] **書記ファイル整理**：ファイルやフォルダを書記であるあすみへ直接ドラッグ＆ドロップし、スクリプトや Skill で素早く仕分け・整理できます。
- [x] **ショートカット＆集中サポート**：ホワイトリスト内の macOS ショートカットやローカルスクリプトを実行でき、環境オーディオ再生、ポモドーロ集中タイマー、毎正時リマインドを備えています。
- [x] **楽曲カバー**：RVC モデルと連携して聴きたい楽曲をあすみの歌声でカバーし、より豊かな寄り添い体験を届けます。
- [x] **Asumi Skill＆セッション横断記憶**：あすみらしい口調や寄り添い習慣を保ちつつ、ユーザーの好みや日々の約束をセッションを跨いで記憶します。
- [x] **Third Party Skill 拡張**：サードパーティの Skill やカスタム巡回コンポーネントを自動検出し、必要に応じて機能を拡張できます。

## アーキテクチャ

- **Asumi Desktop**：独立軽量な Tauri 2 デスクトップホスト。立ち絵合成、クイックチャット、TTS 連携・再生、楽曲検知・歌詞同期、モジュール式通知クローラー、ファイル処理、コマンド実行、RVC 連携・再生、設定 UI、および Streamable HTTP MCP サーバーを担います。
- **エージェントワークベンチ連携**：標準 MCP・宣言的 `SKILL.md`・テーマプラグインを介して公式 [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) や Google Antigravity（`agy`）と連携し、エンジン内蔵不要で上流の破壊的変更に影響されにくい構成です。
- **関連バックエンド**：[Asumi-TTS](https://github.com/jayi0908/Asumi-TTS) が日常会話用の TTS サービスを提供し、[Asumi-RVC](https://github.com/jayi0908/Asumi-RVC) が聴きたい楽曲をあすみの声でカバーするための RVC サービスを提供します。

設計の詳細は [docs/architecture.md](./docs/architecture.md) を参照してください。

## クイックスタート＆ソースからのビルド

### macOS（Apple Silicon / Intel）

```bash
# 1. 前提ツールをインストール
xcode-select --install
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
brew install node pnpm

# オプション：マルチモーダル音楽クリップ解析用
brew install ffmpeg python

# 2. リポジトリをクローンして依存関係をインストール
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent
pnpm install

# 3. DeepSeek Harness / Google Antigravity へ MCP と Skills を登録
pnpm setup:all
# 個別に指定する場合：
# pnpm setup:dsh      # DeepSeek Harness のみ
# pnpm setup:agy      # Google Antigravity のみ

# 4. 開発モードで起動
pnpm dev

# 5. スタンドアロン macOS .app / .dmg をビルド
pnpm build
```

### Windows

```powershell
# 1. 前提ツールをインストール（Windows 10/11 は WebView2 標準搭載。C++ Build Tools・Rust・Node.js >= 22・pnpm が必要）
winget install --id Microsoft.VisualStudio.2022.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
winget install --id Rustlang.Rustup
winget install --id OpenJS.NodeJS.LTS
winget install --id pnpm.pnpm

# オプション：マルチモーダル音楽クリップ解析およびカバー音声圧縮用
winget install --id Gyan.FFmpeg
winget install --id Python.Python.3.12

# 2. リポジトリをクローンして依存関係をインストール（初回インストール後は PATH 反映のため端末を再起動）
git clone https://github.com/jayi0908/Asumi-Agent.git
cd Asumi-Agent
pnpm install

# 3. DeepSeek Harness / Google Antigravity へ MCP と Skills を登録
pnpm setup:all
# 個別に指定する場合：
# pnpm setup:dsh      # DeepSeek Harness のみ
# pnpm setup:agy      # Google Antigravity のみ

# 4. 開発モードで起動
pnpm dev

# 5. スタンドアロン Windows インストーラー（NSIS .exe / MSI）をビルド
pnpm build
# NSIS インストーラーのみビルドする場合（Windows on ARM 環境など）：
# pnpm tauri build --bundles nsis
```

### リリース版のインストール

本リポジトリで配布している macOS 向け `.dmg` / `.app` リリース版は GitHub Actions でビルドされており、ad-hoc 署名のみで**Apple による公証（notarization）はされていない**ため、初回起動前に隔離属性を解除してください：

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

画面理解機能には画面収録の権限が必要です（**システム設定 → プライバシーとセキュリティ → 画面収録 → Asumi Agent を有効化**）。

## 謝辞

- [ハミダシクリエイティブ](https://madosoft.net/hamidashi) — あすみのキャラクターデザインと性格のインスピレーション。
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — 日本語ニューラル音声合成エンジン。

## ライセンス

本プロジェクトは [AGPL-3.0](./LICENSE) ライセンスの下で公開されています。

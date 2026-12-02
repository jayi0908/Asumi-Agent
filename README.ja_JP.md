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

[錦 あすみ](https://madosoft.net/hamidashi/character#asumi)（まどそふと『ハミダシクリエイティブ』）のイメージと性格を取り入れた軽量 macOS デスクトップ AI コンパニオンです。**Tauri 2（Rust）** で構築され、標準 **Streamable HTTP MCP サーバー**（`http://127.0.0.1:3099/mcp`）と宣言的 **Skills**（`SKILL.md`）によって疎結合化されており、**DeepSeek Harness**・**Google Antigravity**・内蔵 **`⌘E` クイックチャット** のいずれともシームレスに連携します。

## 機能

- [x] **メニューバー操作**：メニューバーにあすみに関連したアイコンを表示し、クリックでペット状態やよく使う機能に素早くアクセスできます。
- [x] **マルチモデル＆ワークベンチ連携**：クラウドやローカルの多様な LLM に対応し、DeepSeek Harness や Google Antigravity とワンコマンドで連携できます。
- [x] **レイヤー立ち絵デスクトップペット**：多彩な表情差分、昼夜の自動お着替え、自由な等比リサイズに対応したあすみをデスクトップに表示し、クリックやテキストでふれあえます。
- [x] **音声出力＆バイリンガル字幕**：TTS によるあすみの日本語音声と中日バイリンガル字幕を同期表示し、話し終えると自然に元の表情へ戻ります。
- [x] **透過コンパニオン**：常駐・透過（発話やふれあい時のみ浮上）・非表示の 3 モードを切り替え、日々の作業に静かに寄り添います。
- [x] **クイック起動＆画面理解**：グローバルホットキーでミニチャットをいつでも呼び出し、範囲・全画面キャプチャで画面内容を理解させたり、ワンクリックでワークベンチへ引き継げます。
- [x] **音楽鑑賞＆フローティング歌詞**：再生中の楽曲をリアルタイムに感知して猫耳ヘッドホンを自動装着し、ペット上部の歌詞表示やマルチモーダルな楽曲感想を楽しめます。
- [x] **ワークベンチテーマ＆背景**：内蔵・カスタム壁紙のローテーションに加え、ワークベンチのテーマ装飾やクリックスルー背景に対応します。
- [x] **情報取得＆通知購読**：取得・解析コンポーネントを自由に組み立てたり、内蔵ブラウザの自然なクリック操作から巡回設定を自動生成し、指定サイトの更新を定期チェックしてシステム通知でお知らせします。
- [x] **書記ファイル整理**：ファイルやフォルダをそのままあすみへドラッグ＆ドロップし、スクリプトや Skill で仕分け・整理できます。
- [x] **ショートカット＆集中サポート**：ホワイトリスト制の macOS ショートカットやローカルスクリプト実行、環境オーディオ再生、ポモドーロ集中タイマーや定期リマインドを備えています。
- [x] **Asumi Skill＆セッション横断記憶**：あすみらしい口調や距離感を保ちつつ、ユーザーの好みや日々の約束をセッションを跨いで記憶します。
- [x] **Third Party Skill 拡張**：サードパーティの Skill やカスタム巡回コンポーネントを自動検出し、必要に応じて機能を拡張できます。

## アーキテクチャ

- **Asumi Desktop（`src-tauri/`）**：独立軽量な Tauri 2（Rust）macOS ホスト。レイヤー立ち絵合成、`⌘E` クイックチャット、Style-Bert-VITS2 音声パイプライン、再生楽曲・`.lrcx` 歌詞同期、拡張可能な通知クローラー＆内蔵ブラウザ録画、CoreGraphics クリックスルー背景、ドラッグ＆ドロップ受信箱、設定 UI、および `http://127.0.0.1:3099/mcp` Streamable HTTP MCP サーバーを担います。
- **エージェントワークベンチ連携（`integrations/`・`scripts/`）**：標準 MCP・ファイルシステム `SKILL.md`・テーマプラグインを介して [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) や Google Antigravity（`agy`）と連携し、上流エンジンの破壊的変更に影響されにくい構成です。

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

> クイックチャット用のモデル API（OpenAI 互換 / 公式 Gemini）や Style-Bert-VITS2 音声サーバーの URL は、Asumi Desktop の設定ウィンドウから直接設定できます。

### リリース版のインストール

Apple Silicon（`aarch64-apple-darwin`）および Intel（`x86_64-apple-darwin`）向けの `.dmg` / `.app` パッケージは GitHub Actions で自動ビルドされます。リリース版は ad-hoc 署名のみで**公証（notarization）はされていない**ため、初回起動前に隔離属性を解除してください：

```bash
xattr -dr com.apple.quarantine "/Applications/Asumi Agent.app"
```

画面理解機能には画面収録の権限が必要です（**システム設定 → プライバシーとセキュリティ → 画面収録 → Asumi Agent を有効化**）。

## 謝辞

- [ハミダシクリエイティブ](https://madosoft.net/hamidashi) — あすみのキャラクターデザインと性格のインスピレーション。
- [Cherry Studio](https://github.com/CherryHQ/cherry-studio) — 共通するデスクトップ機能のデザイン参考。
- [Style-Bert-VITS2](https://github.com/litagin02/Style-Bert-VITS2) — 日本語ニューラル音声合成エンジン。

## ライセンス

本プロジェクトは [AGPL-3.0](./LICENSE) ライセンスの下で公開されています。

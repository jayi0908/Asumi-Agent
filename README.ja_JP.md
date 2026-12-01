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

- [x] **マルチワークベンチ MCP 連携**：**18 個の標準 Streamable HTTP MCP ツール**（`127.0.0.1:3099/mcp`）と宣言的 `SKILL.md`（`asumi` / `asumi-secretary` / `asumi-digest` / `asumi-memory`）を公開。`pnpm setup:all` のワンコマンドで **DeepSeek Harness** と **Google Antigravity** に接続できます。
- [x] **レイヤー立ち絵差分＆自動お着替え**：ピクセル精度のレイヤー CG 立ち絵合成（`assets/z1/`・`z2/`・`no/`・`fa/`）と SD ステッカー表示に対応。**20 種類の表情 × 照れ差分**、昼夜の自動お着替え（千玉制服 / 私服 / 猫耳パーカー）、音楽再生時の猫耳ヘッドホン自動装着に加え、メニューバーから手動切替やデフォルト復元も可能です。
- [x] **`⌘E` クイックチャット＆`⌘⇧E` 画面理解**：グローバルホットキーでミニマルなモノクロチャット（ペット横ドック `beside-pet` / 中央 `spotlight`）を呼び出し、範囲・全画面キャプチャ（`⌘⇧E`）、クリップボード画像貼り付け（`⌘V`）、Markdown ストリーミング、音声・表情連動、さらに会話コンテキストを保持したまま DeepSeek Harness / Antigravity へのワンクリック **`↗` 引き継ぎ**に対応します。
- [x] **キャラクター音声出力**：**Style-Bert-VITS2** による日本語音声合成（未接続時は macOS 標準 TTS へ自動フォールバック）とバイリンガル字幕の同期表示に対応。
- [x] **Dynamic Lyrics 同期＆マルチモーダル音楽鑑賞**：macOS の再生中楽曲をリアルタイム取得し、**Dynamic Lyrics（`.lrcx`）** のタイムスタンプ（`[offset]` 補正・ホットリロード対応）をペット上部の歌詞カプセルへ同期表示。さらに `ffmpeg` 音声抽出 + ローカル MIR 解析 + **Gemini** マルチモーダル音楽鑑賞（`asumi_music_analyze`）にも対応します。
- [x] **ワークベンチテーマ＆クリックスルー背景**：内蔵 CG 壁紙 6 種（`assets/bg-1.png`–`bg-6.png`）とカスタム壁紙インポート、ランダム / 選択ランダム / 固定ローテーションおよび 60fps 雪アニメーションを搭載。DeepSeek Harness 向けテーマプラグイン（`integrations/dsh-asumi-theme/`）と、Google Antigravity 向け CoreGraphics クリックスルー背景（前面ウィンドウで自動隠蔽、アイドル時は自動破棄してメモリ常駐を最小化）を提供します。
- [x] **透過コンパニオン＆メニューバー操作**：常駐・透過（発話時のみ浮上）・非表示の 3 モードとフェード / ひょっこり演出、およびメニューバートレイからの各種操作に対応。
- [x] **書記インボックス・ダイジェスト・ショートカット・記憶帳**：ドラッグ＆ドロップによるファイル整理（`asumi-secretary`）、RSS / Web 購読ダイジェスト（`asumi-digest`）、ポモドーロ集中タイマー（`asumi_focus`）、ホワイトリスト制 macOS ショートカット / スクリプト実行（`asumi_commands` / `asumi_run`）、環境オーディオ再生、セッション横断メモ（`asumi-memory`）、サードパーティ Skill 自動検出（`~/.dsh/skills/`・`~/.agents/skills/`）を搭載。

## アーキテクチャ

- **Asumi Desktop（`src-tauri/`）**：独立軽量な Tauri 2（Rust）macOS ホスト。レイヤー立ち絵合成、`⌘E` クイックチャット、Style-Bert-VITS2 音声パイプライン、再生楽曲・`.lrcx` 歌詞同期、CoreGraphics クリックスルー背景、ドラッグ＆ドロップ受信箱、設定 UI、および `http://127.0.0.1:3099/mcp` Streamable HTTP MCP サーバー（18 ツール）を担います。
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

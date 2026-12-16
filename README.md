<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="112" height="112" />

# ReplayRS

**Windows 向け 超軽量・ゼロコピー GPU ハードウェア インスタントリプレイ＆画面録画ツール**

[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat-square&logo=windows)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat-square)](#対応状況検証マトリクス)
[![Language](https://img.shields.io/badge/Rust-2021-DEA584?style=flat-square&logo=rust)](https://www.rust-lang.org/)
[![i18n](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat-square)](#6-多言語対応とポータブルモード)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat-square)](LICENSE)

**日本語 (README.md)** | [English (README.en.md)](README.en.md) | [アーキテクチャ詳細 (docs/ARCHITECTURE.md)](docs/ARCHITECTURE.md) | [GitHub 公開手順 (docs/GITHUB_PUBLISH_GUIDE.md)](docs/GITHUB_PUBLISH_GUIDE.md)

</div>

---

## 概要

**ReplayRS** は、ゲームプレイやデスクトップ操作の決定的瞬間を **常駐負荷ほぼゼロ・アイドル時 SSD 書き込み完全ゼロ** で逃さず保存できる、Rust 製ネイティブ Windows インスタントリプレイ＆手動録画アプリケーションです。

DXGI Desktop Duplication / Windows Graphics Capture (WGC) で取得したフレームを **GPU メモリ（VRAM）上のまま** D3D11 VideoProcessor で NV12 変換・クロップ・スケーリング・HDR→SDR トーンマッピングし、非同期ハードウェアエンコーダ（AMD / NVIDIA / Intel / Microsoft DX12）へゼロコピー投入。エンコード済みビットストリームだけを `Arc<[u8]>` RAM リングバッファに保持し、保存時は再エンコードなしのパススルー MP4 リマックス＋Web/SNS FastStart 最適化で即座に書き出します。

### 主なハイライト

- **ゼロコピー GPU パイプライン**: キャプチャ → NV12 変換 → HW エンコードを VRAM 上で完結。ロックフリー `IMFTrackedSample` / `SlotLease` により 60–120fps でも競合・フレーム破損なし。
- **アイドル時 SSD 書き込み `0 ops / 0 B`**: リプレイバッファは 100% RAM 完結。保存または手動録画時以外はディスクに一切アクセスしません。
- **追加 GPU エンコード負荷ゼロのライブ手動録画**: 稼働中のリプレイエンコーダのストリームを `LivePacket` タップでそのまま MP4 へ流し込むため、二重エンコードが発生しません。
- **完全プロセス分離の常駐設計**: バックグラウンド常駐デーモン（システムトレイ）と設定 UI（`--settings` 子プロセス）を分離。UI を閉じている間は常駐 CPU **0.214%**（1 コア換算 3.42%）で動作します。
- **マルチベンダー GPU ＆自動フォールバック**: AMD AMF / NVIDIA NVENC / Intel QSV / Microsoft DX12 HW MFT に対応。コーデック自動フォールバック（`AV1 → HEVC → H.264`）、CPU ソフトウェア H.264 フォールバック、Hybrid GPU 環境での `DXGI → WGC Monitor` 自動フォールバックを搭載。
- **Apple HIG × Fluent Design 2 × Linear 思想のダーク UI ＆ Acrylic HUD**: Direct2D/DirectWrite 透過ガラス通知トースト、`● REC` ピル（録画への映り込み防止 `WDA_EXCLUDEFROMCAPTURE` デフォルト ON）、合成サウンド「Velvet Double Tap」、4 言語リアルタイム切り替え対応。

---

## 実測パフォーマンス

> **測定環境**: Windows 11 Build 26300 / AMD Ryzen 7 5700X3D / Radeon RX 9070 XT / 2560×1440@200Hz (125% DPI) + 1080×1920 デュアルモニター（HEVC 60fps 常駐リプレイ稼働中・10 秒間プロファイリング）

| 計測項目 | 実測値 | 備考 |
| --- | --- | --- |
| 常駐デーモン CPU 使用率（UI クローズ時） | **0.214%**（全コア平均） / **3.42%**（1 コア換算） | `ReplayRS.exe` デーモン単体 |
| アイドル時 SSD / ディスク書き込み | **0 ops / 0 B** | 100% RAM リングバッファ完結 |
| 設定 UI プロセス Working Set | **88 – 98 MB** | UI を閉じると **0 MB** に完全解放 |
| ユニバーサルインストーラー容量 | **5.62 MB** | x64 + x86 両バイナリ内蔵（LZMA2/ultra64） |

---

## 実装されている全機能

### 1. キャプチャ対象・バックエンド
- **モニター全体 (`Monitor`)**: マルチモニター選択対応。高効率な `DXGI Desktop Duplication` を優先し、Hybrid GPU（Optimus 等）/ アクセス拒否 / DRM 制約時には自動で `WGC Monitor` へフォールバック。
- **特定ウィンドウ (`Window`)**: `Windows Graphics Capture (WGC)` によるアプリ単体キャプチャ。Windows 10 Build 20348+ では黄色い録画枠の非表示（Borderless）に対応。ウィンドウリサイズ・再起動時の自動追従（再アタッチ）とネイティブ解像度同期を実装。
- **指定範囲 (`Region`)**: 仮想スクリーン全体（マルチモニター・高 DPI 混在対応）を覆うインタラクティブなドラッグ範囲選択オーバーレイを搭載。選択領域を D3D11 VideoProcessor で GPU クロップしてエンコード。
- **キャプチャ互換設定**:
  - バックエンド手動指定（`Auto` / `DXGI Desktop Duplication` / `WGC`）
  - **HDR → SDR ハードウェアトーンマッピング**: DXGI 側は `IDXGIOutput5::DuplicateOutput1`（scRGB fp16 / 10-bit PQ）、WGC 側は `R16G16B16A16Float` フレームプールを取得し、`ID3D11VideoContext1` で BT.709 Studio NV12 へ変換
  - マウスカーソル録画 ON/OFF
- **解像度・フレームレート**:
  - 解像度プリセット: `Native` / `1440p (2560×1440)` / `1080p (1920×1080)` / `720p (1280×720)` / `Custom`（`320×240` 〜 `7680×4320`、NV12 向けに自動偶数アラインメント）
  - フレームレート: `15 – 120 fps`（高分解能 `CreateWaitableTimerExW` による高精度ペーシング、60fps 超では NV12 GPU プールを自動で 8 → 12 スロットに拡張）

### 2. ビデオエンコード・ゼロコピー RAM リングバッファ
- **対応コーデック**: **AV1** / **HEVC (H.265)** / **H.264 (AVC)**（デフォルト: `HEVC`）
- **エンコーダ優先設定**: `Auto`（キャプチャ GPU と同ベンダーを優先） / `HardwareOnly` / `AMD` / `NVIDIA` / `Intel` / `Software`
- **多段階フォールバック**:
  - コーデック自動フォールバック（`AV1 → HEVC → H.264`）
  - CPU ソフトウェア H.264 フォールバック（D3D11 ステージング NV12 リードバック＋同期 MFT）
- **レート制御・画質**:
  - レート制御モード: `VBR`（Peak-Constrained VBR） / `CBR` / `Quality`
  - ビットレート: `2 – 150 Mbps`（デフォルト `25 Mbps`）
  - キーフレーム間隔（GOP）: `1 – 5 秒`（デフォルト `2 秒`）
  - リプレイ保持時間: `5 – 600 秒`（デフォルト `60 秒`）＋推定 RAM 使用量リアルタイム表示
- **リングバッファ設計 (`src/ring_buffer.rs`)**:
  - `Arc<[u8]>` 参照カウント共有によるゼロコピースナップショット（600 秒・36,000 フレームでも一瞬で切り出し）
  - 単調キーフレームキューによる **O(1) 償却 GOP アライン削除** と **O(log N) 二分探索スナップショット**
  - キーフレーム未出力時の防御ハードキャップ、および動画一時停止時でも音声キューを上限内に抑える安全ガード
  - **32-bit (x86) 専用メモリ保護**: `/LARGEADDRESSAWARE` リンク＋`768 MB` 仮想メモリ上限による古い GOP の自動トリミング

### 3. オーディオパイプライン（WASAPI + Media Foundation AAC-LC）
- **システム音声（ループバック）＆マイク同時収録**: イベント駆動 WASAPI キャプチャ（48 kHz ステレオ、2048 フレーム = 42.67ms チャンクで AAC-LC 1024 フレーム境界に完全整合しウェイクアップ負荷を半減）。
- **デフォルトデバイス自動追従 (`IMMNotificationClient`)**: Windows の既定出力／入力デバイス切り替えや抜き差しをリアルタイム検知して自動再接続。
- **3 段階フォーマットネゴシエーション＆ネイティブフォールバック**:
  - WASAPI 自動変換が通らない特殊デバイス（Bluetooth HFP 16kHz モノラルや 5.1 / 7.1 サラウンド Float 等）向けに、Rust 製の **位相連続リサンプラー (`NativeResamplerState`)** と **マルチチャンネル・ステレオダウンミックス** を内蔵。
- **トラック構成・音質**:
  - **1 トラック統合（Mixed）** または **2 トラック分離（システム音声＋マイク独立トラック）**
  - AAC-LC ビットレート: `96 / 128 / 160 / 192 kbps`（デフォルト `192 kbps`）
  - システム音／マイク独立ゲインスライダー（`0% – 200%`）
  - ロックフリー共有メモリ経由のリアルタイムステレオピーク VU メーター

### 4. 保存・ライブ手動録画・ファイル整理
- **インスタントリプレイ保存**: デフォルト `Ctrl + Shift + F10`（設定 UI から自由変更・競合検知付き）。直近の RAM バッファを即座にパススルー MP4 書き出し。
- **ライブ手動録画**: デフォルト `Ctrl + Alt + F9`（有効/無効切替可）。リプレイバッファの一時停止中に開始した場合は自動で一時停止解除して録画開始し、追加 GPU 負荷ゼロで長時間録画可能。
- **Web / SNS FastStart 最適化**: MP4 書き出し後に `moov` アトムを `mdat` より前方へ再配置し、`stco`（32-bit）および `co64`（64-bit）チャンクオフセットを自動補正（Discord / X / YouTube / ブラウザでの即座のストリーミング再生に対応）。
- **アプリ別自動フォルダ整理**: ウィンドウキャプチャ時は対象アプリ名、モニター／範囲キャプチャ時はフォアグラウンドアプリ名を自動検出し、`{出力先}/{AppName}/{AppName}_YYYY-MM-DD_HH-MM-SS.mp4` 形式で保存（Windows 予約語 `CON`/`NUL` 等・不正文字・Unicode の安全なサニタイズ＋同名衝突時の連番付与）。
- **空き容量事前チェック**: 書き出し前にディスク空き容量を検証し、不足時はエラー通知して破損ファイル生成を防止。

### 5. 設定 UI・アクリル HUD・システムトレイ・サウンド
- **7 ページ構成の設定 UI (`src/ui.rs`)**:
  - **Overview（Bento Grid）**: ライブ状態・操作ボタン、リアルタイムオーディオ VU メーター、安定性＆互換ステータス、最近保存したクリップ一覧（ワンクリック再生・フォルダ表示）
  - **Basic**: キャプチャ（対象・解像度・FPS・互換設定・バッファ時間） / オーディオ（システム・マイク・トラック・ビットレート） / オーバーレイ＆保存（HUD・フォルダ・ホットキー・確認音）
  - **Advanced**: エンコード（コーデック・ベンダー・フォールバック・レート制御・GOP） / プライバシー＆動作（言語・録画除外・優先度・自動起動・ポータブル表示） / 診断＆システム（システム互換性プリフライト・レポートコピー・設定エクスポート/インポート・デバイス再検出・トレイ再登録・リアルタイム診断ログビューア）。下部アクションバーには保存先やホットキーを保持したまま初期化するリセット機能を搭載。
- **多言語インクリメンタル検索**: `Ctrl+K` / `Ctrl+F`（`Esc` でクリア）で日・英・中・韓キーワードから設定カードへ即座にジャンプ。
- **バッファを失わないライブ設定反映**: 言語・ホットキー・HUD・効果音・保存先・FastStart・プロセス優先度・自動起動の変更時は、稼働中の RAM リプレイバッファを破棄せずに即時反映（`requires_engine_restart` 判定）。
- **Direct2D / DirectWrite Acrylic HUD (`src/overlay.rs`)**:
  - 保存完了・録画開始・エラー通知を画面 4 隅（`TopRight` / `TopLeft` / `BottomRight` / `BottomLeft`、表示時間 `1.0 – 6.0 秒`、Per-Monitor DPI ＆ タスクバー除算 `rcWork` クランプ対応）に透過ガラス表示。ホールド中は再描画 0 回。
  - ライブ録画中の **`● REC` ピル**表示（ON/OFF 可能）。
  - トースト・ピル・設定ウィンドウともに **`WDA_EXCLUDEFROMCAPTURE`** デフォルト ON（Windows 10 2004+ で録画映像や画面共有に一切映り込みません）。
- **高信頼 3 状態システムトレイ (`src/tray.rs`)**:
  - DPI 認識アイコン（稼働中 / 一時停止 / ライブ録画中）、`TaskbarCreated` による Explorer 再起動時の自動復旧、定期セルフヒール。
  - **左クリック 1 回で設定画面を開く**、右クリックメニューから保存・手動録画・一時停止・モニター/ウィンドウ/範囲の即時切替・直近ファイルの再生・保存先を開く・設定・終了が可能。
  - ディスプレイ構成変更（`WM_DISPLAYCHANGE`）やスリープ復帰（`WM_POWERBROADCAST`）時の自動パイプライン再初期化。
- **合成サウンドフィードバック (`src/sound.rs`)**:
  - 外部 WAV ファイル不要のプロシージャル 48 kHz ステレオ PCM 合成（**Velvet Double Tap** 保存音・録画開始シングルタップ・エラーダウンワードトーン、`0% – 200%` 音量スライダー付き）。

### 6. 多言語対応とポータブルモード
- **4 言語ランタイム即時切替 (`src/i18n.rs`)**: `Auto`（OS UI 言語自動判定）/ `日本語 (JA)` / `English (EN)` / `简体中文 (ZH-CN)` / `한국어 (KO)`。各言語に最適な Windows システムフォント（`Yu Gothic UI` / `Segoe UI` / `Microsoft YaHei UI` / `Malgun Gothic`）を自動選択。
- **ポータブルモード**: `ReplayRS.exe` と同じフォルダに `portable.txt`（または `portable.flag` / `portable` / `ReplayRS.portable` / `config.toml`）を置くだけで有効化。設定と診断ログを同一フォルダに完結させ、Windows レジストリ（自動起動等）を一切変更しません。
- **レガシー移行対応**: 旧 `AmdReplayRS` の `%APPDATA%\AmdReplayRS\config.toml` およびスタートアップ登録を初回起動時に透過マイグレーション。

---

## デザインシステム・ビジュアルアイデンティティ

ReplayRS の UI・オーバーレイ・アイコンは、**Apple HIG (Dark Neutral) × Fluent Design 2 (Dark) × Linear Dark Minimal × Bento Grid** の設計思想で統一されています。

### カラーパレット (`src/ui.rs`)

| トークン | Hex | 用途 |
| --- | --- | --- |
| `BG_CANVAS` | `#131316` | メイン背景キャンバス |
| `BG_SIDEBAR` | `#18181C` | 左ナビゲーションサイドバー |
| `BG_CARD` | `#1D1D22` | Bento Grid / 設定カード面 |
| `BG_CONTROL` | `#26262C` | ボタン・入力・コントロール面（Hover: `#303038`） |
| `BORDER_HAIRLINE` | `#2A2A31` | 1px ヘアライン区切り線（強調: `#3E3E48`） |
| `TEXT_PRIMARY` | `#F5F5F7` | メインラベル（Secondary: `#A1A1AA` / Muted: `#71717A`） |
| `ACCENT_BLUE` | `#0A84FF` | プライマリアクセント（macOS System Blue） |
| `ACCENT_RED` | `#FF453A` | 録画中インジケータ・エラー専用（macOS System Red） |
| `ACCENT_GREEN` | `#30D158` | 稼働・正常・成功ステータス |
| `ACCENT_AMBER` | `#FF9F0A` | 一時停止・警告・フォールバック注意 |

### ブランドアイコン＆ 3 状態トレイアイコン (`src/brand_icon.rs`)

外部ラスタ画像に依存せず、Rust 内の **スーパーサンプリング SDF（符号付き距離関数、小サイズ 4×4 / 大サイズ 3×3）レンダラー** で全サイズ・全状態を生成しています。連続曲率スクワークル（超楕円 `n = 4.6`）、オブシディアンガラスのグラデーションと上部光沢、16–24px 小サイズ時の光学ストローク補正、シルバーホワイトの反時計回りリプレイ弧、ルビーコアの組み合わせで視認性を最大化しています。

| 通常 / リプレイ待機 (`Active`) | ライブ手動録画中 (`LiveRecording`) | 一時停止中 (`Paused`) |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active Icon" width="72" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording Icon" width="72" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused Icon" width="72" /> |
| オブシディアン＋ルビーコア | ルビー発光リム＋強調コア | ミュートグラファイト＋一時停止バー |

---

## アーキテクチャ概要

```text
+-----------------------------------------------------------------------------------+
|  ReplayRS.exe (Daemon Process: System Tray + Global Hotkeys + Recovery)           |
|                                                                                   |
|  [Capture] DXGI Desktop Duplication / WGC (Monitor / Window / Region)             |
|       │  (GPU Texture: BGRA / HDR scRGB fp16 / 10-bit PQ)                         |
|       ▼                                                                           |
|  [D3D11 VideoProcessor] GPU Crop / Scale / HDR→SDR Tone Map → NV12 Pool (8-12)    |
|       │  (Zero-Copy SlotLease + Lock-Free IMFTrackedSample Callback)              |
|       ▼                                                                           |
|  [Video Encoder] Async HW MFT (AMD / NVIDIA / Intel / DX12) or SW H.264 Fallback  |
|       │                                                                           |
|       ├───────────────────────────────┐                                           |
|       ▼                               ▼                                           |
|  [RAM Ring Buffer: Arc<[u8]>]    (Live Tap: Zero Extra GPU Cost)                  |
|   + [WASAPI Event Audio + AAC]        │                                           |
|       │  (Save Hotkey)                │  (Live Record Hotkey)                     |
|       ▼                               ▼                                           |
|  [Passthrough MP4 Muxer (IMFSinkWriter)] → [Web/SNS FastStart moov/stco/co64]     |
|                                                                                   |
|  [Overlay HUD] Direct2D/DirectWrite Acrylic Toast + ● REC Pill (WDA Exclude)      |
|  [Sound] Procedural 48kHz PCM "Velvet Double Tap"                                 |
+------------------------------▲----------------------------------------------------+
                               │ Win32 IPC (WM_APP+*) + Shared Memory
                               │ (Local\ReplayRS_Telemetry_V3, Seq-Locked)
+------------------------------▼----------------------------------------------------+
|  ReplayRS.exe --settings (Isolated UI Child Process: eframe/egui + DWM Dark)      |
|  Overview Bento Grid / Basic & Advanced Pages / VU Meters / Preflight / Logs      |
+-----------------------------------------------------------------------------------+
```

全 21 モジュールの詳細責務や同期設計については [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) を参照してください。

---

## 対応状況・検証マトリクス

オープンソース公開にあたり、**実機で動作確認済みの項目**と**実装済みだが物理実機での検証が未完了の項目**を明確に区別して記載します。

### 動作要件
- **OS**: Windows 10 (1809 / Build 17763 以降) または Windows 11
  - WGC（ウィンドウ／モニターフォールバックキャプチャ）: Windows 10 1903 (Build 18362)+
  - 録画映り込み防止 (`WDA_EXCLUDEFROMCAPTURE`): Windows 10 2004 (Build 19041)+
  - WGC 黄色枠非表示（Borderless）: Windows 10 / 11 Build 20348+
- **アーキテクチャ**: x64 (`x86_64`) / x86 (`i686` 32-bit, `/LARGEADDRESSAWARE` 対応)

### 検証ステータス一覧

| カテゴリ | 項目 | ステータス | 詳細・検証内容 |
| --- | --- | :---: | --- |
| **OS** | Windows 11 (x64) | ✅ 実機検証済 | Windows 11 Build 26300 で全機能・常駐・プロファイリング確認 |
| **OS** | Windows 10 (1809–22H2) | 🧪 実装済・実機未検証 | Build 判定・API フォールバック実装済。実機 Windows 10 での総合検証未実施 |
| **アーキテクチャ** | x64 (`x86_64`) | ✅ 実機検証済 | ユニットテスト 20/20、HW E2E 5/5、実機常駐・録画確認 |
| **アーキテクチャ** | x86 (`i686` 32-bit) | ✅ 実機検証済 | ユニットテスト 20/20、実機 HEVC ライブ録画、`768 MB` リング上限＋LAA 確認 |
| **アーキテクチャ** | ARM64 (`aarch64`) | ⚠️ 未検証 | インストーラーは ARM64 Win11 で x64 エミュレーション導入可。ネイティブ ARM64 ビルド未検証 |
| **GPU エンコーダ** | AMD Radeon (AMF / DX12 MFT) | ✅ 実機検証済 | Radeon RX 9070 XT で H.264 / HEVC / AV1 HW 録画・リプレイ確認 |
| **GPU エンコーダ** | NVIDIA GeForce (NVENC MFT) | 🧪 実装済・実機未検証 | PCI ID (`0x10DE`) / MFT ベンダー判定・優先選択は実装＆ユニットテスト済。物理実機未検証 |
| **GPU エンコーダ** | Intel Arc / iGPU (QSV MFT) | 🧪 実装済・実機未検証 | PCI ID (`0x8086`) / MFT ベンダー判定・優先選択は実装＆ユニットテスト済。物理実機未検証 |
| **GPU エンコーダ** | CPU ソフトウェア H.264 | ✅ 実機検証済 | HW E2E テスト（`hw_e2e_software_cpu_fallback_h264`）で MP4 生成・検証済 |
| **キャプチャ** | DXGI Desktop Duplication / 範囲クロップ | ✅ 実機検証済 | 2560×1440@200Hz (125% DPI) + 1080×1920 環境で検証済 |
| **キャプチャ** | WGC Window / WGC Monitor フォールバック | ✅ 実機検証済 | `--test-targets` および `hw_e2e_wgc_monitor_and_faststart` で検証済 |
| **キャプチャ** | HDR10 / scRGB → SDR トーンマッピング | 🧪 実装済・実機未検証 | `DuplicateOutput1` / WGC fp16 / `ID3D11VideoContext1` 実装済。物理 HDR モニター未検証 |
| **オーディオ** | WASAPI ループバック・マイク・1/2 トラック AAC | ✅ 実機検証済 | 1 トラック＆2 トラック分離の順序・再生を HW E2E テストで検証済 |
| **オーディオ** | Bluetooth HFP / 5.1・7.1 サラウンド変換 | 🧪 ユニットテスト済・実機未検証 | 16kHz モノラル＆サラウンド Float 変換はユニットテスト済。物理 BT/サラウンド機器未検証 |
| **出力 / 配布** | MP4 FastStart (`moov`/`stco`/`co64`) | ✅ 実機検証済 | ユニットテスト＋HW E2E テストでオフセット整合・再生確認 |
| **出力 / 配布** | Universal Installer (`ReplayRS-Setup.exe`) | ✅ 実機検証済 | Inno Setup 6.7.3 で実機インストール＆アンインストール確認 |
| **対象外** | Windows 7 / 8 / 8.1、macOS / Linux、RTMP 配信 | ❌ 非対応 | Windows 10/11 ネイティブ録画専用設計 |

> **実機レポート歓迎**: NVIDIA / Intel GPU、HDR モニター、Windows 10、Bluetooth ヘッドセット環境での動作報告をぜひ Issue の [Hardware Compatibility Report](.github/ISSUE_TEMPLATE/compat_report.yml) からお寄せください（`ReplayRS.exe --compat-report` で診断テキストを簡単に取得できます）。

---

## インストールと使い方

### 1. インストーラー版（推奨）
1. GitHub Releases から **`ReplayRS-Setup.exe`** をダウンロードして実行します。
2. 管理者権限不要（ユーザー領域へインストール可能。必要に応じシステム全体インストールも選択可）で、OS に応じて 64-bit / 32-bit バイナリが自動選択されます。
3. 起動するとシステムトレイに常駐します。トレイアイコンを **左クリック** すると設定画面が開きます。

### 2. ポータブル版
1. `ReplayRS.exe` を任意のフォルダに配置し、同じフォルダに空ファイル **`portable.txt`** を作成します。
2. 起動すると `config.toml` と `diagnostic.log` が同フォルダに保存され、レジストリを一切書き換えません。

### デフォルトホットキー
- **`Ctrl + Shift + F10`**: インスタントリプレイを保存
- **`Ctrl + Alt + F9`**: ライブ手動録画の開始／停止

---

## CLI オプション

上級者・検証・自動化向けに以下のコマンドライン引数を備えています。

| オプション | 説明 |
| --- | --- |
| `ReplayRS.exe` | 常駐デーモン（システムトレイ）を起動 |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | 設定 UI ウィンドウを直接起動（初期タブ・検索語・表示言語・録画除外解除を指定可） |
| `ReplayRS.exe --lang <auto\|ja\|en\|zh\|ko>` | `--settings` / `--compat-report` / `--test-overlay` 実行時の表示言語を一時指定 |
| `ReplayRS.exe --compat-report [--out <path>]` | OS・GPU・MFT エンコーダ・空き容量のシステム互換性レポートを出力 |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture]` | Acrylic HUD トースト（および `● REC` ピル）の表示テスト |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | 指定コーデックでの自動リプレイ録画＆MP4 保存 E2E テスト |
| `ReplayRS.exe --test-targets [out_dir] [report]` | Region キャプチャ＆WGC Window キャプチャの自動テスト |
| `ReplayRS.exe --gen-icons [out_dir]` | ブランドアイコン（`.ico` およびプレビュー PNG）を再生成 |
| `ReplayRS.exe --refresh-shell-icons` | Windows シェルアイコンキャッシュの更新を通知 |

---

## ソースからのビルドとテスト

### 前提環境
- **Rust** (stable, edition 2021)
- **ツールチェーン**（いずれか一方）:
  - **標準 Windows MSVC**（推奨）: Visual Studio Build Tools（C++ ビルドツール + Windows 10/11 SDK）
  - **llvm-mingw (`gnullvm`)**: `x86_64-pc-windows-gnullvm` / `i686-pc-windows-gnullvm`（設定例は [`.cargo/config.toml.example`](.cargo/config.toml.example) を参照）
- **Inno Setup 6**（インストーラー `ReplayRS-Setup.exe` をビルドする場合のみ。Windows 11 動的ダーク／ライトスタイルには **6.6 以上**を推奨、6.0–6.5 では自動でモダンテーマへフォールバック）

### ビルドコマンド（MSVC 標準）
```powershell
# 64-bit リリースビルド
cargo build --release --target x86_64-pc-windows-msvc

# 32-bit (x86) リリースビルド（/LARGEADDRESSAWARE 自動付与）
rustup target add i686-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc
```

### テスト実行
```powershell
# ユニットテスト 20 件（ハードウェア非依存・高速）
cargo test

# 実機ハードウェア E2E テスト 5 件（実際の GPU / WASAPI / MP4 書き出しを検証）
cargo test -- --ignored --test-threads=1
```

### ユニバーサルインストーラーのビルド
```powershell
# MSVC ビルド成果物から dist\ReplayRS-Setup.exe を生成
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss

# llvm-mingw (gnullvm) ビルド成果物から生成（デフォルトパス）
ISCC.exe installer\ReplayRS.iss
```

---

## ライセンス

[MIT License](LICENSE) の下で公開されています。

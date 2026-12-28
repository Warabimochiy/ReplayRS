<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="108" height="108" />

# ReplayRS

**Windows 向け 超軽量・ゼロコピー GPU ハードウェア インスタントリプレイ＆画面録画ツール**

[![CI](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml/badge.svg)](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat)](docs/ARCHITECTURE.md)
[![Rust](https://img.shields.io/badge/Rust-2021-DEA584?style=flat&logo=rust)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat)](#主な機能まとめ)
[![Dev](https://img.shields.io/badge/Dev-Human%20%2B%20AI-5E5CE6?style=flat)](#ai-の活用について)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat)](LICENSE)

**日本語** · [English](README.en.md) · [简体中文](README.zh-CN.md) · [한국어](README.ko.md)

[ベンチマーク詳細 (EN)](docs/BENCHMARKS.md) · [アーキテクチャ (EN)](docs/ARCHITECTURE.md) · [更新履歴 (EN)](CHANGELOG.md)

</div>

---

## 従来方式より約 16 倍軽量な常駐パフォーマンス

**ReplayRS** は、ゲームやデスクトップの決定的瞬間を **常駐負荷ほぼゼロ・アイドル時 SSD 書き込み完全ゼロ・アンチチート安全** で保存できる、Rust 製ネイティブ Windows インスタントリプレイ＆手動録画ツールです。

キャプチャ〜NV12 変換〜HW エンコードを GPU メモリ（VRAM）上でゼロコピー完結させ、符号化ビットストリームのみをチャンクドスラブ (`Arc<SlabChunk>`) RAM リングバッファに保持。設定 UI は別プロセスへ完全分離しているため、UI 終了時の常駐 CPU は **0.214%**（同一 PC 上の AMD Adrenalin `AMDRSServ` 比で **約 16 倍軽量**）に抑えています。

<div align="center">
  <img src="assets/benchmark_ja.svg" alt="ReplayRS v2.4.1 vs AMDRSServ パフォーマンス比較チャート" width="100%" />
</div>

> **測定環境（同一 PC）**: Windows 11 Pro 26H2 (Build 26300) / AMD Ryzen 7 5700X3D (8C/16T) / Radeon RX 9070 XT / Dual DisplayPort (`2560×1440@200Hz` 125% DPI 10-bit SDR + `1080×1920@180Hz` 縦画面)  
> **録画プロファイル（双方同一設定）**: `2560×1440@60fps`・HEVC `30 Mbps`・`360 秒` RAM バッファ・音声 192 kbps（AMD 側 `HKCU:\Software\AMD\DVR` は `2026-12-27` に 31.40 秒間実測、`ReplayRS` は 10 秒間サンプリング＋実機保存クリップ解析）

| 計測項目 | 従来 (`AMDRSServ` / Adrenalin) | `ReplayRS v2.4.1` (UI クローズ) | `ReplayRS v2.4.1` (UI 表示・無音) |
| --- | :---: | :---: | :---: |
| **常駐デーモン CPU（1 コア換算）** | `37.76–55.6%`（`AMDRSSrcExt` 込 `38.71%`） | **`3.42%`**（約 11〜16 倍軽量） | `5.43%` |
| **常駐デーモン CPU（全 16 スレッド）** | `2.36–3.5%` | **`0.214%`** | `0.339%` |
| **常駐専用 VRAM（1440p60 HEVC）** | `1,855.09 MB`（スイート全体 **`2,365.32 MB`**） | **`93.89 MB`**（**約 20〜25 分の 1**） | ソフトウェア D2D HUD リーク **`0.00 MB`** |
| **GPU `Video Codec Engine`（1440p60 HEVC）** | `68.26%`（最大 `69.56%`） | **`13.03%`**（アクティブ） / **`0.72–1.34%`**（5 秒静止参考値） | AMD 比 **約 5〜95 分の 1** |
| **GPU `3D` / `Compute` エンジン使用率** | `Compute`: `1.90%`（`3D`: `0.00%`） | `3D`: **`0.52%`**（デスクトップ更新あり） | `v2.1.1` 完全静止計測では `0.01%` |
| **360 秒 / 1.35 GiB FastStart 保存時間** | 非 FastStart（末尾 `moov`・未計測） | **`402.3 ms` (`3,429.3 MiB/s`)** | `v2.1.1` (`4.2–4.7 s`) 比 **約 10 倍高速**（1 パス MP4） |
| **MP4 構造 / `stts` / AAC ドリフト** | 末尾 `moov`・`colr`/`pasp` なし・`stts=45`（`16.602–16.667 ms`, `>17.5 ms = 0`）\* | **`moov@32`・`stts=1`（`10,814f`）・`0.000 ms/hr`**\*\* | `pasp`・`colr`・`hvcC`・`esds` 準拠 |
| **6 分 1440p60 HEVC ピーク IDR（1 秒 GOP）** | `2,174.5 KB`（平均 `957.3 KB`・デスクトップ `10.4 Mbps`）\* | **`1,355 KB`（平均 `623 KB`・ゲーム `30 Mbps`）**† | **ピーク `-37.7%`**（1.0 秒 VBV 平滑化） |
| **Win11 EcoQoS / 外部ランタイム依存** | `Ctrl=0x0`（既定）・`VCRUNTIME140`＋Qt6 80 個＋WebEngine | **`StateMask=0x0`（解除済）/ `VCRUNTIME140` 依存ゼロ** | `+crt-static` 単体実行可能 |
| **アイドル時 SSD 書き込み** | `0 ops / 0 B`（RAM バッファ時） | **`0 ops / 0 B`** | **`0 ops / 0 B`** |
| **設定 UI CPU / メモリ** | `0.000%` / `502.86 MB` WS（`992.78 MB` Priv＋`404.76 MB` VRAM 常駐） | **`0.000%` / `0 MB`**（未起動） | **`0.000%`** / **`88.7–98.0 MB`** (JA) · **`91.1 MB`** (ZH-CN) |
| **常駐 Private RAM / ハンドル / スレッド** | `854.4 MB` / `2,147` / `112`（全体 `2.10 GB` / `8,428` / `297`） | `~82–87 MB` WS / **`1,333` ハンドル** | — |
| **インストール / バイナリ容量** | `559.6 MB`（`CNext`・UI 258 DLL ロード） | **`6.8 MB`** 単体 `.exe`（RNNoise 内蔵） | **約 82 分の 1** |

<sub>\* AMD サンプル: `unknown_replay_2026.12.27-21.45.mp4`（`2560×1440@60fps` HEVC / 360.0 s / 447.4 MB、`>17.5 ms = 0`、361 IDR）。 \*\* ReplayRS 3 分実録画（MP4 コンテナ・`stts` 検証用）: `VALORANT_2026-12-26_22-28-14.mp4`（1440p60 HEVC / 180.23 s、`>17.5 ms = 0`）。 † ReplayRS 6 分実録画（ピーク IDR 計測用）: `Muse Dash` 実プレイ（`2560×1440@60fps` HEVC `30 Mbps` / 360 s / `21,640` フレーム / 1 秒 GOP・`v2.1.1` 実測、1.0 秒 VBV 平滑化）。全 4 プロセス内訳は [docs/BENCHMARKS.md](docs/BENCHMARKS.md) を参照。</sub>

<details>
<summary><strong>バージョン別の最適化推移を見る（プロトタイプ → v1.0 → v2.0.0 → v2.4.1）</strong></summary>

| 項目 | 従来 / 旧バージョン | `ReplayRS v2.4.1` | 改善幅 |
| --- | :---: | :---: | :---: |
| キャプチャ常駐 CPU（スピンループ試作 → `v1.0` → `v2.4.1`） | `~20%` (1C) → `7.20%` (`0.45%` 全) | **`3.42%`** (`0.214%` 全) | **`v1.0` 比 `-52.4%`** |
| アイドル時ディスク書き込み（`v1.0` 初期 → `v2.4.1`） | `5 ops / 5 s`（ステータス書込） | **`0 ops / 0 B`** | **書き込み完全ゼロ化** |
| 常駐専用 VRAM（`v2.2.0` → `v2.4.1`） | `127.88 MB`（NV12 12–16 / WGC 3） | **`93.89 MB`**（NV12 6–8 / WGC 2） | **`-33.99 MB` (`-26.6%`)** |
| 1440p60 HEVC アクティブ / 静止時 VCN | `38.0–38.9%`（常時） | **アクティブ `13.03%` / 5 秒静止 `0.72–1.34%`** | **`-66%` 〜 `-98%`** |
| 360 秒 / 1.35 GiB FastStart 保存 | `4.2–4.7 s` (`IMFSinkWriter` + 2 パス書換) | **`402.3 ms` (`3,429.3 MiB/s`)**（1 パス `mp4_fast`） | **約 10 倍高速（保存遅延解消）** |
| MP4 `stts` エントリ / AAC PTS ドリフト | `20,951` 件 / `5.625 ms/hr` | **`1` 件（`16.667 ms` 固定）/ `0.000 ms/hr`** | **有理数グリッド PTS ＋ SPSC 音声** |
| 設定 UI アイドル CPU / Working Set | `~9.3%` (1C) / JA `144.3 MB` · ZH `212.7 MB` | **`0.000%`** / **JA `88.7–98.0 MB`** · **ZH `91.1 MB`** | **アイドル再描画ゼロ / `-32%〜-57%`** |
| 音声クロックドリフト保護 & Win11 制御 | Mutex キュー / 既定 EcoQoS | **ロックフリー SPSC + 最小深度 PLL / `StateMask=0`** | **音飛び抑止・Eコア固定防止** |

全計測データと最適化の仕組みは [docs/BENCHMARKS.md](docs/BENCHMARKS.md) を参照してください。

</details>

---

## インストールとクイックスタート

### 1. インストーラー版（推奨）
1. [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) から **`ReplayRS-Setup.exe`**（約 `6.4 MiB`）をダウンロードして実行します。
2. 管理者権限不要で導入でき、OS に合わせて 64-bit / 32-bit バイナリを自動選択します。
3. 起動後はシステムトレイに常駐し、トレイアイコンを **左クリック 1 回** で設定画面が開きます。

### 2. ポータブル版（レジストリ無変更）
[GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) のポータブル ZIP（`portable.txt` 同梱）を展開するか、`ReplayRS.exe` と同じフォルダに空ファイル **`portable.txt`** を置くだけで有効化されます。設定 (`config.toml`) と診断ログ (`diagnostic.log`) が同フォルダに完結し、Windows レジストリを一切変更しません。

### 3. Scoop（公式個人バケット）
```powershell
scoop bucket add replayrs https://github.com/Warabimochiy/scoop-bucket
scoop install replayrs/replayrs
```

### ビルド来歴検証（SLSA）と SmartScreen について
公式 GitHub Releases には GitHub Actions による **SLSA Build Provenance Attestations** が付与されています。ダウンロード後は以下で真正性を検証できます：
```powershell
gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS
```
> 未署名の GitHub 配布バイナリは初回起動時に SmartScreen 警告が出る場合があります。SHA-256 検証および誤検知対応は [SECURITY.md](SECURITY.md) を参照してください。

> **ランタイム不要（ゼロ依存単体配布）・自動アップデート**: `v2.3.0` 以降は Windows MSVC 静的 CRT リンク（`+crt-static`）により **`VCRUNTIME140.dll` / VC++ 再頒布可能パッケージの事前導入は不要** です（CI の `dumpbin /dependents` で自動検証）。アプリ内（詳細設定 → システム ＆ 診断）からワンクリックで最新版の確認・SHA-256 検証付き更新が可能です。

### デフォルトホットキー
- **`Ctrl + Shift + F10`**: インスタントリプレイを即座に保存
- **`Ctrl + Alt + F9`**: ライブ手動録画の開始／停止（追加 GPU エンコード負荷ゼロ）

---

## 主な機能まとめ

| カテゴリ | 主な機能 |
| --- | --- |
| **キャプチャ** | モニター全体 (`DXGI` カーソル即時リトライ + Hybrid GPU 時 `WGC` 自動フォールバック) · 特定ウィンドウ (**PUBG 等の排他フルスクリーン最小化 `[Min]`・仮想デスクトップ検出** / WGC 遅延アタッチ＆復帰自動再接続) · マルチモニター対応ドラッグ範囲指定 (`Region`) · ハードウェア HDR→SDR トーンマッピング · `15–120 fps` |
| **エンコード & バッファ** | **AV1 / HEVC / H.264** · マルチベンダー HW MFT (`AMD` / `NVIDIA` / `Intel` / `Microsoft DX12`) · **EcoQoS 解除 (`StateMask=0`) + MMCSS + オプション `+1` GPU 優先度** · 最小化 NV12 プール (`6–8`, キュー `3–5`) & WGC `2` バッファ (`93.89 MB` VRAM) · **BT.709 入出力色空間一致 + 5 秒 MFT ハング監視 + TDR HRESULT 診断** · **チャンクドスラブリングバッファ (`Arc<SlabChunk>`, 割当 >99% 削減)** · **深部静止時 DXGI C-State 省電力 (`Trim()` 併用)** · `5–600 秒` RAM バッファ |
| **オーディオ** | イベント駆動 **WASAPI** ＋ **ハンドルレス Process Loopback（アプリ別音声分離／Discord・Spotify 除外・Win11 24H2+ 公式対応）** · **ロックフリー SPSC リング (`32,768` サンプル) + 22 ms 最小深度 EMA ドリフト PLL + 有理数 AAC PTS (`0.000 ms/hr`)** · **純 Rust マイク DSP（80 Hz HPF + オプション純 Rust RNNoise AI 降噪 + 150 ms ゲート + コンプ/リミッター）** · **ISO 準拠 1 / 2 / 3 トラック AAC-LC（3 トラック: Track 1 合成 default=1 ＋ ゲーム ＋ マイク分離）** · 既定デバイス自動追従 · BT HFP / 5.1・7.1 リサンプラー |
| **保存 & 手動録画** | **Rust 製 1 パス FastStart MP4**（1.35 GiB を **`402–422 ms`** で即時保存） · **クラッシュ耐性 Pure-Rust Hybrid MP4 手動録画**（1 秒 GOP 順次フラッシュ・停止 ms 級ゼロコピー Soft-Remux・未完了修復 UI） · **第 2 クイック保存・タイムラインブックマーク（MP4 チャプター埋込＋YouTube 形式コピー）・RawInput ゲームパッドホットキー（ゼロポーリング）・アプリ別自動プロファイル（3 秒防振）** · **無劣化 1 秒 GOP トリミング・GPU `VideoProcessor` 加速 Discord 10/20 MiB 自動圧縮（`1.15–1.31 s`）・`CF_HDROP` クリップボードコピー** · スリープ/ロック/バッテリー/プライバシー保護自動一時停止 |
| **UI・HUD・トレイ・更新** | Apple HIG × Fluent 2 × Linear 思想の 7 ページ設定 UI (`Ctrl+K` 多言語検索・ライブ反映) · **アプリ内バージョン表示＆WinHTTP＋SHA-256 自動アップデート** · **ソフトウェア Direct2D** Acrylic 通知 HUD & `● REC` ピル（VRAM リーク `0.00 MB`・映り込み防止デフォルト ON） · 3 状態トレイ自動復旧 · **12 種内蔵通知音＋無制限カスタム効果音 (WAV/MP3/FLAC 等)＋9 タイミング個別設定** |
| **多言語 & 移行** | **4 言語ランタイム即時切替** (`Auto` / `JA` / `EN` / `ZH-CN` / `KO`) · ポータブルモード · 旧 `AmdReplayRS` からの設定＆自動起動の透過マイグレーション |

<details>
<summary><strong>全機能の詳細仕様を展開する（解像度・ビットレート・リング設計・診断機能など）</strong></summary>

- **解像度・フレームレート**: `Native` / `1440p` / `1080p` / `720p` / `Custom`（`320×240` 〜 `7680×4320`、NV12 偶数自動補正）。`15–120 fps` を高分解能 `CreateWaitableTimerExW`（`timeBeginPeriod` 不使用）＋Win11 EcoQoS 解除＋MMCSS リアルタイム優先度でペーシングし、60fps 超では NV12 GPU プールを自動で 6 → 8 スロットに拡張。
- **HDR → SDR 変換**: DXGI 側は `IDXGIOutput5::DuplicateOutput1`（scRGB fp16 / 10-bit PQ）、WGC 側は `R16G16B16A16Float` を取得し、`ID3D11VideoContext1` で BT.709 Studio NV12 へハードウェア変換。
- **レート制御 & リングバッファ (`src/ring_buffer.rs`)**: Peak-Constrained `VBR` / `CBR` / `Quality`、`2–150 Mbps`（デフォルト `25 Mbps`）、GOP `1–5 秒`（デフォルト `2 秒`）、保持時間 `5–600 秒`（デフォルト `60 秒`）＋推定 RAM リアルタイム表示。O(1) 償却 GOP アライン削除＆O(log N) 二分探索スナップショット。
- **オーディオ詳細 (`src/audio.rs`)**: AAC-LC `96 / 128 / 160 / 192 kbps`、システム音／マイク独立ゲイン（`0–200%`）、ロックフリー共有メモリ (`Local\ReplayRS_Telemetry_V4`) 経由のリアルタイムステレオピーク VU メーター、位相連続リサンプラー (`NativeResamplerState`) ＆サラウンドダウンミックス内蔵。
- **出力 & 1 パス FastStart (`src/mp4_fast.rs` / `src/muxer.rs` / `src/app_detect.rs`)**: `{出力先}/{AppName}/Replay_YYYY-MM-DD_HH-MM-SS.mp4` 形式（手動録画は `Recording_YYYY-MM-DD_HH-MM-SS.mp4`）で保存（Windows 予約語 `CON`/`NUL` や不正文字・同名衝突を安全処理）。1 パスで `ftyp`＋`moov`＋1 秒インターリーブ `mdat` を書き出し、Discord / X / YouTube / ブラウザでの即座のストリーミング再生に対応。
- **設定 UI & 診断 (`src/ui.rs` / `src/overlay.rs` / `src/sound.rs`)**: Overview (Bento Grid・最近保存したクリップ一覧) + Basic (3 画面) + Advanced (3 画面)。システム互換性プリフライト、レポートコピー、設定エクスポート/インポート、保存先・ホットキー・言語保持リセット、512 KB ローテーション診断ログビューア、Direct2D 透過ガラス HUD（ホールド中再描画 0 回）、外部 WAV 不要のプロシージャル 48 kHz ステレオ PCM 効果音。

</details>

---

## アンチチート安全性とプライバシー設計

競技系 FPS のカーネルレベル・アンチチート（**Vanguard / Ricochet / Easy Anti-Cheat / BattlEye** 等）環境でも安心して常駐できるよう、**読み取り専用の標準 Windows API のみ** で設計しています。

- **DLL インジェクション 0 / API フック 0**: ゲームプロセスへのオーバーレイ注入や DirectX `Present()` フックを一切行いません。映像取得は Windows コンポジタ標準の `DXGI Desktop Duplication` / `WGC`、音声取得は `WASAPI` のみを使用します。
- **ゲームメモリ読み取り 0 / カーネルドライバ 0**: アプリ別フォルダ自動整理やウィンドウ一覧取得では `GetForegroundWindow` と最小権限 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `QueryFullProcessImageNameW` を使用し、アンチチート保護プロセスで `OpenProcess` が拒否された場合は **プロセスハンドルを一切開かない読み取り専用 `NtQuerySystemInformation(SystemProcessIdInformation)`** で実行ファイル名のみを解決（それでも取得不可ならウィンドウタイトルまたは `"Desktop"` へ安全フォールバック）します。`PROCESS_VM_READ` 等は一切要求しません。
- **テレメトリ 0・外部 HTTP クレート 0**: 解析・利用状況の送信は一切行いません。唯一の外部通信は任意（オプトアウト可能）な最新版確認・公式 GitHub Releases 取得のみで、Windows 標準 **WinHTTP（TLS 1.3・HTTPS 専用リダイレクト）＋フェイルクローズ SHA-256 検証** により完結します。設定画面で「起動時に最新版を自動確認」を OFF にすれば 100% オフラインで動作します。
- **録画映り込み防止（デフォルト ON）**: 設定ウィンドウ・通知 HUD・`● REC` ピルすべてに `WDA_EXCLUDEFROMCAPTURE` を適用し、録画や画面共有に映り込みません。

---

## アーキテクチャ & ビジュアルアイデンティティ

```mermaid
flowchart TB
  subgraph Daemon["ReplayRS.exe (常駐デーモン · CPU 0.214%)"]
    CAP["DXGI / WGC Capture<br/>(BGRA / HDR fp16 / 10-bit PQ)"]
    VP["D3D11 VideoProcessor<br/>(GPU Crop / Scale / HDR→SDR → NV12 Pool 6–8)"]
    ENC["Async HW MFT Encoder · EcoQoS Off + MMCSS<br/>(AMD / NVIDIA / Intel / DX12 · SW Fallback)"]
    AUDIO["WASAPI Loopback & Mic · Lock-Free SPSC<br/>(2048f AAC-LC · Min-Depth PLL · Rational PTS)"]
    RING["Chunked Slab RAM Ring (Arc&lt;SlabChunk&gt;)<br/>0 ops / 0 B Idle SSD Writes"]
    MUX["1-Pass FastStart MP4 &amp; Crash-Resilient Hybrid MP4<br/>(402.3 ms / 1.35 GiB · Chapters · Soft-Remux)"]
    CAP -->|"VRAM Zero-Copy"| VP -->|"SlotLease / IMFTrackedSample"| ENC
    ENC --> RING
    AUDIO --> RING
    RING -->|"Save Hotkey (&lt; 1 ms Zero-Copy)"| MUX
    RING -.->|"LivePacket Tap (追加GPU負荷ゼロ · 映像+音声)"| MUX
  end

  subgraph UI["ReplayRS.exe --settings (分離 UI 子プロセス · 終了時 0 MB)"]
    GUI["eframe / egui 7-Page Dark UI<br/>Bento Grid · VU Meters · Logs"]
  end

  Daemon <-->|"Win32 IPC (WM_APP+*) + Lock-Free Shared Memory"| UI
```

アイコンは外部ラスタ画像を使わず、Rust 内の **スーパーサンプリング SDF（超楕円 `n = 4.6`）レンダラー** (`src/brand_icon.rs`) で全サイズ・3 状態をプロシージャル生成しています。

| 通常 / リプレイ待機 (`Active`) | ライブ手動録画中 (`LiveRecording`) | 一時停止中 (`Paused`) |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active Icon" width="68" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording Icon" width="68" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused Icon" width="68" /> |
| オブシディアン＋ルビーコア | ルビー発光リム＋強調コア | ミュートグラファイト＋一時停止バー |

カラーパレットや `crates/replayrs-core` ＋全 27 モジュールの詳細設計は [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) を参照してください。

---

## 対応状況・検証マトリクス

**実機で動作確認済みの項目**と**実装済みだが物理実機での検証が未完了の項目**を明確に区別しています。

- **必須 OS**: Windows 10 (1809 / Build 17763+) または Windows 11（WGC: 1903+ / 映り込み防止: 2004+ / WGC 枠なし: Build 20348+）
- **対応アーキテクチャ**: x64 (`x86_64`) / x86 (`i686` 32-bit, `/LARGEADDRESSAWARE`)

| カテゴリ | 項目 | ステータス | 詳細 |
| --- | --- | :---: | --- |
| **OS** | Windows 11 (x64) | ✅ 実機検証済 | Windows 11 Pro 26H2 (Build 26300) で全機能・プロファイリング確認 |
| **OS** | Windows 10 (1809–22H2) | 🧪 実装済・実機未検証 | Build 判定・API フォールバック実装済。実機 Win10 総合検証は未実施 |
| **アーキテクチャ** | x64 (`x86_64`) & x86 (`i686`) | ✅ 実機検証済 | 両ターゲット CI（`VCRUNTIME140` ゼロ確認 + ヘッドレス WARP+CPU MFT E2E + Linux Miri コア検証）＆ ユニットテスト **96/96**（ルート 89 + `replayrs-core` 7）、x64 実機 E2E **13/13**（Process Loopback・3 トラック MP4・モノラル高速 RNNoise・GPU VP Discord 10MB 圧縮/64k モノラル CBR・Hybrid 修復・無劣化トリム・MP4 チャプター/EDL `ffmpeg` 検証） |
| **アーキテクチャ** | ARM64 (`aarch64`) | ⚠️ 未検証 | Win11 ARM64 で x64 エミュレーション導入可。ネイティブビルド未検証 |
| **GPU** | AMD Radeon (AMF / DX12 MFT) | ✅ 実機検証済 | Radeon RX 9070 XT で H.264 / HEVC / AV1 HW 録画・リプレイ確認（VRAM `93.89 MB`） |
| **GPU** | NVIDIA (NVENC) | ✅ テスター検証済 | NVIDIA GeForce RTX 5070 Ti 環境でのテスター動作チェック完了 |
| **GPU** | Intel (QSV) | 🧪 実装済・実機未検証 | PCI ID (`0x8086`) ＆ MFT ベンダー選択・`IsModifiable` 準拠は実装・テスト済。実機未検証 |
| **GPU** | CPU ソフトウェア H.264 | ✅ 実機検証済 | `hw_e2e_software_cpu_fallback_h264` で MP4 生成確認済 |
| **キャプチャ** | DXGI / Region / WGC Window & Monitor | ✅ 実機検証済 | 2560×1440@200Hz (125% DPI) + 1080×1920 環境で検証済 |
| **キャプチャ** | HDR10 / scRGB → SDR トーンマッピング | 🧪 実装済・実機未検証 | `DuplicateOutput1` / WGC fp16 実装済。物理 HDR モニター未検証 |
| **オーディオ** | WASAPI ループバック・Process Loopback (Win11 24H2+)・マイク DSP/RNNoise・1/2/3 トラック AAC | ✅ 実機検証済 | Win11 Build 26300 で Process Loopback 起動・3 トラック (`Mixed`/`System`/`Mic`)・RNNoise を HW E2E ＆ `ffprobe` で検証済 |
| **オーディオ** | Bluetooth HFP / 5.1・7.1 サラウンド変換 | 🧪 テスト済・実機未検証 | 位相連続リサンプラー＆ダウンミックスはユニットテスト済。実機未検証 |
| **入力** | 物理 HID ゲームパッド（RawInput ホットキー） | 🧪 実装済・実機未検証 | `WM_INPUT` + `HidP_GetUsages` 同時押し判定はユニットテスト済。物理 Xbox/DualSense/Switch 実機未検証 |
| **出力 / 配布** | MP4 FastStart & Universal Installer | ✅ 実機検証済 | `moov`/`stco`/`co64` 検証＆Inno Setup 6.7.3 導入・削除確認 |
| **対象外** | Windows 7/8/8.1・macOS/Linux・RTMP 配信 | ❌ 非対応 | Windows 10/11 ネイティブ録画専用設計 |

> **実機レポート歓迎**: Intel GPU、HDR モニター、Windows 10、Bluetooth / サラウンド環境、物理 HID ゲームパッドでの動作報告を [Hardware Compatibility Report](https://github.com/Warabimochiy/ReplayRS/issues/new?template=compat_report.yml) または [GitHub Discussions](https://github.com/Warabimochiy/ReplayRS/discussions) からお寄せください（`ReplayRS.exe --compat-report` で診断テキストを自動出力できます）。

---

## ソースからのビルド・テスト & CLI

前提: **Rust (stable, edition 2021)** + **Visual Studio Build Tools (Windows MSVC)**（`llvm-mingw` 設定例は [`.cargo/config.toml.example`](.cargo/config.toml.example)）。インストーラー生成時のみ **Inno Setup 6**（6.6+ 推奨）。

```powershell
# 64-bit / 32-bit リリースビルド（MSVC 標準）
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc

# ユニット＋ヘッドレス CI E2E テスト 96 件（ルート 89 + replayrs-core 7） / 実機 HW (12) + WinHTTP (1) E2E テスト 13 件
cargo test --workspace
cargo test -- --ignored --test-threads=1

# ユニバーサルインストーラー生成（dist\ReplayRS-Setup.exe）
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss
```

<details>
<summary><strong>上級者・検証向け CLI オプション一覧を見る</strong></summary>

| オプション | 説明 |
| --- | --- |
| `ReplayRS.exe` | 常駐デーモン（システムトレイ）を起動 |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | 設定 UI を直接起動（タブ・検索語・一時言語・録画除外解除を指定可） |
| `ReplayRS.exe --compat-report [--out <path>] [--lang <auto\|ja\|en\|zh\|ko>]` | OS・GPU・MFT エンコーダ・空き容量のシステム互換性レポートを出力 |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture] [--lang <auto\|ja\|en\|zh\|ko>]` | Acrylic HUD トースト（および `● REC` ピル）の表示テスト |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | 指定コーデックでの自動リプレイ録画＆MP4 保存 E2E テスト |
| `ReplayRS.exe --test-targets [out_dir] [report]` | Region ＆ WGC Window キャプチャの自動テスト |
| `ReplayRS.exe --gen-icons [out_dir]` | ブランドアイコン（`.ico` / プレビュー PNG）を再生成 |
| `ReplayRS.exe --refresh-shell-icons` | Windows シェルアイコンキャッシュの更新を通知 |

</details>

---

## AI の活用について

ReplayRS の開発では、**AI（生成 AI / コーディング支援エージェント）を積極的に活用**しています。

- **人間の役割**: 要件定義、設計方針・UI/UX の方向性決定、実機 Windows 11 環境での動作検証・プロファイリング確認、最終レビューおよびリリース判断は作者 (`warabiy`) が主導しています。
- **AI の役割**: Rust による実装（DXGI / WGC / Media Foundation / WASAPI / Win32 UI）、プロファイリングに基づくボトルネック解析と最適化、4 言語ローカライズ、およびドキュメント作成の支援に使用しています。
- **品質担保**: すべての変更について自動ユニットテスト（x64 / x86 CI）、実機ハードウェア E2E テスト、および実測プロファイリングで検証した内容のみを記載しています。実機未検証の機能については上記の検証マトリクスで明示しています。

---

## ライセンス

[MIT License](LICENSE)（`Copyright (c) 2026 warabiy`）の下で公開されています。

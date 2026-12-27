<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="108" height="108" />

# ReplayRS

**Ultra-Lightweight Zero-Copy GPU Hardware Instant Replay & Screen Recorder for Windows**

[![CI](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml/badge.svg)](https://github.com/Warabimochiy/ReplayRS/actions/workflows/ci.yml)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat)](docs/ARCHITECTURE.md)
[![Rust](https://img.shields.io/badge/Rust-2021-DEA584?style=flat&logo=rust)](https://www.rust-lang.org/)
[![UI](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat)](#features-at-a-glance)
[![Dev](https://img.shields.io/badge/Dev-Human%20%2B%20AI-5E5CE6?style=flat)](#ai-assisted-development)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat)](LICENSE)

[日本語](README.ja.md) · **English** · [简体中文](README.zh-CN.md) · [한국어](README.ko.md)

[Benchmarks](docs/BENCHMARKS.md) · [Architecture](docs/ARCHITECTURE.md) · [Changelog](CHANGELOG.md)

</div>

---

## ~16× Lighter Than Conventional Instant Replay

**ReplayRS** is a native Windows instant replay and live screen recorder written in Rust, engineered for **near-zero background overhead**, **zero idle SSD writes**, and **anti-cheat-safe read-only capture**.

Frames travel from capture through NV12 conversion and hardware encoding entirely inside GPU memory (VRAM), storing only encoded bitstreams in a chunked slab (`Arc<SlabChunk>`) RAM ring buffer. Because the settings UI runs in an isolated child process, the background daemon runs at **0.214% total CPU** when the UI is closed—**~16× lighter** than AMD Adrenalin's conventional `AMDRSServ` background replay service on the same PC.

<div align="center">
  <img src="assets/benchmark_en.svg" alt="ReplayRS v2.4.1 vs AMDRSServ Performance Benchmark Chart" width="100%" />
</div>

> **Testbed (same host)**: Windows 11 Pro 26H2 (Build 26300) / AMD Ryzen 7 5700X3D (8C/16T) / Radeon RX 9070 XT / Dual DisplayPort (`2560×1440@200Hz` 125% DPI 10-bit SDR + `1080×1920@180Hz` Portrait)  
> **Identical Capture Profile**: `2560×1440@60fps`, HEVC `30 Mbps`, `360 s` RAM buffer, `192 kbps` audio (AMD `HKCU:\Software\AMD\DVR` sampled live for 31.40 s on `2026-12-27`; ReplayRS 10 s sample + saved clip analysis)

| Metric | Conventional (`AMDRSServ` / Adrenalin) | `ReplayRS v2.4.1` (UI Closed) | `ReplayRS v2.4.1` (UI Visible-Silent) |
| --- | :---: | :---: | :---: |
| **Daemon CPU (1-Core Equiv.)** | `37.76–55.6%` (`38.71%` w/ `AMDRSSrcExt`) | **`3.42%`** (~11×–16× lighter) | `5.43%` |
| **Daemon CPU (Total 16T)** | `2.36–3.5%` | **`0.214%`** | `0.339%` |
| **Dedicated VRAM (1440p60 HEVC)** | `1,855.09 MB` (full suite **`2,365.32 MB`**) | **`93.89 MB`** (**~20×–25× less**) | Software D2D HUD leak: **`0.00 MB`** |
| **GPU `Video Codec Engine` (1440p60 HEVC)** | `68.26%` avg (max `69.56%`) | **`13.03%`** (Active) / **`0.72–1.34%`** (5 s Static ref.) | **~5×–95× lower** than AMD |
| **GPU `3D` / `Compute` Engine** | `Compute`: `1.90%` (`3D`: `0.00%`) | `3D`: **`0.52%`** (Active desktop) | `0.01%` in `v2.1.1` static measurement |
| **360 s / 1.35 GiB FastStart Save Time** | Non-FastStart (`moov` at EOF, unmeasured) | **`402.3 ms` (`3,429.3 MiB/s`)** | **~10× faster** vs. `v2.1.1` (`4.2–4.7 s`) |
| **MP4 Container / `stts` / AAC Drift** | `moov` at EOF · no `colr`/`pasp` · `stts=45` (`16.602–16.667 ms`, `>17.5 ms = 0`)\* | **`moov@32` · `stts=1` (`10,814f`) · `0.000 ms/hr`**\*\* | `pasp` · `colr` · `hvcC` · `esds` verified |
| **6-Min 1440p60 HEVC Peak IDR (1 s GOP)** | `2,174.5 KB` (`avg 957.3 KB`, `10.4 Mbps` desktop)\* | **`1,355 KB` (`avg 623 KB`, `30 Mbps` gameplay)**† | **`-37.7%` peak spike** (1.0 s VBV smoothing) |
| **Win11 EcoQoS / Runtime Dependency** | `Ctrl=0x0` (default) · `VCRUNTIME140` + `80` Qt6 + WebEngine | **`StateMask=0x0` (opt-out) / Zero `VCRUNTIME140`** | Static CRT (`+crt-static`) standalone binary |
| **Idle SSD Writes** | `0 ops / 0 B` (RAM buffer mode) | **`0 ops / 0 B`** | **`0 ops / 0 B`** |
| **Settings UI CPU / Memory** | `0.000%` / `502.86 MB` WS (`992.78 MB` Priv + `404.76 MB` VRAM, always resident) | **`0.000%` / `0 MB`** (closed) | **`0.000%`** / **`88.7–98.0 MB`** (JA) · **`91.1 MB`** (ZH-CN) |
| **Private RAM / Handles / Threads** | `854.4 MB` / `2,147` / `112` (suite `2.10 GB` / `8,428` / `297`) | `~82–87 MB` WS / **`1,333` handles** | — |
| **Install / Binary Size** | `559.6 MB` (`CNext` dir, `258` DLLs in UI) | **`6.8 MB`** single `.exe` (incl. embedded RNNoise) | **~82× smaller** |

<sub>\* AMD sample: `unknown_replay_2026.12.27-21.45.mp4` (`2560×1440@60fps` HEVC / 360.0 s / 447.4 MB, `>17.5 ms = 0`, 361 IDR). \*\* ReplayRS 3-min clip (MP4 container & `stts` inspection): `VALORANT_2026-12-26_22-28-14.mp4` (1440p60 HEVC / 180.23 s, `>17.5 ms = 0`). † ReplayRS 6-min clip (Peak IDR measurement): live `Muse Dash` gameplay (`2560×1440@60fps` HEVC `30 Mbps` / `360 s` / `21,640` frames / `1 s` GOP, `v2.1.1`, `1.0 s` VBV smoothing). Full 4-process breakdown in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).</sub>

<details>
<summary><strong>Expand version-by-version optimization history (Prototype → v1.0 → v2.0.0 → v2.4.1)</strong></summary>

| Metric | Previous / Baseline | `ReplayRS v2.4.1` | Improvement |
| --- | :---: | :---: | :---: |
| Capture Daemon CPU (Spin-loop → `v1.0` → `v2.4.1`) | `~20%` (1C) → `7.20%` (`0.45%` total) | **`3.42%`** (`0.214%` total) | **`-52.4%` vs. `v1.0`** |
| Idle Disk Writes (`v1.0` initial → `v2.4.1`) | `5 ops / 5 s` (status file writes) | **`0 ops / 0 B`** | **Zero idle SSD writes** |
| Dedicated VRAM (`v2.2.0` → `v2.4.1`) | `127.88 MB` (NV12 12–16 / WGC 3) | **`93.89 MB`** (NV12 6–8 / WGC 2) | **`-33.99 MB` (`-26.6%`)** |
| 1440p60 HEVC Active / Static VCN | `38.0–38.9%` (constant) | **Active `13.03%` / 5 s Static `0.72–1.34%`** | **`-66%` to `-98%`** |
| 360 s / 1.35 GiB FastStart Save | `4.2–4.7 s` (`IMFSinkWriter` + 2-pass rewrite) | **`402.3 ms` (`3,429.3 MiB/s`)** (1-pass `mp4_fast`) | **~10× faster (instant save)** |
| MP4 `stts` Entries / AAC PTS Drift | `20,951` entries / `5.625 ms/hr` | **`1` entry (`16.667 ms`) / `0.000 ms/hr`** | **Exact rational PTS + SPSC audio** |
| Settings UI Idle CPU / Working Set | `~9.3%` (1C) / JA `144.3 MB` · ZH `212.7 MB` | **`0.000%`** / **JA `88.7–98.0 MB`** · **ZH `91.1 MB`** | **Zero idle repaints / `-32%` to `-57%`** |
| Audio Clock-Drift & Win11 Scheduling | Mutex queue / default EcoQoS | **Lock-free SPSC + min-depth PLL / `StateMask=0`** | **Zero-lock audio & no E-core throttle** |

See [docs/BENCHMARKS.md](docs/BENCHMARKS.md) for the complete benchmark methodology and architectural breakdown.

</details>

---

## Installation & Quick Start

### 1. Universal Installer (Recommended)
1. Download and run **`ReplayRS-Setup.exe`** (`~6.4 MiB`) from [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases).
2. Requires no administrator privileges and automatically installs the native x64 or x86 binary for your OS.
3. ReplayRS stays unobtrusively in the system tray—**single-click** the tray icon to open Settings.

### 2. Portable Mode (Zero Registry Writes)
Extract a Portable ZIP from [GitHub Releases](https://github.com/Warabimochiy/ReplayRS/releases) (`portable.txt` pre-included), or place an empty **`portable.txt`** file beside `ReplayRS.exe`. Configuration (`config.toml`) and logs (`diagnostic.log`) stay self-contained in that folder with zero Windows Registry modifications.

### 3. Scoop (Personal Bucket)
```powershell
scoop bucket add replayrs https://github.com/Warabimochiy/scoop-bucket
scoop install replayrs/replayrs
```

### Verify Build Provenance & SmartScreen Note
Official GitHub Releases include **SLSA Build Provenance Attestations** generated by GitHub Actions. Verify any downloaded asset before running:
```powershell
gh attestation verify ReplayRS-Setup.exe -R Warabimochiy/ReplayRS
```
> Unsigned GitHub binaries may trigger a Windows Defender SmartScreen prompt on first run—see [SECURITY.md](SECURITY.md) for SHA-256 verification and false-positive transparency.

> **Zero-Dependency Standalone Binary & Auto-Update**: Starting with `v2.3.0`, official Windows MSVC builds statically link the CRT (`+crt-static`), so **`VCRUNTIME140.dll` / Visual C++ Redistributable is NOT required** on clean Windows installs (enforced in CI via `dumpbin /dependents`). Built-in version checking and one-click SHA-256-verified updates are available under **Advanced → System & Diagnostics**.

### Default Hotkeys
- **`Ctrl + Shift + F10`**: Save instant replay immediately
- **`Ctrl + Alt + F9`**: Start / stop live manual recording (zero extra GPU encoding cost)

---

## Features at a Glance

| Area | Highlights |
| --- | --- |
| **Capture** | Full Monitor (`DXGI` instant cursor retry + automatic `WGC` fallback on hybrid GPUs) · Per-Window (**Minimized exclusive-fullscreen `[Min]` & Virtual Desktop discovery for PUBG etc.** / deferred WGC attach & auto re-attach) · Multi-monitor mixed-DPI interactive Region crop · Hardware HDR→SDR tone mapping · `15–120 fps` |
| **Encoding & Buffer** | **AV1 / HEVC / H.264** · Multi-vendor HW MFT (`AMD` / `NVIDIA` / `Intel` / `Microsoft DX12`) · **EcoQoS opt-out (`StateMask=0`) + MMCSS (`Capture`/`Pro Audio`) + opt-in `+1` GPU priority** · Compact NV12 pool (`6–8`, queue `3–5`) & WGC `2` buffers (`93.89 MB` VRAM) · `ICodecAPI::IsModifiable` hygiene / `Speed`·`Balanced` / optional `DPB=1` · **Smart Idle VFR (`Trim()`)** · Exact rational `60.000 fps` · `5–600 s` RAM buffer |
| **Audio** | Event-driven **WASAPI** + **Handle-less Process Loopback (Per-App Audio Isolation / Exclude Discord·Spotify, Win11 24H2+ official + pre-24H2 OBS #8064 guard)** · **Lock-free SPSC ring (`32,768` samples) + 22 ms min-depth EMA drift PLL + exact rational AAC PTS (`0.000 ms/hr`)** · **Pure-Rust Mic DSP (80 Hz HPF + opt-in Pure-Rust RNNoise AI denoiser + 150 ms Noise Gate + Compressor / Limiter)** · **ISO 1 / 2 / 3-Track AAC-LC (3-track: Track 1 `Mixed Audio` default=1 + `System Audio` + `Microphone`)** · Auto device hot-switch · BT HFP & 5.1/7.1 resampler |
| **Saving & Live Rec** | **Pure-Rust 1-Pass FastStart MP4** (`1.35 GiB` in **`402–422 ms`**) · **Crash-Resilient Pure-Rust Hybrid MP4 Live Rec** (1 s GOP flush + ms-level zero-copy Soft-Remux + Repair UI) · **Chunked Slab Ring (`Arc<SlabChunk>`, >99% fewer allocs)** · **Secondary Quick Save, Timeline Bookmarks (MP4 chapters + YouTube copy), Zero-Polling RawInput Gamepad Hotkeys & Per-App Auto Profiles (3 s debounce)** · **Lossless 1 s GOP trim, GPU `ID3D11VideoProcessor` Discord 10/20 MiB Auto-Compression (`1.15–1.31 s`) & `CF_HDROP` clipboard copy** · Sleep/Lock/Battery/Privacy auto-pause & 5 s MFT hang watchdog |
| **UI, HUD, Tray & Updates** | 7-page Apple HIG × Fluent 2 × Linear dark UI (`Ctrl+K` multilingual search & live non-disruptive config reload) · **Built-in version display & WinHTTP + SHA-256 auto-updater** · **Software Direct2D** Acrylic HUD toast & `● REC` pill (`0.00 MB` VRAM leak · `WDA_EXCLUDEFROMCAPTURE` default ON) · Self-healing 3-state tray · **12 built-in notification sounds + unlimited custom SFX (WAV/MP3/FLAC/etc.) + 9 per-event trigger timings** |
| **i18n & Migration** | **4-language runtime hot-reload** (`Auto` / `JA` / `EN` / `ZH-CN` / `KO`) · Portable mode · Transparent legacy `AmdReplayRS` config & autostart migration |

<details>
<summary><strong>Expand detailed feature specifications (resolutions, bitrates, ring design, diagnostics)</strong></summary>

- **Resolutions & Pacing**: `Native` / `1440p` / `1080p` / `720p` / `Custom` (`320×240` – `7680×4320`, even-aligned for NV12). `15–120 fps` paced by high-resolution `CreateWaitableTimerExW` (zero `timeBeginPeriod(1)`) + Win11 EcoQoS opt-out + MMCSS real-time priority, dynamically expanding the NV12 GPU surface pool from 6 to 8 slots above 60 fps.
- **HDR → SDR Tone Mapping**: `IDXGIOutput5::DuplicateOutput1` (scRGB fp16 / 10-bit PQ) on DXGI and `R16G16B16A16Float` on WGC, hardware-converted to BT.709 Studio NV12 via `ID3D11VideoContext1`.
- **Rate Control & Ring Buffer (`src/ring_buffer.rs`)**: Peak-Constrained `VBR` / `CBR` / `Quality`, `2–150 Mbps` (default `25 Mbps`), GOP `1–5 s` (default `2 s`), Replay Duration `5–600 s` (default `60 s`) with live RAM estimation. O(1) amortized GOP-aligned trimming and O(log N) binary-search snapshots.
- **Audio Details (`src/audio.rs`)**: AAC-LC `96 / 128 / 160 / 192 kbps`, independent `0–200%` system/mic gain sliders, live stereo peak VU meters over lock-free shared memory (`Local\ReplayRS_Telemetry_V4`), and stateful phase-continuous Rust resampler (`NativeResamplerState`) + surround downmixer.
- **Output & 1-Pass FastStart (`src/mp4_fast.rs` / `src/muxer.rs` / `src/app_detect.rs`)**: Saves to `{OutputDir}/{AppName}/Replay_YYYY-MM-DD_HH-MM-SS.mp4` (live recordings: `Recording_YYYY-MM-DD_HH-MM-SS.mp4`) with safe reserved-name/Unicode sanitization and collision numbering. Streams `ftyp` + `moov` + 1 s interleaved `mdat` in a single pass for instant playback on Discord, X, YouTube, and browsers.
- **Settings UI & Diagnostics (`src/ui.rs` / `src/overlay.rs` / `src/sound.rs`)**: Overview Bento Grid (status, live VU meters, recent clips) + Basic (3 pages) + Advanced (3 pages), Compatibility Preflight, Export/Import config, path/hotkey/language-preserving reset, 512 KB UTF-8-safe rotating `diagnostic.log` viewer, zero-idle-redraw Direct2D Acrylic HUD, and procedural 48 kHz stereo PCM audio cues with zero external WAV assets.

</details>

---

## Anti-Cheat Safety & Privacy

Designed from day one to coexist safely with kernel-level competitive anti-cheat systems (**Vanguard, Ricochet, Easy Anti-Cheat, BattlEye**):

- **Zero DLL Injection & Zero API Hooking**: Never injects overlay DLLs or hooks DirectX `Present()` inside game processes. Capture relies exclusively on standard Windows compositor APIs (`DXGI Desktop Duplication`, `WGC`) and user-mode `WASAPI`.
- **Zero Game Memory Reads & Zero Kernel Drivers**: Per-app folder naming and window listing use `GetForegroundWindow` and minimal-privilege `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `QueryFullProcessImageNameW`. When kernel anti-cheat denies `OpenProcess`, ReplayRS falls back to **read-only, handle-less `NtQuerySystemInformation(SystemProcessIdInformation)`** to resolve the executable name without ever opening a process handle (and falls back cleanly to the window title or `"Desktop"`). Never requests `PROCESS_VM_READ` or debugging privileges.
- **Zero Telemetry & Zero Third-Party HTTP Crates**: Zero analytics or tracking of any kind. The only optional network request is checking/downloading official GitHub Releases via native Windows **WinHTTP (TLS 1.3, HTTPS-only redirects)** with fail-closed streaming **SHA-256** verification—disable *"Automatically check for updates"* in Settings for 100% offline operation.
- **Capture Exclusion (Default ON)**: `WDA_EXCLUDEFROMCAPTURE` keeps the settings window, notification HUD, and `● REC` pill invisible to recordings and screen shares.

---

## Architecture & Visual Identity

```mermaid
flowchart TB
  subgraph Daemon["ReplayRS.exe (Background Daemon · 0.214% CPU)"]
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
    RING -.->|"LivePacket Tap (Zero Extra GPU Cost · Video + Audio)"| MUX
  end

  subgraph UI["ReplayRS.exe --settings (Isolated UI Child · 0 MB Closed)"]
    GUI["eframe / egui 7-Page Dark UI<br/>Bento Grid · VU Meters · Logs"]
  end

  Daemon <-->|"Win32 IPC (WM_APP+*) + Lock-Free Shared Memory"| UI
```

All icons are generated procedurally in Rust via a supersampled SDF squircle renderer (`superellipse n = 4.6`, `src/brand_icon.rs`) with zero external raster assets:

| Active / Standby | Live Recording | Paused |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active Icon" width="68" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording Icon" width="68" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused Icon" width="68" /> |
| Obsidian + Ruby Core | Glowing Ruby Rim + Core | Muted Graphite + Pause Bars |

For full color tokens, synchronization invariants, and all 27 module specs (+ `crates/replayrs-core`), see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

---

## Compatibility & Verification Matrix

We explicitly distinguish **live-verified hardware** from **implemented but not yet verified on physical hardware**.

- **OS**: Windows 10 (1809 / Build 17763+) or Windows 11 (WGC: 1903+ / `WDA_EXCLUDEFROMCAPTURE`: 2004+ / WGC borderless: Build 20348+)
- **Architecture**: x64 (`x86_64`) and x86 (`i686`, `/LARGEADDRESSAWARE`)

| Area | Item | Status | Notes |
| --- | --- | :---: | --- |
| **OS** | Windows 11 (x64) | ✅ Verified Live | Tested on Windows 11 Pro 26H2 (Build 26300) |
| **OS** | Windows 10 (1809–22H2) | 🧪 Implemented / Unverified on HW | Build checks & API fallbacks implemented; physical Win10 host untested |
| **Arch** | x64 (`x86_64`) & x86 (`i686`) | ✅ Verified Live | CI (zero `VCRUNTIME140` gate + headless WARP/CPU-MFT E2E + Linux Miri core check) + **96/96** workspace tests (`89` root + `7` `replayrs-core`) on both targets; x64 live HW + `ffmpeg` **13/13** E2E verified (incl. Win11 24H2+ Process Loopback, 3-track MP4, mono-fast RNNoise, GPU VP Discord 10 MiB / 64k mono CBR, Hybrid repair, lossless trim & chapters/EDL) |
| **Arch** | ARM64 (`aarch64`) | ⚠️ Unverified | Runs under Win11 x64 emulation; native ARM64 build untested |
| **GPU** | AMD Radeon (AMF / DX12 MFT) | ✅ Verified Live | Verified H.264 / HEVC / AV1 HW capture on Radeon RX 9070 XT (`93.89 MB` VRAM) |
| **GPU** | NVIDIA (NVENC) | ✅ Tester Verified | Tester verification completed on NVIDIA GeForce RTX 5070 Ti |
| **GPU** | Intel (QSV) | 🧪 Implemented / Unverified on HW | PCI ID (`0x8086`), MFT vendor selection & `IsModifiable` hygiene implemented; physical HW untested |
| **GPU** | CPU Software H.264 Fallback | ✅ Verified Live | Verified via `hw_e2e_software_cpu_fallback_h264` |
| **Capture** | DXGI / Region / WGC Window & Monitor | ✅ Verified Live | Verified on `2560×1440@200Hz` (125% DPI) + `1080×1920` |
| **Capture** | HDR10 / scRGB → SDR Tone Mapping | 🧪 Implemented / Unverified on HW | `DuplicateOutput1` & WGC fp16 implemented; physical HDR display untested |
| **Audio** | WASAPI Loopback, Process Loopback (Win11 24H2+), Mic DSP/RNNoise, 1/2/3-Track AAC | ✅ Verified Live | Live-verified Process Loopback, 3-track ISO ordering (`Mixed`/`System`/`Mic`) & RNNoise on Win11 Build 26300 via HW E2E + `ffprobe` |
| **Audio** | Bluetooth HFP / 5.1–7.1 Surround Fallback | 🧪 Unit-Tested / Unverified on HW | Resampler & surround downmix unit-tested; physical BT/surround HW untested |
| **Input** | Physical HID Gamepads (RawInput Hotkey) | 🧪 Implemented / Unverified on HW | `WM_INPUT` + `HidP_GetUsages` chord tracker unit-tested; physical Xbox/DualSense/Switch controllers untested |
| **Output** | MP4 FastStart & Universal Installer | ✅ Verified Live | Verified `moov`/`stco`/`co64` & Inno Setup 6.7.3 install/uninstall |
| **Out of Scope** | Windows 7/8/8.1, Linux/macOS, RTMP | ❌ Not Supported | Windows 10/11 native recorder only |

> **Hardware reports welcome**: If you test on Intel GPUs, HDR monitors, Windows 10, Bluetooth/surround devices, or physical HID gamepads, please share a quick report via [Hardware Compatibility Report](https://github.com/Warabimochiy/ReplayRS/issues/new?template=compat_report.yml) or join the Hardware Verification Matrix in [GitHub Discussions](https://github.com/Warabimochiy/ReplayRS/discussions) (`ReplayRS.exe --compat-report`).

---

## Building from Source, Testing & CLI

Prerequisites: **Rust (stable, edition 2021)** + **Visual Studio Build Tools (Windows MSVC)** (for `llvm-mingw`, see [`.cargo/config.toml.example`](.cargo/config.toml.example)). **Inno Setup 6** (6.6+ recommended) is only required to build the installer.

```powershell
# Build x64 & x86 release binaries (Windows MSVC)
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc

# Run 96 workspace unit + headless CI E2E tests (89 root + 7 replayrs-core) / 13 live E2E tests (12 HW + 1 WinHTTP)
cargo test --workspace
cargo test -- --ignored --test-threads=1

# Build Universal Installer (dist\ReplayRS-Setup.exe)
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss
```

<details>
<summary><strong>Expand CLI options reference</strong></summary>

| Command | Description |
| --- | --- |
| `ReplayRS.exe` | Launch the background tray daemon |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | Launch the isolated Settings UI directly |
| `ReplayRS.exe --compat-report [--out <path>] [--lang <auto\|ja\|en\|zh\|ko>]` | Print or save OS, GPU, MFT encoder & free-disk compatibility report |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture] [--lang <auto\|ja\|en\|zh\|ko>]` | Preview Acrylic HUD toast (and optional `● REC` pill) |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | Run automated replay capture & MP4 save E2E test |
| `ReplayRS.exe --test-targets [out_dir] [report]` | Run automated Region & WGC Window capture test |
| `ReplayRS.exe --gen-icons [out_dir]` | Regenerate procedural `.ico` and preview PNG assets |
| `ReplayRS.exe --refresh-shell-icons` | Notify Windows Explorer to refresh the shell icon cache |

</details>

---

## AI-Assisted Development

**ReplayRS** is actively developed with the assistance of **AI coding and documentation tools**.

- **Human Direction**: Requirements, product and UX direction, architectural trade-offs, live Windows 11 hardware testing and profiling, and final review are directed by the author (`warabiy`).
- **AI Assistance**: Used for Rust implementation across low-level Windows APIs (DXGI, WGC, Media Foundation, WASAPI, Win32/Direct2D), profiling-driven optimization, 4-language localization, and documentation.
- **Verification**: All published metrics and working claims are backed by automated unit tests (x64/x86 CI), live hardware E2E tests, and measured profiling; anything not yet tested on physical hardware is explicitly marked in the verification matrix above.

---

## License

Released under the [MIT License](LICENSE) (`Copyright (c) 2026 warabiy`).

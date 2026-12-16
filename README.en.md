<div align="center">

<img src="assets/app_preview_256.png" alt="ReplayRS Icon" width="112" height="112" />

# ReplayRS

**Ultra-Lightweight Zero-Copy GPU Hardware Instant Replay & Screen Recorder for Windows**

[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0A84FF?style=flat-square&logo=windows)](https://www.microsoft.com/windows)
[![Arch](https://img.shields.io/badge/Arch-x64%20%7C%20x86-26262C?style=flat-square)](#compatibility--verification-matrix)
[![Language](https://img.shields.io/badge/Rust-2021-DEA584?style=flat-square&logo=rust)](https://www.rust-lang.org/)
[![i18n](https://img.shields.io/badge/UI-JA%20%7C%20EN%20%7C%20ZH--CN%20%7C%20KO-30D158?style=flat-square)](#6-localization--portable-mode)
[![License](https://img.shields.io/badge/License-MIT-A1A1AA?style=flat-square)](LICENSE)

[日本語 (README.md)](README.md) | **English (README.en.md)** | [Architecture (docs/ARCHITECTURE.md)](docs/ARCHITECTURE.md)

</div>

---

## Overview

**ReplayRS** is a native Windows instant replay and live screen recorder written in Rust, engineered for **near-zero background overhead** and **zero idle SSD writes**.

Captured frames from DXGI Desktop Duplication or Windows Graphics Capture (WGC) stay **entirely in GPU memory (VRAM)** through D3D11 VideoProcessor color conversion, cropping, scaling, and HDR-to-SDR tone mapping, and are fed zero-copy into async hardware video encoders (AMD / NVIDIA / Intel / Microsoft DX12). Encoded bitstreams live in an `Arc<[u8]>` RAM ring buffer and are saved via zero-reencode passthrough MP4 remuxing with Web/SNS FastStart optimization.

### Key Highlights

- **Zero-Copy GPU Pipeline**: Capture → D3D11 VideoProcessor (NV12) → Async HW MFT encoder stays strictly in VRAM, synchronized by lock-free `IMFTrackedSample` / `SlotLease` tracking across an adaptive 8–12 surface pool.
- **0 ops / 0 B Idle SSD Writes**: The instant replay buffer lives 100% in RAM; your SSD is never touched until you save a clip or start manual recording.
- **Zero-Extra-GPU-Cost Live Manual Recording**: Reuses the already-running replay encoder stream through a ring-buffer `LivePacket` tap—no duplicate encode session.
- **Process-Isolated Daemon Architecture**: Lightweight Win32 tray daemon runs continuously while the settings UI runs as an isolated child process (`--settings`) and frees 100% of its memory when closed.
- **Multi-Vendor GPU & Resilient Fallbacks**: Supports AMD AMF, NVIDIA NVENC, Intel QSV, and Microsoft DX12 HW MFTs, with automatic codec fallback (`AV1 → HEVC → H.264`), CPU software H.264 fallback, and hybrid-GPU `DXGI → WGC Monitor` fallback.
- **Refined Dark UI, Acrylic HUD & Procedural Audio**: Apple HIG Dark Neutral × Fluent Design 2 × Linear Minimal × Bento Grid settings UI, Direct2D/DirectWrite Acrylic HUD toast & optional `● REC` pill (`WDA_EXCLUDEFROMCAPTURE` ON by default), synthesized "Velvet Double Tap" chime, and 4-language runtime hot-reload.

---

## Measured Performance

> **Test Rig**: Windows 11 Build 26300 / AMD Ryzen 7 5700X3D / Radeon RX 9070 XT / Dual Monitor 2560×1440@200Hz (125% DPI) + 1080×1920 (HEVC 60fps instant replay active, 10-second profiling)

| Metric | Measured Result | Notes |
| --- | --- | --- |
| Daemon CPU Usage (UI closed) | **0.214%** total / **3.42%** of 1 core | `ReplayRS.exe` background daemon |
| Idle SSD / Disk Writes | **0 ops / 0 B** | 100% in-RAM ring buffer |
| Settings UI Process Working Set | **88 – 98 MB** | **0 MB** once settings window is closed |
| Universal Installer Size | **5.62 MB** | Bundled x64 + x86 binaries (LZMA2/ultra64) |

---

## Complete Feature Catalog

### 1. Capture Targets & Backends
- **Monitor**: Multi-monitor selection via `DXGI Desktop Duplication`, with automatic fallback to `WGC Monitor` on hybrid-GPU (Optimus), access-denied, or DRM-restricted setups.
- **Window**: Per-application capture via `Windows Graphics Capture (WGC)` with borderless capture support (Build 20348+), automatic native window-resize handling, and re-attach when a target app restarts.
- **Region**: Interactive multi-monitor / mixed-DPI virtual-screen drag selector overlay backed by GPU-cropped D3D11 VideoProcessor output.
- **Compatibility Controls**: Manual backend selection (`Auto` / `DXGI` / `WGC`), cursor capture toggle, and hardware **HDR → SDR tone mapping** (`IDXGIOutput5::DuplicateOutput1` scRGB fp16 / 10-bit PQ & WGC `R16G16B16A16Float` → BT.709 Studio NV12 via `ID3D11VideoContext1`).
- **Resolution & Frame Rate**: `Native` / `1440p` / `1080p` / `720p` / `Custom` (`320×240` – `7680×4320`, even-aligned); `15 – 120 fps` paced by high-resolution waitable timers (`CreateWaitableTimerExW`).

### 2. Video Encoding & Zero-Copy RAM Ring Buffer
- **Codecs**: **AV1**, **HEVC (H.265)** (default), **H.264 (AVC)**.
- **Vendor Preference & Fallback**: `Auto` (matches capture adapter vendor), `HardwareOnly`, `AMD`, `NVIDIA`, `Intel`, or `Software`, with automatic codec fallback (`AV1 → HEVC → H.264`) and optional CPU software H.264 fallback.
- **Rate Control**: Peak-Constrained `VBR`, `CBR`, or `Quality`; `2 – 150 Mbps` (default `25 Mbps`), GOP `1 – 5 s` (default `2 s`), Replay Duration `5 – 600 s` (default `60 s`) with live RAM estimate.
- **Ring Buffer (`src/ring_buffer.rs`)**: `Arc<[u8]>` zero-copy snapshots, O(1) amortized GOP-aligned trimming, O(log N) binary-search snapshot slicing, defensive non-keyframe hard cap, and a **768 MB virtual-memory ceiling + `/LARGEADDRESSAWARE`** on 32-bit x86 builds.

### 3. Audio Pipeline (WASAPI + Media Foundation AAC-LC)
- **Event-Driven WASAPI System Loopback & Microphone**: 48 kHz stereo capture using 2048-frame (42.67 ms) chunks aligned to 2× AAC-LC 1024-frame blocks to halve timer/COM overhead.
- **Automatic Default-Device Switching**: `IMMNotificationClient` detects Windows default output/input switches and hotplug events and seamlessly reopens streams.
- **Universal Native Fallback**: Built-in stateful phase-continuous Rust resampler (`NativeResamplerState`) and 5.1/7.1 surround-to-stereo downmixer for non-standard endpoints (e.g., Bluetooth HFP 16 kHz mono, multichannel float).
- **Tracks & Levels**: 1-track Mixed or 2-track Separate AAC-LC (`96 / 128 / 160 / 192 kbps`), independent gain sliders (`0% – 200%`), and live stereo peak VU meters via lock-free shared memory (`Local\ReplayRS_Telemetry_V3`).

### 4. Recording, Saving & File Organization
- **Instant Replay Save** (`Ctrl + Shift + F10` default) & **Live Manual Recording** (`Ctrl + Alt + F9` default, auto-unpauses if started while paused).
- **Zero-Reencode Passthrough MP4 Muxer + Web/SNS FastStart**: Relocates the `moov` atom ahead of `mdat` and patches both 32-bit `stco` and 64-bit `co64` chunk offsets for instant playback on Discord, X, YouTube, and browsers.
- **Per-App Subfolder Organization**: Auto-detects target or foreground application names, sanitizes reserved Windows names/Unicode, guards free disk space before writing, and saves collision-safe `{App}_{YYYY-MM-DD_HH-MM-SS}.mp4` files.

### 5. Settings UI, Acrylic HUD, System Tray & Synthesized Sound
- **7-Page Settings UI (`src/ui.rs`)**: Overview (Bento Grid with live VU meters, status & recent clips) + Basic (Capture / Audio / Overlay & Save) + Advanced (Encode / Privacy & Language / Diagnostics).
- **Multilingual Instant Search**: `Ctrl+K` / `Ctrl+F` (`Esc` to clear) across JA/EN/ZH/KO keywords.
- **Non-Disruptive Live Config Reload**: Changing UI language, hotkeys, overlay, sound, output directory, FastStart, priority, or autostart applies immediately without discarding the active RAM replay buffer.
- **Acrylic Glassmorphism HUD (`src/overlay.rs`)**: Per-Monitor DPI Direct2D/DirectWrite notification toast (4 corners, 1–6 s, zero-idle-redraw during hold) + optional `● REC` live pill, with `WDA_EXCLUDEFROMCAPTURE` ON by default.
- **Resilient 3-State System Tray (`src/tray.rs`)**: DPI-aware icons (Active / Paused / Live Recording), `TaskbarCreated` Explorer-restart recovery, periodic self-heal, single-click to open settings, right-click quick controls, and `WM_DISPLAYCHANGE` / `WM_POWERBROADCAST` auto-recovery.
- **Synthesized Audio Chimes (`src/sound.rs`)**: Zero external WAV assets—procedural 48 kHz stereo PCM ("Velvet Double Tap" save chime, single-tap rec start, downward error tone) with `0% – 200%` volume control.
- **Config & Diagnostics**: Atomic TOML saves, Export/Import config, Copy Compatibility Report, Device Re-detect, Tray Icon Restore, Reset preserving user paths & hotkeys, System Compatibility Preflight, UTF-8-safe 512 KB rotating `diagnostic.log` viewer, and panic hook.

### 6. Localization & Portable Mode
- **4-Language Runtime Hot-Reload**: `Auto` (OS language detection), `日本語 (JA)`, `English (EN)`, `简体中文 (ZH-CN)`, `한국어 (KO)` with per-locale DirectWrite/GDI fonts.
- **Portable Mode**: Place `portable.txt` (or `portable.flag` / `portable` / `ReplayRS.portable` / `config.toml`) beside `ReplayRS.exe` to store config & logs locally without touching the Windows Registry.

---

## Design System & Visual Identity

ReplayRS follows **Apple HIG Dark Neutral × Fluent Design 2 (Dark) × Linear Dark Minimal × Bento Grid**.

### Color Tokens (`src/ui.rs`)

| Token | Hex | Role |
| --- | --- | --- |
| `BG_CANVAS` / `BG_SIDEBAR` | `#131316` / `#18181C` | Window canvas & left navigation rail |
| `BG_CARD` / `BG_CONTROL` | `#1D1D22` / `#26262C` | Bento cards & interactive controls (Hover `#303038`) |
| `BORDER_HAIRLINE` / `STRONG` | `#2A2A31` / `#3E3E48` | 1px subtle dividers & active strokes |
| `TEXT_PRIMARY` / `SECONDARY` / `MUTED` | `#F5F5F7` / `#A1A1AA` / `#71717A` | Typography hierarchy |
| `ACCENT_BLUE` / `RED` / `GREEN` / `AMBER` | `#0A84FF` / `#FF453A` / `#30D158` / `#FF9F0A` | Primary accent, Recording/Error only, Healthy, Warning/Paused |

### Procedural Brand & 3-State Tray Icons (`src/brand_icon.rs`)

Rendered procedurally via a supersampled SDF squircle (superellipse `n = 4.6`, 4×4 SSAA for `<= 32px` tray icons / 3×3 SSAA for larger icons) with optical stroke compensation for small 16–24px taskbar icons:

| Active / Standby | Live Recording | Paused |
| :---: | :---: | :---: |
| <img src="assets/app_preview_256.png" alt="Active" width="72" /> | <img src="assets/icon_rec_preview_128.png" alt="Live Recording" width="72" /> | <img src="assets/icon_pause_preview_128.png" alt="Paused" width="72" /> |

---

## Compatibility & Verification Matrix

### Requirements
- **OS**: Windows 10 (1809 / Build 17763+) or Windows 11 (WGC requires 1903 / Build 18362+; `WDA_EXCLUDEFROMCAPTURE` requires 2004 / Build 19041+; WGC borderless requires Build 20348+)
- **Architecture**: x64 (`x86_64`) and x86 (`i686`, `/LARGEADDRESSAWARE`)

| Area | Item | Status | Notes |
| --- | --- | :---: | --- |
| **OS** | Windows 11 (x64) | ✅ Verified Live | Tested on Windows 11 Build 26300 |
| **OS** | Windows 10 (1809–22H2) | 🧪 Implemented / Unverified on HW | Build checks & API fallbacks implemented; not yet tested on physical Win10 host |
| **Arch** | x64 (`x86_64`) & x86 (`i686`) | ✅ Verified Live | 20/20 unit tests on both x64 & x86; x64 5/5 HW E2E; x86 live HEVC capture |
| **GPU** | AMD Radeon (AMF / DX12 MFT) | ✅ Verified Live | Verified H.264 / HEVC / AV1 HW capture on Radeon RX 9070 XT |
| **GPU** | NVIDIA GeForce (NVENC) & Intel (QSV) | 🧪 Implemented / Unverified on HW | PCI ID & MFT vendor matching implemented & unit-tested; physical HW untested |
| **GPU** | CPU Software H.264 Fallback | ✅ Verified Live | Verified via `hw_e2e_software_cpu_fallback_h264` |
| **Capture** | DXGI / Region / WGC Window & Monitor | ✅ Verified Live | Verified on 2560×1440@200Hz (125% DPI) + 1080×1920 |
| **Capture** | HDR → SDR Tone Mapping | 🧪 Implemented / Unverified on HW | `DuplicateOutput1` & WGC fp16 implemented; physical HDR display untested |
| **Audio** | WASAPI Loopback, Mic, 1/2-Track AAC | ✅ Verified Live | Verified via HW E2E tests |
| **Audio** | Bluetooth HFP / 5.1–7.1 Surround Fallback | 🧪 Unit-Tested / Unverified on HW | Resampler & surround downmix unit-tested; live BT/surround HW untested |
| **Output** | MP4 FastStart & Universal Installer | ✅ Verified Live | Verified `moov`/`stco`/`co64` & Inno Setup 6.7.3 install/uninstall |
| **Out of Scope** | Windows 7/8/8.1, Linux/macOS, RTMP | ❌ Not Supported | Windows 10/11 native recorder only |

Hardware reports from NVIDIA, Intel, HDR, Windows 10, and Bluetooth/surround users are warmly welcomed via the [Hardware Compatibility Report](.github/ISSUE_TEMPLATE/compat_report.yml) template (`ReplayRS.exe --compat-report`).

---

## CLI Options

| Command | Description |
| --- | --- |
| `ReplayRS.exe` | Launch the background tray daemon |
| `ReplayRS.exe --settings [--tab <page>] [--search <query>] [--lang <auto\|ja\|en\|zh\|ko>] [--allow-capture]` | Launch the isolated Settings UI directly |
| `ReplayRS.exe --compat-report [--out <path>] [--lang <...>]` | Print or save the OS, GPU, MFT encoder & disk compatibility report |
| `ReplayRS.exe --test-overlay [--with-pill] [--allow-capture] [--lang <...>]` | Preview the Acrylic HUD toast (and optional `● REC` pill) |
| `ReplayRS.exe --test-record [h264\|hevc\|av1] [secs] [out_dir] [report]` | Run automated replay capture & MP4 save E2E test |
| `ReplayRS.exe --test-targets [out_dir] [report]` | Run automated Region & WGC Window capture test |
| `ReplayRS.exe --gen-icons [out_dir]` | Regenerate procedural `.ico` and preview PNG assets |
| `ReplayRS.exe --refresh-shell-icons` | Notify Windows Explorer to refresh the shell icon cache |

---

## Building & Testing from Source

```powershell
# Build x64 & x86 with standard Windows MSVC toolchain
cargo build --release --target x86_64-pc-windows-msvc
cargo build --release --target i686-pc-windows-msvc

# Run 20 hardware-independent unit tests
cargo test

# Run 5 live hardware E2E tests (GPU + WASAPI + MP4 output)
cargo test -- --ignored --test-threads=1

# Build Universal Installer (Inno Setup 6; 6.6+ recommended for Win11 dynamic theme)
ISCC.exe /DX64ExePath="..\target\x86_64-pc-windows-msvc\release\ReplayRS.exe" `
         /DX86ExePath="..\target\i686-pc-windows-msvc\release\ReplayRS.exe" `
         installer\ReplayRS.iss
```

For `llvm-mingw` (`gnullvm`) builds, see [`.cargo/config.toml.example`](.cargo/config.toml.example).

---

## License

Released under the [MIT License](LICENSE).

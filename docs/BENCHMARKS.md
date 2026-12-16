# ReplayRS Benchmarks & Optimization Log

This document records all live hardware measurements collected during the development of **ReplayRS v2.0.0 – v2.1.1**, including direct head-to-head comparisons against conventional instant replay (`AMDRSServ`) and the version-by-version CPU, GPU/VCN, and frame-pacing optimization progression.

---

## 1. Testbed Configuration

All measurements below were captured on the **same physical Windows PC**:

| Component | Specification |
| --- | --- |
| **OS** | Windows 11 Pro 26H2 (Build 26300) |
| **CPU** | AMD Ryzen 7 5700X3D (8 Cores / 16 Threads) |
| **GPU** | AMD Radeon RX 9070 XT |
| **Displays** | Dual DisplayPort: `2560×1440 @ 200 Hz` (125% DPI, 10-bit SDR) + `1080×1920 @ 180 Hz` (Portrait) |
| **Capture Profile** | `2560×1440 @ 60 fps`, HEVC `30 Mbps`, `1 s` GOP, `360 s` RAM Ring Buffer, System Audio ON |
| **Profiling Window** | 10-second continuous process CPU / I/O / handle / working-set sampling |

---

## 2. Conventional Instant Replay vs. ReplayRS v2.0.0

| Measurement | `AMDRSServ` (AMD Software: Adrenalin Edition) | `ReplayRS v2.0.0` (Daemon, UI Closed) | `ReplayRS v2.0.0` (Daemon, UI Visible-Silent) | Delta / Notes |
| --- | :---: | :---: | :---: | --- |
| **CPU Load (1-Core Equiv.)** | `~55.6%` | **`3.42%`** | `5.43%` | **~16× lighter** (UI closed) |
| **CPU Load (Total 16T)** | `~3.5%` | **`0.214%`** | `0.339%` | Near-zero background footprint |
| **Idle SSD / Disk Writes (10s)** | — | **`0 ops / 0 B`** | **`0 ops / 0 B`** | 100% in-RAM ring buffer |
| **Daemon Handle Count** | — | — | **`1,333`** | `-63` handles vs. pre-v2.0 |
| **Settings UI CPU (Visible-Silent)** | — | `0.000%` (not running) | **`0.000%`** (`0.0000s / 10s`) | Adaptive repaint when silent |
| **Settings UI Working Set** | — | **`0 MB`** (process exited) | **`88.7 – 98.0 MB`** (JA) / **`91.1 MB`** (ZH-CN) | Zero-copy mmap system fonts |

> **Why `1-Core Equiv.` is reported alongside Total CPU**: On a 16-thread CPU, total CPU percentage divides single-thread work by 16. Reporting both total CPU (`0.214%`) and 1-core equivalent (`3.42%` vs `~55.6%`) makes single-thread overhead transparent and comparable across CPUs with different core counts.

---

## 3. Version-by-Version Optimization Progression

### A. Capture & Daemon CPU Evolution

| Stage | Total CPU (16T) | 1-Core Equiv. | Idle Disk Writes | Key Optimization |
| --- | :---: | :---: | :---: | --- |
| **Early Spin-Loop Prototype** | `~1.25%` | `~20.0%` | — | Busy-wait frame pacing |
| **`v1.0`** | `0.45%` | `7.20%` | `5 ops / 5 s` → `0 ops / 0 B` | High-resolution `CreateWaitableTimerExW` pacing; removed periodic status file writes |
| **Pre-v2.0 (`AmdReplayRS`, UI visible-silent)** | `0.405%` | `6.48%` | `0 ops / 0 B` | Event-driven WASAPI & zero-copy GPU NV12 pool |
| **`ReplayRS v2.0.0` (UI visible-silent)** | **`0.339%`** | **`5.43%`** | **`0 ops / 0 B`** | **-16.3%** vs. pre-v2.0; 2048-frame AAC-aligned audio chunks + lock-free shared-memory telemetry |
| **`ReplayRS v2.0.0` (UI closed)** | **`0.214%`** | **`3.42%`** | **`0 ops / 0 B`** | **-52.4%** vs. `v1.0`; **~16× lighter** than `AMDRSServ` |

### B. Pre-v2.0 (`AmdReplayRS`) → `ReplayRS v2.0.0` Deep Dive

Measured under identical `360 s @ 30 Mbps` buffering conditions:

| Metric | Pre-v2.0 (`AmdReplayRS`) | `ReplayRS v2.0.0` | Improvement |
| --- | :---: | :---: | :---: |
| **Daemon CPU (UI visible-silent)** | `0.405%` (`6.48%` 1-core) | **`0.339%`** (`5.43%` 1-core) | **`-16.3%`** |
| **Daemon Handle Count** | `1,396` | **`1,333`** | **`-63 handles`** |
| **Settings UI Idle CPU (visible-silent)** | `~9.3%` of 1 core | **`0.000%`** (`0.0000s / 10s`) | **Eliminated idle repaint spin** |
| **Settings UI Working Set (JA)** | `144.3 MB` | **`98.0 MB`** (fresh launch: **`88.7 MB`**) | **`-32.1%`** (up to `-38.5%`) |
| **Settings UI Working Set (ZH-CN)** | `212.7 MB` | **`91.1 MB`** | **`-57.2%`** |
| **Snapshot Slice (360 s worst case)** | Deep clone (`~1.35 GB` `memcpy` + lock stall) | **`Arc<[u8]>` zero-copy (`< 1 ms` lock hold, `~0 MB` RAM spike)** | **Zero-copy + FastStart passthrough** |
| **x64 Binary Size (`ReplayRS.exe`)** | `5,468,160 B` | **`5,437,952 B`** | **`-30.2 KB`** |
| **x86 Binary Size (`ReplayRS.exe`)** | — | **`5,359,616 B`** | `/LARGEADDRESSAWARE` + `768 MB` ring cap |
| **Universal Installer (`ReplayRS-Setup.exe`)** | — | **`5.54 MiB`** (CI MSVC `v2.1.x`) | Both x64 & x86 binaries (LZMA2/ultra64) |

### C. `v2.0.0` → `v2.1.1` GPU/VCN, Frame-Pacing & Audio Hardening

Measured on the exact same `2560×1440 @ 60 fps` HEVC `30 Mbps` / RX 9070 XT testbed (including a live 6-minute `Muse Dash` gameplay capture):

| Metric | `v2.0.0` | `v2.1.1` | Improvement |
| --- | :---: | :---: | :---: |
| **Active 1440p60 HEVC `Video Codec Engine`** | `37.98%` (Max `38.88%`) | **`12.9% – 13.2%`** | **`-66%` VCN load** |
| **Active 1440p60 H.264 `Video Codec Engine`** | `~39%` | **`16.9% – 17.6%`** | **`-55%` VCN load** |
| **Static Idle Desktop (5 s+) `Video Codec Engine`** | `37.98%` (Max `38.88%`) | **`0.72% – 1.34%`** | **`-97%` idle GPU load** |
| **`3D` Engine Utilization (Active 1440p60)** | `0.52%` | **`0.01%`** | **`-98%` 3D overhead** |
| **6-Min Gameplay Clip MP4 `stts` Entries** | `20,951` (jitter `10.5–23.0 ms`) | **`1` entry (`21,640 × 16.667 ms`)** | **Exact `60.0000 fps` CFR grid** |
| **6-Min Gameplay Clip Peak IDR Keyframe** | `2,156 KB` (`v2.0.2` pre-VBV) | **`1,355 KB`** (`avg 623 KB`) | **`-37%` peak decoder spike** |
| **Audio Underrun Protection** | `0 ms` cushion (`2048 mod 480`) | **`20 ms` pre-buffer cushion + sync AAC init** | **Eliminates periodic underrun clicks** |

---

## 4. Key Architectural Levers Behind These Numbers

1. **Zero-Copy VRAM Pipeline**: Frames travel `DXGI / WGC → D3D11 VideoProcessor (OPTIMAL_SPEED, NV12 Pool) → Async HW MFT` without ever touching CPU RAM, synchronized by lock-free `IMFTrackedSample` / `SlotLease` callbacks.
2. **Low-Overhead HW Encoder Presets & VBV Smoothing**: Sets `CODECAPI_AVEncCommonQualityVsSpeed = 0` (Speed preset), `CODECAPI_AVEncMPVDefaultBPictureCount = 0` (IPPP), `CODECAPI_AVLowLatencyMode = true`, and a 1.0 s VBV buffer (`CODECAPI_AVEncCommonBufferSize`), cutting active 1440p60 VCN load by ~66% and smoothing single-IDR spikes.
3. **Exact Rational Frame-Grid PTS + `AcquireNextFrame(2)` + Safe 5 s Idle VFR**: Anchors video PTS to `(frame_idx * 10_000_000) / fps` locked to the WASAPI audio epoch (collapsing thousands of jittery `stts` entries to `1` uniform `16.667 ms` entry), uses a 2 ms active acquire timeout to avoid VSync near-miss duplicates, and drops to 2 fps keepalive only after 5 continuous seconds of a 100% static screen (`~0.7–1.3%` idle GPU).
4. **AAC-Aligned WASAPI Chunking + 20 ms Jitter Cushion**: Capturing `2048` stereo frames (`42.67 ms` @ 48 kHz = exact `2×` AAC-LC 1024-frame blocks) with a 20 ms pre-buffer cushion halves thread wakeups while preventing 10 ms WASAPI cadence underruns.
5. **`Arc<[u8]>` Zero-Copy Ring Snapshots**: Saving a 360 s / 30 Mbps clip clones only reference-counted slice handles (`< 1 ms` mutex hold, `~0 MB` transient RAM spike) instead of copying up to `~1.35 GB` of bitstream bytes.
6. **Process Isolation, Adaptive UI Repaint & Zero-Extra-GPU Live Recording**: The `--settings` child process uses zero-copy mmap Windows fonts (`-32%` to `-57%` Working Set), skips redraws when silent (`0.000%` idle CPU), releases `0 MB` when closed, and manual live recording taps the active replay encoder via `SyncSender<LivePacket>`.

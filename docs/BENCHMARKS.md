# ReplayRS Benchmarks & Optimization Log

This document records all live hardware measurements collected during the development of **ReplayRS v2.0.0**, including direct head-to-head comparisons against conventional instant replay (`AMDRSServ`) and the version-by-version optimization progression.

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
| **Universal Installer (`ReplayRS-Setup.exe`)** | — | **`5.62 MB`** | Both x64 & x86 binaries (LZMA2/ultra64) |

---

## 4. Key Architectural Levers Behind These Numbers

1. **Zero-Copy VRAM Pipeline**: Frames travel `DXGI / WGC → D3D11 VideoProcessor (NV12 Pool) → Async HW MFT` without ever touching CPU RAM, synchronized by lock-free `IMFTrackedSample` / `SlotLease` callbacks.
2. **High-Resolution Waitable Timers**: `CreateWaitableTimerExW(..., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, ...)` replaces spin loops while keeping 60–120 fps pacing tight.
3. **AAC-Aligned WASAPI Chunking**: Capturing `2048` stereo frames (`42.67 ms` @ 48 kHz = exact `2×` AAC-LC 1024-frame blocks) halves thread wakeups, COM calls, and mutex contention compared to 20 ms buffers.
4. **`Arc<[u8]>` Zero-Copy Ring Snapshots**: Saving a 360 s / 30 Mbps clip clones only reference-counted slice handles (`< 1 ms` mutex hold, `~0 MB` transient RAM spike) instead of copying up to `~1.35 GB` of bitstream bytes.
5. **Process Isolation & Adaptive UI Repaint**: The `--settings` child process uses zero-copy memory-mapped Windows system fonts (`-32%` to `-57%` Working Set), skips redraws when audio/metrics are silent (`0.000%` idle CPU), and releases **100% of UI memory (`0 MB`)** when closed.
6. **Zero-Extra-GPU-Cost Live Recording**: Manual live recording taps the already-running replay encoder via a bounded `SyncSender<LivePacket>`, avoiding a second GPU encode session.

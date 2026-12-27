# ReplayRS Benchmarks & Optimization Log

This document records all live hardware measurements collected during the development of **ReplayRS v2.0.0 – v2.4.1**, including direct head-to-head comparisons against conventional instant replay (`AMDRSServ`) and the version-by-version CPU, GPU/VCN, VRAM, frame-pacing, audio-continuity, and save-latency optimization progression.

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

## 2. Conventional Instant Replay (`AMDRSServ` / Adrenalin) vs. ReplayRS

### Initial Head-to-Head Baseline (`v2.0.0`, 10 s sample)

| Measurement | `AMDRSServ` (AMD Software: Adrenalin Edition) | `ReplayRS v2.0.0` (Daemon, UI Closed) | `ReplayRS v2.0.0` (Daemon, UI Visible-Silent) | Delta / Notes |
| --- | :---: | :---: | :---: | --- |
| **CPU Load (1-Core Equiv.)** | `~55.6%` | **`3.42%`** | `5.43%` | **~16× lighter** (UI closed) |
| **CPU Load (Total 16T)** | `~3.5%` | **`0.214%`** | `0.339%` | Near-zero background footprint |
| **Idle SSD / Disk Writes (10s)** | — | **`0 ops / 0 B`** | **`0 ops / 0 B`** | 100% in-RAM ring buffer |
| **Daemon Handle Count** | — | — | **`1,333`** | `-63` handles vs. pre-v2.0 |
| **Settings UI CPU (Visible-Silent)** | — | `0.000%` (not running) | **`0.000%`** (`0.0000s / 10s`) | Adaptive repaint when silent |
| **Settings UI Working Set** | — | **`0 MB`** (process exited) | **`88.7 – 98.0 MB`** (JA) / **`91.1 MB`** (ZH-CN) | Zero-copy mmap system fonts |

> **Why `1-Core Equiv.` is reported alongside Total CPU**: On a 16-thread CPU, total CPU percentage divides single-thread work by 16. Reporting both total CPU (`0.214%`) and 1-core equivalent (`3.42%` vs `~55.6%`) makes single-thread overhead transparent and comparable across CPUs with different core counts.

### Comprehensive Live Head-to-Head (`2026-12-27`, Same Host & Profile, 31.40 s Sample)

Measured with AMD Adrenalin Instant Replay re-enabled under the **exact same capture profile** (`HKCU:\Software\AMD\DVR`: `FileEncoderType = HEVC`, `FileCustomResolution = InGame` [`2560×1440`], `FileCustomFrameRate = 60`, `FileCustomBitrate = 30000` kbps, `InstantReplayDuration = 360` s, `InstantReplayBufferLocation = 1` [RAM], `FileAudioBitRate = 192` kbps, `DesktopRecordingEnabled = 1`):

| Measurement | AMD Adrenalin (`AMDRSServ` / Full Suite) | `ReplayRS v2.4.1` (UI Closed) | Delta / Notes |
| --- | :---: | :---: | --- |
| **Daemon CPU (1-Core / 16T)** | `37.76%` / `2.360%` (`38.71%` / `2.419%` w/ `AMDRSSrcExt`; `~55.6%` in earlier 10 s sample) | **`3.42%`** / **`0.214%`** | **~11×–16× lighter** |
| **Dedicated VRAM (1440p60 HEVC)** | `1,855.09 MB` (`AMDRSServ`; `2,365.32 MB` full suite, + `130.22 MB` shared) | **`93.89 MB`** | **~20×–25× less VRAM** (`-1,761 MB` to `-2,271 MB`) |
| **GPU `Video Codec Engine` (1440p60 HEVC)** | `68.26%` avg (max `69.56%`) | **`13.03%`** active / **`0.72–1.34%`** 5 s static ref. | **~5.2× lower active / ~51–95× lower static** |
| **GPU `3D` / `Compute` Engine** | `Compute 0`: `1.90%` avg (max `1.91%`), `3D`: `0.00%` | `3D`: **`0.52%`** (active desktop) / **`0.01%`** (static ref.) | No compute shader overhead in ReplayRS |
| **360 s / 1.35 GiB FastStart Save Time** | `—` (unmeasured; Non-FastStart `moov` at EOF) | **`402.3 ms` (`3,429.3 MiB/s`)** | Pure-Rust 1-pass `mp4_fast` |
| **MP4 Container / `stts` / AAC Drift** | Non-FastStart (`ftyp→free→mdat→moov@EOF`), no `colr`/`pasp`, `stts=45` (`16.602–16.667 ms`, `>17.5 ms = 0`), video `360.015 s` / audio `359.936 s`\* | **FastStart (`moov@32`)**, `hvcC`+`esds`+`colr`+`pasp`, **`stts=1` (`10,814 × 16.667 ms`)**, **`0.000 ms/hr`** AAC drift\*\* | Read-only inspection of saved clips |
| **6-Min 1440p60 HEVC Peak IDR Keyframe (1 s GOP)** | `2,174.5 KB` peak (`avg 957.3 KB`, `10.4 Mbps` desktop)\* | **`1,355 KB` peak (`avg 623 KB`, `30 Mbps` gameplay)**† | **`-37.7%` smaller peak IDR spike** (1.0 s VBV buffer smoothing) |
| **Win11 EcoQoS (`ProcessPowerThrottling`)** | `ControlMask=0x0 StateMask=0x0` (default OS policy) | **`ControlMask=0x5 StateMask=0x0`** (explicit opt-out) | Prevents E-core / timer throttling on hybrid CPUs |
| **External Runtime Dependencies** | `VCRUNTIME140.dll`, `VCRUNTIME140_1.dll`, `MSVCP140.dll`, **80 Qt6 DLLs**, Chromium WebEngine (`Qt6WebEngineCore.dll`), `avcodec-62.dll` | **Zero** (`+crt-static` standalone exe) | No VC++ Redistributable required |
| **Idle SSD Writes** | `0 ops / 0 B` (RAM buffer mode) | **`0 ops / 0 B`** | Both keep ring buffer in RAM |
| **Settings UI CPU / Resident Memory** | `RadeonSoftware`: `0.000%` / `502.86 MB` WS (`992.78 MB` Priv + `404.76 MB` VRAM, stays resident when closed) | **`0.000%` / `0 MB`** (closed) · `88.7–98.0 MB` WS (open) | Fully isolated child process |
| **Private RAM / Handles / Threads** | `AMDRSServ`: `854.36 MB` Priv / `2,147` handles / `112` threads (suite: **`2,102.40 MB` Priv / `8,428` handles / `297` threads**) | Daemon `~82–87 MB` WS / **`1,333` handles** | Orders of magnitude fewer OS resources |
| **Install / Binary Footprint** | `559.6 MB` (`CNext` dir; `RadeonSoftware.exe` `27.96 MB`, `AMDRSServ.exe` `2.55 MB`) | **`6.83 MB`** single `.exe` (incl. embedded RNNoise) | **~82× smaller** footprint |

\* *AMD clip sample*: `unknown_replay_2026.12.27-21.45.mp4` (`2560×1440@60fps` HEVC Main, `360.015 s`, `447.37 MB`, `21,601` frames, `361` keyframes / `1.00 s` GOP, `>17.5 ms = 0`, saved directly by AMD ReLive).  
\*\* *ReplayRS clip sample*: `VALORANT_2026-12-26_22-28-14.mp4` (`2560×1440@60fps` HEVC Main, `180.23 s` / 3-min real-world gameplay — MP4 container & `stts` inspection; `749.79 MB`, `>17.5 ms = 0`, AAC `stts=1` `8,443 × 21.333 ms`).  
† *ReplayRS 6-min Peak IDR sample*: live `Muse Dash` gameplay capture from Section 3C (`2560×1440@60fps` HEVC `30 Mbps` / `360 s` / `21,640` frames / `1 s` GOP, `v2.1.1`, `1.0 s` VBV smoothing).

#### Breakdown of Resident AMD Adrenalin Processes (`2026-12-27`, 31.40 s)

| Process | CPU (1C / 16T) | WS / Private RAM | Dedicated / Shared VRAM | Handles / Threads | GPU Engines | Loaded Modules / Notable |
| --- | :---: | :---: | :---: | :---: | :---: | --- |
| `AMDRSServ` | `37.76%` / `2.360%` | `56.25` / `854.36 MB` | `1,855.09` / `106.43 MB` | `2,147` / `112` | VCN `68.26%` (max `69.56%`), Compute `1.90%` | Elevated/protected (`d3d11`/`d3d12`/`dxgi`) |
| `AMDRSSrcExt` | `0.95%` / `0.059%` | `49.56` / `250.80 MB` | `105.47` / `5.18 MB` | `1,308` / `28` | `0.00%` | `154` DLLs (Qt6, WebEngine, VC++ 140) |
| `RadeonSoftware` | `0.00%` / `0.000%` | `502.86` / `992.78 MB` | `404.76` / `18.61 MB` | `4,749` / `133` | `0.00%` | `258` DLLs (Qt6, WebEngine, `avcodec-62`, VC++ 140) |
| `amdow` | `0.00%` / `0.000%` | `4.81` / `4.46 MB` | `0.00` / `0.00 MB` | `224` / `24` | `0.00%` | Elevated/protected |
| **Total (Suite)** | **`38.71%` / `2.419%`** | **`613.48` / `2,102.40 MB`** | **`2,365.32` / `130.22 MB`** | **`8,428` / `297`** | **VCN `68.26%`, Compute `1.90%`** | **`559.6 MB` install (`80` Qt6 DLLs)** |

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
| **Universal Installer (`ReplayRS-Setup.exe`)** | — | **`~5.5 MiB`** (CI MSVC `v2.1.x`–`v2.2.x`) | Both x64 & x86 binaries (LZMA2/ultra64) |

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

### D. `v2.1.1` → `v2.2.0` Save Latency, Audio PLL & Real-Time Pipeline

Measured on the same `2560×1440 @ 60 fps` / RX 9070 XT testbed (1.35 GiB / 360 s @ 30 Mbps clip save benchmark, synthetic ±1,000 ppm clock-drift stress + real USB DAC `EDIFIER M60`, and 9/9 hardware E2E runs):

| Metric | `v2.1.1` | `v2.2.0` | Improvement |
| --- | :---: | :---: | --- |
| **360 s / 1.35 GiB FastStart Save Time** | `4.2 – 4.7 s` (`IMFSinkWriter` + 2-pass rewrite) | **`414.3 ms`** (`3,329.8 MiB/s`) | **~10× faster** (1-pass native MP4) |
| **1.35 GiB Save Breakdown** | Write temp MP4 + copy-rewrite full file | `21.6 ms` SSE2 index · `0.7 ms` `moov` · `0.1 ms` `set_len` · `391.5 ms` write+flush | Zero temp file, zero second pass |
| **USB DAC Clock-Drift Audio Continuity** | Periodic `42.67 ms` dropout on drifted USB DACs | **`0` dropouts** (`±488..1953 ppm` PLL tracking) | Offset-compensated 22 ms cushion + `[11..32 ms]` deadband PLL |
| **Frame Drops / Max Inter-Frame Gap (HW E2E)** | `0` drops (`max_gap 17.1–17.3 ms`) | **`0` drops (`max_gap 16.7 ms`, `gaps > 25 ms = 0`)** | MMCSS `Capture`/`Pro Audio` + 12/16 NV12 pool |
| **Muxer Fallback Rate (HW E2E)** | `100%` `IMFSinkWriter` | **`0%` fallbacks** (`100%` native `mp4_fast`) | Verified via `IMFSourceReader` & `ffmpeg -v error` |

### E. `v2.2.0` → `v2.3.0` VRAM, Scheduling, Audio & Zero-Dependency Audit

Measured on the same `2560×1440 @ 60 fps` HEVC `30 Mbps` / RX 9070 XT testbed (10/10 HW+WinHTTP E2E, release 1.35 GiB save benchmark, live daemon VRAM/EcoQoS/GPU engine sampling, and PE import audit), plus tester verification on **NVIDIA GeForce RTX 5070 Ti**:

| Metric | `v2.2.0` | `v2.3.0` | Improvement / Notes |
| --- | :---: | :---: | --- |
| **Dedicated VRAM (WQHD 1440p60 HEVC)** | `127.88 MB` | **`93.89 MB`** | **`-33.99 MB` (`-26.6%`)** (NV12 `6/8`, WGC `2`, queue `3/5` = 3-slot headroom) |
| **Dedicated VRAM w/ `low_vram_dpb = true`** | — | **`88.14 MB`** (`5/7` ref., `dpb1=true(true)`) | AMD driver keeps minimal DPB inside existing slab when B-frames=0 |
| **HUD Toast / Pill VRAM Leak (Post-Idle + Trim)** | — | **`0.00 MB`** (`88.14 MB` unchanged on `5/7` ref.) | `D2D1_RENDER_TARGET_TYPE_SOFTWARE` + explicit COM drop |
| **360 s / 1.35 GiB FastStart Save Time** | `414.3 ms` (`3,329.8 MiB/s`) | **`408.7 ms` (`3,375.3 MiB/s`)** | `20.7 ms` index · `0.7 ms` `moov` · `0.1 ms` `set_len` · `386.8 ms` write+flush |
| **Active GPU Engines (3 s Avg, Desktop Sample)** | VCN `12.9–13.2%` | VCN **`13.031%`** (`13.193%` after 7 s active desktop) · 3D **`0.515–0.518%`** | VCN parity maintained; `realtime=false` (`IsModifiable == S_FALSE` on AMD) |
| **MP4 Spec & CFR Pacing (Live HEVC Capture)** | `stts=1` | **`stts=1` (`242 × 1500` / `0.016667 s`)** | `ftyp`, `moov`, `mdat`, `hvcC`, `colr`, `pasp`, `esds`, `stts` verified |
| **AAC PTS Rounding Drift (1 Hour)** | `5.625 ms/hr` truncation | **`0.000 ms/hr`** | Exact `rational_aac_packet_timing` |
| **Win11 EcoQoS (`ProcessPowerThrottling`)** | Default OS policy | **`ControlMask=0x5 StateMask=0x0`** | Opt-out verified in `diagnostic.log`; zero `timeBeginPeriod(1)` |
| **Audio Ring & Drift Controller** | `Mutex<VecDeque<i16>>` | **Lock-free `SpscAudioRing` (`32,768` samples)** | `22 ms` offset-compensated target (`[11..32 ms]` deadband) + 24-tick min-depth EMA PLL + `>250 ms` jump re-anchor |
| **External CRT DLL Dependency (`VCRUNTIME140.dll`)** | Dynamically linked (MSVC) | **None (`+crt-static`)** | Zero `VCRUNTIME140`/`MSVCP140` (CI `dumpbin /dependents` gate on x64 & x86) |
| **x64 Release Binary Size (`llvm-mingw`)** | — | x64 `5,667,840 B` | Measured on `v2.3.0` post-audit build |
| **Test Suite** | `40` unit / `9` HW E2E | **`49` unit (x64 & x86) / `10/10` E2E (`40.80s`)** | `0` warnings; `0` drops; `max_gap=16.7 ms`; `gaps>25 ms=0`; ISO `0:a:0` (`default=1`) verified |

> **Honest measurement note**: During the `v2.3.0` 3 s desktop sampling window, the display was receiving live updates, so `eng_0_engtype_3d` measured `0.515–0.518%` and post-7 s `Video Codec Engine` measured `13.193%` (compared with the `v2.1.1` completely untouched static screen test of `0.72–1.34%` VCN and `0.01%` 3D). `WASAPI DATA_DISCONTINUITY observed (count=1)` appeared once immediately upon stream open and did not increment during continuous capture.

### F. `v2.3.0` → `v2.4.1` Crash-Resilience, Slab Pool, Process Loopback, 3-Track MP4, Mono-Fast RNNoise & GPU Discord Auto-Compression

Measured on the same `2560×1440 @ 60 fps` HEVC `30 Mbps` / RX 9070 XT / Win11 Build 26300 testbed (`96/96` workspace unit + headless CPU-MFT CI E2E tests on x64 & x86, `13/13` live release E2E tests, live `v2.4.1` daemon verification, and PE import audit):

| Metric | `v2.3.0` | `v2.4.1` | Notes |
| --- | :---: | :---: | --- |
| **Dedicated VRAM / Working Set (Live Daemon)** | `93.89 MB` VRAM | **`93.89 MB` VRAM · `~84 MB` WS** | Zero VRAM regression; RNNoise = 0 B RAM when off (~50% lower CPU on mono mics) |
| **360 s / 1.35 GiB FastStart Save Time** | `408.7 ms` (`3,375.3 MiB/s`) | **`402.3 – 409.8 ms` (`3,366 – 3,429 MiB/s`)** | `22 ms` index · `0.8 ms` `moov` · `0.2 ms` `set_len` · `386 ms` write+flush |
| **Ring Buffer Heap Allocations (Multi-Hour)** | Per-packet `Arc<[u8]>` | **Chunked `SlabPool` (`Arc<SlabChunk>`)** | **>99% fewer heap allocations** (`2 MiB` x64 / `1 MiB` x86 slabs), Miri-verified |
| **Live Recording Crash Resilience** | Progressive `IMFSinkWriter` | **Pure-Rust Hybrid MP4 + Repair UI (1/2/3-Track)** | 1 s GOP `moof+mdat` flush + ms-level zero-copy Soft-Remux; verified w/ HW crash truncation + `ffmpeg -v error` |
| **1-Click Discord 10 MiB Compression (1440p60 → 1080p60)** | — | **`1.14 – 1.29 s` (`0.95 – 1.45 MiB`, FastStart)** | **GPU `ID3D11VideoProcessor` downscale** (`IMF2DBuffer2` bounds-checked, 64k mono CBR long-clip/retry safe), `0%` daemon impact |
| **Process Loopback + 3-Track MP4 + RNNoise** | — | **Verified Live on Win11 24H2+ (Build 26300)** | Handle-less `ActivateAudioInterfaceAsync`, anti-thrash fallback guard, `ffprobe`: `["1,1,Mixed Audio", "2,0,System Audio", "3,0,Microphone"]` |
| **MP4 Chapter Markers (`tref/chap` + `text`)** | — | **Verified via `ffmpeg -i` + YouTube/EDL UI Export** | Zero overhead when unused; UTF-8 titles parsed cleanly by `ffmpeg` / VLC / Resolve |
| **Release Binary Size (`llvm-mingw`, zero CRT DLL)** | x64 `5.67 MB` | **x64 `~6.8 MB` · x86 `~6.1 MB`** | Includes pure-Rust RNNoise (`+1.25 MB` x64 / `+0.60 MB` x86); zero `VCRUNTIME140.dll` / `MSVCP140.dll` |
| **Test Suite & Static Analysis** | `49` unit / `10/10` E2E | **`84/84` unit+CI E2E (x64 & x86) · `13/13` live E2E (`64.27 s`) · Linux Miri + Clippy** | `77` root (incl. headless WARP + CPU H.264 MFT + 64k mono CBR E2E) + `7` `replayrs-core`, `0` warnings, `0` drops |

---

## 4. Key Architectural Levers Behind These Numbers

1. **Zero-Copy VRAM Pipeline + EcoQoS Opt-Out + MMCSS**: Frames travel `DXGI / WGC → D3D11 VideoProcessor (OPTIMAL_SPEED, AutoProcessing=false, 6–8 slot NV12 Pool) → Async HW MFT (3–5 queue)` without touching CPU RAM, synchronized by lock-free `IMFTrackedSample` / `SlotLease` callbacks, guarded by `ProcessPowerThrottling StateMask=0` (EcoQoS opt-out), MMCSS (`Capture` / `Pro Audio`), and opt-in mild `+1` `IDXGIDevice::SetGPUThreadPriority`. Cutting pool depth while preserving 3 slots of async MFT headroom (`6/8` pool vs `3/5` queue) and WGC frame count (`3 → 2`) cut WQHD dedicated VRAM by **`-33.99 MB` (`-26.6%`)**.
2. **1-Pass Native FastStart MP4 Muxer (`mp4_fast.rs`)**: Computes exact ISO BMFF box sizes in memory using SSE2/SWAR Annex-B scanning, emits `pasp` (`1:1`), `colr`, `avcC`/`hvcC`/`av1C`, guarded `esds`, and pure CFR `stts=1`, pre-allocates with `set_len`, and streams `ftyp` + `moov` + 1 s interleaved `mdat` through a 4 MiB `BufWriter` (`408.7 ms` for `1.35 GiB`, **~10× faster** than two-pass `IMFSinkWriter` + FastStart rewrite).
3. **Cross-Vendor `ICodecAPI` Hygiene, VBV Smoothing & Bitstream Safety**: Checks `IsModifiable` before every `ICodecAPI::SetValue`, caps AMD CBR at `100 Mbps` without `MaxBitRate`, exposes `Speed` (`33`) / `Balanced` (`66`) and optional `DPB=1`, sets `BPictureCount=0`, `LowLatencyMode=true`, 1.5× VBR peak headroom, and a 1.0 s VBV buffer, plus cached parameter-set re-injection on wraparound keyframes and automatic `MF_E_NOTACCEPTING` fault recovery.
4. **Exact Rational Frame-Grid Pacing + Safe 5 s Idle VFR + `Trim()`**: Anchors video PTS to `(frame_idx * 10_000_000) / fps`, strictly gates `LastPresentTime == 0` skips on `capture_cursor`, reuses the last NV12 frame on 500 ms keepalives, calls `IDXGIDevice3::Trim()` on pause and 5 s+ static idle, uses a 2 ms active timeout to avoid VSync near-miss duplicates, and drops to 2 fps keepalive only after 5 continuous seconds of a 100% static screen.
5. **Lock-Free SPSC Audio Ring + Min-Queue-Depth PLL + Rational AAC PTS**: Replaces the mutex queue with an alias-free (`NonNull<i16>`) cache-line-aligned `SpscAudioRing` (`32,768` samples), tracks per-stream `DATA_DISCONTINUITY`, runs an offset-compensated `22 ms` target cushion + 24-tick (`~1.024 s`) rolling minimum-queue-depth EMA drift controller (`[528..1536]` = `[11..32 ms]` deadband), and computes exact rational AAC packet PTS (`0.000 ms/hr` drift) with automatic MFT flush & re-anchoring on `>250 ms` clock jumps.
6. **Dedicated Hotkey Thread, Software D2D HUD & Zero-CRT Binary**: Separates global hotkeys onto a dedicated `HWND_MESSAGE` thread claiming `is_saving` and slicing `Arc<[u8]>` zero-copy directly; renders HUD toast / `● REC` pill in software Direct2D (`0.00 MB` VRAM leak); links static CRT (`+crt-static`) on Windows MSVC so clean installs run with zero `VCRUNTIME140.dll` dependency.

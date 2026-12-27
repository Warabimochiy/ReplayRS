# ReplayRS Architecture & Module Reference

This document details the internal architecture, zero-copy synchronization mechanisms, IPC design, and responsibilities of the Rust workspace (`crates/replayrs-core` + 27 source modules) in `ReplayRS v2.4.1`.

---

## 1. Process Isolation Model

ReplayRS splits responsibilities across two separate OS processes compiled into the single `ReplayRS.exe` binary:

1. **Background Daemon (`ReplayRS.exe`)**
   - Owns the hidden **top-level** daemon window (`ReplayRS_DaemonWindowClass`, never `HWND_MESSAGE`) so it reliably receives `TaskbarCreated`, `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST` (`PBT_APMSUSPEND` / `PBT_APMRESUME*` / `PBT_APMPOWERSTATUSCHANGE`), and `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK` via `WTSRegisterSessionNotification` / `WTSUnRegisterSessionNotification`).
   - Owns the DPI-aware 3-state system tray icon, `ReplayEngine`, 1 Hz handle-less **Safe Privacy Auto-Pause** (`NtQuerySystemInformation` foreground check for password managers / sensitive apps) + **Per-App Auto Profiles** (3-second anti-Alt-Tab debounce preserving saved `config.toml` base settings), and a **dedicated `hotkey_listener` thread** (`HWND_MESSAGE` window `ReplayRS_HotkeyWindowClass`) that dispatches global hotkeys (`RegisterHotKey` — full replay Save, secondary Quick Save e.g. 30 s, Live Record, and Timeline Bookmark) AND optional **Zero-Polling Background Gamepad Hotkeys** via Win32 Raw Input (`RegisterRawInputDevices` with `RIDEV_INPUTSINK` + `HidP_GetUsages` button page `0x09`) without blocking on the tray UI loop.
   - Calls `ensure_process_power_throttling_disabled()` (EcoQoS opt-out, `StateMask = 0`) at startup and logs UIPI elevation status (`elevated=...`).
   - Wraps Win32 `WndProc` and COM callbacks in `std::panic::catch_unwind` for FFI panic safety alongside `panic = "abort"` in release builds.
   - Built with static CRT (`+crt-static` on Windows MSVC) for zero external `VCRUNTIME140.dll` / `MSVCP140.dll` dependency; supports `--features msix-store` for Microsoft Store MSIX packaging without self-updater.
   - When the settings UI is closed, **zero `egui` / OpenGL / font-atlas resources exist in memory**, keeping daemon CPU at ~`0.214%` total (`3.42%` of 1 core) and idle disk writes at `0 ops / 0 B`.
2. **Settings UI Child Process (`ReplayRS.exe --settings`)**
   - Single-instance guarded via `Local\ReplayRS_SettingsUI_SingleInstance`.
   - Built with `eframe`/`egui` (glow backend) + Windows 11 DWM dark titlebar/border/rounded corner styling and `WDA_EXCLUDEFROMCAPTURE` support.
   - Hosts zero-daemon-overhead clip utilities: pure-Rust 1-second GOP lossless MP4 trimmer (`src/mp4_trim.rs`) + YouTube/EDL chapter export, GPU `ID3D11VideoProcessor`-accelerated 1-click Discord 10/20 MiB auto-compressor (`src/discord_compress.rs`), `CF_HDROP` clipboard file copy for instant Discord `Ctrl+V`, 2-step Recycle Bin clip deletion, and in-place Hybrid MP4 crash repair (`src/hybrid_mp4.rs`).
   - Communicates with the daemon through:
     - **Win32 IPC Messages (`WM_APP + *`)**: `WM_RELOAD_CONFIG`, `WM_SAVE_REPLAY_IPC`, `WM_TOGGLE_RECORD_IPC`, `WM_TOGGLE_PAUSE_IPC`, `WM_TEST_OVERLAY_IPC`, `WM_REDETECT_DEVICES_IPC`, etc.
     - **Lock-Free Shared Memory (`Local\ReplayRS_Telemetry_V4`, `magic = 0x5250_5253`)**: Sequence-locked telemetry snapshot + real-time L/R stereo audio peak levels (with `is_finite()` NaN/Inf sanitization) + UI heartbeat timestamp, protected by an explicit current-user-SID SDDL DACL (`D:P(A;;GA;;;<user_sid>)(A;;GA;;;BA)(A;;GA;;;SY)`).

---

## 2. Zero-Copy Video Pipeline

```text
DXGI OutputDuplication / WGC FramePool
  │ (GPU Texture: BGRA8 / HDR scRGB fp16 / 10-bit PQ)
  ▼
D3D11 VideoProcessor (GPU-side crop, aspect-fit scale, AutoProcessing=false, HDR→SDR BT.709 Studio NV12)
  │ Writes into compact adaptive NV12 GPU Pool (6 slots @ <=60fps, 8 slots @ >60fps)
  │ Acquires `SlotLease` (Arc<AtomicU32> active-reader count; checks before CopyResource)
  ▼
HardwareVideoEncoder Worker Thread (`video_enc`, queue 3/5, MMCSS `Capture` + opt-in +1 GPU Priority)
  │ Wraps GPU surface via `MFCreateDXGISurfaceBuffer` + `MFCreateTrackedSample`
  │ Registers lock-free `TrackedSlotReleaser` (`IMFAsyncCallback`)
  ▼
Async Hardware MFT (AMD AMF / NVIDIA NVENC / Intel QSV / Microsoft DX12)
  │ Releases input sample → `TrackedSlotReleaser::Invoke` decrements slot reader count
  │ Emits encoded H.264 / HEVC / AV1 Annex-B / OBU bitstreams
  ▼
ReplayRingBuffer (`SlabPool` / `Arc<SlabChunk>`)
```

### Key Safety & Performance Invariants
- **No GPU Surface Overwrite Races**: Every NV12 pool texture has an atomic reader counter (`Arc<AtomicU32>`). `VideoProcessorBlt` only writes to slots with `0` active readers, and Media Foundation's `IMFTrackedSample` invokes `TrackedSlotReleaser` lock-free as soon as the hardware MFT finishes reading a frame.
- **RAII Frame Guards**: `DxgiFrameGuard` guarantees `IDXGIOutputDuplication::ReleaseFrame()` and `WgcFrameGuard` guarantees `Direct3D11CaptureFrame::Close()` on every return or error path.
- **Exact Rational Frame-Grid Pacing & Deep-Idle C-State Optimization**: `engine.rs` uses `CreateWaitableTimerExW(..., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, ...)` (zero `timeBeginPeriod(1)` calls) with rational grid PTS (`(frame_idx * 10_000_000) / fps`) locked to the pause-compensated WASAPI epoch, strict `LastPresentTime == 0` gating based on `capture_cursor`, zero-clone `CapturePoll::Unchanged`, `reuse_last_nv12()` on keepalives, `IDXGIDevice3::Trim()` on pause and 5 s+ static idle, `AcquireNextFrame(2)` during active capture, and kernel-blocking `AcquireNextFrame(40)` during deep DXGI static idle (>5.0 s unchanged screen) for higher CPU C-State residency with <1 ms wake-on-present.
- **EcoQoS Opt-Out, Color Metadata Parity, TDR Diagnostics & MFT Hang Watchdog**: `rt_prio.rs` disables Windows 11 `ProcessPowerThrottling` (`EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION`, `StateMask = 0`, Win10 fallback), raises capture/encode/audio threads via MMCSS (`Capture` / `Pro Audio`), and applies mild `+1` `IDXGIDevice::SetGPUThreadPriority` only when opted in (`gpu_priority_boost`). `video_enc.rs` sets explicit BT.709 Limited color metadata (`Primaries`, `YUVMatrix`, `TransferFunction`, `NominalRange`) on **both** input and output `IMFMediaType` (with graceful fallback), verifies `ICodecAPI::IsModifiable` before every `SetValue`, exposes an external **5 s MFT `ProcessOutput` hang watchdog** (`MftWatchdog` + bounded 3 s stop detach) monitored by `engine.rs`, and `capture.rs` / `wgc_capture.rs` log exact `ID3D11Device::GetDeviceRemovedReason()` HRESULTs (`DEVICE_HUNG`, `DEVICE_RESET`, `DRIVER_INTERNAL_ERROR`) before releasing lost devices.
- **Automatic Recovery & Exclusive Fullscreen WGC Lifecycle**: Handles `DXGI_ERROR_ACCESS_LOST`, `DXGI_ERROR_DEVICE_REMOVED`/`RESET`, `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST` (sleep/resume), WGC target window resize, minimized fullscreen deferral with exponential backoff (`250 ms → 2000 ms`), 700 ms post-restore auto-reattach, and recycled-HWND executable verification.
- **Multi-Stage Fallbacks**:
  - **Capture Backend**: `Auto` tries DXGI Desktop Duplication first, transparently falling back to `WGC Monitor` if DXGI fails (e.g., hybrid GPU laptops / Optimus / access denied).
  - **Codec Chain**: `AV1 → HEVC → H.264` when `auto_codec_fallback = true`.
  - **Software Fallback**: If hardware MFT initialization fails and `allow_software_fallback = true`, falls back to D3D11 staging NV12 readback + synchronous CPU H.264 MFT.

---

## 3. Zero-Copy Chunked Slab RAM Ring Buffer & Live Recording Tap

- **Chunked Slab Allocator (`crates/replayrs-core/src/slab_pool.rs`, `src/ring_buffer.rs`)**: Encoded video and audio packets are copied directly from locked MFT buffers into fixed-size reusable `Arc<SlabChunk>` slabs (`2 MiB` on 64-bit, `1 MiB` on 32-bit x86) via `PacketBytes`, cutting heap allocations by **>99%** over multi-hour sessions and recycling retired slabs via `Arc::get_mut` once all ring and snapshot references drop. Memory safety of both `SlabPool` and `SpscAudioRing` is continuously verified under Linux CI + Miri (`cargo +nightly miri test -p replayrs-core`).
- **O(1) Amortized Trimming & RAM Ceiling Guards**: A parallel `keyframe_pts: VecDeque<i64>` queue drops entire expired GOPs in O(1) amortized time while keeping the ring front aligned to a clean keyframe. Enforces a `768 MiB` ceiling on 32-bit x86 (paired with `/LARGEADDRESSAWARE`) and a defensive `3 GiB` ceiling on 64-bit so Quality/VBR spikes cannot cause OOM.
- **O(log N) Zero-Copy Snapshot & Secondary Quick Save**: `snapshot(duration_sec)` binary-searches via `partition_point` and clones only `PacketBytes` (`Arc<SlabChunk>` refcount bump, zero payload memcpy), supporting both the main replay duration and a secondary Quick Save hotkey (e.g. last 30 s) with zero extra RAM.
- **Zero-Extra-GPU-Cost Live Recording**: Starting manual live recording installs a bounded `SyncSender<LivePacket>` tap on the ring buffer forwarding packets directly into the Pure-Rust Hybrid MP4 recorder (`src/hybrid_mp4.rs`) with zero additional GPU encode sessions.

---

## 4. Audio Pipeline (`src/audio.rs`)

- **Event-Driven WASAPI + Handle-less Process Loopback + MMCSS `Pro Audio`**: System loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`), optional anti-cheat-safe PID-only **Process Loopback** (`ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` with root process-tree lookup via `CreateToolhelp32Snapshot`, Win11 24H2+ official support, pre-24H2 OBS #8064 silent-recreation guard, silence fill, and auto-fallback), and microphone capture run in dedicated `Pro Audio` MMCSS threads synchronized with Win32 events + high-res timers.
- **Lock-Free SPSC Ring, AAC-Aligned Chunking & Min-Queue-Depth Drift PLL**: Transfers PCM samples between capture and encoder through a zero-dependency, alias-free (`NonNull<i16>`) cache-line-aligned `SpscAudioRing` (`32,768` samples = `341.3 ms`), logs per-stream `DATA_DISCONTINUITY` counts (`AtomicU32`), processes `2048` stereo frames (`42.667 ms` @ 48 kHz = exact `2×` AAC-LC 1024-frame blocks) via an offset-compensated `22 ms` (`1056`-frame) target cushion and 24-tick (`~1.024 s`) rolling minimum-queue-depth EMA drift controller (`[528..1536]` = `[11..32 ms]` deadband, gentle `±1` micro-resampling outside), supports **1-track Mixed**, **2-track Separate (`System Audio` / `Microphone`)**, and **3-track ISO MP4 (`Track 1: Mixed Audio [default=1]` + `Track 2: System Audio` + `Track 3: Microphone`)**, and assigns exact rational AAC packet timestamps (`rational_aac_packet_timing`, `0.000 ms/hr` drift) with automatic MFT flush & `AacPtsClock` re-anchoring on `>250 ms` timeline jumps.
- **Pure-Rust Real-Time Mic DSP + Optional RNNoise (`crates/replayrs-core/src/mic_dsp.rs`, `src/audio.rs`)**: Opt-in 48 kHz microphone processing chain (**80 Hz 2nd-order Butterworth HPF** → optional pure-Rust **`nnnoiseless` RNNoise** neural speech denoiser [allocated only when enabled] → **hysteresis Noise Gate w/ 150 ms hold grace period** → **soft-knee vocal compressor** → **-1.0 dBFS peak limiter**), with core DSP verified under Linux CI + Miri.
- **Hot-Switching**: `EndpointChangeNotifier` (`IMMNotificationClient`) listens for `OnDefaultDeviceChanged`, `OnDeviceRemoved`, and `OnDeviceStateChanged` to reopen streams automatically when the user switches headphones/speakers.
- **3-Tier Format Negotiation**:
  1. Event-driven WASAPI with `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` (48 kHz stereo PCM16).
  2. Polling fallback if event callback is rejected by the driver.
  3. **Universal Native Fallback**: Opens device at native `GetMixFormat()`, then runs `NativeResamplerState` (phase-continuous linear resampler across buffer boundaries) + multichannel (5.1 / 7.1) stereo downmix in pure Rust.

---

## 5. 1-Pass FastStart MP4, Crash-Resilient Hybrid MP4 & Lossless Trimmer (`src/mp4_fast.rs`, `src/hybrid_mp4.rs`, `src/mp4_trim.rs`, `src/muxer.rs`)

- **Replay Snapshot Primary Path (`src/mp4_fast.rs`)**: Pure-Rust single-pass ISO BMFF muxer that indexes H.264 / HEVC Annex-B NALs via SSE2/SWAR scanning (or AV1 OBU bitstreams), builds exact `avcC` / `hvcC` / `av1C` + `colr` + `pasp` (`1:1`) + guarded `esds` + `edts`/`elst` + `stts` (preserving pure CFR `stts_entries = 1` across normal trailing AAC overshoot) + `co64` tables + optional QuickTime `text` chapter tracks (`tref/chap` + UTF-8 `encd`) in memory, pre-allocates the output file via `file.set_len`, and streams `ftyp` + `moov` (Web/SNS FastStart) + 1-second interleaved `mdat` through a 4 MiB `BufWriter` in a single sequential pass (`402.3 ms` for a `1.35 GiB` 360 s clip, ~10× faster than two-pass muxing).
- **Crash-Resilient Live Recording (`src/hybrid_mp4.rs`, `src/muxer.rs`)**: Pure-Rust OBS-style Hybrid MP4 recorder writes `[ftyp][free(16)][init moov (mvex/trex)]` followed by sequential 1-second GOP `moof+mdat` fragments flushed to disk on every keyframe so BSOD / GPU hang / power loss never destroys an active recording. Clean stop executes a millisecond **zero-copy progressive Soft-Remux** (appending any recorded chapter payloads inside `mdat`, writing progressive `moov` with `co64` + `tref/chap` at EOF, and overwriting the 16-byte `free` box with a 64-bit `mdat` header covering all fragments). `repair_hybrid_mp4()` recovers unfinished/crash-truncated files in-place from Settings UI Diagnostics; `IMFSinkWriter` remains as seamless fallback.
- **Lossless 1-Second GOP Fast Trimmer, GPU-Accelerated Discord Auto-Compressor & `CF_HDROP` Clipboard (`src/mp4_trim.rs`, `src/discord_compress.rs`)**: Pure-Rust ISO BMFF reader + FastStart writer (supporting 0/1/2/3 audio tracks + YouTube/EDL chapter export) and Media Foundation `IMFSourceReader` → **GPU `ID3D11VideoProcessor` NV12 downscaler** (automatic fallback to stride-aware bilinear CPU scaler on headless VMs) → HW/SW H.264 `IMFSinkWriter` Discord 10/20 MiB auto-compressor (`1.15–1.31 s` on 1440p60 HEVC) running exclusively inside `--settings` UI (zero daemon overhead, zero FFmpeg), copying finished files directly to the Windows clipboard (`CF_HDROP`) for instant `Ctrl+V` into Discord/Explorer.

---

## 6. Anti-Cheat-Safe Read-Only API Boundary

ReplayRS is deliberately designed to avoid every behavior flagged by kernel-level competitive anti-cheat systems (Vanguard, Ricochet, Easy Anti-Cheat, BattlEye):

- **Display Capture**: Uses standard Windows compositor APIs (`DXGI Desktop Duplication` / `Windows Graphics Capture`). Never injects overlay DLLs or hooks `Present()` / `SwapChain` inside game processes.
- **Audio Capture**: Uses standard user-mode `WASAPI` loopback and microphone capture.
- **Per-App Folder & Window Discovery (`src/app_detect.rs`, `src/devices.rs`)**: Queries window metadata via `GetForegroundWindow`, `GetWindowTextW`, `GetWindowThreadProcessId`, and `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, ...)` → `QueryFullProcessImageNameW`. When kernel anti-cheat blocks `OpenProcess`, ReplayRS falls back to read-only, handle-less `NtQuerySystemInformation(SystemProcessIdInformation = 88)` (resolving executable names such as `TslGame.exe` without opening any process handle) and finally window-title or `"Desktop"` fallback. Never requests `PROCESS_VM_READ`, `PROCESS_VM_WRITE`, or debugging privileges.
- **Zero Telemetry & Optional WinHTTP-Only Updates (`src/updater.rs`)**: Zero analytics, tracking, or third-party HTTP/crypto crates. The only optional network request is checking/downloading official GitHub Releases via native Windows `WinHTTP` (TLS 1.3, HTTPS-only redirects) with fail-closed streaming FIPS-180-4 SHA-256 verification against `SHA256SUMS.txt`—disable **"Automatically check for updates"** in Settings for 100% offline operation.

---

## 7. Design System & Visual Identity

ReplayRS follows **Apple HIG Dark Neutral × Fluent Design 2 (Dark) × Linear Dark Minimal × Bento Grid**.

### Color Tokens (`src/ui.rs`)

| Token | Hex | Role |
| --- | --- | --- |
| `BG_CANVAS` / `BG_SIDEBAR` | `#131316` / `#18181C` | Window canvas & left navigation rail |
| `BG_CARD` / `BG_CONTROL` | `#1D1D22` / `#26262C` | Bento cards & interactive controls (Hover: `#303038`) |
| `BORDER_HAIRLINE` / `BORDER_STRONG` | `#2A2A31` / `#3E3E48` | 1px subtle dividers & active strokes |
| `TEXT_PRIMARY` / `SECONDARY` / `MUTED` | `#F5F5F7` / `#A1A1AA` / `#71717A` | Typography hierarchy |
| `ACCENT_BLUE` | `#0A84FF` | Primary accent (macOS System Blue) |
| `ACCENT_RED` | `#FF453A` | Recording indicator & errors only (macOS System Red) |
| `ACCENT_GREEN` | `#30D158` | Active / healthy / success states |
| `ACCENT_AMBER` | `#FF9F0A` | Paused / warning / fallback notices |

### Procedural Brand & 3-State Tray Icons (`src/brand_icon.rs`)

All icons (`.ico`, titlebar, sidebar, and DPI-aware 3-state tray icons) are generated procedurally in Rust via a supersampled SDF squircle renderer (`superellipse n = 4.6`, 4×4 SSAA for `<= 32 px` tray sizes / 3×3 SSAA for larger icons) with optical stroke compensation for small 16–24 px taskbar icons and zero external raster assets.

---

## 8. Source Module Map (`src/*.rs`)

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | Entry point, Per-Monitor V2 DPI setup, CLI flags (`--settings`, `--compat-report`, `--test-*`, `--gen-icons`), non-ignored headless WARP+CPU-MFT CI E2E test, and 13 `#[ignore]` live E2E tests (12 HW + 1 WinHTTP) |
| `src/engine.rs` | Top-level `ReplayEngine`, frame pacing loop, pause/resume clock compensation, `IDXGIDevice3::Trim()` idle management, auto-recovery, and `LiveRecordingHandle` |
| `src/rt_prio.rs` | Windows 11 EcoQoS opt-out (`ProcessPowerThrottling StateMask=0`), RAII MMCSS (`Pro Audio` / `Capture`) thread priority guards, and opt-in mild `+1` `IDXGIDevice::SetGPUThreadPriority` |
| `src/capture.rs` | DXGI Desktop Duplication (strict `capture_cursor` `LastPresentTime==0` gating), HDR `DuplicateOutput1`, D3D11 VideoProcessor NV12 conversion (6–8 pool), `CapturePoll::PoolExhausted`, `reuse_last_nv12()`, `Trim()`, `SlotLease` |
| `src/wgc_capture.rs` | Windows Graphics Capture (Window & Monitor fallback), 2-slot frame pool, HDR fp16, `Trim()`, minimized deferral, exponential backoff, dynamic resize & post-restore re-attach |
| `src/video_enc.rs` | Async HW & Sync SW Media Foundation MFT encoder (3–5 queue), BT.709 input/output color parity, `MftWatchdog` hang monitor, `ICodecAPI::IsModifiable` hygiene, AMD CBR cap, `Speed`/`Balanced` preset, optional `DPB=1`, `TrackedSlotReleaser`, parameter-set re-injection, fault recovery |
| `src/ring_buffer.rs` | Chunked slab (`SlabPool` / `PacketBytes` `Arc<SlabChunk>`) zero-copy RAM ring buffer, O(1) GOP trimming, O(log N) snapshots, live recording tap, 32-bit 768 MiB & 64-bit 3 GiB ceilings |
| `src/audio.rs` | Event-driven WASAPI loopback & mic capture, lock-free `SpscAudioRing`, 24-tick min-queue-depth PLL, discontinuity counter, rational AAC PTS, `IMMNotificationClient` switching, resampler & downmix |
| `crates/replayrs-core` | Pure-Rust OS-independent workspace crate housing `SpscAudioRing` (`NonNull<i16>`), `SlabPool` (`Arc<SlabChunk>` + `PacketBytes`), and `MicDspChain` (80 Hz HPF + Noise Gate + Compressor + Limiter), verified under Linux CI + Miri |
| `src/hybrid_mp4.rs` | Pure-Rust crash-resilient Hybrid MP4 live recorder (1 s GOP `moof+mdat` flush, ms-level zero-copy progressive Soft-Remux with `co64` & chapter tracks) and in-place `repair_hybrid_mp4()` crash recovery |
| `src/mp4_trim.rs` | Pure-Rust 1-second GOP lossless FastStart MP4 trimmer (no FFmpeg, zero daemon overhead) and Win32 `CF_HDROP` clipboard file copy |
| `src/discord_compress.rs` | Isolated `--settings` UI 1-click Discord 10/20 MiB auto-compressor (`IMFSourceReader` + smart budget planner + GPU `ID3D11VideoProcessor` NV12 scaler w/ CPU bilinear fallback + HW/SW H.264 `IMFSinkWriter` + FastStart + VBR-overshoot retry) |
| `src/mp4_fast.rs` | Pure-Rust 1-pass Native FastStart ISO BMFF MP4 muxer (SSE2/SWAR Annex-B scanner, `avcC`/`hvcC`/`av1C`, `colr`, `pasp`, guarded `esds`, CFR `stts=1`, `co64`, `edts`/`elst`, 4 MiB `BufWriter`, `set_len`) |
| `src/muxer.rs` | Replay snapshot dispatcher (`mp4_fast` primary + `IMFSinkWriter` fallback), zero-reencode live streaming MP4 muxer (`SendStreamTick` Finalize guard), free disk check, FastStart relocator |
| `src/app_detect.rs` | Foreground/target app friendly-name detection with handle-less `NtQuerySystemInformation(88)` fallback and safe Windows folder/filename sanitization |
| `src/devices.rs` | Enumeration of DXGI monitors, capturable windows (including minimized fullscreen & virtual desktops), unified target matching, and WASAPI audio endpoints |
| `src/region_select.rs` | Multi-monitor virtual-screen interactive drag-to-select overlay for Region capture |
| `src/config.rs` | `AppConfig` schema (`EncoderQualityPreset`, `low_vram_dpb`, `gpu_priority_boost`, `quick_save_*`, `auto_pause_on_battery`), defaults, sanitization, `requires_engine_restart`, atomic TOML persistence, portable mode, autostart, legacy migration |
| `src/compat.rs` | `RtlGetVersion` OS probe, `is_current_process_elevated()` UIPI check, MPO registry & Windows N Media Feature Pack probes, DXGI GPU & HDR enumeration, Media Foundation MFT encoder matrix, disk free check, formatted compatibility reports |
| `src/telemetry.rs` | Lock-free sequence-locked Windows Shared Memory (`Local\ReplayRS_Telemetry_V4`, current-user SDDL DACL, finite bounds) for live metrics & stereo VU peaks |
| `src/diag.rs` | Panic hook and UTF-8 char-boundary-safe rotating `diagnostic.log` (512 KB cap) |
| `src/tray.rs` | Background daemon window, EcoQoS opt-out, WTS lock/unlock & suspend/battery power lifecycle, dedicated `hotkey_listener` thread (`HWND_MESSAGE`) with fast direct `PacketBytes` (`Arc<SlabChunk>`) snapshot & Quick Save trigger, DPI-aware 3-state tray icon, context menu, IPC dispatch |
| `src/ui.rs` | Isolated `eframe`/`egui` 7-page settings UI (Overview Bento Grid + Basic/Advanced), `Speed`/`Balanced`, `DPB=1`, opt-in GPU priority, `Ctrl+K` search, VU meters, recent clips, logs, updater |
| `src/updater.rs` | Zero-dependency native Windows WinHTTP TLS 1.3 GitHub Releases updater with O(N) JSON parser (UTF-16 surrogates), path-traversal guards, and fail-closed streaming FIPS-180-4 SHA-256 verification |
| `src/overlay.rs` | Software Direct2D/DirectWrite (`D2D1_RENDER_TARGET_TYPE_SOFTWARE`) Acrylic glassmorphism HUD toast and `● REC` live pill with explicit COM drop cleanup, Per-Monitor DPI, `rcWork` clamp, and `WDA_EXCLUDEFROMCAPTURE` |
| `src/brand_icon.rs` | Procedural supersampled (4×4 `<= 32px` / 3×3 `> 32px`) SDF squircle brand & 3-state tray icon renderer (`.ico` / PNG / `HICON` generation) |
| `src/sound.rs` | 12 built-in synthesized 48 kHz stereo PCM presets + unlimited custom audio sounds (pure-Rust WAV decoder & Windows Media Foundation `IMFSourceReader` fallback, 12 s cap, 16-entry LRU cache, portable relative paths) + 9 per-event trigger timings via `PlaySoundW` |
| `src/i18n.rs` | 4-language (`JA` / `EN` / `ZH-CN` / `KO`) localization tables, OS language auto-detection, and per-locale DirectWrite/GDI font mapping |

# ReplayRS Architecture & Module Reference

This document details the internal architecture, zero-copy synchronization mechanisms, IPC design, and responsibilities of all 24 Rust source modules in `ReplayRS v2.2.0`.

---

## 1. Process Isolation Model

ReplayRS splits responsibilities across two separate OS processes compiled into the single `ReplayRS.exe` binary:

1. **Background Daemon (`ReplayRS.exe`)**
   - Owns the Win32 message-only / hidden daemon window (`ReplayRS_DaemonWindowClass`), DPI-aware 3-state system tray icon, global hotkeys (`RegisterHotKey`), and `ReplayEngine`.
   - When the settings UI is closed, **zero `egui` / OpenGL / font-atlas resources exist in memory**, keeping daemon CPU at ~`0.214%` total (`3.42%` of 1 core) and idle disk writes at `0 ops / 0 B`.
2. **Settings UI Child Process (`ReplayRS.exe --settings`)**
   - Single-instance guarded via `Local\ReplayRS_SettingsUI_SingleInstance`.
   - Built with `eframe`/`egui` (glow backend) + Windows 11 DWM dark titlebar/border/rounded corner styling and `WDA_EXCLUDEFROMCAPTURE` support.
   - Communicates with the daemon through:
     - **Win32 IPC Messages (`WM_APP + *`)**: `WM_RELOAD_CONFIG`, `WM_SAVE_REPLAY_IPC`, `WM_TOGGLE_RECORD_IPC`, `WM_TOGGLE_PAUSE_IPC`, `WM_TEST_OVERLAY_IPC`, `WM_REDETECT_DEVICES_IPC`, etc.
     - **Lock-Free Shared Memory (`Local\ReplayRS_Telemetry_V3`, `magic = 0x5250_5253`)**: Sequence-locked telemetry snapshot + real-time L/R stereo audio peak levels + UI heartbeat timestamp.

---

## 2. Zero-Copy Video Pipeline

```text
DXGI OutputDuplication / WGC FramePool
  │ (GPU Texture: BGRA8 / HDR scRGB fp16 / 10-bit PQ)
  ▼
D3D11 VideoProcessor (GPU-side crop, aspect-fit scale, AutoProcessing=false, HDR→SDR BT.709 Studio NV12)
  │ Writes into adaptive NV12 GPU Pool (12 slots @ <=60fps, 16 slots @ >60fps)
  │ Acquires `SlotLease` (Arc<AtomicU32> active-reader count)
  ▼
HardwareVideoEncoder Worker Thread (`video_enc`, MMCSS `Capture` + GPU Priority)
  │ Wraps GPU surface via `MFCreateDXGISurfaceBuffer` + `MFCreateTrackedSample`
  │ Registers lock-free `TrackedSlotReleaser` (`IMFAsyncCallback`)
  ▼
Async Hardware MFT (AMD AMF / NVIDIA NVENC / Intel QSV / Microsoft DX12)
  │ Releases input sample → `TrackedSlotReleaser::Invoke` decrements slot reader count
  │ Emits encoded H.264 / HEVC / AV1 Annex-B / OBU bitstreams
  ▼
ReplayRingBuffer (`Arc<[u8]>`)
```

### Key Safety & Performance Invariants
- **No GPU Surface Overwrite Races**: Every NV12 pool texture has an atomic reader counter (`Arc<AtomicU32>`). `VideoProcessorBlt` only writes to slots with `0` active readers, and Media Foundation's `IMFTrackedSample` invokes `TrackedSlotReleaser` lock-free as soon as the hardware MFT finishes reading a frame.
- **RAII Frame Guards**: `DxgiFrameGuard` guarantees `IDXGIOutputDuplication::ReleaseFrame()` and `WgcFrameGuard` guarantees `Direct3D11CaptureFrame::Close()` on every return or error path.
- **Exact Rational Frame-Grid Pacing & Safe True-Idle VFR**: `engine.rs` uses `CreateWaitableTimerExW(..., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, ...)` with rational grid PTS (`(frame_idx * 10_000_000) / fps`) locked to the pause-compensated WASAPI epoch, immediate `AcquireNextFrame(0)` retry on cursor-only DXGI presents, `AcquireNextFrame(2)` during active capture to prevent VSync near-miss duplicates, and optional Smart Idle VFR (default ON) that throttles to 2 fps keepalive only after 5.0 continuous seconds of a 100% static screen.
- **MMCSS Real-Time Scheduling & Bitstream Resilience**: `rt_prio.rs` raises capture, encode, and audio threads via MMCSS (`Capture` / `Pro Audio`) plus `IDXGIDevice::SetGPUThreadPriority`. `video_enc.rs` configures `CODECAPI_AVEncCommonQualityVsSpeed = 33`, `CODECAPI_AVEncMPVDefaultBPictureCount = 0`, `CODECAPI_AVLowLatencyMode = true`, 1.5× VBR peak headroom, a 1.0 s VBV buffer, explicit BT.709 transfer metadata, cached SPS/PPS/VPS/AV1 parameter-set re-injection on wraparound keyframes, monotonic PTS protection, and bounded `MF_E_NOTACCEPTING` fault recovery, paired with `D3D11_VIDEO_USAGE_OPTIMAL_SPEED` and `VideoProcessorSetStreamAutoProcessingMode(false)` in `capture.rs`.
- **Automatic Recovery & Exclusive Fullscreen WGC Lifecycle**: Handles `DXGI_ERROR_ACCESS_LOST`, `DXGI_ERROR_DEVICE_REMOVED`/`RESET`, `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST` (sleep/resume), WGC target window resize, minimized fullscreen deferral with exponential backoff (`250 ms → 2000 ms`), 700 ms post-restore auto-reattach, and recycled-HWND executable verification.
- **Multi-Stage Fallbacks**:
  - **Capture Backend**: `Auto` tries DXGI Desktop Duplication first, transparently falling back to `WGC Monitor` if DXGI fails (e.g., hybrid GPU laptops / Optimus / access denied).
  - **Codec Chain**: `AV1 → HEVC → H.264` when `auto_codec_fallback = true`.
  - **Software Fallback**: If hardware MFT initialization fails and `allow_software_fallback = true`, falls back to D3D11 staging NV12 readback + synchronous CPU H.264 MFT.

---

## 3. Zero-Copy RAM Ring Buffer & Live Recording Tap

- **Data Representation (`src/ring_buffer.rs`)**: Encoded video and audio packets store `data: Arc<[u8]>`.
- **O(1) Amortized Trimming**: A parallel `keyframe_pts: VecDeque<i64>` queue allows `trim_video_and_audio` to drop entire expired GOPs without linearly scanning frames while keeping the ring front aligned to a clean keyframe (IDR / AV1 Sequence Header).
- **O(log N) Zero-Copy Snapshot**: `snapshot()` binary-searches via `partition_point` to locate the latest keyframe at or before `latest_pts - target_duration`, then clones only `Arc` pointers (zero payload memcpy).
- **Zero-Extra-GPU-Cost Live Recording**: Starting manual live recording installs a bounded `SyncSender<LivePacket>` tap on the ring buffer. Every packet pushed by the already-running video/audio encoders is forwarded directly to `run_live_mp4_recording()` with zero additional GPU encode sessions.
- **32-bit x86 Address Space Protection**: On `target_pointer_width = "32"`, `ReplayRingBuffer` enforces a `768 MB` ceiling (`MAX_RING_BYTES_32BIT`) by trimming oldest GOPs, paired with `/LARGEADDRESSAWARE` (`-Wl,--large-address-aware`) emitted by `build.rs`.

---

## 4. Audio Pipeline (`src/audio.rs`)

- **Event-Driven WASAPI + MMCSS `Pro Audio`**: System loopback (`AUDCLNT_STREAMFLAGS_LOOPBACK`) and microphone capture run in dedicated `Pro Audio` MMCSS threads synchronized with Win32 events + high-res timers.
- **AAC-Aligned Chunking & Adaptive Clock-Drift PLL**: Processes `2048` stereo frames (`42.667 ms` @ 48 kHz = exact `2×` AAC-LC 1024-frame blocks) using a 40 ms target cushion with a `[24 ms .. 65 ms]` zero-float deadband. Outside the deadband, a gentle ±1–6 frame linear micro-resampler tracks ±1,000–2,930 ppm USB DAC / headset clock drift continuously without dropping `primed`, paired with ≤12-frame seamless micro-stretch, 32-frame de-click fade, and synchronous `AacEncoder` startup.
- **Hot-Switching**: `EndpointChangeNotifier` (`IMMNotificationClient`) listens for `OnDefaultDeviceChanged`, `OnDeviceRemoved`, and `OnDeviceStateChanged` to reopen streams automatically when the user switches headphones/speakers.
- **3-Tier Format Negotiation**:
  1. Event-driven WASAPI with `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` (48 kHz stereo PCM16).
  2. Polling fallback if event callback is rejected by the driver.
  3. **Universal Native Fallback**: Opens device at native `GetMixFormat()`, then runs `NativeResamplerState` (phase-continuous linear resampler across buffer boundaries) + multichannel (5.1 / 7.1) stereo downmix in pure Rust.

---

## 5. 1-Pass Native FastStart MP4 Muxer (`src/mp4_fast.rs`, `src/muxer.rs`)

- **Replay Snapshot Primary Path (`src/mp4_fast.rs`)**: Pure-Rust single-pass ISO BMFF muxer that indexes H.264 / HEVC Annex-B NALs via SSE2/SWAR scanning (or AV1 OBU bitstreams), builds exact `avcC` / `hvcC` / `av1C` + `edts`/`elst` + `stts` + `co64` tables in memory, pre-allocates the output file via `file.set_len`, and streams `ftyp` + `moov` (Web/SNS FastStart) + 1-second interleaved `mdat` through a 4 MiB `BufWriter` in a single sequential pass (`~414 ms` for a `1.35 GiB` 360 s clip, ~10× faster than two-pass muxing).
- **Live Recording & Seamless Fallback (`src/muxer.rs`)**: Uses Media Foundation `IMFSinkWriter` (`MF_READWRITE_DISABLE_CONVERTERS`) for zero-reencode streaming live recording (with post-close FastStart `moov`/`stco`/`co64` relocation) and as an automatic fallback if a snapshot ever contains an unsupported bitstream layout.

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
| `src/main.rs` | Entry point, Per-Monitor V2 DPI setup, CLI flags (`--settings`, `--compat-report`, `--test-*`, `--gen-icons`), and 9 `#[ignore]` HW E2E tests |
| `src/engine.rs` | Top-level `ReplayEngine`, frame pacing loop, pause/resume clock compensation, auto-recovery, and `LiveRecordingHandle` |
| `src/rt_prio.rs` | RAII MMCSS (`AvSetMmThreadCharacteristicsW` `Pro Audio` / `Capture`) real-time thread priority guards & `IDXGIDevice::SetGPUThreadPriority` |
| `src/capture.rs` | DXGI Desktop Duplication (cursor-only fast retry), HDR `DuplicateOutput1`, D3D11 VideoProcessor NV12 conversion (12–16 pool), `SlotLease`, and `CaptureSource` abstraction |
| `src/wgc_capture.rs` | Windows Graphics Capture (Window & Monitor fallback), 3-slot frame pool, HDR fp16, minimized deferral, exponential backoff, dynamic resize & post-restore re-attach |
| `src/video_enc.rs` | Async HW & Sync SW Media Foundation MFT encoder lifecycle, vendor scoring, codec fallback, `TrackedSlotReleaser`, cached parameter-set re-injection, monotonic PTS & fault recovery |
| `src/ring_buffer.rs` | `Arc<[u8]>` zero-copy RAM ring buffer, O(1) GOP trimming, O(log N) snapshots, live recording tap, 32-bit 768 MB ceiling |
| `src/audio.rs` | Event-driven WASAPI loopback & mic capture, adaptive 40 ms clock-drift PLL, `IMMNotificationClient` switching, stateful resampler & surround downmix, AAC-LC MFT encoder |
| `src/mp4_fast.rs` | Pure-Rust 1-pass Native FastStart ISO BMFF MP4 muxer (SSE2/SWAR Annex-B scanner, `avcC`/`hvcC`/`av1C`, `co64`, `edts`/`elst`, 4 MiB `BufWriter`, `set_len` pre-sizing) |
| `src/muxer.rs` | Replay snapshot dispatcher (`mp4_fast` primary + `IMFSinkWriter` fallback), zero-reencode live streaming MP4 muxer, free disk check, and FastStart relocator |
| `src/app_detect.rs` | Foreground/target app friendly-name detection with handle-less `NtQuerySystemInformation(88)` fallback and safe Windows folder/filename sanitization |
| `src/devices.rs` | Enumeration of DXGI monitors, capturable windows (including minimized fullscreen & virtual desktops), unified target matching, and WASAPI audio endpoints |
| `src/region_select.rs` | Multi-monitor virtual-screen interactive drag-to-select overlay for Region capture |
| `src/config.rs` | `AppConfig` schema, defaults, sanitization, `requires_engine_restart`, atomic TOML persistence, portable mode, autostart registry, legacy `AmdReplayRS` migration |
| `src/compat.rs` | `RtlGetVersion` OS probe, DXGI GPU & HDR enumeration, Media Foundation MFT encoder matrix, disk free check, formatted compatibility reports |
| `src/telemetry.rs` | Lock-free sequence-locked Windows Shared Memory (`Local\ReplayRS_Telemetry_V3`) for live metrics & stereo VU peaks |
| `src/diag.rs` | Panic hook and UTF-8 char-boundary-safe rotating `diagnostic.log` (512 KB cap) |
| `src/tray.rs` | Background daemon window, DPI-aware 3-state tray icon, `TaskbarCreated` recovery, self-heal, global hotkeys, context menu, IPC dispatch |
| `src/ui.rs` | Isolated `eframe`/`egui` 7-page settings UI (Overview Bento Grid + Basic/Advanced), `Ctrl+K`/`Ctrl+F` search, VU meters, recent clips, log viewer, version & update controls |
| `src/updater.rs` | Zero-dependency native Windows WinHTTP TLS 1.3 GitHub Releases updater with O(N) JSON parser (UTF-16 surrogates), path-traversal guards, and fail-closed streaming FIPS-180-4 SHA-256 verification |
| `src/overlay.rs` | Direct2D/DirectWrite Acrylic glassmorphism HUD toast and `● REC` live pill with Per-Monitor DPI, `rcWork` clamp, and `WDA_EXCLUDEFROMCAPTURE` |
| `src/brand_icon.rs` | Procedural supersampled (4×4 `<= 32px` / 3×3 `> 32px`) SDF squircle brand & 3-state tray icon renderer (`.ico` / PNG / `HICON` generation) |
| `src/sound.rs` | Procedural 48 kHz stereo PCM audio feedback ("Velvet Double Tap", live-rec tap, error tone) via `PlaySoundW` |
| `src/i18n.rs` | 4-language (`JA` / `EN` / `ZH-CN` / `KO`) localization tables, OS language auto-detection, and per-locale DirectWrite/GDI font mapping |

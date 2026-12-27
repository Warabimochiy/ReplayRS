# Changelog

All notable changes to **ReplayRS** are documented in this file.

## [2.4.1] - 2026-12-27

Post-release audit hardening, fatal bug fixes, and CPU/UI polish release on top of `v2.4.0`.

### Critical Bug Fixes
- **Discord 10/20 MiB Compressor — Fixed Windows AAC MFT `0xC00D36B4` Crash on Long Clips (`>146 s`) & Overshoot Retry (`src/discord_compress.rs`)**:
  - Microsoft's built-in Windows AAC Encoder MFT supports `96/128/160/192 kbps` at 48 kHz stereo and rejects `64 kbps` stereo with `MF_E_INVALIDMEDIATYPE (0xC00D36B4)` (which previously crashed every 10 MiB clip longer than ~2m 26s and every CBR overshoot retry).
  - Updated `DiscordCompressPlan` to switch cleanly to **64 kbps mono (`1 ch`, verified `Ok(())` on Windows AAC MFT)** for low-budget long clips and retries (with automatic Rust stereo-to-mono PCM fold fallback if a decoder rejects 1-ch PCM), lowered the video bitrate floor to `64 kbps` (`48 kbps` on retry) + `15–20 fps / 240p` for very long clips, and made retry return an explicit actionable error if a clip physically cannot fit inside the hard MiB ceiling.
  - Fixed source dimension resolution so 1080p clips whose SPS reports macroblock-aligned `1088px` crop cleanly to display `1080px` while small clips (`640×360`) without MP4 summary metadata are never inflated to `1280×720`.
  - Added `IMF2DBuffer2::Lock2DSize` buffer-length bounds checks before NV12 slice reads and explicit `Unmap` + `Err` fallback in `D3d11Nv12Scaler::scale_nv12` on null/invalid `Map()` pitches.
- **Process Loopback — Eliminated 1 Hz Reconnect Storm on Activation Failure + Pre-24H2 Zero-Packet Silence Guard (`src/audio.rs`)**:
  - Tracked `failed_pl_pid` when `ActivateAudioInterfaceAsync` or `Initialize()` fails for a target process so fallback to standard system loopback stays completely stable instead of tearing down and reopening WASAPI every 1.0 second.
  - Switched pre-24H2 OBS #8064 silent session recycling to track `last_non_silent_at: Instant` so recycling triggers cleanly during BOTH `AUDCLNT_BUFFERFLAGS_SILENT` packets AND zero-packet (`GetNextPacketSize() == 0`) idle silence.
  - Improved multi-process Electron/Chromium root selection (`select_root_process_pid`) to pick the root with the largest matching descendant subtree (preventing attachment to a stray singleton crashpad/updater process over the real Discord/Spotify root).
  - Replaced mismatched 20 ms-vs-31.25 ms `IncludeProcess` waiting zero-pushes with a clean 500 ms wait leaving the SPSC ring naturally silent (zero drift, 25× fewer wakeups, 2× faster launch pickup).
- **Multi-Device RawInput Gamepad Isolation & Power State Hardening (`src/tray.rs`)**:
  - Keyed `GamepadChordTracker` hold state per HID device handle (`chord_held_by_dev: HashMap<usize, bool>`) so a second idle HID gamepad, flight stick, or analog keyboard can never reset hold state while holding a chord on Controller A, and replaced the 256-byte fixed stack report buffer with a reusable `Vec<u8>` up to 4 KiB.
  - Fixed `PBT_APMRESUME*` to include `auto_paused_for_privacy` alongside `auto_paused_for_lock` so waking onto DC battery from a privacy-paused state latches `auto_paused_for_battery` cleanly.
  - Added dedicated 4-language localized toast title (`ov_title_profile_changed`) when Per-App Auto Profiles switch instead of reusing `"Capture Target Changed"`.
- **Settings UI Layout Fixes, Full-App Consolidation & Responsive `860 px` Polish (`src/ui.rs`, `src/i18n.rs`, `src/muxer.rs`)**:
  - **Fixed Recent Saved Clips Row Overlap & Grouped Secondary Actions**: Replaced the crowded button row with a clean 2-row per-clip card layout (Row 1: bounded App pill + deduplicated display filename with full hover path + right-aligned timestamp & file size; Row 2: only **4 clean buttons** — **Play**, **Tools (`編集・共有`)** dropdown menu grouping **Trim Last 30s**, **Discord 10/20 MB Compress**, **Copy Clip File**, **Copy Chapters (YouTube)**, and **Export `.edl` Markers**, **Folder**, and **Delete**) — zero clutter or collisions at any width.
  - **Natural Per-App Folder & Filename Naming (`src/muxer.rs`, `src/ui.rs`)**: Eliminated redundant app-name repetition inside per-app subfolders so new clips save as `VALORANT\Replay_YYYY-MM-DD_HH-MM-SS.mp4` and live recordings as `VALORANT\Recording_YYYY-MM-DD_HH-MM-SS.mp4` (respecting custom `filename_prefix`), while existing clips on disk (e.g. `VALORANT\VALORANT_...`, `unknown\unknown_replay_...`, `Street Fighter 6\StreetFighter6_...`) automatically display without the redundant prefix in Recent Saved Clips (full path preserved on hover).
  - **Fixed Windows Japanese / CJK IME `Tab` / `Enter` / `Escape` Conversion (`src/ui.rs`)**: Added `raw_input_hook` `VK_PROCESSKEY` IME event filtering with `ime_composing` tracking, `.lock_focus(true)` on all singleline `TextEdit` widgets, `.return_key(None)` on the Search Bar, and popup/IME-guarded `Escape` clearing — fixing `Tab` candidate conversion, post-commit next-word predictions, `Enter` commit focus loss, and `Escape` preedit cancellation in the Search Bar and all text fields.
  - **Fixed 3-Track Audio & Tile Selector Overflow**: Replaced fixed-height non-wrapping tiles with `selectable_tile_row` and `codec_tile_row` featuring dynamic uniform row height (accounting for icon/line-spacing slack so text never clips vertically), explicit `TextWrapMode::Wrap`, clip rects, and balanced 4-language labels — verified zero horizontal overflow at minimum `860 px` window width across `JA` / `EN` / `ZH-CN` / `KO`.
  - **Full-App UI Consolidation**: Relocated **Audio Track Architecture (1/2/3-Track) & AAC Bitrate** directly onto **Audio & Mixer** so all audio settings live in one page; consolidated **Resolution/FPS & Replay Buffer** on Capture; consolidated **Language, Startup & Power** and upgraded **Per-App Auto Profiles** into localized 2-line sub-cards; compacted Hotkeys & Save Destination; made all `setting_row` ComboBoxes/TextEdits, `summary_kv_row`s, `Ctrl+K` Search Results cards, Update/Discord banners, stereo meters, footer toasts, and diagnostic status/log headers responsive at `860 px`.
  - Handled `TryRecvError::Disconnected` and thread-spawn errors on background Discord compression jobs so the UI can never permanently lock out Discord buttons, extended the Mic Noise Gate slider to `-80 (Off) .. -18 dBFS`, and wired CMX 3600 **EDL** export next to **Chapters**.
- **Notification Sound Expansion — 12 Built-in Presets, Unlimited Custom Sounds & 9 Event Timings (`src/sound.rs`, `src/config.rs`, `src/tray.rs`, `src/ui.rs`, `src/i18n.rs`)**:
  - Added **12 built-in synthesized 48 kHz stereo notification sounds**: *Velvet Double Tap*, *Velvet Single*, *Crystal Chime*, *Glass Ping*, *Soft Marimba*, *Camera Shutter*, *Minimal Pop*, *Retro Arcade*, *Cyber Pulse*, *Warm Chord*, *Soft Descend*, and *Error Alert*.
  - Added **Unlimited Custom Notification Sounds** (`custom_sounds: Vec<CustomSoundEntry>` with no count cap): multi-file picker supporting `WAV / MP3 / M4A / AAC / FLAC / WMA / OGG` (zero-COM pure-Rust WAV decoder for 8/16/24/32-bit PCM & 32/64-bit IEEE float including `data`-before-`fmt ` RIFF ordering, 32-bit x86 chunk-advance overflow protection, 32 MiB pure-Rust RAM guard, and strict format validation + Windows Media Foundation `IMFSourceReader` fallback with Unicode/special-char path support, 12 s safety cap, bounded 16-entry LRU cache, async generation-guarded playback, and Windows case-insensitive portable relative path resolution), inline display-name editing (with filename-stem fallback), cached missing-file badge (zero per-frame disk I/O), and instant preview.
  - Added **9 individually toggleable & assignable notification trigger timings** (`sound_events`): **Replay Saved**, **Recording Started**, **Recording Saved**, **Bookmark Added**, **Buffer Paused**, **Buffer Resumed**, **Compress / Trim Done**, **App Profile Switched**, and **On Error** (including async reload init failure and non-swallowing priority when disabled privacy-pause coincides with profile switch) — all applied live with zero engine restart.

### Performance & DSP Optimizations
- **~50% Lower RNNoise CPU on Mono Mics (`src/audio.rs`)**: Added automatic mono detection (`L == R`) in `RnnoiseStereoProcessor` to run a single neural network pass mirrored to both channels (eliminating L/R stereo gain drift on standard mono mics while seamlessly engaging dual-channel mode on true stereo mics).
- **Subnormal Hygiene (`crates/replayrs-core/src/mic_dsp.rs`)**: Flushed `< 1e-25` denormals in `gate_env` / `comp_env` and sanitized trailing odd-length samples.
- **Expanded Verification**: `96/96` workspace unit + headless CPU-MFT CI E2E + full 7-page × 4-locale × all-mode + search/banner/popup `860 px` UI layout + IME `Tab`/`Enter`/`Escape` simulation + WAV/Media Foundation sound decoder tests on BOTH x64 & x86 + `13/13` live RX 9070 XT E2E tests + Linux Miri & Clippy (`-D warnings`).

## [2.4.0] - 2026-12-27

Next-generation reliability, crash-resilience, long-running memory hygiene, zero-daemon-overhead clip workflow, and Miri/SLSA supply-chain hardening release.

### Crash-Resilient Live Recording & Zero-Daemon-Overhead Clip Tools
- **Pure-Rust Hybrid MP4 Live Recording (`src/hybrid_mp4.rs`, `src/muxer.rs`)**:
  - Replaced progressive `IMFSinkWriter` as the primary manual live recording (`Ctrl+Alt+F9`) writer with a Pure-Rust OBS-style **Hybrid MP4** (`[ftyp][free(16)][init moov (mvex/trex)][moof+mdat]...`) that flushes every 1-second GOP fragment sequentially to disk so BSOD, GPU driver crash, or power loss never destroys an active recording.
  - On clean stop, completes via millisecond **zero-copy progressive Soft-Remux** (appending progressive `moov` with `co64` >4 GiB safety at EOF and overwriting the leading 16-byte `free` box with a 64-bit `mdat` header covering all fragments — zero multi-GB file copy, full Explorer / Premiere / Resolve / Discord / FFmpeg compatibility, ISO 2-track `System Audio` / `Microphone` labels preserved).
  - Added in-place **`repair_hybrid_mp4()`** crash recovery tool exposed in **Settings → Diagnostics → Repair Unfinished MP4** (trims partial trailing crash debris, preserves `tfdt`-derived audio start offsets and inter-fragment gaps—including post-safety-flush video VFR gaps—for A/V sync, and atomically rolls back partially corrupted trailing fragments during validation before patching the leading `free` box). Verified with real HW HEVC+AAC crash truncation + `ffmpeg -v error` + `IMFSourceReader`.
- **Pure-Rust 1-Second GOP Lossless Fast Trimmer, GPU-Accelerated 1-Click Discord 10/20 MiB Auto-Compression & Clipboard Copy (`src/mp4_trim.rs`, `src/discord_compress.rs`, `src/ui.rs`, `src/i18n.rs`)**:
  - Runs exclusively inside the isolated `--settings` UI process (**zero daemon overhead, zero external FFmpeg**): parses any progressive MP4 (`stco`/`co64`, FastStart or EOF `moov`, H.264/HEVC/AV1, 0/1/2/3 AAC tracks), preserves B-frame `ctts` composition offsets with strict OOB & `size64 >= 16` header bounds checks, snaps start to the preceding keyframe (`stss`), and writes a single-pass FastStart MP4.
  - Added **1-click Discord 10 MiB / 20 MiB Auto-Compression** (`src/discord_compress.rs`) using Media Foundation `IMFSourceReader` (with dynamic `MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED` macroblock-alignment refresh and safe bottom-up `pitch <= 0` `ContiguousCopyTo` guard) + smart bitrate/resolution/FPS planner (4% container safety margin -> `9.60 / 19.20 MiB` budget) + **GPU `ID3D11VideoProcessor` NV12 downscaler** (automatic fallback to stride-aware fixed-point bilinear CPU scaler on headless VMs) + HW H.264 `IMFSinkWriter` (automatic SW H.264 MFT fallback + single CBR retry on VBR overshoot) + FastStart relocation + automatic `CF_HDROP` clipboard copy (**`1440p60 → 1080p60 0.95–1.45 MiB` in `1.15–1.31 s`** on RX 9070 XT — ~2.5× faster than CPU scaling).
  - Added inline **Last 30s** lossless trim, **10MB / 20MB** Discord compress (with live progress bar & cancel button), **Chapters** (copies YouTube-ready `00:00 Start\n...` timestamps to clipboard; CMX 3600 `.edl` formatter also built in), **Copy** (`CF_HDROP` clipboard file copy for instant `Ctrl+V` paste into Discord / Explorer), and 2-step Recycle Bin **Delete** buttons to Recent Saved Clips (`Overview`), plus disabled accidental UI label text selection (`selectable_labels = false`).
- **Handle-less Process Loopback Per-App Audio Isolation / Exclusion (`src/audio.rs`, `src/config.rs`, `src/compat.rs`, `src/ui.rs`)**:
  - Implemented anti-cheat-safe, handle-less PID-only WASAPI Process Loopback (`ActivateAudioInterfaceAsync` with `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` — `IncludeProcess` / `ExcludeProcess`) using `CreateToolhelp32Snapshot` root process-tree resolution (covering full multi-process Electron/Chromium trees such as `Discord.exe` / `Spotify.exe` without ever calling `OpenProcess`).
  - Officially verified live on **Windows 11 24H2+ (Build 26300)**; includes pre-24H2 (`20348..26100`) OBS #8064 UI warning + silent-period / discontinuity session recreation guard, silence fill while waiting for an included app, dynamic switch when an excluded app launches/exits, and clean auto-fallback to standard system loopback on unsupported OS builds.
- **Pure-Rust Real-Time Mic DSP + Optional Pure-Rust RNNoise (`nnnoiseless`) & 3-Track MP4 Support (`crates/replayrs-core/src/mic_dsp.rs`, `src/audio.rs`, `src/ring_buffer.rs`, `src/mp4_fast.rs`, `src/hybrid_mp4.rs`, `src/muxer.rs`, `src/ui.rs`)**:
  - Added opt-in pure-Rust 48 kHz microphone DSP chain (**80 Hz 2nd-order Butterworth HPF** + **hysteresis Noise Gate with 150 ms grace/hold period** + **soft-knee vocal compressor** + **-1.0 dBFS peak limiter**, configurable gate threshold `-60..-18 dBFS`), verified under Linux CI + Miri with zero heap allocations on the audio hot path.
  - Added opt-in **Pure-Rust AI Noise Suppression (`nnnoiseless` RNNoise)** positioned cleanly between the 80 Hz HPF and Noise Gate/Dynamics — instantiated **only when enabled** (`0 KB` RAM / `0%` CPU when off; `+1.25 MB` x64 / `+0.60 MB` x86 stripped binary delta, zero C deps / zero `VCRUNTIME140.dll`).
  - Added **3-Track ISO MP4 Mode (`AudioTrackMode::MixedPlusSeparateThreeTracks`)** across `mp4_fast.rs`, `hybrid_mp4.rs` (including crash repair), `mp4_trim.rs`, and `muxer.rs`: **Track 1: `Mixed Audio` (`default=1` for instant Discord / Chrome / Photos playback of both game + mic)**, **Track 2: `System Audio`**, and **Track 3: `Microphone`** for NLE editing (Premiere Pro / DaVinci Resolve).
- **Secondary Quick Save, Timeline Bookmarks (MP4 Chapters), Zero-Polling RawInput Gamepad Hotkeys & Per-App Auto Profiles (`src/config.rs`, `src/ring_buffer.rs`, `src/mp4_fast.rs`, `src/hybrid_mp4.rs`, `src/tray.rs`, `src/ui.rs`)**:
  - Added optional secondary Quick Save hotkey (default `Ctrl+Alt+F10`, configurable 15/30/45/60 s) on the dedicated `hotkey_listener` thread slicing directly from the existing ring buffer with **zero extra RAM or GPU overhead**.
  - Added optional **Timeline Bookmark Hotkey** (default `Ctrl+Alt+B`) and tray menu action embedding standard QuickTime/ISO BMFF **`text` chapter tracks + video `tref/chap` references** (UTF-8 `encd` titles) into both instant replay MP4s (`mp4_fast.rs`) and live Hybrid MP4 recordings (`hybrid_mp4.rs`) — zero extra bytes emitted when unused, full 4-way hotkey conflict detection across Save / Quick Save / Record / Bookmark.
  - Added optional **Zero-Polling Background Gamepad Save Hotkey** using Win32 Raw Input (`RegisterRawInputDevices` with `RIDEV_INPUTSINK` on `usUsagePage=0x01`, `usUsage=0x05/0x04` on `hotkey_listener`) + `HidP_GetUsages` (Usage Page `0x09`) with per-device preparsed descriptor caching and 1.5 s edge-triggered chord debounce (supports Xbox / DualSense / Switch / HID controllers; completely unregistered with `RIDEV_REMOVE` when off).
  - Added optional **Per-App Auto Profiles** (`app_profiles`) driven by the 1 Hz handle-less foreground check with 3-second anti-Alt-Tab debounce — automatically switches FPS, bitrate, resolution, codec, or replay duration per game while preserving `config.toml` base settings and never interrupting active live recordings, saves, or system/privacy auto-pauses.

### Long-Running Memory, C-State, Color & Pipeline Reliability
- **Chunked Slab Ring Buffer & `crates/replayrs-core` Workspace (`crates/replayrs-core`, `src/ring_buffer.rs`, `src/video_enc.rs`, `src/audio.rs`)**:
  - Extracted OS-independent memory-critical primitives (`SpscAudioRing` `NonNull<i16>` and `SlabPool` `Arc<SlabChunk>` + `PacketBytes`) into a pure-Rust `crates/replayrs-core` crate verified on **Linux CI with Clippy and Miri** (`cargo +nightly miri test -p replayrs-core`).
  - Replaced per-packet `Arc<[u8]>` heap allocations with fixed-size reusable `Arc<SlabChunk>` slabs (`2 MiB` x64 / `1 MiB` x86) recycled via `Arc::get_mut` once ring & snapshot references drop — cutting multi-hour heap allocations by **>99%** while keeping O(1) zero-copy snapshots and adding a defensive `3 GiB` 64-bit RAM ceiling guard alongside the `768 MiB` 32-bit guard.
- **MFT Output Color Metadata Parity (`src/video_enc.rs`)**:
  - Explicitly sets BT.709 Limited color metadata (`Primaries`, `YUVMatrix`, `TransferFunction`, `NominalRange`) on **both** output and input `IMFMediaType` (with graceful fallback), eliminating VUI-to-MP4 `colr` mismatches.
- **External MFT `ProcessOutput` Hang Watchdog & TDR HRESULT Logging (`src/video_enc.rs`, `src/engine.rs`, `src/capture.rs`, `src/wgc_capture.rs`)**:
  - Added lock-free `MftWatchdog` monitored externally by `engine.rs` (triggers full pipeline rebuild after `>= 5 s` with submitted frames and zero encoded output while cleanly distinguishing genuine idle/static-screen lulls from stalls, with 3 s bounded detach on stop to prevent deadlock on wedged GPU drivers).
  - Logs exact `ID3D11Device::GetDeviceRemovedReason()` HRESULT (`DXGI_ERROR_DEVICE_HUNG`, `DEVICE_RESET`, `DRIVER_INTERNAL_ERROR`, etc.) before releasing lost devices.
- **Deep Static-Idle C-State Optimization (`src/engine.rs`)**:
  - During deep DXGI static idle (`> 5.0 s` unchanged screen with Smart Idle VFR), blocks directly inside kernel `AcquireNextFrame(40)` with an elapsed-time anti-spin guard (falling back to waitable-timer sleep if the driver returns immediately) instead of waking 60–120×/s, increasing CPU C-State residency while preserving `< 1 ms` wake-on-present.
- **Windows Power, Lock Screen, Safe Privacy Auto-Pause & Diagnostics (`src/tray.rs`, `src/config.rs`, `src/compat.rs`)**:
  - Registered `WTSRegisterSessionNotification` / `WTSUnRegisterSessionNotification` on the hidden top-level daemon window to auto-pause + `Trim()` on `WTS_SESSION_LOCK` (including latching lock over prior suspend/battery/privacy auto-pause without overriding manual user pauses) and auto-resume + reinit on `WTS_SESSION_UNLOCK`.
  - Handled `PBT_APMSUSPEND` (finalizes active Hybrid MP4 before sleep + auto-pause) and `PBT_APMPOWERSTATUSCHANGE` / wake-on-battery re-check (optional laptop **Auto-Pause on Battery Power**, `auto_pause_on_battery`).
  - Added opt-in **Safe Privacy Auto-Pause** (`privacy_auto_pause`, editable process list defaulting to password managers such as `1password`, `bitwarden`, `keepass`, `keepassxc`, etc.) using 1 Hz handle-less `NtQuerySystemInformation` foreground detection — auto-pauses buffering while sensitive apps are focused and auto-resumes cleanly while respecting manual user overrides.
  - Added **Multi-Plane Overlay (MPO)** registry status (`OverlayTestMode`) and **Windows N/KN Edition Media Feature Pack** missing detection to `--compat-report`.

### Security, Supply Chain & Distribution
- **Shared Memory SDDL DACL & NaN/Inf Fix (`src/telemetry.rs`)**: Applied an explicit current-user-SID SDDL DACL (`D:P(A;;GA;;;<sid>)(A;;GA;;;BA)(A;;GA;;;SY)`) to `Local\ReplayRS_Telemetry_V4` (version-bumped to cleanly prevent collisions with pre-v2.4.0 sections), fixed `NaN` passthrough in `read_audio_peaks()` via `is_finite()`, and validated `magic`/`version`/finite bounds on read.
- **FFI Panic Safety (`src/tray.rs`, `src/overlay.rs`, `src/video_enc.rs`, `src/audio.rs`)**: Wrapped Win32 `WndProc` and COM callback implementations in `std::panic::catch_unwind`.
- **MSIX Feature Flag, SLSA Build Provenance, Headless CI E2E & WinGet/Scoop Templates (`Cargo.toml`, `src/updater.rs`, `src/main.rs`, `packaging/`, `.github/workflows/*.yml`)**: Added `--features msix-store` to cleanly disable the self-updater for Microsoft Store MSIX packaging, added Linux Miri CI job for `replayrs-core`, added non-ignored **Headless WARP + CPU H.264 MFT Full-Pipeline CI E2E test** (`headless_cpu_mft_full_pipeline_e2e`) covering 3-track MP4 + chapters + Hybrid crash repair + lossless trim + Discord compress on GitHub Actions `windows-latest` (x64 & x86), added `packaging/winget` & `packaging/scoop` manifest templates, and added `actions/attest-build-provenance@v2` to Release CI.

### Verification
- **Unit & Headless CI E2E tests**: **`83/83` passing** (`76` root incl. `headless_cpu_mft_full_pipeline_e2e`, RNNoise, Process Loopback layout/PID lookup, RawInput Gamepad chord/lifecycle, Per-App Auto Profiles, 3-track chapter extraction + `7` `replayrs-core`) on both x64 and x86 (`0` warnings), plus `--features msix-store` check (x64 & x86) and Linux Miri/Clippy (`-D warnings`) CI on `replayrs-core`.
- **Live HW E2E (AMD RX 9070 XT + Win11 Build 26300 + `ffmpeg`/`ffprobe`, release profile)**: **`13/13` passing** (`64.42 s`) — verified `422.1 ms` (`3,268.2 MiB/s`) 1.35 GiB FastStart save, Hybrid MP4 2-track live recording (`["1,1,System Audio", "2,0,Microphone"]`, `max_gap=16.7 ms`, `gaps>25 ms=0`), real HW HEVC+AAC crash truncation → `repair_hybrid_mp4` → `trim_mp4_lossless`, live MP4 chapter markers (`ffmpeg -i` parsed `"Intro Highlight"` / `"Final Clutch 勝利"`), **live Win11 24H2+ Process Loopback (`ActivateAudioInterfaceAsync`) + 3-Track MP4 (`["1,1,Mixed Audio", "2,0,System Audio", "3,0,Microphone"]`) + Pure-Rust RNNoise**, **GPU `ID3D11VideoProcessor` 1-click Discord 10 MiB auto-compression (`0.95–1.45 MiB` 1080p60 in `1.15–1.31 s`, `ffmpeg -v error` 0 errors)**, and native HEVC/H.264/AV1 capture (`dropped=0`).
- **Release Binaries (`llvm-mingw`, zero `VCRUNTIME140.dll`)**: x64 `6.83 MB` (`7,163,904 B`), x86 `6.13 MB` (`6,430,208 B`); live `v2.4.0` daemon verified `VRAM = 93.89 MB`, `WS = 84.23 MB`, `EcoQoS ControlMask=0x5 StateMask=0x0`, `WTS` registered.
- **Intentionally Skipped / Unverified Status**: NVIDIA GeForce RTX 5070 Ti tester-verified; Intel QSV, Windows 10, physical HDR displays, and Bluetooth HFP / 5.1–7.1 surround remain honestly marked as unverified on physical hardware. Native 10-bit HDR10 (`P010`) output (no physical HDR monitor to validate), offline Ed25519 updater keys (no external offline key-signing infra; TLS 1.3 + fail-closed SHA-256 + SLSA provenance used), automated heuristic Smart Cut, DirtyRect partial copy, D3D12 encode, vendor SDKs, PGO, Opus-in-MP4, and 4:4:4 chroma were intentionally skipped as untestable, compatibility-breaking, or negative ROI.

## [2.3.0] - 2026-12-22

Comprehensive 8-item optimization audit & hardening release: **`-26.6%` dedicated VRAM** (`127.88 MB → 93.89 MB` on WQHD with 3-slot NV12 headroom), dedicated hotkey thread, sound lock-free SPSC audio ring with 22 ms offset-compensated min-queue-depth PLL & exact rational AAC PTS (`0.000 ms/hr` drift + discontinuity re-anchoring), ISO/FFmpeg-standard 2-track MP4 audio ordering (`System Audio` / `Microphone`), Windows 11 EcoQoS opt-out, cross-vendor `ICodecAPI::IsModifiable` hygiene, zero `VCRUNTIME140.dll` standalone distribution (`+crt-static`), software Direct2D HUD (`0.00 MB` VRAM leak), and **NVIDIA GeForce RTX 5070 Ti** tester verification.

### Performance, VRAM & Scheduling
- **VRAM Pool Minimization & Safe Idle Optimization (`src/capture.rs`, `src/wgc_capture.rs`, `src/video_enc.rs`, `src/engine.rs`)**:
  - Reduced the NV12 GPU surface pool (`12/16 → 6/8`), WGC `Direct3D11CaptureFramePool` count (`3 → 2`), and encoder input queue (`8 → 3` at `≤60 fps`, `5` at `>60 fps`), preserving 3 full slots of headroom for in-flight async HW MFT samples + next capture blit, checking slot availability before `CopyResource`, and counting backpressure explicitly via `CapturePoll::PoolExhausted`. Measured on Radeon RX 9070 XT (`2560×1440@60fps HEVC 30 Mbps`): dedicated VRAM dropped from **`127.88 MB` → `93.89 MB`** (**`-33.99 MB` / `-26.6%`**).
  - Strictly gated `LastPresentTime == 0` skips on `capture_cursor` (when cursor capture is OFF, skip unconditionally; when ON, skip only when `AccumulatedFrames == 0`), avoided cloning on idle (`CapturePoll::Unchanged`), reused the last NV12 frame on 500 ms keepalives, and added `IDXGIDevice3::Trim()` on pause and 5 s+ static idle.
  - Added optional **Low-VRAM Reference Pool (`DPB=1`, `low_vram_dpb`, default OFF)** (`CODECAPI_AVEncVideoMaxNumRefFrame = 1`). Verified applied on AMD RX 9070 XT (`dpb1=true(true)`); VRAM stayed flat (`88.14 MB` on the 5/7 ref. run) on AMD where the driver keeps minimal DPB within its existing slab when `BPictureCount=0`.
- **Windows 11 EcoQoS Opt-Out & High-Res Timer Hygiene (`src/rt_prio.rs`, `src/tray.rs`, `src/engine.rs`)**:
  - Opts out of Windows 11 `ProcessPowerThrottling` (`EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION`, `StateMask = 0`, Win10 fallback to `EXECUTION_SPEED` only) at daemon startup and engine start. Verified `EcoQoS opt-out active: ProcessPowerThrottling ControlMask=0x5 StateMask=0x0`.
  - Audited timer usage: zero `timeBeginPeriod(1)` calls anywhere; uses `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)` only while actively waiting.

### Instant Save, Hotkeys & MP4 Spec Compliance
- **Dedicated Hotkey Thread & Finalize Deadlock Guard (`src/tray.rs`, `src/muxer.rs`, `src/compat.rs`)**:
  - Separated global hotkeys onto a dedicated `hotkey_listener` thread owning `HWND_MESSAGE` (`ReplayRS_HotkeyWindowClass`) with clean `WM_HOTKEY_STOP` → `DestroyWindow` → `PostQuitMessage` shutdown. `trigger_fast_snapshot_save()` claims `is_saving`, captures `capture_foreground_hwnd()`, takes a zero-copy `Arc<[u8]>` snapshot with zero file I/O on the hotkey thread, and spawns `mp4_saver`. `handle_save_finished()` joins `save_worker` and drains `save_mailbox` before releasing `is_saving`, and `toggle_live_recording()` atomically claims `is_saving` via `compare_exchange` before stopping live recording to prevent concurrent save races.
  - Preserved `MF_SINK_WRITER_DISABLE_THROTTLING=1` and `MF_READWRITE_DISABLE_CONVERTERS=1`, and added `writer.SendStreamTick(idx, final_end_pts.max(0))` before `Finalize()` in `stream_live_packets_to_mp4` for any audio stream with no packets written.
  - Added `is_current_process_elevated()` UIPI elevation detection logged at daemon startup and included in `--compat-report`.
- **1-Pass FastStart MP4 Spec Audit (`src/mp4_fast.rs`)**:
  - Added `pasp` (`1:1` pixel aspect ratio) box after `colr`, guarded `build_esds()` against oversized `ASC` (`> 64` bytes fallback), preserved pure CFR `stts_entries = 1` when trailing AAC tail overshoot stays within normal packet bounds, and aligned 2-track MP4 `moov` ordering (`mp4_fast.rs` & `muxer.rs`) with the ISO/IEC 14496-12 & FFmpeg/OBS standard (`Track 1`: `"System Audio"` `flags=0x03`, `alternate_group=1`; `Track 2`: `"Microphone"` `flags=0x02`, `alternate_group=1`) so VLC, FFmpeg, Discord, Chrome, Premiere Pro, and DaVinci Resolve all play System/Game audio as default stream `0:a:0`.
  - Release 1.35 GiB (`1379.5 MiB`) save benchmark improved slightly from `414.3 ms` → **`408.7 ms` (`3,375.3 MiB/s`)**; live HEVC capture verified `ftyp` + `moov` + `mdat` + `hvcC` + `colr` + `pasp` + `esds` + `stts` (`entry_count=1`, `0.016667 s`).

### Audio Pipeline (`src/audio.rs`)
- **Lock-Free SPSC Ring Buffer**: Replaced `Arc<Mutex<VecDeque<i16>>>` with a zero-dependency, alias-free (`NonNull<i16>` raw pointer) cache-line-aligned `SpscAudioRing` (`32,768` samples = `16,384` stereo frames = `341.3 ms`).
- **Low-Bandwidth Min-Queue-Depth Drift Controller, ~0 ms A/V Sync & Rational AAC PTS**: Upgraded `AudioPopState` to a compact `22 ms` (`1056`-frame) target cushion compensated in `audio_tick_target_ns()` for ~0 ms A/V sync (priming on tick 0 without an initial 42.67 ms silence offset) with a 24-tick (`~1.024 s`) rolling minimum-queue-depth EMA controller (`[528..1536]` = `[11..32 ms]` deadband `adj = 0`), tracked `DATA_DISCONTINUITY` counts per stream (`AtomicU32`), and added exact `rational_aac_packet_timing` (`0.000 ms/hr` drift) with automatic MFT flush & `AacPtsClock` re-anchoring on `>250 ms` timeline jumps.

### Cross-Vendor `ICodecAPI` Hygiene & Controls (`src/video_enc.rs`, `src/config.rs`, `src/ui.rs`, `src/i18n.rs`)
- Added `set_codec_api_checked()` calling `ICodecAPI::IsModifiable` before every `SetValue`, consistent AMD CBR `100 Mbps` capping across `ICodecAPI`, `SetOutputType` (`MF_MT_AVG_BITRATE`), and `StreamMeta.video_bitrate_bps` (omitting `CODECAPI_AVEncCommonMaxBitRate`), **`EncoderQualityPreset` (`Speed` `33` default / `Balanced` `66`)**, optional **`low_vram_dpb`**, and opt-in mild `+1` **`gpu_priority_boost`** (default OFF) across all 4 UI languages (`JA` / `EN` / `ZH-CN` / `KO`) and `Ctrl+K` search.

### Zero-Dependency Distribution & Software HUD (`src/overlay.rs`, `.github/workflows/*.yml`, `.cargo/config.toml.example`)
- Enabled static CRT linking (`-C target-feature=+crt-static`) on Windows MSVC builds with an automated CI/Release **`dumpbin /dependents`** check guaranteeing zero `VCRUNTIME140.dll` / `MSVCP140.dll` imports (also verified on local `llvm-mingw` x64 & x86 builds via `llvm-objdump -p`).
- Switched Direct2D HUD toast and `● REC` live pill to `D2D1_RENDER_TARGET_TYPE_SOFTWARE` with explicit `drop(pill_renderer)` cleanup before window destruction (`0.00 MB` VRAM leak after toast/pill + idle/Trim).
- Audited `Cargo.toml` (`panic = "abort"` retained cleanly across x64/x86).

### Verification & Tests
- **Unit tests**: `40` → **`49` passing** on both x64 and x86 (0 warnings), including `HotkeyThread` `WM_HOTKEY_STOP` lifecycle and concurrent save/live-rec slot serialization tests.
- **Live E2E (AMD RX 9070 XT)**: **`10/10` passing** (`9` HW + `1` WinHTTP) in `40.76s` (`dropped=0`, `max_gap=16.7 ms`, `gaps>25 ms=0`, `faststart=true`, `mp4_fast=true`, plus `ffprobe`/`ffmpeg` ISO `0:a:0` 2-track verification).
- **Tester Hardware Verification**: **NVIDIA GeForce RTX 5070 Ti** tester verification completed.

## [2.2.0] - 2026-12-19

Major latency, audio-continuity, exclusive-fullscreen window capture, and real-time encoding reliability release (~**10× faster** clip saving, zero USB DAC audio skips, PUBG / anti-cheat fullscreen window discovery, and MMCSS real-time scheduling).

### Performance & Instant Save (`src/mp4_fast.rs`, `src/muxer.rs`, `src/tray.rs`)
- **1-Pass Native FastStart MP4 Muxer (`src/mp4_fast.rs`)**: Replaced the two-pass `IMFSinkWriter` + FastStart rewrite for replay snapshots with a pure-Rust single-pass ISO BMFF muxer writing `ftyp` + `moov` (FastStart) + 1-second interleaved `mdat` directly through a 4 MiB `BufWriter`, NTFS `file.set_len` pre-allocation, and SSE2/SWAR Annex-B start-code scanning.
  - Supports H.264 High Profile (`avcC`), HEVC (`hvcC`), AV1 (`av1C`), 64-bit `co64`, `edts`/`elst` audio start offsets, and mid-stream `stts` audio gap preservation, with automatic seamless fallback to `IMFSinkWriter`.
  - Measured on a **1.35 GiB / 360 s @ 30 Mbps** (21,600-frame) clip: save time dropped from **4.2–4.7 s → `414.3 ms` (`3,329.8 MiB/s`)** (**~10× faster**), eliminating multi-second save hotkey lag.
- **Zero-I/O Hotkey Path (`src/tray.rs`)**: Global save hotkey now captures only `capture_foreground_hwnd()` on the UI thread and performs process/app resolution and snapshot muxing asynchronously on the save worker.

### Audio Continuity (`src/audio.rs`)
- **Adaptive Clock-Drift PLL Controller**: Upgraded the fixed 20 ms pre-buffer to a 40 ms target cushion with a `[24 ms .. 65 ms]` zero-float deadband, ±1–6 frame linear micro-resampling outside the deadband (tracking ±1,000–2,930 ppm USB DAC / headset clock drift without dropping `primed`), ≤12-frame seamless micro-stretch, 32-frame de-click fade, and clean re-prime on genuine silence—eliminating periodic `42.67 ms` audio dropouts on USB audio devices.

### Exclusive Fullscreen & Anti-Cheat Window Capture (`src/devices.rs`, `src/app_detect.rs`, `src/wgc_capture.rs`, `src/ui.rs`, `src/tray.rs`)
- **Minimized Fullscreen & Virtual Desktop Discovery**: Window enumeration now includes Alt-Tabbed / minimized (`IsIconic`) fullscreen games (labeled `[Min]` with restored monitor bounds) and non-UWP Virtual Desktop windows (`DWM_CLOAKED_SHELL`), and raises the tray window menu limit from `12` → `32`.
- **Handle-less Anti-Cheat Process Resolution**: Added a read-only, handle-less `NtQuerySystemInformation(SystemProcessIdInformation = 88)` fallback when anti-cheat drivers (BattlEye / EAC / Vanguard) deny `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`—resolving titles such as `TslGame.exe` → `PUBG BATTLEGROUNDS` cleanly without ever opening a process handle, plus title-based fallback matching.
- **Resilient WGC Attach Lifecycle**: Added unified `matches_target_window` with recycled-HWND executable verification, deferred WGC attach while minimized, exponential backoff (`250 ms → 2000 ms`), 700 ms post-restore auto-reattach, and an Administrator elevation log hint on `0x80070005`.

### Real-Time Priority & Encoding Reliability (`src/rt_prio.rs`, `src/capture.rs`, `src/video_enc.rs`, `src/engine.rs`)
- **MMCSS & GPU Thread Priority (`src/rt_prio.rs`)**: Added RAII MMCSS (`AvSetMmThreadCharacteristicsW`) guards for `Pro Audio` and `Capture` worker threads plus `IDXGIDevice::SetGPUThreadPriority`, preventing Windows scheduler preemption under heavy CPU/GPU game load.
- **Zero-Drop Pipeline & Bitstream Hardening**: Expanded the NV12 GPU pool (`8/12 → 12/16` slots), encoder input queue (`4 → 8`), and WGC frame pool (`2 → 3`); disabled implicit D3D11 VideoProcessor auto-processing (`VideoProcessorSetStreamAutoProcessingMode(false)`); added immediate DXGI cursor-only `AcquireNextFrame(0)` retry; cached & re-injected SPS/PPS/VPS/AV1 Sequence Headers on wraparound keyframes; added monotonic PTS guard, bounded `MF_E_NOTACCEPTING` retries with automatic encoder fault recovery, explicit BT.709 transfer metadata, VBR 1.5× peak headroom, and `QualityVsSpeed = 33`.
- **Expanded Test Coverage**: Grew hardware-independent unit test suite from `20` → **`40` tests** (x64 & x86, 0 warnings) and hardware E2E suite from `6` → **`9` tests** (0 dropped frames, `max_gap = 16.7 ms`, `gaps > 25 ms = 0`, 0 `IMFSinkWriter` fallbacks).

## [2.1.1] - 2026-12-17

Comprehensive security, audio-quality, 32-bit compatibility, and UI stability hardening release.

### Security & Updater Hardening (`src/updater.rs`)
- **Fail-Closed SHA-256 Verification & Streaming Hash**: Replaced full-file double-buffered SHA-256 with a streaming FIPS-180-4 hasher (~120 B RAM, zero extra disk read), enforced exact `Content-Length` completion checks, fixed blank/comment line handling in `SHA256SUMS.txt`, and failed closed (deleting the downloaded file) if checksum retrieval or matching fails.
- **Path Traversal & Handle Lifetime Safety**: Strictly validates single-segment asset filenames, enforces `WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP` without ignoring errors, wraps WinHTTP handles in a child-first drop struct (`HttpsRequest`), fixes `explorer.exe /select` quoting via `raw_arg` for Portable ZIPs, and decodes UTF-16 surrogate pairs (emojis) in O(N) JSON string parsing.

### Audio, Capture, Muxer & UI Reliability
- **Audio Jitter Cushion & Startup Sync (`src/audio.rs`)**: Added a 20 ms stereo pre-buffer cushion (`PREBUF_CUSHION_SAMPLES`) to eliminate periodic 2.67 ms zero-fill underrun clicks between 10 ms WASAPI packets and 42.67 ms AAC chunks, and synchronized `AacEncoder::new` startup so live recordings started immediately after engine init never lose audio tracks.
- **32-bit x86 >4 GB FastStart & Idle Audio Tail (`src/muxer.rs`, `src/ring_buffer.rs`)**: Fixed potential 32-bit `usize` truncation in `stream_copy_exact` and checked `moov` box arithmetic; extended snapshot audio tail window to `600 ms` so idle VFR never trims trailing audio.
- **Pipeline, Config, Overlay & UI Polish (`src/engine.rs`, `src/video_enc.rs`, `src/config.rs`, `src/overlay.rs`, `src/tray.rs`, `src/ui.rs`)**: Detached `live_tap` cleanly on encoder recovery, fixed SW encoder fallback duration and `in_buf.Lock` error handling, guarded `NaN` volume config values and invalid `filename_prefix` characters, cached `is_portable_mode()` in `OnceLock`, replaced `TOAST_VISIBLE` flag with an atomic refcount, fixed `GetMessageW` `-1` loop check, fixed Overview update banner layout, handled disconnected UI worker channels cleanly, and cleared stale telemetry when the daemon is stopped.

## [2.1.0] - 2026-12-16

Playback smoothness overhaul + built-in version display and automatic GitHub Releases updater.

### Added
- **In-App Version Display & Automatic Updater (`src/updater.rs`)**
  - Displays the current version (`v2.1.0`) permanently in the left sidebar header and a dedicated **Version & Auto-Updates** Bento card under **Advanced → System & Diagnostics** (searchable via `Ctrl+K` across `JA` / `EN` / `ZH-CN` / `KO`).
  - Zero-dependency native **WinHTTP** TLS 1.3 client (`Win32_Networking_WinHttp`) with Windows system proxy support, strict HTTPS-only redirects, and automatic background check against GitHub Releases when Settings opens (`auto_check_updates`, default ON).
  - Sleek update banner on Overview + sidebar `↑ vX.Y.Z` badge when a newer version is available, with one-click download, live MB progress bar, pure-Rust **FIPS-180-4 SHA-256** verification against `SHA256SUMS.txt`, automatic Inno Setup installer launch (Standard mode), or verified ZIP folder reveal (Portable mode).

### Improved
- **Silky-Smooth Frame Pacing & Zero Playback Heaviness**
  - Replaced raw wall-clock PTS (`±0.5 ms` OS timer jitter creating ~17,000+ uneven MP4 `stts` entries) with **exact rational frame-grid PTS** (`(frame_idx * 10_000_000) / fps`) locked to the WASAPI audio epoch — collapsing active 60/120 fps MP4 `stts` tables to clean uniform frame intervals (`16.6667 ms`) with zero VSync micro-judder and zero cumulative drift.
  - Increased active DXGI `AcquireNextFrame` timeout from `0 ms` to `2 ms` (keeping `0 ms` during static idle) to catch imminent VSync flips instead of duplicating the prior frame.
  - Added 1.0-second VBV buffer smoothing (`CODECAPI_AVEncCommonBufferSize`) to eliminate multi-MB single-IDR spikes during playback and seeking.
  - Extended Smart Idle VFR grace window from `2.0 s` to `5.0 s` so brief in-game loading / song-select screens stay 100% pure CFR (`60.00 fps`) while untouched desktops still drop to `< 1%` GPU.

## [2.0.2] - 2026-12-16

Critical hotfix resolving frame skipping / rhythmic stuttering introduced in `v2.0.1` across both H.265 (HEVC) and H.264 (AVC).

### Fixed
- **Eliminated Frame Skipping in H.265 & H.264 Recordings**
  - Removed the aggressive DXGI `< 2%` dirty-rect area (`Minor`) throttling and short `250 ms` grace timer introduced in `v2.0.1`, which caused rhythmic `133–216 ms` freezes every ~0.38s during desktop interaction, video playback, and localized UI/HUD updates.
  - Every frame presented by DXGI (`LastPresentTime != 0 || AccumulatedFrames > 0`) or WGC is now **always** captured and encoded immediately at full target FPS (`60/120 fps`, verified at `max_gap = 17.1–17.3 ms`, `gaps > 25 ms = 0`, `dropped = 0` at `2560×1440@60fps 30 Mbps` on both `AMDh265Encoder` and `AMDh264Encoder`).
  - **Safe True-Idle VFR**: Smart Idle VFR now activates **only** after **2.0 continuous seconds** of a 100% unchanged screen (zero pixel presents) at `2 fps` keepalive, while retaining the `v2.0.1` `ICodecAPI` low-overhead encoder presets (`~65%` lower active VCN load vs `v2.0.0`, `~97%` lower on truly static screens).
  - Replaced `hw_e2e_idle_vfr_power_save_and_av_sync` with `hw_e2e_hevc_and_h264_native_smooth_no_skips`, asserting zero `> 25 ms` frame gaps on native-resolution H.265 and H.264 recordings.

## [2.0.1] - 2026-12-16

Major GPU / VCN utilization reduction release (up to **97% lower idle desktop GPU usage** and **~65% lower active 1440p60 VCN usage**).

### Performance & Power Efficiency
- **Smart Idle VFR (GPU Power Save, default ON)**
  - Added zero-allocation DXGI dirty/move rect area classification (`Full` / `Minor < 2%` / `Static`) in `capture.rs` and `engine.rs`.
  - Automatically throttles static desktops to **1 fps** keepalive and tiny localized UI repaints (blinking cursor, clock, small spinners < 2% area) to **5 fps**, skipping `CopyResource`, `VideoProcessorBlt`, and hardware VCN encoding on skipped frames.
  - Resumes full **60/120 fps** instantaneously (`< 16 ms`) on active gameplay, fullscreen/MPO presents, video playback, scrolling, or window motion (with a 250 ms full-rate grace window).
  - Measured on AMD Radeon RX 9070 XT (`2560×1440@60fps HEVC 30 Mbps`): idle/normal desktop `Video Codec Engine` dropped from **38.0–38.9%** → **0.72–1.34%**, and `3D` dropped from **0.52%** → **0.04%**.
- **Hardware Encoder & VideoProcessor Low-Overhead Presets**
  - Configured `ICodecAPI` speed/low-overhead hints (`CODECAPI_AVEncCommonQualityVsSpeed = 0`, `CODECAPI_AVEncMPVDefaultBPictureCount = 0`, `CODECAPI_AVEncCommonRealTime = true`, `CODECAPI_AVLowLatencyMode = true`), reducing active full-rate 1440p60 `Video Codec Engine` load from **38.9%** → **12.7–14.7%** while preserving full compatibility with `AMDh264Encoder`, `AMDh265Encoder`, and CPU fallback MFTs.
  - Switched D3D11 VideoProcessor usage from `D3D11_VIDEO_USAGE_PLAYBACK_NORMAL` to `D3D11_VIDEO_USAGE_OPTIMAL_SPEED`.
- **True VFR MP4 Muxing & UI Control**
  - Updated both replay snapshot (`write_mp4_passthrough`) and live recording (`stream_live_packets_to_mp4`) MP4 muxers to compute exact per-frame VFR sample durations (including audio-tail alignment) for glitch-free A/V sync across VLC, Windows Media Player, Discord, and browsers.
  - Added the **Smart Idle VFR (GPU Power Save)** toggle under **Advanced → Encode & Compatibility** in all 4 languages (`JA` / `EN` / `ZH-CN` / `KO`) for users who prefer strict CFR for NLE workflows.
  - Added hardware E2E test `hw_e2e_idle_vfr_power_save_and_av_sync` (all 6/6 hardware E2E tests and 20/20 unit tests passing on x64 & x86).

## [2.0.0] - 2026-12-16

Initial public release of **ReplayRS 2.0.0** (evolved from the legacy `AmdReplayRS` prototype into a multi-vendor, multi-language universal Windows instant replay and screen recorder).

### Added
- **Zero-Copy GPU Capture & Encode Pipeline**
  - Monitor capture via `DXGI Desktop Duplication` with automatic hybrid-GPU / access-lost fallback to `WGC Monitor`.
  - Window capture via `Windows Graphics Capture (WGC)` with borderless mode (Build 20348+), dynamic resize tracking, and target re-attach.
  - Region capture with an interactive multi-monitor, mixed-DPI drag selector overlay and GPU-cropped D3D11 VideoProcessor pipeline.
  - Hardware HDR → SDR tone mapping (`IDXGIOutput5::DuplicateOutput1` scRGB fp16 / 10-bit PQ & WGC `R16G16B16A16Float` → BT.709 Studio NV12 via `ID3D11VideoContext1`).
  - Adaptive 8–12 surface NV12 GPU pool synchronized by lock-free `IMFTrackedSample` / `SlotLease` callbacks.
  - Multi-vendor Media Foundation HW encoders (AMD AMF / NVIDIA NVENC / Intel QSV / Microsoft DX12) supporting AV1, HEVC (H.265), and H.264 (AVC), automatic codec fallback (`AV1 → HEVC → H.264`), and CPU software H.264 fallback.
- **Zero-Copy RAM Ring Buffer & Zero-Extra-GPU-Cost Live Recording**
  - `Arc<[u8]>` zero-copy snapshots, O(1) amortized GOP-aligned trimming, O(log N) binary-search slicing, and 0 ops / 0 B idle SSD writes.
  - `LivePacket` ring tap for manual live recording with zero additional GPU encoding load (auto-unpauses when started from paused state).
  - 32-bit x86 virtual-memory protection (`768 MB` ring buffer ceiling + `/LARGEADDRESSAWARE`).
- **WASAPI Audio Pipeline & MP4 Output**
  - Event-driven WASAPI system loopback + microphone capture at 48 kHz stereo (2048-frame chunks aligned to 2× AAC-LC blocks), `IMMNotificationClient` automatic default-device switching, stateful phase-continuous fallback resampler, and 5.1/7.1 surround-to-stereo downmix.
  - 1-track Mixed or 2-track Separate AAC-LC (`96 / 128 / 160 / 192 kbps`), independent gain (`0–200%`), and real-time stereo peak VU meters via lock-free shared memory (`Local\ReplayRS_Telemetry_V3`).
  - Zero-reencode passthrough MP4 muxer (`IMFSinkWriter`) with Web/SNS FastStart (`moov`-before-`mdat` + `stco`/`co64` offset patching), free disk space guard, and per-app subfolder organization.
- **UI, Acrylic HUD, System Tray, Sound & Distribution**
  - Isolated `--settings` UI process (`eframe`/`egui` + Win11 DWM dark styling) with Apple HIG Dark Neutral × Fluent Design 2 × Linear Minimal × Bento Grid layout, 7 pages, `Ctrl+K`/`Ctrl+F` multilingual search, live non-disruptive config reload, recent clips viewer, compatibility preflight, config export/import, and 512 KB UTF-8-safe rotating diagnostic log viewer.
  - Direct2D/DirectWrite Acrylic glassmorphism notification toast + optional `● REC` live pill (`WDA_EXCLUDEFROMCAPTURE` default ON).
  - Unified procedural 4×4 supersampled SDF obsidian/silver/ruby squircle icon across desktop, titlebar, sidebar, and DPI-aware 3-state system tray (with `TaskbarCreated` recovery, self-heal, and single-click settings).
  - Synthesized 48 kHz stereo PCM "Velvet Double Tap" chime with volume slider (`0–200%`).
  - 4-language runtime hot-reload (`Auto` / `JA` / `EN` / `ZH-CN` / `KO`), Portable Mode (`portable.txt`), transparent legacy `AmdReplayRS` config & autostart migration, and universal x64/x86 Inno Setup 6 installer (`ReplayRS-Setup.exe`).

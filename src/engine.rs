use crate::audio::{AudioPipeline, AudioSharedState};
use crate::capture::{CaptureError, CapturePoll, CaptureSource, GpuCapture};
use crate::config::{
    AppConfig, AudioTrackMode, CaptureBackend, CaptureTargetMode, ResolutionPreset,
};
use crate::devices::{enumerate_monitors, resolve_target_window, MonitorInfo};
use crate::diag;
use crate::i18n::{self, ResolvedLang};
use crate::muxer::{run_live_mp4_recording, save_snapshot_to_mp4};
use crate::ring_buffer::{BufferStats, LivePacket, ReplayRingBuffer, ReplaySnapshot, StreamMeta};
use crate::telemetry::SharedTelemetry;
use crate::video_enc::{
    EncoderActiveInfo, EncoderStartOptions, GpuVideoFrame, HardwareVideoEncoder,
};
use crate::wgc_capture::WgcCapture;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

pub struct LiveRecordingHandle {
    ring: Arc<Mutex<ReplayRingBuffer>>,
    worker: Option<JoinHandle<Result<(PathBuf, f64), String>>>,
    pub started_at: Instant,
    pub app_name: String,
}

impl LiveRecordingHandle {
    pub fn stop(mut self) -> Result<(PathBuf, f64), String> {
        if let Ok(mut rb) = self.ring.lock() {
            rb.set_live_tap(None);
        }
        match self.worker.take() {
            Some(h) => h
                .join()
                .map_err(|_| "Recording writer thread terminated abnormally".to_string())?,
            None => Err("Recording handle already stopped".to_string()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActivePipelineInfo {
    pub backend_label: String,
    pub encoder_name: String,
    pub codec_label: String,
}

pub struct ReplayEngine {
    cfg: AppConfig,
    ring: Arc<Mutex<ReplayRingBuffer>>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    paused_accum_ns: Arc<AtomicU64>,
    pause_started: Arc<Mutex<Option<Instant>>>,
    resume_flush_flag: Arc<AtomicBool>,
    resume_gen: Arc<AtomicU32>,
    force_idr_flag: Arc<AtomicBool>,
    reinit_flag: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    target_app_name: Arc<Mutex<Option<String>>>,
    recovery_count: Arc<AtomicU32>,
    last_recovery: Arc<Mutex<String>>,
    pipeline_info: Arc<Mutex<ActivePipelineInfo>>,
    audio_shared: Arc<AudioSharedState>,
    worker: Option<JoinHandle<()>>,
}

impl ReplayEngine {
    pub fn start(cfg: AppConfig, telemetry: Option<Arc<SharedTelemetry>>) -> Result<Self, String> {
        crate::rt_prio::ensure_process_power_throttling_disabled();
        let lang = cfg.resolved_lang();
        let monitors = enumerate_monitors();
        if monitors.is_empty() {
            return Err(i18n::strings(lang).err_no_monitor.to_string());
        }
        let (mon, crop_rect_opt, initial_hwnd_raw, initial_target_app, dst_w, dst_h) =
            resolve_capture_layout(&cfg, &monitors);

        let audio_tracks = match (
            cfg.capture_system_audio,
            cfg.capture_mic_audio,
            cfg.audio_track_mode,
        ) {
            (false, false, _) => 0,
            (true, true, AudioTrackMode::SeparateTwoTracks) => 2,
            (true, true, AudioTrackMode::MixedPlusSeparateThreeTracks) => 3,
            _ => 1,
        };

        let meta = StreamMeta {
            width: dst_w,
            height: dst_h,
            fps: cfg.fps,
            codec: cfg.codec,
            video_bitrate_bps: cfg.video_bitrate_mbps * 1_000_000,
            video_seq_header: Vec::new(),
            audio_tracks,
            audio_bitrate_bps: cfg.audio_bitrate_kbps * 1000,
            audio_user_data: Vec::new(),
        };

        let ring = Arc::new(Mutex::new(ReplayRingBuffer::new(
            meta,
            cfg.replay_duration_sec,
            cfg.keyframe_interval_sec,
        )));

        let start_paused = !cfg.always_on_startup;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(start_paused));
        let paused_accum_ns = Arc::new(AtomicU64::new(0));
        let pause_started = Arc::new(Mutex::new(None));
        let resume_flush_flag = Arc::new(AtomicBool::new(false));
        let resume_gen = Arc::new(AtomicU32::new(0));
        let force_idr_flag = Arc::new(AtomicBool::new(false));
        let reinit_flag = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let target_app_name = Arc::new(Mutex::new(initial_target_app));
        let recovery_count = Arc::new(AtomicU32::new(0));
        let last_recovery = Arc::new(Mutex::new(String::new()));
        let pipeline_info = Arc::new(Mutex::new(ActivePipelineInfo::default()));
        let audio_shared = Arc::new(AudioSharedState::default());

        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let cfg_clone = cfg.clone();
        let ring_clone = ring.clone();
        let stop_clone = stop_flag.clone();
        let paused_clone = paused_flag.clone();
        let paused_accum_clone = paused_accum_ns.clone();
        let pause_started_clone = pause_started.clone();
        let resume_flush_clone = resume_flush_flag.clone();
        let resume_gen_clone = resume_gen.clone();
        let force_idr_clone = force_idr_flag.clone();
        let reinit_clone = reinit_flag.clone();
        let err_clone = last_error.clone();
        let target_app_clone = target_app_name.clone();
        let rec_cnt_clone = recovery_count.clone();
        let last_rec_clone = last_recovery.clone();
        let pipe_info_clone = pipeline_info.clone();
        let audio_shared_clone = audio_shared.clone();

        let worker = thread::Builder::new()
            .name("replay_capture".to_string())
            .spawn(move || {
                let ro_inited = unsafe { RoInitialize(RO_INIT_MULTITHREADED).is_ok() };
                let com_inited = if !ro_inited {
                    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() }
                } else {
                    false
                };
                let _rt_guard =
                    crate::rt_prio::RtThreadGuard::enter(crate::rt_prio::RtProfile::Capture);
                unsafe {
                    let _ = MFStartup(MF_VERSION, 0);
                }

                let init_res = (|| -> Result<
                    (CaptureSource, HardwareVideoEncoder, AudioPipeline, Instant, u32, u32),
                    String,
                > {
                    let cap = create_capture_source(
                        &cfg_clone,
                        &mon,
                        crop_rect_opt,
                        initial_hwnd_raw,
                        dst_w,
                        dst_h,
                    )?;
                    let enc = start_encoder_for_capture(
                        &cap,
                        &cfg_clone,
                        dst_w,
                        dst_h,
                        ring_clone.clone(),
                    )?;
                    update_pipeline_info(&pipe_info_clone, &cap, enc.active_info());

                    let epoch = Instant::now();
                    if start_paused {
                        if let Ok(mut ps) = pause_started_clone.lock() {
                            *ps = Some(epoch);
                        }
                    }
                    let audio = AudioPipeline::start(
                        &cfg_clone,
                        epoch,
                        paused_clone.clone(),
                        paused_accum_clone.clone(),
                        resume_gen_clone.clone(),
                        ring_clone.clone(),
                        err_clone.clone(),
                        audio_shared_clone.clone(),
                        telemetry.clone(),
                    )?;
                    Ok((cap, enc, audio, epoch, dst_w, dst_h))
                })();

                match init_res {
                    Ok((mut cap, mut enc, audio, epoch, mut cur_w, mut cur_h)) => {
                        let _ = init_tx.send(Ok(()));

                        let htimer: Option<HANDLE> = unsafe {
                            CreateWaitableTimerExW(
                                None,
                                None,
                                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                                TIMER_ALL_ACCESS.0,
                            )
                            .ok()
                        };

                        let fps_u128 = cfg_clone.fps.max(1) as u128;
                        let frame_dur_100ns: i64 = (10_000_000u128 / fps_u128) as i64;
                        let idle_vfr = cfg_clone.idle_vfr_power_save;
                        let gop_100ns: i64 =
                            (cfg_clone.keyframe_interval_sec.max(1) as i64) * 10_000_000;
                        let idle_grace_100ns: i64 = 50_000_000; // 5.0s full-rate grace (keeps game loading screens 100% pure CFR!)
                        let idle_keepalive_100ns: i64 = 5_000_000; // 2 fps keepalive ONLY when screen is 100% static for >=5s
                        let mut frame_idx: u64 = 0;
                        let mut last_pts_100ns: i64 = -1;
                        let mut last_fresh_pts_100ns: i64 = -1;
                        let mut last_submitted_pts_100ns: i64 = -1;
                        let mut last_idle_kf_pts_100ns: i64 = -1;
                        let mut force_submit_once: bool = true;
                        let mut trimmed_for_idle: bool = false;
                        let mut consecutive_transient_errs: u32 = 0;
                        let mut was_paused = paused_clone.load(Ordering::Relaxed);

                        while !stop_clone.load(Ordering::Relaxed) {
                            let explicit_reinit = reinit_clone.swap(false, Ordering::AcqRel);
                            let encoder_faulted = !explicit_reinit && enc.is_faulted();
                            let encoder_stalled = !explicit_reinit
                                && !encoder_faulted
                                && !paused_clone.load(Ordering::Relaxed)
                                && enc.is_stalled(5_000);
                            if explicit_reinit || encoder_faulted || encoder_stalled {
                                if explicit_reinit {
                                    audio_shared_clone.request_redetect();
                                }
                                if encoder_stalled {
                                    diag::log_error(
                                        "engine",
                                        "MFT ProcessOutput hang watchdog triggered (>=5s without encoded output); rebuilding pipeline",
                                    );
                                }
                                let reason = if explicit_reinit {
                                    "Display/Device Redetect"
                                } else if encoder_stalled {
                                    "Encoder Hang Watchdog Recovery"
                                } else {
                                    "Video Encoder Fault Recovery"
                                };
                                if let Some((new_cap, new_enc, nw, nh)) = recover_video_pipeline(
                                    &cfg_clone,
                                    cap,
                                    enc,
                                    &ring_clone,
                                    &err_clone,
                                    &rec_cnt_clone,
                                    &last_rec_clone,
                                    &pipe_info_clone,
                                    &stop_clone,
                                    reason,
                                    None,
                                ) {
                                    cap = new_cap;
                                    enc = new_enc;
                                    cur_w = nw;
                                    cur_h = nh;
                                    consecutive_transient_errs = 0;
                                    force_submit_once = true;
                                    continue;
                                } else {
                                    audio.stop();
                                    if let Some(ht) = htimer {
                                        unsafe {
                                            let _ = CloseHandle(ht);
                                        }
                                    }
                                    unsafe {
                                        let _ = MFShutdown();
                                        if ro_inited {
                                            RoUninitialize();
                                        } else if com_inited {
                                            CoUninitialize();
                                        }
                                    }
                                    return;
                                }
                            }

                            if paused_clone.load(Ordering::Relaxed) {
                                if !was_paused {
                                    was_paused = true;
                                    enc.note_capture_paused_or_resumed();
                                    cap.trim_gpu_memory();
                                    trimmed_for_idle = true;
                                }
                                thread::sleep(Duration::from_millis(40));
                                continue;
                            } else if was_paused || resume_flush_clone.swap(false, Ordering::AcqRel)
                            {
                                was_paused = false;
                                trimmed_for_idle = false;
                                enc.request_flush_and_keyframe();
                                force_submit_once = true;
                                last_idle_kf_pts_100ns = -1;
                                let p_ns = paused_accum_clone.load(Ordering::Acquire);
                                let active_ns = (Instant::now().duration_since(epoch).as_nanos()
                                    as u64)
                                    .saturating_sub(p_ns);
                                frame_idx = ((active_ns as u128 * fps_u128) / 1_000_000_000) as u64;
                            }

                            if force_idr_clone.swap(false, Ordering::AcqRel) {
                                enc.request_keyframe();
                                force_submit_once = true;
                            }

                            // Determine if we are in deep static idle (>5.0s unchanged screen with
                            // Smart Idle VFR enabled on DXGI): instead of waking 60-120x/sec on the
                            // high-res waitable timer, block directly inside kernel AcquireNextFrame(40)
                            // for higher CPU C-State residency AND instant <1ms wake on real present!
                            let deep_dxgi_idle = idle_vfr
                                && cap.is_dxgi()
                                && !force_submit_once
                                && last_submitted_pts_100ns >= 0
                                && last_fresh_pts_100ns >= 0
                                && last_pts_100ns.saturating_sub(last_fresh_pts_100ns)
                                    >= idle_grace_100ns;

                            if !deep_dxgi_idle {
                                let p_ns = paused_accum_clone.load(Ordering::Acquire);
                                let target_ns =
                                    ((frame_idx as u128 * 1_000_000_000) / fps_u128) as u64;
                                let active_now_ns = (Instant::now().duration_since(epoch).as_nanos()
                                    as u64)
                                    .saturating_sub(p_ns);

                                if target_ns > active_now_ns + 150_000_000 {
                                    frame_idx = ((active_now_ns as u128 * fps_u128)
                                        / 1_000_000_000)
                                        as u64;
                                } else if target_ns > active_now_ns {
                                    let wait_ns = (target_ns - active_now_ns).min(100_000_000);
                                    if let Some(ht) = htimer {
                                        let due_100ns = -((wait_ns / 100).max(1) as i64);
                                        unsafe {
                                            if SetWaitableTimer(ht, &due_100ns, 0, None, None, false)
                                                .is_ok()
                                            {
                                                WaitForSingleObject(ht, 120);
                                            } else {
                                                thread::sleep(Duration::from_nanos(wait_ns));
                                            }
                                        }
                                    } else {
                                        thread::sleep(Duration::from_nanos(wait_ns));
                                    }
                                } else if active_now_ns - target_ns > 150_000_000 {
                                    frame_idx = ((active_now_ns as u128 * fps_u128)
                                        / 1_000_000_000)
                                        as u64;
                                }
                            }

                            if stop_clone.load(Ordering::Relaxed)
                                || paused_clone.load(Ordering::Relaxed)
                            {
                                continue;
                            }

                            // Use 2ms AcquireNextFrame timeout during active capture to catch imminent
                            // VSync flips without duplicating the previous frame; kernel-blocking 40ms
                            // during deep DXGI static idle to maximize CPU C-State residency.
                            let cap_timeout_ms = if deep_dxgi_idle {
                                40
                            } else if !idle_vfr
                                || last_fresh_pts_100ns < 0
                                || last_pts_100ns.saturating_sub(last_fresh_pts_100ns)
                                    < idle_grace_100ns
                            {
                                2
                            } else {
                                0
                            };

                            let poll_started = Instant::now();
                            let poll_res = cap.capture_nv12(cap_timeout_ms);

                            // Anti-spin guard for deep DXGI static idle: if capture_nv12(40) returned
                            // early without kernel-blocking (e.g. duplication=None during UAC/secure
                            // desktop, cursor-only updates with capture_cursor=false, or transient error),
                            // sleep briefly so the capture loop never spins at 100% CPU or races PTS.
                            if deep_dxgi_idle && !matches!(poll_res, Ok(CapturePoll::Fresh(_))) {
                                let elapsed = poll_started.elapsed();
                                if elapsed < Duration::from_millis(12) {
                                    let rem = Duration::from_millis(20).saturating_sub(elapsed);
                                    if !rem.is_zero() {
                                        thread::sleep(rem);
                                    }
                                }
                            }

                            // Re-sync rational frame-grid PTS to wall-clock after deep DXGI idle wait
                            if deep_dxgi_idle {
                                let p_ns = paused_accum_clone.load(Ordering::Acquire);
                                let active_now_ns = (Instant::now().duration_since(epoch).as_nanos()
                                    as u64)
                                    .saturating_sub(p_ns);
                                frame_idx =
                                    ((active_now_ns as u128 * fps_u128) / 1_000_000_000) as u64;
                            }

                            // Exact rational frame-grid PTS eliminates ±0.5ms OS timer jitter in MP4 stts
                            // while staying locked within ~1ms of WASAPI audio wall-clock epoch.
                            let grid_pts = ((frame_idx as u128 * 10_000_000) / fps_u128) as i64;
                            let pts_100ns = grid_pts.max(last_pts_100ns + 1);
                            last_pts_100ns = pts_100ns;
                            frame_idx += 1;

                            match poll_res {
                                Ok(CapturePoll::Fresh(tracked)) => {
                                    consecutive_transient_errs = 0;
                                    trimmed_for_idle = false;

                                    if cfg_clone.capture_target == CaptureTargetMode::Window
                                        && cfg_clone.resolution_preset == ResolutionPreset::Native
                                    {
                                        if let Some((nw, nh)) =
                                            cap.wgc_native_size_mismatch(cur_w, cur_h)
                                        {
                                            drop(tracked);
                                            if let Some((new_cap, new_enc, rw, rh)) =
                                                recover_video_pipeline(
                                                    &cfg_clone,
                                                    cap,
                                                    enc,
                                                    &ring_clone,
                                                    &err_clone,
                                                    &rec_cnt_clone,
                                                    &last_rec_clone,
                                                    &pipe_info_clone,
                                                    &stop_clone,
                                                    "Window Native Resize",
                                                    Some((nw, nh)),
                                                )
                                            {
                                                cap = new_cap;
                                                enc = new_enc;
                                                cur_w = rw;
                                                cur_h = rh;
                                                force_submit_once = true;
                                                continue;
                                            } else {
                                                audio.stop();
                                                if let Some(ht) = htimer {
                                                    unsafe {
                                                        let _ = CloseHandle(ht);
                                                    }
                                                }
                                                unsafe {
                                                    let _ = MFShutdown();
                                                    if ro_inited {
                                                        RoUninitialize();
                                                    } else if com_inited {
                                                        CoUninitialize();
                                                    }
                                                }
                                                return;
                                            }
                                        }
                                    }

                                    if cfg_clone.capture_target == CaptureTargetMode::Window
                                        && frame_idx % 60 == 1
                                    {
                                        if let Some(app) = cap.target_app_name() {
                                            if let Ok(mut ta) = target_app_clone.lock() {
                                                *ta = Some(app);
                                            }
                                        }
                                    }

                                    // EVERY real screen present (`Fresh`) is ALWAYS encoded at full target FPS.
                                    last_fresh_pts_100ns = pts_100ns;
                                    force_submit_once = false;
                                    last_submitted_pts_100ns = pts_100ns;
                                    let submitted = enc.submit_frame(GpuVideoFrame {
                                        tracked,
                                        pts_100ns,
                                        duration_100ns: frame_dur_100ns,
                                    });
                                    if !submitted {
                                        if let Ok(mut rb) = ring_clone.lock() {
                                            rb.dropped_frames_total += 1;
                                        }
                                    }
                                }
                                Ok(CapturePoll::PoolExhausted) => {
                                    // All NV12 pool slots are leased by the async HW encoder: count
                                    // the dropped present accurately without duplicating an old frame.
                                    consecutive_transient_errs = 0;
                                    if let Ok(mut rb) = ring_clone.lock() {
                                        rb.dropped_frames_total += 1;
                                    }
                                }
                                Ok(CapturePoll::Unchanged) => {
                                    let in_grace = last_fresh_pts_100ns >= 0
                                        && pts_100ns.saturating_sub(last_fresh_pts_100ns)
                                            < idle_grace_100ns;
                                    let reuse_for_cfr = !idle_vfr
                                        || force_submit_once
                                        || last_submitted_pts_100ns < 0
                                        || in_grace;
                                    let need_keepalive = !reuse_for_cfr
                                        && pts_100ns.saturating_sub(last_submitted_pts_100ns)
                                            >= idle_keepalive_100ns;

                                    if !reuse_for_cfr && !trimmed_for_idle {
                                        cap.trim_gpu_memory();
                                        trimmed_for_idle = true;
                                    }

                                    if reuse_for_cfr || need_keepalive {
                                        if let Some(tracked) = cap.reuse_last_nv12() {
                                            if need_keepalive
                                                && (last_idle_kf_pts_100ns < 0
                                                    || pts_100ns
                                                        .saturating_sub(last_idle_kf_pts_100ns)
                                                        >= gop_100ns)
                                            {
                                                enc.request_keyframe();
                                                last_idle_kf_pts_100ns = pts_100ns;
                                            }
                                            force_submit_once = false;
                                            last_submitted_pts_100ns = pts_100ns;
                                            let submitted = enc.submit_frame(GpuVideoFrame {
                                                tracked,
                                                pts_100ns,
                                                duration_100ns: frame_dur_100ns,
                                            });
                                            if !submitted {
                                                if let Ok(mut rb) = ring_clone.lock() {
                                                    rb.dropped_frames_total += 1;
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(CaptureError::DeviceLost(reason)) => {
                                    diag::log_warn(
                                        "engine",
                                        &format!("DeviceLost: {}; initiating auto-recovery", reason),
                                    );
                                    if let Some((new_cap, new_enc, nw, nh)) = recover_video_pipeline(
                                        &cfg_clone,
                                        cap,
                                        enc,
                                        &ring_clone,
                                        &err_clone,
                                        &rec_cnt_clone,
                                        &last_rec_clone,
                                        &pipe_info_clone,
                                        &stop_clone,
                                        "GPU Device Reset Recovery",
                                        None,
                                    ) {
                                        cap = new_cap;
                                        enc = new_enc;
                                        cur_w = nw;
                                        cur_h = nh;
                                        consecutive_transient_errs = 0;
                                        force_submit_once = true;
                                    } else {
                                        audio.stop();
                                        if let Some(ht) = htimer {
                                            unsafe {
                                                let _ = CloseHandle(ht);
                                            }
                                        }
                                        unsafe {
                                            let _ = MFShutdown();
                                            if ro_inited {
                                                RoUninitialize();
                                            } else if com_inited {
                                                CoUninitialize();
                                            }
                                        }
                                        return;
                                    }
                                }
                                Err(CaptureError::Transient(e)) => {
                                    consecutive_transient_errs += 1;
                                    if consecutive_transient_errs == 1
                                        || consecutive_transient_errs % 60 == 0
                                    {
                                        diag::log_warn(
                                            "engine",
                                            &format!(
                                                "Transient capture error ({}): {}",
                                                consecutive_transient_errs, e
                                            ),
                                        );
                                    }
                                    if let Ok(mut le) = err_clone.lock() {
                                        *le = Some(e);
                                    }
                                    if consecutive_transient_errs >= 40 {
                                        if let Some((new_cap, new_enc, nw, nh)) =
                                            recover_video_pipeline(
                                                &cfg_clone,
                                                cap,
                                                enc,
                                                &ring_clone,
                                                &err_clone,
                                                &rec_cnt_clone,
                                                &last_rec_clone,
                                                &pipe_info_clone,
                                                &stop_clone,
                                                "Capture Error Auto-Recovery",
                                                None,
                                            )
                                        {
                                            cap = new_cap;
                                            enc = new_enc;
                                            cur_w = nw;
                                            cur_h = nh;
                                            consecutive_transient_errs = 0;
                                            force_submit_once = true;
                                        } else {
                                            audio.stop();
                                            if let Some(ht) = htimer {
                                                unsafe {
                                                    let _ = CloseHandle(ht);
                                                }
                                            }
                                            unsafe {
                                                let _ = MFShutdown();
                                                if ro_inited {
                                                    RoUninitialize();
                                                } else if com_inited {
                                                    CoUninitialize();
                                                }
                                            }
                                            return;
                                        }
                                    } else {
                                        thread::sleep(Duration::from_millis(50));
                                    }
                                }
                            }
                        }

                        if let Some(ht) = htimer {
                            unsafe {
                                let _ = CloseHandle(ht);
                            }
                        }

                        audio.stop();
                        enc.stop();
                    }
                    Err(e) => {
                        diag::log_error("engine", &format!("Engine startup failed: {}", e));
                        if let Ok(mut le) = err_clone.lock() {
                            *le = Some(e.clone());
                        }
                        let _ = init_tx.send(Err(e));
                    }
                }

                unsafe {
                    let _ = MFShutdown();
                    if ro_inited {
                        RoUninitialize();
                    } else if com_inited {
                        CoUninitialize();
                    }
                }
            })
            .map_err(|e| format!("Spawn capture thread: {}", e))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cfg,
                ring,
                stop_flag,
                paused_flag,
                paused_accum_ns,
                pause_started,
                resume_flush_flag,
                resume_gen,
                force_idr_flag,
                reinit_flag,
                last_error,
                target_app_name,
                recovery_count,
                last_recovery,
                pipeline_info,
                audio_shared,
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                let _ = worker.join();
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                Err("Capture engine thread failed during startup".to_string())
            }
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused_flag.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        let Ok(mut ps) = self.pause_started.lock() else {
            return;
        };
        let was_paused = self.paused_flag.load(Ordering::Acquire);
        if !was_paused && paused {
            self.paused_flag.store(true, Ordering::SeqCst);
            *ps = Some(Instant::now());
        } else if was_paused && !paused {
            if let Some(started) = ps.take() {
                let delta_ns = started.elapsed().as_nanos() as u64;
                self.paused_accum_ns.fetch_add(delta_ns, Ordering::AcqRel);
            }
            if let Ok(mut rb) = self.ring.lock() {
                rb.clear();
            }
            self.resume_flush_flag.store(true, Ordering::Release);
            self.resume_gen.fetch_add(1, Ordering::AcqRel);
            self.force_idr_flag.store(true, Ordering::Release);
            self.paused_flag.store(false, Ordering::Release);
        }
    }

    pub fn request_reinit(&self) {
        self.reinit_flag.store(true, Ordering::Release);
        self.audio_shared.request_redetect();
    }

    /// Record a timeline chapter bookmark at the current encoded video PTS (both in RAM ring
    /// buffer and forwarded to any active Hybrid MP4 live recording).
    pub fn add_bookmark(&self, label: String) -> Option<crate::ring_buffer::BookmarkEvent> {
        if self.is_paused() {
            return None;
        }
        self.ring
            .lock()
            .ok()
            .map(|mut rb| rb.push_bookmark(label, 0))
    }

    pub fn stats(&self) -> BufferStats {
        self.ring
            .lock()
            .map(|rb| rb.stats())
            .unwrap_or_default()
    }

    pub fn pipeline_info(&self) -> ActivePipelineInfo {
        self.pipeline_info
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn ring_arc(&self) -> Arc<Mutex<ReplayRingBuffer>> {
        self.ring.clone()
    }

    pub fn target_app_arc(&self) -> Arc<Mutex<Option<String>>> {
        self.target_app_name.clone()
    }

    pub fn pipeline_info_arc(&self) -> Arc<Mutex<ActivePipelineInfo>> {
        self.pipeline_info.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn target_app_name(&self) -> Option<String> {
        self.target_app_name.lock().ok().and_then(|g| g.clone())
    }

    pub fn recovery_count(&self) -> u32 {
        self.recovery_count.load(Ordering::Relaxed)
    }

    pub fn last_recovery(&self) -> String {
        self.last_recovery
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn audio_switch_count(&self) -> u32 {
        self.audio_shared.switch_count.load(Ordering::Relaxed)
    }

    pub fn active_audio_devices(&self) -> (String, String) {
        let sys = self
            .audio_shared
            .sys_device_name
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mic = self
            .audio_shared
            .mic_device_name
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        (sys, mic)
    }

    pub fn take_snapshot(&self, lang: ResolvedLang) -> Result<(ReplaySnapshot, f64), String> {
        let snapshot = self
            .ring
            .lock()
            .map_err(|_| "Ring buffer lock poisoned".to_string())?
            .snapshot(self.cfg.replay_duration_sec)
            .ok_or_else(|| i18n::strings(lang).err_no_keyframe.to_string())?;

        let dur_sec = compute_snapshot_duration_sec(&snapshot);
        Ok((snapshot, dur_sec))
    }

    pub fn save_replay(&self) -> Result<(PathBuf, f64), String> {
        let lang = self.cfg.resolved_lang();
        let (snapshot, dur_sec) = self.take_snapshot(lang)?;
        let out_path = save_snapshot_to_mp4(
            &snapshot,
            &self.cfg.output_dir,
            &self.cfg.filename_prefix,
            None,
            self.cfg.mp4_faststart,
            lang,
        )?;
        Ok((out_path, dur_sec))
    }

    pub fn start_live_recording(
        &self,
        app_name: String,
        output_dir: String,
        organize_by_app: bool,
        faststart: bool,
        lang: ResolvedLang,
    ) -> Result<LiveRecordingHandle, String> {
        if self.is_paused() {
            self.set_paused(false);
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<LivePacket>(512);
        let meta = {
            let mut rb = self
                .ring
                .lock()
                .map_err(|_| "Ring buffer lock poisoned".to_string())?;
            rb.set_live_tap(Some(tx));
            rb.meta.clone()
        };

        self.force_idr_flag.store(true, Ordering::Release);

        let sub_opt = if organize_by_app {
            Some(app_name.clone())
        } else {
            None
        };

        let ring_for_live = self.ring.clone();
        let worker = thread::Builder::new()
            .name("mp4_live_writer".to_string())
            .spawn(move || {
                run_live_mp4_recording(
                    ring_for_live,
                    meta,
                    &output_dir,
                    sub_opt.as_deref(),
                    faststart,
                    lang,
                    rx,
                )
            })
            .map_err(|e| format!("Spawn live writer: {}", e))?;

        Ok(LiveRecordingHandle {
            ring: self.ring.clone(),
            worker: Some(worker),
            started_at: Instant::now(),
            app_name,
        })
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

pub fn compute_snapshot_duration_sec(snapshot: &ReplaySnapshot) -> f64 {
    match (snapshot.video.first(), snapshot.video.last()) {
        (Some(f), Some(l)) => {
            let v_end = l.pts_100ns + l.duration_100ns.max(1);
            let a1_end = snapshot
                .audio_track1
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0);
            let a2_end = snapshot
                .audio_track2
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0);
            let max_end = v_end.max(a1_end).max(a2_end);
            (max_end - f.pts_100ns).max(0) as f64 / 10_000_000.0
        }
        _ => 0.0,
    }
}

fn update_pipeline_info(
    slot: &Arc<Mutex<ActivePipelineInfo>>,
    cap: &CaptureSource,
    enc: &EncoderActiveInfo,
) {
    let codec_label = match (enc.is_hardware, enc.fell_back) {
        (true, false) => enc.codec.short_name().to_string(),
        (true, true) => format!("{} (Fallback)", enc.codec.short_name()),
        (false, _) => format!("{} (CPU)", enc.codec.short_name()),
    };
    crate::diag::log_info(
        "engine",
        &format!(
            "Active pipeline: capture={} encoder={} hw={} codec={}",
            cap.backend_label(),
            enc.encoder_name,
            enc.is_hardware,
            codec_label
        ),
    );
    if let Ok(mut info) = slot.lock() {
        info.backend_label = cap.backend_label().to_string();
        info.encoder_name = enc.encoder_name.clone();
        info.codec_label = codec_label;
    }
}

fn start_encoder_for_capture(
    cap: &CaptureSource,
    cfg: &AppConfig,
    dst_w: u32,
    dst_h: u32,
    ring: Arc<Mutex<ReplayRingBuffer>>,
) -> Result<HardwareVideoEncoder, String> {
    let (dev, ctx) = cap.d3d_device_and_context();
    let opts = EncoderStartOptions {
        codec: cfg.codec,
        encoder_preference: cfg.encoder_preference,
        auto_codec_fallback: cfg.auto_codec_fallback,
        allow_software_fallback: cfg.allow_software_fallback,
        quality_preset: cfg.encoder_quality_preset,
        low_vram_dpb: cfg.low_vram_dpb,
        rate_control: cfg.rate_control,
        adapter_vendor: cap.adapter_vendor(),
        width: dst_w,
        height: dst_h,
        fps: cfg.fps,
        bitrate_bps: cfg.video_bitrate_mbps * 1_000_000,
        gop_sec: cfg.keyframe_interval_sec,
    };
    HardwareVideoEncoder::start(cap.dxgi_manager(), dev, ctx, opts, ring)
}

fn resolve_capture_layout(
    cfg: &AppConfig,
    monitors: &[MonitorInfo],
) -> (
    MonitorInfo,
    Option<RECT>,
    Option<usize>,
    Option<String>,
    u32,
    u32,
) {
    let mon = monitors
        .get(cfg.monitor_index)
        .unwrap_or(&monitors[0])
        .clone();

    let (crop_rect_opt, resolved_window, dst_w, dst_h) = match cfg.capture_target {
        CaptureTargetMode::Monitor => {
            let (w, h) = cfg.resolve_dimensions(mon.width, mon.height);
            (None, None, w, h)
        }
        CaptureTargetMode::Region => {
            let rw = ((cfg.region_width.clamp(64, mon.width)) / 2 * 2).max(64);
            let rh = ((cfg.region_height.clamp(64, mon.height)) / 2 * 2).max(64);
            let rx = cfg.region_x.clamp(0, (mon.width.saturating_sub(rw)) as i32);
            let ry = cfg.region_y.clamp(0, (mon.height.saturating_sub(rh)) as i32);
            let crop = RECT {
                left: rx,
                top: ry,
                right: rx + rw as i32,
                bottom: ry + rh as i32,
            };
            let (w, h) = cfg.resolve_dimensions(rw, rh);
            (Some(crop), None, w, h)
        }
        CaptureTargetMode::Window => {
            let win = resolve_target_window(
                cfg.target_window_hwnd,
                &cfg.target_window_exe,
                &cfg.target_window_title,
            );
            let (src_w, src_h) = win
                .as_ref()
                .map(|w| (w.width.max(64), w.height.max(64)))
                .unwrap_or((1920, 1080));
            let (w, h) = cfg.resolve_dimensions(src_w, src_h);
            (None, win, w, h)
        }
    };

    let initial_target_app = resolved_window.as_ref().map(|w| w.app_name.clone());
    let initial_hwnd_raw = resolved_window.as_ref().map(|w| w.hwnd);
    (mon, crop_rect_opt, initial_hwnd_raw, initial_target_app, dst_w, dst_h)
}

fn create_capture_source(
    cfg: &AppConfig,
    mon: &MonitorInfo,
    crop_rect_opt: Option<RECT>,
    initial_hwnd_raw: Option<usize>,
    dst_w: u32,
    dst_h: u32,
) -> Result<CaptureSource, String> {
    match cfg.capture_target {
        CaptureTargetMode::Monitor | CaptureTargetMode::Region => match cfg.capture_backend {
            CaptureBackend::DxgiDuplication => Ok(CaptureSource::Dxgi(GpuCapture::new(
                mon.adapter_index,
                mon.output_index,
                crop_rect_opt,
                dst_w,
                dst_h,
                cfg.fps,
                cfg.hdr_tonemap,
                cfg.capture_cursor,
                cfg.gpu_priority_boost,
            )?)),
            CaptureBackend::Wgc => Ok(CaptureSource::Wgc(WgcCapture::new_monitor(
                mon.adapter_index,
                mon.hmonitor(),
                crop_rect_opt,
                dst_w,
                dst_h,
                cfg.fps,
                cfg.hdr_tonemap,
                cfg.capture_cursor,
                cfg.gpu_priority_boost,
            )?)),
            CaptureBackend::Auto => {
                match GpuCapture::new(
                    mon.adapter_index,
                    mon.output_index,
                    crop_rect_opt,
                    dst_w,
                    dst_h,
                    cfg.fps,
                    cfg.hdr_tonemap,
                    cfg.capture_cursor,
                    cfg.gpu_priority_boost,
                ) {
                    Ok(dxgi) => Ok(CaptureSource::Dxgi(dxgi)),
                    Err(dxgi_err) => {
                        diag::log_warn(
                            "capture",
                            &format!(
                                "DXGI Desktop Duplication failed ({}); automatically falling back to WGC Monitor capture",
                                dxgi_err
                            ),
                        );
                        WgcCapture::new_monitor(
                            mon.adapter_index,
                            mon.hmonitor(),
                            crop_rect_opt,
                            dst_w,
                            dst_h,
                            cfg.fps,
                            cfg.hdr_tonemap,
                            cfg.capture_cursor,
                            cfg.gpu_priority_boost,
                        )
                        .map(CaptureSource::Wgc)
                        .map_err(|wgc_err| {
                            format!("DXGI failed ({}) and WGC fallback failed ({})", dxgi_err, wgc_err)
                        })
                    }
                }
            }
        },
        CaptureTargetMode::Window => {
            let hwnd_opt = initial_hwnd_raw.map(|h| HWND(h as *mut _));
            Ok(CaptureSource::Wgc(WgcCapture::new_window(
                mon.adapter_index,
                hwnd_opt,
                cfg.target_window_exe.clone(),
                cfg.target_window_title.clone(),
                dst_w,
                dst_h,
                cfg.fps,
                cfg.hdr_tonemap,
                cfg.capture_cursor,
                cfg.gpu_priority_boost,
            )?))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn recover_video_pipeline(
    cfg: &AppConfig,
    old_cap: CaptureSource,
    old_enc: HardwareVideoEncoder,
    ring: &Arc<Mutex<ReplayRingBuffer>>,
    last_error: &Arc<Mutex<Option<String>>>,
    recovery_count: &Arc<AtomicU32>,
    last_recovery: &Arc<Mutex<String>>,
    pipeline_info: &Arc<Mutex<ActivePipelineInfo>>,
    stop_flag: &AtomicBool,
    reason_label: &str,
    override_dims: Option<(u32, u32)>,
) -> Option<(CaptureSource, HardwareVideoEncoder, u32, u32)> {
    old_enc.stop();
    drop(old_cap);

    let mut backoff_ms = 250u64;
    while !stop_flag.load(Ordering::Relaxed) {
        let monitors = enumerate_monitors();
        if !monitors.is_empty() {
            let (mon, crop_rect_opt, hwnd_raw, _, mut dst_w, mut dst_h) =
                resolve_capture_layout(cfg, &monitors);
            if let Some((ow, oh)) = override_dims {
                dst_w = ow;
                dst_h = oh;
            }
            match create_capture_source(cfg, &mon, crop_rect_opt, hwnd_raw, dst_w, dst_h) {
                Ok(cap) => {
                    if let Ok(mut rb) = ring.lock() {
                        rb.clear();
                        // Always detach live tap cleanly on encoder/pipeline recovery so codec or
                        // sequence-header changes can never corrupt an in-flight live MP4 stream.
                        rb.set_live_tap(None);
                        rb.meta.width = dst_w;
                        rb.meta.height = dst_h;
                        rb.meta.video_seq_header.clear();
                    }
                    match start_encoder_for_capture(&cap, cfg, dst_w, dst_h, ring.clone()) {
                        Ok(enc) => {
                            update_pipeline_info(pipeline_info, &cap, enc.active_info());
                            let cnt = recovery_count.fetch_add(1, Ordering::Relaxed) + 1;
                            let ts = chrono::Local::now().format("%H:%M:%S");
                            let msg = format!("{} {} (#{})", ts, reason_label, cnt);
                            diag::log_info("engine", &format!("Auto-recovery succeeded: {}", msg));
                            if let Ok(mut lr) = last_recovery.lock() {
                                *lr = msg;
                            }
                            if let Ok(mut le) = last_error.lock() {
                                *le = None;
                            }
                            return Some((cap, enc, dst_w, dst_h));
                        }
                        Err(e) => {
                            diag::log_warn(
                                "engine",
                                &format!("Recovery encoder retry failed: {}", e),
                            );
                            if let Ok(mut le) = last_error.lock() {
                                *le = Some(format!("Auto-recovery: {}", e));
                            }
                        }
                    }
                }
                Err(e) => {
                    diag::log_warn("engine", &format!("Recovery capture retry failed: {}", e));
                    if let Ok(mut le) = last_error.lock() {
                        *le = Some(format!("Auto-recovery: {}", e));
                    }
                }
            }
        }

        let mut waited = 0u64;
        while waited < backoff_ms && !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
            waited += 50;
        }
        backoff_ms = (backoff_ms * 2).min(2000);
    }

    None
}

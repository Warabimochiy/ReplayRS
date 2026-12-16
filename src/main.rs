#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_detect;
mod audio;
mod brand_icon;
mod capture;
mod compat;
mod config;
mod devices;
mod diag;
mod engine;
mod i18n;
mod muxer;
mod overlay;
mod region_select;
mod ring_buffer;
mod sound;
mod telemetry;
mod tray;
mod ui;
mod updater;
mod video_enc;
mod wgc_capture;

use config::{AudioTrackMode, CaptureTargetMode, ResolutionPreset, VideoCodec};
use engine::ReplayEngine;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn parse_cli_lang(args: &[String]) -> Option<i18n::Language> {
    args.iter()
        .position(|a| a == "--lang")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| i18n::Language::from_cli_str(s))
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = std::env::args().collect();

    if let Some(pos) = args.iter().position(|a| a == "--gen-icons") {
        let out_dir = args
            .get(pos + 1)
            .map(PathBuf::from)
            .unwrap_or_else(|| config::project_root_dir().join("assets"));
        if let Err(e) = brand_icon::generate_asset_files(&out_dir) {
            diag::log_error("icon_gen", &e);
            std::process::exit(1);
        }
        brand_icon::notify_shell_icon_cache_refresh();
        return;
    }

    if args.iter().any(|a| a == "--refresh-shell-icons") {
        brand_icon::notify_shell_icon_cache_refresh();
        return;
    }

    if args.iter().any(|a| a == "--settings") {
        ui::run_settings_ui();
        return;
    }

    if args.iter().any(|a| a == "--compat-report") {
        let mut cfg = config::load_config();
        if let Some(ov) = parse_cli_lang(&args) {
            cfg.language = ov;
        }
        let report = compat::probe_system_compat(&cfg.output_dir);
        let text = report.format_text_report(cfg.resolved_lang(), "", "", &cfg.output_dir);
        if let Some(pos) = args.iter().position(|a| a == "--out") {
            if let Some(p) = args.get(pos + 1) {
                let _ = fs::write(p, &text);
                return;
            }
        }
        // Only attach parent console when stdout is not already redirected to a pipe/file;
        // calling AttachConsole on an already-redirected GUI subsystem process would clobber the pipe handle!
        unsafe {
            let need_attach = match GetStdHandle(STD_OUTPUT_HANDLE) {
                Ok(h) => h.is_invalid() || h.0.is_null(),
                Err(_) => true,
            };
            if need_attach {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        return;
    }

    if args.iter().any(|a| a == "--test-overlay") {
        let mut cfg = config::load_config();
        if let Some(ov) = parse_cli_lang(&args) {
            cfg.language = ov;
        }
        let lang = cfg.resolved_lang();
        let tr = i18n::strings(lang);
        let exclude = !args.iter().any(|a| a == "--allow-capture");
        let dur = if args.iter().any(|a| a == "--allow-capture") {
            3500
        } else {
            cfg.overlay_duration_ms
        };
        overlay::show_overlay_notification(
            cfg.monitor_index,
            cfg.overlay_corner,
            dur,
            exclude,
            lang,
            overlay::OverlayTone::Success,
            tr.ov_title_replay_saved.to_string(),
            format!(
                "{}{}  •  {}  •  {}",
                cfg.replay_duration_sec,
                tr.unit_sec,
                tr.ov_preview_label,
                cfg.codec.short_name()
            ),
        );
        let pill = if args.iter().any(|a| a == "--with-pill") {
            overlay::LiveRecPillHandle::start(cfg.monitor_index, cfg.overlay_corner, exclude)
        } else {
            None
        };
        thread::sleep(Duration::from_millis(dur as u64 + 700));
        if let Some(p) = pill {
            p.stop();
        }
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--test-record") {
        let codec_str = args.get(pos + 1).map(|s| s.as_str()).unwrap_or("hevc");
        let secs: u64 = args
            .get(pos + 2)
            .and_then(|s| s.parse().ok())
            .unwrap_or(5);
        let out_dir = args
            .get(pos + 3)
            .cloned()
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("replayrs_e2e_test")
                    .to_string_lossy()
                    .to_string()
            });
        let report_path = args
            .get(pos + 4)
            .cloned()
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("replayrs_test.txt")
                    .to_string_lossy()
                    .to_string()
            });
        run_cli_test(codec_str, secs, &out_dir, &report_path);
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "--test-targets") {
        let out_dir = args
            .get(pos + 1)
            .cloned()
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("replayrs_e2e_test")
                    .to_string_lossy()
                    .to_string()
            });
        let report_path = args
            .get(pos + 2)
            .cloned()
            .unwrap_or_else(|| {
                std::env::temp_dir()
                    .join("replayrs_targets_test.txt")
                    .to_string_lossy()
                    .to_string()
            });
        run_cli_targets_test(&out_dir, &report_path);
        return;
    }

    tray::run_daemon();
}

fn run_cli_targets_test(out_dir: &str, report_path: &str) {
    let mut log = String::new();
    let _ = fs::create_dir_all(out_dir);

    // 1. Test Region Capture (1280x720 crop at X:200, Y:120 on Monitor #0)
    log.push_str("=== TEST 1: REGION CAPTURE (1280x720 @ 200,120) ===\n");
    {
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string();
        cfg.capture_target = CaptureTargetMode::Region;
        cfg.monitor_index = 0;
        cfg.region_x = 200;
        cfg.region_y = 120;
        cfg.region_width = 1280;
        cfg.region_height = 720;
        cfg.resolution_preset = ResolutionPreset::Native;
        cfg.fps = 60;
        cfg.video_bitrate_mbps = 18;
        cfg.keyframe_interval_sec = 2;
        cfg.replay_duration_sec = 4;
        cfg.codec = VideoCodec::Hevc;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;
        cfg.filename_prefix = "TestRegion".to_string();

        match ReplayEngine::start(cfg, None) {
            Ok(eng) => {
                thread::sleep(Duration::from_secs(4));
                let st = eng.stats();
                log.push_str(&format!(
                    "Region Stats: buffered={:.2}s frames={} dropped={}\n",
                    st.buffered_seconds, st.encoded_frames_total, st.dropped_frames_total
                ));
                if let Some(err) = eng.last_error() {
                    log.push_str(&format!("Region LastError: {}\n", err));
                }
                match eng.save_replay() {
                    Ok((path, dur)) => {
                        let sz = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        log.push_str(&format!(
                            "REGION_SAVED_OK: path={} dur={:.2}s bytes={}\n",
                            path.display(),
                            dur,
                            sz
                        ));
                    }
                    Err(e) => log.push_str(&format!("REGION_SAVE_ERR: {}\n", e)),
                }
                eng.stop();
            }
            Err(e) => log.push_str(&format!("REGION_START_ERR: {}\n", e)),
        }
    }

    // 2. Test WGC Window Capture
    log.push_str("\n=== TEST 2: WGC WINDOW CAPTURE ===\n");
    let wins = devices::enumerate_capturable_windows();
    log.push_str(&format!("Enumerated {} capturable windows\n", wins.len()));
    for w in wins.iter().take(5) {
        log.push_str(&format!(
            "  - [{}] {} ({}x{}, exe={})\n",
            w.app_name, w.title, w.width, w.height, w.exe_stem
        ));
    }
    if let Some(target) = wins.first() {
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string();
        cfg.capture_target = CaptureTargetMode::Window;
        cfg.target_window_hwnd = target.hwnd;
        cfg.target_window_exe = target.exe_stem.clone();
        cfg.target_window_title = target.title.clone();
        cfg.resolution_preset = ResolutionPreset::Native;
        cfg.fps = 60;
        cfg.video_bitrate_mbps = 18;
        cfg.keyframe_interval_sec = 2;
        cfg.replay_duration_sec = 4;
        cfg.codec = VideoCodec::Hevc;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;
        cfg.filename_prefix = "TestWindow".to_string();

        match ReplayEngine::start(cfg, None) {
            Ok(eng) => {
                thread::sleep(Duration::from_secs(4));
                let st = eng.stats();
                log.push_str(&format!(
                    "Window Stats: target_app={:?} buffered={:.2}s frames={} dropped={}\n",
                    eng.target_app_name(),
                    st.buffered_seconds,
                    st.encoded_frames_total,
                    st.dropped_frames_total
                ));
                if let Some(err) = eng.last_error() {
                    log.push_str(&format!("Window LastError: {}\n", err));
                }
                match eng.save_replay() {
                    Ok((path, dur)) => {
                        let sz = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                        log.push_str(&format!(
                            "WINDOW_SAVED_OK: path={} dur={:.2}s bytes={}\n",
                            path.display(),
                            dur,
                            sz
                        ));
                    }
                    Err(e) => log.push_str(&format!("WINDOW_SAVE_ERR: {}\n", e)),
                }
                eng.stop();
            }
            Err(e) => log.push_str(&format!("WINDOW_START_ERR: {}\n", e)),
        }
    } else {
        log.push_str("NO_WINDOW_FOUND\n");
    }

    let _ = fs::write(report_path, &log);
}

fn run_cli_test(codec_str: &str, secs: u64, out_dir: &str, report_path: &str) {
    let _ = fs::create_dir_all(out_dir);
    let mut cfg = config::load_config();
    cfg.always_on_startup = true;
    cfg.output_dir = out_dir.to_string();
    cfg.capture_target = CaptureTargetMode::Monitor;
    cfg.resolution_preset = ResolutionPreset::Native;
    cfg.fps = 60;
    cfg.video_bitrate_mbps = 25;
    cfg.keyframe_interval_sec = 1;
    cfg.replay_duration_sec = secs.max(4) as u32;
    cfg.capture_system_audio = true;
    cfg.capture_mic_audio = false;
    cfg.audio_track_mode = AudioTrackMode::MixedSingleTrack;
    cfg.codec = match codec_str.to_lowercase().as_str() {
        "h264" => VideoCodec::H264,
        "av1" => VideoCodec::Av1,
        _ => VideoCodec::Hevc,
    };
    cfg.filename_prefix = format!("Test_{}", cfg.codec.short_name());

    let mut log = String::new();
    log.push_str(&format!("Testing codec={:?}, duration={}s\n", cfg.codec, secs));

    match ReplayEngine::start(cfg.clone(), None) {
        Ok(eng) => {
            // Play a confirmation chime halfway through so loopback audio is guaranteed non-silent!
            thread::sleep(Duration::from_millis(1200));
            sound::play_save_chime(1.0);
            thread::sleep(Duration::from_millis(800));
            sound::play_save_chime(1.0);
            let rem = secs.saturating_sub(2);
            if rem > 0 {
                thread::sleep(Duration::from_secs(rem));
            }

            let stats = eng.stats();
            let (sys_dev, mic_dev) = eng.active_audio_devices();
            log.push_str(&format!(
                "Stats: buffered={:.2}s ram={:.2}MB frames={} dropped={} sys_audio='{}' mic_audio='{}'\n",
                stats.buffered_seconds,
                stats.ram_bytes as f64 / (1024.0 * 1024.0),
                stats.encoded_frames_total,
                stats.dropped_frames_total,
                sys_dev,
                mic_dev
            ));
            if let Some(err) = eng.last_error() {
                log.push_str(&format!("LastError: {}\n", err));
            }
            match eng.save_replay() {
                Ok((path, dur)) => {
                    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    log.push_str(&format!(
                        "SAVED_OK: path={} duration={:.2}s size_bytes={}\n",
                        path.display(),
                        dur,
                        size
                    ));
                }
                Err(e) => {
                    log.push_str(&format!("SAVE_ERR: {}\n", e));
                }
            }
            eng.stop();
        }
        Err(e) => {
            log.push_str(&format!("START_ERR: {}\n", e));
        }
    }

    let _ = fs::write(report_path, &log);
}

#[cfg(test)]
mod hw_e2e_tests {
    use super::*;
    use crate::config::{CaptureBackend, EncoderPreference};
    use std::time::Instant;
    use windows::core::PCWSTR;
    use windows::Win32::Media::MediaFoundation::{
        IMFSourceReader, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio,
        MFMediaType_Video, MFAudioFormat_PCM, MFShutdown, MFStartup, MFVideoFormat_NV12,
        MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    fn inspect_mp4(path: &std::path::Path) -> Result<(u32, u32, u32, f32, f32, f64, u32), String> {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            MFStartup(MF_VERSION, 0).map_err(|e| format!("MFStartup: {e}"))?;
            let res = (|| -> Result<(u32, u32, u32, f32, f32, f64, u32), String> {
                let wide: Vec<u16> = path
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let reader: IMFSourceReader =
                    MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None)
                        .map_err(|e| format!("MFCreateSourceReaderFromURL: {e}"))?;

                let mut audio_stream_count = 0u32;
                let mut stream_idx = 0u32;
                while let Ok(mt) = reader.GetNativeMediaType(stream_idx, 0) {
                    if let Ok(maj) = mt.GetGUID(&MF_MT_MAJOR_TYPE) {
                        if maj == MFMediaType_Audio {
                            audio_stream_count += 1;
                        }
                    }
                    stream_idx += 1;
                }

                let vtype = MFCreateMediaType().map_err(|e| format!("{e}"))?;
                let _ = vtype.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = vtype.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                let _ = reader.SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &vtype,
                );

                let mut video_frames = 0u32;
                let mut prev_v_ts: Option<i64> = None;
                let mut max_v_gap_ms: f64 = 0.0;
                let mut gaps_gt_25ms = 0u32;
                for _ in 0..600 {
                    let mut flags = 0u32;
                    let mut ts: i64 = 0;
                    let mut sample = None;
                    if reader
                        .ReadSample(
                            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                            0,
                            None,
                            Some(&mut flags),
                            Some(&mut ts),
                            Some(&mut sample),
                        )
                        .is_err()
                    {
                        break;
                    }
                    if sample.is_some() {
                        if let Some(prev) = prev_v_ts {
                            let gap_ms = (ts - prev) as f64 / 10_000.0;
                            if gap_ms > max_v_gap_ms {
                                max_v_gap_ms = gap_ms;
                            }
                            if gap_ms > 25.0 {
                                gaps_gt_25ms += 1;
                            }
                        }
                        prev_v_ts = Some(ts);
                        video_frames += 1;
                    }
                    if (flags & 0x2) != 0 {
                        break;
                    }
                }
                let _ = (max_v_gap_ms, gaps_gt_25ms);

                let mut audio_packets = 0u32;
                let mut peak_abs: f32 = 0.0;
                let mut sum_sq: f64 = 0.0;
                let mut total_samples: u64 = 0;

                if audio_stream_count > 0 {
                    let atype = MFCreateMediaType().map_err(|e| format!("{e}"))?;
                    let _ = atype.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
                    let _ = atype.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM);
                    let _ = atype.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
                    reader
                        .SetCurrentMediaType(
                            MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                            None,
                            &atype,
                        )
                        .map_err(|e| format!("Audio SetCurrentMediaType: {e}"))?;

                    for _ in 0..1000 {
                        let mut flags = 0u32;
                        let mut sample = None;
                        if reader
                            .ReadSample(
                                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                                0,
                                None,
                                Some(&mut flags),
                                None,
                                Some(&mut sample),
                            )
                            .is_err()
                        {
                            break;
                        }
                        if let Some(s) = sample {
                            audio_packets += 1;
                            if let Ok(mb) = s.ConvertToContiguousBuffer() {
                                let mut ptr = std::ptr::null_mut();
                                let mut clen = 0u32;
                                if mb.Lock(&mut ptr, None, Some(&mut clen)).is_ok() {
                                    let samples = std::slice::from_raw_parts(
                                        ptr as *const i16,
                                        (clen as usize) / 2,
                                    );
                                    for &v in samples {
                                        let fv = (v as f32) / 32768.0;
                                        let a = fv.abs();
                                        if a > peak_abs {
                                            peak_abs = a;
                                        }
                                        sum_sq += (fv as f64) * (fv as f64);
                                        total_samples += 1;
                                    }
                                    let _ = mb.Unlock();
                                }
                            }
                        }
                        if (flags & 0x2) != 0 {
                            break;
                        }
                    }
                }
                let rms = if total_samples > 0 {
                    (sum_sq / total_samples as f64).sqrt() as f32
                } else {
                    0.0
                };
                Ok((video_frames, audio_stream_count, audio_packets, peak_abs, rms, max_v_gap_ms, gaps_gt_25ms))
            })();
            let _ = MFShutdown();
            if com {
                CoUninitialize();
            }
            res
        }
    }

    #[test]
    #[ignore]
    fn hw_e2e_pause_resume_and_flush() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_pause");
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::Hevc;
        cfg.video_bitrate_mbps = 15;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 10;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        let eng = ReplayEngine::start(cfg, None).expect("engine start");
        thread::sleep(Duration::from_millis(1500));
        let st_before = eng.stats();

        eng.set_paused(true);
        thread::sleep(Duration::from_millis(2500));

        let t_resume = Instant::now();
        eng.set_paused(false);
        thread::sleep(Duration::from_millis(800));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(1700));

        let st_after = eng.stats();
        let new_frames = st_after
            .encoded_frames_total
            .saturating_sub(st_before.encoded_frames_total);
        println!(
            "Pause/Resume ({:.2}s): new_frames={} buf={:.2}s dropped={}",
            t_resume.elapsed().as_secs_f64(),
            new_frames,
            st_after.buffered_seconds,
            st_after.dropped_frames_total
        );
        let save_res = eng.save_replay();
        eng.stop();

        let (path, dur) = save_res.expect("post-resume save_replay failed");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) = inspect_mp4(&path).expect("inspect post-resume mp4");
        println!(
            "Post-resume MP4: dur={:.2}s vf={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} peak={:.3} rms={:.4}",
            dur, vf, max_gap, gaps25, acnt, apkt, peak, rms
        );
        let _ = fs::remove_dir_all(&out_dir);
        assert!(new_frames >= 100);
        assert!(vf >= 90);
        assert!(peak > 0.01);
    }

    #[test]
    #[ignore]
    fn hw_e2e_live_rec_from_paused_and_two_track_order() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_live_2t");
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = false;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::Hevc;
        cfg.video_bitrate_mbps = 15;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 10;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = true;
        cfg.audio_track_mode = AudioTrackMode::SeparateTwoTracks;

        let out_str = cfg.output_dir.clone();
        let lang = cfg.resolved_lang();
        let eng = ReplayEngine::start(cfg, None).expect("engine start");
        thread::sleep(Duration::from_millis(1200));
        let rec = eng
            .start_live_recording("TestLive".to_string(), out_str, true, true, lang)
            .expect("start_live_recording");
        thread::sleep(Duration::from_millis(900));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(2100));
        let stop_res = rec.stop();
        eng.stop();

        let (path, dur) = stop_res.expect("live recording failed");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) = inspect_mp4(&path).expect("inspect live mp4");
        println!(
            "Live 2-Track MP4: dur={:.2}s vf={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} tr1_peak={:.3} rms={:.4}",
            dur, vf, max_gap, gaps25, acnt, apkt, peak, rms
        );
        let _ = fs::remove_dir_all(&out_dir);
        assert!(dur >= 2.85, "Expected ~3.0s duration without startup overshoot, got {:.2}s", dur);
        assert!(vf >= 165, "Expected >=165 video frames, got {}", vf);
        assert_eq!(acnt, 2, "Expected 2 separate audio tracks");
        assert!(peak > 0.01, "Audio Track 1 (System/Game) must be non-silent! peak={}", peak);
    }

    #[test]
    #[ignore]
    fn hw_e2e_snapshot_two_track_order() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_snap_2t");
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::Hevc;
        cfg.video_bitrate_mbps = 15;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = true;
        cfg.audio_track_mode = AudioTrackMode::SeparateTwoTracks;

        let eng = ReplayEngine::start(cfg, None).expect("engine start");
        thread::sleep(Duration::from_millis(900));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(2100));
        let save_res = eng.save_replay();
        eng.stop();

        let (path, dur) = save_res.expect("snapshot 2-track save failed");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) = inspect_mp4(&path).expect("inspect snap 2-track mp4");
        println!(
            "Snapshot 2-Track MP4: dur={:.2}s vf={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} tr1_peak={:.3} rms={:.4}",
            dur, vf, max_gap, gaps25, acnt, apkt, peak, rms
        );
        let _ = fs::remove_dir_all(&out_dir);
        assert!(vf >= 150, "Expected >=150 video frames, got {}", vf);
        assert_eq!(acnt, 2, "Expected 2 separate audio tracks");
        assert!(peak > 0.01, "Snapshot Audio Track 1 (System/Game) must be non-silent! peak={}", peak);
    }

    #[test]
    #[ignore]
    fn hw_e2e_wgc_monitor_and_faststart() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_wgc_mon");
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::Wgc;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::H264;
        cfg.mp4_faststart = true;
        cfg.video_bitrate_mbps = 15;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        let eng = ReplayEngine::start(cfg, None).expect("WGC monitor engine start");
        let pipe = eng.pipeline_info();
        println!(
            "WGC Monitor Pipeline: backend='{}' encoder='{}' codec='{}'",
            pipe.backend_label, pipe.encoder_name, pipe.codec_label
        );
        assert_eq!(pipe.backend_label, "WGC Monitor");
        thread::sleep(Duration::from_millis(900));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(2200));
        let save_res = eng.save_replay();
        eng.stop();

        let (path, dur) = save_res.expect("WGC monitor save_replay failed");
        let is_fs = muxer::verify_mp4_is_faststart(&path).expect("verify faststart");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) = inspect_mp4(&path).expect("inspect wgc faststart mp4");
        println!(
            "WGC+FastStart MP4: faststart={} dur={:.2}s vf={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} peak={:.3} rms={:.4}",
            is_fs, dur, vf, max_gap, gaps25, acnt, apkt, peak, rms
        );
        let _ = fs::remove_dir_all(&out_dir);
        assert!(is_fs, "Expected MP4 moov atom before mdat (FastStart)");
        assert!(vf >= 120, "Expected >=120 video frames from WGC Monitor, got {}", vf);
        assert_eq!(acnt, 1);
        assert!(peak > 0.01, "Expected non-silent audio, peak={}", peak);
    }

    #[test]
    #[ignore]
    fn hw_e2e_software_cpu_fallback_h264() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_sw_cpu");
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::DxgiDuplication;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 30;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::H264;
        cfg.encoder_preference = EncoderPreference::Software;
        cfg.mp4_faststart = true;
        cfg.video_bitrate_mbps = 8;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        let eng = ReplayEngine::start(cfg, None).expect("SW CPU fallback engine start");
        let pipe = eng.pipeline_info();
        println!(
            "SW Fallback Pipeline: backend='{}' encoder='{}' codec='{}'",
            pipe.backend_label, pipe.encoder_name, pipe.codec_label
        );
        assert!(
            pipe.encoder_name.contains("(CPU)"),
            "Expected CPU software encoder, got {}",
            pipe.encoder_name
        );
        thread::sleep(Duration::from_millis(800));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(2400));
        let save_res = eng.save_replay();
        eng.stop();

        let (path, dur) = save_res.expect("SW CPU save_replay failed");
        let is_fs = muxer::verify_mp4_is_faststart(&path).expect("verify faststart");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) = inspect_mp4(&path).expect("inspect sw cpu mp4");
        println!(
            "SW CPU MP4: faststart={} dur={:.2}s vf={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} peak={:.3} rms={:.4}",
            is_fs, dur, vf, max_gap, gaps25, acnt, apkt, peak, rms
        );
        let _ = fs::remove_dir_all(&out_dir);
        assert!(is_fs);
        assert!(vf >= 60, "Expected >=60 video frames from CPU SW encoder, got {}", vf);
        assert_eq!(acnt, 1);
        assert!(peak > 0.01);
    }

    #[test]
    #[ignore]
    fn hw_e2e_hevc_and_h264_native_smooth_no_skips() {
        for codec in [VideoCodec::Hevc, VideoCodec::H264] {
            let out_dir = std::env::temp_dir().join(format!("replayrs_e2e_smooth_{:?}", codec));
            let _ = fs::create_dir_all(&out_dir);
            let mut cfg = config::load_config();
            cfg.always_on_startup = true;
            cfg.output_dir = out_dir.to_string_lossy().to_string();
            cfg.capture_target = CaptureTargetMode::Monitor;
            cfg.capture_backend = CaptureBackend::DxgiDuplication;
            cfg.resolution_preset = ResolutionPreset::Native;
            cfg.fps = 60;
            cfg.idle_vfr_power_save = true;
            cfg.codec = codec;
            cfg.mp4_faststart = true;
            cfg.video_bitrate_mbps = 30;
            cfg.keyframe_interval_sec = 1;
            cfg.replay_duration_sec = 5;
            cfg.capture_system_audio = true;
            cfg.capture_mic_audio = false;

            let eng = ReplayEngine::start(cfg, None).expect("native smooth engine start");
            let pipe = eng.pipeline_info();
            thread::sleep(Duration::from_millis(900));
            sound::play_save_chime(0.8);
            thread::sleep(Duration::from_millis(2400));
            let st = eng.stats();
            let save_res = eng.save_replay();
            eng.stop();

            let (path, dur) = save_res.expect("native smooth save_replay failed");
            let is_fs = muxer::verify_mp4_is_faststart(&path).expect("verify faststart");
            let (vf, acnt, apkt, peak, rms, max_gap, gaps25) =
                inspect_mp4(&path).expect("inspect native smooth mp4");
            println!(
                "Native Smooth ({:?} / {}): faststart={} dur={:.2}s vf={} dropped={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} peak={:.3} rms={:.4}",
                codec, pipe.encoder_name, is_fs, dur, vf, st.dropped_frames_total, max_gap, gaps25, acnt, apkt, peak, rms
            );
            let _ = fs::remove_dir_all(&out_dir);
            assert!(is_fs, "Expected FastStart MP4");
            assert!(dur >= 2.3, "Expected >=2.3s clip duration, got {:.2}s", dur);
            assert_eq!(st.dropped_frames_total, 0, "Expected 0 dropped frames for {:?}", codec);
            // If screen was active (e.g. desktop UI running), verify ZERO stutter gaps (>25ms)!
            if vf >= 120 {
                assert!(
                    gaps25 == 0 && max_gap < 35.0,
                    "Frame skip detected on {:?}! gaps>25ms={} max_gap={:.1}ms",
                    codec,
                    gaps25,
                    max_gap
                );
            } else {
                // Truly static screen (>2s with zero pixels changed) -> safe true-idle VFR
                assert!(vf >= 4, "Expected >=4 frames even under true static idle, got {}", vf);
            }
            assert_eq!(acnt, 1);
            assert!(peak > 0.01, "Expected non-silent audio, peak={}", peak);
        }
    }
}

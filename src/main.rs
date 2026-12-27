#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_detect;
mod audio;
mod brand_icon;
mod capture;
mod compat;
mod config;
mod devices;
mod diag;
mod discord_compress;
mod engine;
mod hybrid_mp4;
mod i18n;
mod mp4_fast;
mod mp4_trim;
mod muxer;
mod overlay;
mod region_select;
mod ring_buffer;
mod rt_prio;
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

    fn verify_mp4_with_ffmpeg(path: &std::path::Path) {
        let ffmpeg = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffmpeg.exe");
        if !ffmpeg.exists() {
            println!(
                "ffmpeg not found at {} (skipping ffmpeg decode check)",
                ffmpeg.display()
            );
            return;
        }
        let out = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .output()
            .expect("failed to execute ffmpeg");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stderr.trim().is_empty(),
            "ffmpeg decode check failed on {} (status={:?}):\n{}",
            path.display(),
            out.status.code(),
            stderr
        );
        println!("ffmpeg -v error decode OK: {}", path.display());
    }

    /// Inspect decoded audio timestamps (`first_ts_ms`, `max_gap_ms`, `count`) via `IMFSourceReader`.
    fn inspect_mp4_audio_timestamps(path: &std::path::Path) -> Result<(f64, f64, u32), String> {
        unsafe {
            let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            MFStartup(MF_VERSION, 0).map_err(|e| format!("MFStartup: {e}"))?;
            let res = (|| -> Result<(f64, f64, u32), String> {
                let wide: Vec<u16> = path
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let reader: IMFSourceReader =
                    MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None)
                        .map_err(|e| format!("MFCreateSourceReaderFromURL: {e}"))?;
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

                let mut first_ts_ms: Option<f64> = None;
                let mut prev_ts_ms: Option<f64> = None;
                let mut max_gap_ms: f64 = 0.0;
                let mut count = 0u32;
                for _ in 0..1000 {
                    let mut flags = 0u32;
                    let mut ts: i64 = 0;
                    let mut sample = None;
                    if reader
                        .ReadSample(
                            MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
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
                        let ts_ms = ts as f64 / 10_000.0;
                        if first_ts_ms.is_none() {
                            first_ts_ms = Some(ts_ms);
                        }
                        if let Some(prev) = prev_ts_ms {
                            let gap = ts_ms - prev;
                            if gap > max_gap_ms {
                                max_gap_ms = gap;
                            }
                        }
                        prev_ts_ms = Some(ts_ms);
                        count += 1;
                    }
                    if (flags & 0x2) != 0 {
                        break;
                    }
                }
                Ok((first_ts_ms.unwrap_or(-1.0), max_gap_ms, count))
            })();
            let _ = MFShutdown();
            if com {
                CoUninitialize();
            }
            res
        }
    }

    /// Inspect audio packet PTS list (`first_pts_ms`, `max_gap_ms`) via LosslessCut `ffprobe.exe` if present.
    fn inspect_mp4_audio_pts_with_ffprobe(path: &std::path::Path) -> Option<(f64, f64)> {
        let ffprobe = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffprobe.exe");
        if !ffprobe.exists() {
            return None;
        }
        let out = std::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let pts_ms: Vec<f64> = stdout
            .lines()
            .filter_map(|l| l.trim().parse::<f64>().ok().map(|s| s * 1000.0))
            .collect();
        if pts_ms.len() < 2 {
            return None;
        }
        let first = pts_ms[0];
        let mut max_gap = 0.0f64;
        for w in pts_ms.windows(2) {
            let g = w[1] - w[0];
            if g > max_gap {
                max_gap = g;
            }
        }
        Some((first, max_gap))
    }

    /// Verify ISO/FFmpeg stream `0:a:0` (first audio track in `moov`) is non-silent and, when
    /// `expect_named_tracks` is true, check `"System Audio"` (`default=1`) & `"Microphone"` (`default=0`).
    fn verify_two_track_iso_order_with_ffmpeg(path: &std::path::Path, expect_named_tracks: bool) {
        let ffmpeg = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffmpeg.exe");
        let ffprobe = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffprobe.exe");
        if !ffmpeg.exists() || !ffprobe.exists() {
            return;
        }
        let probe = std::process::Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index:stream_disposition=default:stream_tags=handler_name",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .expect("run ffprobe");
        assert!(probe.status.success(), "ffprobe failed");
        let out_str = String::from_utf8_lossy(&probe.stdout);
        let lines: Vec<&str> = out_str.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 2, "Expected 2 audio streams in ffprobe: {:?}", lines);
        if expect_named_tracks {
            // csv=p=0 outputs `<index>,<default>,<handler_name>` (e.g. `1,1,System Audio`, `2,0,Microphone`)
            let cols0: Vec<&str> = lines[0].split(',').collect();
            let cols1: Vec<&str> = lines[1].split(',').collect();
            assert!(
                cols0.len() >= 3 && cols0[1] == "1" && cols0[2].contains("System Audio"),
                "ISO 0:a:0 must be default=1 System Audio, got {:?}",
                lines
            );
            assert!(
                cols1.len() >= 3 && cols1[1] == "0" && cols1[2].contains("Microphone"),
                "ISO 0:a:1 must be default=0 Microphone, got {:?}",
                lines
            );
        }

        // Decode ISO stream 0:a:0 to s16le PCM and assert System/Game chime peak > 0.01
        let dec = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-f", "s16le", "-acodec", "pcm_s16le", "-"])
            .output()
            .expect("run ffmpeg decode 0:a:0");
        assert!(dec.status.success(), "ffmpeg 0:a:0 decode failed");
        let mut peak = 0.0f32;
        for chunk in dec.stdout.chunks_exact(2) {
            let s = i16::from_le_bytes([chunk[0], chunk[1]]);
            let a = (s as f32 / 32768.0).abs();
            if a > peak {
                peak = a;
            }
        }
        println!("ffprobe 2-track streams: {:?} | ISO 0:a:0 peak={:.3}", lines, peak);
        assert!(
            peak > 0.01,
            "ISO 0:a:0 (System/Game) must be non-silent in FFmpeg/VLC/Discord/Premiere! peak={}",
            peak
        );
    }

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

                let mut audio_stream_indices = Vec::new();
                let mut stream_idx = 0u32;
                while let Ok(mt) = reader.GetNativeMediaType(stream_idx, 0) {
                    if let Ok(maj) = mt.GetGUID(&MF_MT_MAJOR_TYPE) {
                        if maj == MFMediaType_Audio {
                            audio_stream_indices.push(stream_idx);
                        }
                    }
                    stream_idx += 1;
                }
                let audio_stream_count = audio_stream_indices.len() as u32;
                // mfmp4srcsnk.dll enumerates MP4 `trak` boxes in reverse order, so the LAST audio
                // stream index in IMFSourceReader corresponds to the FIRST `soun` track in `moov`
                // (Audio Track 1 = System/Game in standard ISO/FFmpeg/OBS layout).
                let target_audio_stream = audio_stream_indices
                    .last()
                    .copied()
                    .unwrap_or(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32);
                if audio_stream_count > 1 {
                    let _ = reader.SetStreamSelection(target_audio_stream, true);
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
                            target_audio_stream,
                            None,
                            &atype,
                        )
                        .map_err(|e| format!("Audio SetCurrentMediaType: {e}"))?;

                    for _ in 0..1000 {
                        let mut flags = 0u32;
                        let mut sample = None;
                        if reader
                            .ReadSample(
                                target_audio_stream,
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
        verify_two_track_iso_order_with_ffmpeg(&path, false);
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
        verify_mp4_with_ffmpeg(&path);
        verify_two_track_iso_order_with_ffmpeg(&path, true);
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
            let file_head = {
                use std::io::Read;
                let mut f = fs::File::open(&path).unwrap();
                let mut buf = vec![0u8; 512 * 1024];
                let n = f.read(&mut buf).unwrap_or(0);
                buf.truncate(n);
                buf
            };
            let used_mp4_fast = file_head.windows(12).any(|w| w == b"VideoHandler");
            let (vf, acnt, apkt, peak, rms, max_gap, gaps25) =
                inspect_mp4(&path).expect("inspect native smooth mp4");
            verify_mp4_with_ffmpeg(&path);
            println!(
                "Native Smooth ({:?} / {}): faststart={} mp4_fast={} dur={:.2}s vf={} dropped={} max_gap={:.1}ms gaps>25ms={} acnt={} apkt={} peak={:.3} rms={:.4}",
                codec, pipe.encoder_name, is_fs, used_mp4_fast, dur, vf, st.dropped_frames_total, max_gap, gaps25, acnt, apkt, peak, rms
            );
            let _ = fs::remove_dir_all(&out_dir);
            assert!(is_fs, "Expected FastStart MP4");
            assert!(
                used_mp4_fast,
                "Expected single-pass mp4_fast without IMFSinkWriter fallback for {:?}",
                codec
            );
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

    #[test]
    #[ignore]
    fn hw_e2e_av1_benchmark_and_window_enum() {
        // 1. Live Win32 window enumeration + minimized bounds check
        let wins = devices::enumerate_capturable_windows();
        let min_count = wins.iter().filter(|w| w.is_minimized).count();
        println!(
            "Enumerated {} capturable windows ({} minimized):",
            wins.len(),
            min_count
        );
        for w in &wins {
            let hwnd = windows::Win32::Foundation::HWND(w.hwnd as *mut std::ffi::c_void);
            let bounds = devices::get_window_bounds(hwnd);
            if w.is_minimized {
                println!("  [MIN] {} -> bounds={:?}", w.display_label(), bounds);
            }
            if let Some(rc) = bounds {
                let width = rc.right - rc.left;
                let height = rc.bottom - rc.top;
                assert!(
                    width >= 64 && height >= 64,
                    "Invalid bounds {}x{} for window '{}'",
                    width,
                    height,
                    w.display_label()
                );
            }
        }
        assert!(!wins.is_empty(), "Expected at least 1 capturable window on active desktop");

        // 2. Hotkey-thread foreground HWND capture latency check (< 1ms!)
        let t0 = Instant::now();
        let fg = app_detect::capture_foreground_hwnd();
        let fg_us = t0.elapsed().as_micros();
        let app_name = app_detect::detect_app_name_for_raw_hwnd(fg);
        let t1 = Instant::now();
        let app_name_cached = app_detect::detect_app_name_for_raw_hwnd(fg);
        let cached_us = t1.elapsed().as_micros();
        println!(
            "Foreground capture={}us, app='{}', cached_lookup={}us",
            fg_us, app_name, cached_us
        );
        assert_eq!(app_name, app_name_cached);
        assert!(fg_us < 5_000, "capture_foreground_hwnd must be instant, took {}us", fg_us);

        // 3. Hardware AV1 E2E (if GPU exposes HW AV1 MFT)
        let out_dir = std::env::temp_dir().join("replayrs_e2e_av1_bench");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);
        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::DxgiDuplication;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::Av1;
        cfg.auto_codec_fallback = false;
        cfg.mp4_faststart = true;
        cfg.video_bitrate_mbps = 12;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        match ReplayEngine::start(cfg, None) {
            Ok(eng) => {
                let pipe = eng.pipeline_info();
                thread::sleep(Duration::from_millis(800));
                sound::play_save_chime(0.8);
                thread::sleep(Duration::from_millis(1600));
                let save_res = eng.save_replay();
                eng.stop();
                let (path, dur) = save_res.expect("AV1 save_replay failed");
                let is_fs = muxer::verify_mp4_is_faststart(&path).expect("AV1 faststart");
                let bytes = fs::read(&path).unwrap();
                let has_av1c = bytes.windows(4).any(|w| w == b"av1C");
                let used_mp4_fast = bytes.windows(12).any(|w| w == b"VideoHandler");
                let inspect_res = inspect_mp4(&path);
                println!(
                    "AV1 ({}) MP4: faststart={} mp4_fast={} has_av1C={} dur={:.2}s inspect={:?}",
                    pipe.encoder_name, is_fs, used_mp4_fast, has_av1c, dur, inspect_res
                );
                assert!(is_fs, "AV1 MP4 must be FastStart");
                assert!(used_mp4_fast, "AV1 MP4 must be written by single-pass mp4_fast without IMFSinkWriter fallback");
                assert!(has_av1c, "AV1 MP4 must contain av1C box");
                if let Ok((vf, acnt, _apkt, peak, _rms, _mg, _g25)) = inspect_res {
                    assert!(vf >= 100, "AV1 IMFSourceReader should decode >=100 frames, got {}", vf);
                    assert_eq!(acnt, 1);
                    assert!(peak > 0.01);
                    println!("AV1 IMFSourceReader decoded {} frames cleanly!", vf);
                } else {
                    panic!("AV1 MP4 failed IMFSourceReader decoding: {:?}", inspect_res);
                }
                verify_mp4_with_ffmpeg(&path);
            }
            Err(e) => {
                println!("AV1 HW MFT not available on this GPU (skipped): {}", e);
            }
        }

        // 4. Realistic 150 MiB single-pass FastStart throughput benchmark (non-zero entropy bytes)
        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        let mut frame_buf = vec![0u8; 42 * 1024]; // ~42 KB/frame -> ~20 Mbps @ 60fps -> ~151 MB for 60s
        frame_buf[0..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
        // Fill with realistic compressed entropy bytes (never 0x000001 emulation violation)
        let mut lcg: u32 = 0x1234_5678;
        for b in &mut frame_buf[5..] {
            lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
            let v = (lcg >> 24) as u8;
            *b = if v < 4 { v | 0x40 } else { v };
        }
        let shared_frame = ring_buffer::PacketBytes::from(frame_buf.as_slice());
        let mut video = Vec::with_capacity(3600);
        for i in 0..3600i64 {
            video.push(ring_buffer::EncodedVideoPacket {
                data: shared_frame.clone(),
                pts_100ns: i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: i % 60 == 0,
            });
        }
        let shared_audio = ring_buffer::PacketBytes::from([0x21u8; 512].as_slice());
        let mut a1 = Vec::with_capacity(2812);
        for i in 0..2812i64 {
            a1.push(ring_buffer::EncodedAudioPacket {
                data: shared_audio.clone(),
                pts_100ns: i * 213_333,
                duration_100ns: 213_333,
            });
        }
        let snap = ring_buffer::ReplaySnapshot {
            meta: ring_buffer::StreamMeta {
                codec: VideoCodec::H264,
                width: 2560,
                height: 1440,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 1,
                video_seq_header: sps_pps,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: a1,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        let bench_path = out_dir.join("bench_150mb.mp4");
        let tb = Instant::now();
        mp4_fast::write_snapshot_mp4_single_pass(&snap, &bench_path).expect("bench write");
        let elapsed_ms = tb.elapsed().as_millis();
        let file_mb = fs::metadata(&bench_path).unwrap().len() as f64 / (1024.0 * 1024.0);
        let mbps = file_mb / (elapsed_ms.max(1) as f64 / 1000.0);
        println!(
            "Single-pass FastStart benchmark: {:.1} MiB written in {} ms ({:.1} MiB/s)",
            file_mb, elapsed_ms, mbps
        );
        assert!(muxer::verify_mp4_is_faststart(&bench_path).unwrap());

        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    #[ignore]
    fn hw_e2e_mp4_fast_edts_and_audio_gap() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_edts_gap");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);

        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::DxgiDuplication;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::H264;
        cfg.mp4_faststart = true;
        cfg.video_bitrate_mbps = 12;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        let lang = cfg.resolved_lang();
        let eng = ReplayEngine::start(cfg, None).expect("edts+gap engine start");
        thread::sleep(Duration::from_millis(800));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(1900));
        let (mut snap, _dur) = eng.take_snapshot(lang).expect("take_snapshot failed");
        eng.stop();

        assert!(
            snap.video.len() >= 100,
            "Expected >=100 video packets, got {}",
            snap.video.len()
        );
        assert!(
            snap.audio_track1.len() >= 60,
            "Expected >=60 real AAC packets, got {}",
            snap.audio_track1.len()
        );

        // Inject +250ms initial audio start offset (edts/elst) AND a 500ms mid-stream audio gap (stts)
        let base_v = snap.video[0].pts_100ns.max(0);
        let orig_a0 = snap.audio_track1[0].pts_100ns;
        let shift_to_plus_250ms = (base_v + 2_500_000) - orig_a0;
        let mid_idx = snap.audio_track1.len() / 2;
        for (i, pkt) in snap.audio_track1.iter_mut().enumerate() {
            let extra_gap = if i >= mid_idx { 5_000_000 } else { 0 };
            pkt.pts_100ns = pkt.pts_100ns + shift_to_plus_250ms + extra_gap;
        }

        let out_path = out_dir.join("edts_250ms_gap_500ms.mp4");
        mp4_fast::write_snapshot_mp4_single_pass(&snap, &out_path)
            .expect("write_snapshot_mp4_single_pass with edts + mid-stream gap failed");

        let is_fs = muxer::verify_mp4_is_faststart(&out_path).expect("verify faststart");
        let bytes = fs::read(&out_path).unwrap();
        let has_edts = bytes.windows(4).any(|w| w == b"edts");
        let has_elst = bytes.windows(4).any(|w| w == b"elst");
        let (vf, acnt, apkt, peak, rms, max_gap, gaps25) =
            inspect_mp4(&out_path).expect("IMFSourceReader decode failed on edts+gap MP4");
        let (mf_a0_ms, mf_a_max_gap_ms, mf_a_cnt) = inspect_mp4_audio_timestamps(&out_path)
            .expect("IMFSourceReader audio timestamp probe failed");
        let ffprobe_audio = inspect_mp4_audio_pts_with_ffprobe(&out_path);
        verify_mp4_with_ffmpeg(&out_path);

        println!(
            "edts+gap MP4: faststart={} has_edts={} has_elst={} vf={} acnt={} apkt={} peak={:.3} rms={:.4} max_v_gap={:.1}ms gaps25={} | MF audio: first={:.1}ms max_gap={:.1}ms cnt={} | ffprobe audio: {:?}",
            is_fs, has_edts, has_elst, vf, acnt, apkt, peak, rms, max_gap, gaps25,
            mf_a0_ms, mf_a_max_gap_ms, mf_a_cnt, ffprobe_audio
        );

        let _ = fs::remove_dir_all(&out_dir);
        assert!(is_fs, "edts+gap MP4 must be FastStart");
        assert!(has_edts && has_elst, "edts+gap MP4 must contain edts/elst boxes");
        assert!(vf >= 100, "Expected >=100 decoded video frames, got {}", vf);
        assert_eq!(acnt, 1, "Expected 1 audio stream");
        assert!(
            apkt >= 50,
            "Expected >=50 decoded audio packets from IMFSourceReader, got {}",
            apkt
        );
        assert!(peak > 0.01, "Expected non-silent decoded audio, peak={}", peak);
        // Media Foundation's IMFSourceReader honors mid-stream `stts` gaps (~521ms = 21.3ms + 500ms);
        // note that mfmp4srcsnk.dll does not expose `elst` empty-edit start delays on standalone
        // IMFSourceReader::ReadSample (verified identically on ffmpeg `-itsoffset 0.25` MP4s),
        // while ffprobe/FFmpeg/VLC/NLEs verify the exact +250ms `edts`/`elst` start offset below.
        assert!(
            mf_a_max_gap_ms >= 480.0 && mf_a_max_gap_ms <= 600.0,
            "IMFSourceReader should preserve ~521ms mid-stream audio gap (stts), got {:.1}ms",
            mf_a_max_gap_ms
        );
        if let Some((fp_a0_ms, fp_max_gap_ms)) = ffprobe_audio {
            assert!(
                (fp_a0_ms - 250.0).abs() <= 40.0,
                "ffprobe first audio packet should start near +250ms (edts/elst), got {:.1}ms",
                fp_a0_ms
            );
            assert!(
                fp_max_gap_ms >= 480.0 && fp_max_gap_ms <= 600.0,
                "ffprobe should preserve ~521ms mid-stream audio gap (stts), got {:.1}ms",
                fp_max_gap_ms
            );
        }
    }

    #[test]
    #[ignore]
    fn hw_e2e_bench_1350mb_save_profile() {
        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let out_dir = std::env::temp_dir().join("replayrs_e2e_bench_1350mb");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);
        let _cleanup = TempDirGuard(out_dir.clone());

        // Realistic 6-minute (360s @ 60fps = 21,600 frames) @ ~30 Mbps (~1.35 GiB total)
        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        const FRAME_COUNT: usize = 21_600;
        const FRAME_BYTES: usize = 66_560; // 65 KiB/frame -> 21,600 * 65 KiB = 1.339 GiB + ~9 MiB audio ~= 1.35 GiB
        const POOL_FRAMES: usize = 512; // ~33 MiB distinct pages (> L3 cache)
        let mut pool: Vec<ring_buffer::PacketBytes> = Vec::with_capacity(POOL_FRAMES);
        let mut lcg: u32 = 0x1234_5678;
        for f_idx in 0..POOL_FRAMES {
            let mut buf = vec![0u8; FRAME_BYTES];
            let nal_hdr = if f_idx % 60 == 0 { 0x65 } else { 0x41 };
            buf[0..5].copy_from_slice(&[0, 0, 0, 1, nal_hdr]);
            for b in &mut buf[5..] {
                lcg = lcg.wrapping_mul(1664525).wrapping_add(1013904223);
                // Realistic entropy including occasional 0x01 bytes (but no accidental 00 00 01 start code)
                let v = (lcg >> 24) as u8;
                *b = if v == 0 { 0x03 } else { v };
            }
            pool.push(ring_buffer::PacketBytes::from(buf.as_slice()));
        }

        let mut video = Vec::with_capacity(FRAME_COUNT);
        for i in 0..FRAME_COUNT as i64 {
            video.push(ring_buffer::EncodedVideoPacket {
                data: pool[(i as usize) % POOL_FRAMES].clone(),
                pts_100ns: i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: i % 60 == 0,
            });
        }

        let shared_audio = ring_buffer::PacketBytes::from([0x21u8; 512].as_slice());
        const AUDIO_COUNT: usize = 16_875; // 360s * 48000 / 1024
        let mut a1 = Vec::with_capacity(AUDIO_COUNT);
        for i in 0..AUDIO_COUNT as i64 {
            a1.push(ring_buffer::EncodedAudioPacket {
                data: shared_audio.clone(),
                pts_100ns: i * 213_333,
                duration_100ns: 213_333,
            });
        }

        let snap = ring_buffer::ReplaySnapshot {
            meta: ring_buffer::StreamMeta {
                codec: VideoCodec::H264,
                width: 2560,
                height: 1440,
                fps: 60,
                video_bitrate_bps: 30_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 1,
                video_seq_header: sps_pps,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: a1,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };

        let bench_path = out_dir.join("bench_1350mb.mp4");
        let prof = mp4_fast::write_snapshot_mp4_single_pass_profiled(&snap, &bench_path)
            .expect("1.35 GiB profiled write failed");
        let gib = prof.file_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let mib = prof.file_bytes as f64 / (1024.0 * 1024.0);
        let mib_s = mib / (prof.total_ms.max(0.1) / 1000.0);
        println!(
            "1.35 GiB (21,600 frames) Save Profile: size={:.3} GiB ({:.1} MiB) | index_video_payloads={:.1} ms | moov={:.1} ms | file.set_len={:.1} ms | write_all+flush={:.1} ms | TOTAL={:.1} ms ({:.1} MiB/s)",
            gib,
            mib,
            prof.index_ms,
            prof.moov_ms,
            prof.set_len_ms,
            prof.write_flush_ms,
            prof.total_ms,
            mib_s
        );
        assert!(muxer::verify_mp4_is_faststart(&bench_path).unwrap());
    }

    #[test]
    #[ignore]
    fn hw_e2e_hybrid_mp4_crash_repair_and_lossless_trim() {
        let out_dir = std::env::temp_dir().join("replayrs_e2e_hybrid_trim");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);

        let mut cfg = config::load_config();
        cfg.always_on_startup = true;
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.resolution_preset = ResolutionPreset::P720;
        cfg.fps = 60;
        cfg.idle_vfr_power_save = false;
        cfg.codec = VideoCodec::Hevc;
        cfg.video_bitrate_mbps = 12;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 5;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;

        let lang = cfg.resolved_lang();
        let eng = ReplayEngine::start(cfg, None).expect("engine start");
        thread::sleep(Duration::from_millis(800));
        sound::play_save_chime(0.8);
        thread::sleep(Duration::from_millis(2600));
        let (snap, _dur) = eng.take_snapshot(lang).expect("take_snapshot");
        eng.stop();

        assert!(snap.video.len() >= 180, "Expected >=180 real HW HEVC frames, got {}", snap.video.len());

        // 1. Write real HW HEVC+AAC bitstream into HybridMp4Writer, simulate crash WITHOUT finalize() + append garbage tail
        let crashed_path = out_dir.join("real_hw_crashed.mp4");
        {
            let mut hw = hybrid_mp4::HybridMp4Writer::create(
                &crashed_path,
                snap.meta.clone(),
                &snap.video[0],
            )
            .expect("create hybrid mp4");
            let mut ai = 0usize;
            for v in &snap.video {
                hw.push_video(v, v.pts_100ns).expect("push_video");
                while ai < snap.audio_track1.len() && snap.audio_track1[ai].pts_100ns <= v.pts_100ns {
                    hw.push_audio(0, &snap.audio_track1[ai], snap.audio_track1[ai].pts_100ns)
                        .expect("push_audio");
                    ai += 1;
                }
            }
            // Drop without finalize() -> simulate BSOD/power loss!
        }
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new().append(true).open(&crashed_path).unwrap();
            f.write_all(&[0x00, 0x00, 0x88, 0x88, b'm', b'o', b'o', b'f', 0xAB, 0xCD, 0xEF])
                .unwrap();
        }

        // 2. Repair the crashed real-HW Hybrid MP4 in-place and verify with BOTH IMFSourceReader and ffmpeg -v error!
        let rep = hybrid_mp4::repair_hybrid_mp4(&crashed_path).expect("repair real HW hybrid mp4");
        assert!(rep.fragments_recovered >= 2, "Expected >=2 recovered GOP fragments, got {:?}", rep);
        assert_eq!(rep.truncated_tail_bytes, 11);
        verify_mp4_with_ffmpeg(&crashed_path);
        let (vf, acnt, _apkt, peak, _rms, _mg, _g25) =
            inspect_mp4(&crashed_path).expect("inspect repaired HW hybrid mp4");
        assert!(vf >= 100, "Expected >=100 decoded frames after crash repair, got {}", vf);
        assert_eq!(acnt, 1);

        // 3. Lossless 1-second GOP trim of the repaired clip -> verify FastStart + ffmpeg -v error!
        let trimmed_path = out_dir.join("real_hw_trimmed.mp4");
        let sum = mp4_trim::inspect_mp4_summary(&crashed_path).expect("inspect summary");
        let trim_rep = mp4_trim::trim_mp4_lossless(
            &crashed_path,
            &trimmed_path,
            (sum.duration_sec - 1.5).max(0.0),
            sum.duration_sec,
        )
        .expect("trim_mp4_lossless");
        assert!(muxer::verify_mp4_is_faststart(&trimmed_path).unwrap());
        verify_mp4_with_ffmpeg(&trimmed_path);
        let (tvf, tacnt, _tapkt, _tpeak, _trms, _tmg, _tg25) =
            inspect_mp4(&trimmed_path).expect("inspect trimmed HW mp4");
        println!(
            "Real HW Hybrid Repair + Lossless Trim OK: repaired={}f ({:.2}s, peak={:.3}) -> trimmed={}f ({:.2}s, {} decoded)",
            rep.video_frames, rep.duration_sec, peak, trim_rep.video_frames, trim_rep.duration_sec, tvf
        );
        assert!(tvf >= 45, "Expected >=45 decoded trimmed frames, got {}", tvf);
        assert_eq!(tacnt, 1);

        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    #[ignore = "Live HW E2E test: records real 1440p60 HEVC clip with MP4 chapters + Discord 10 MiB auto-compression"]
    fn hw_e2e_discord_compress_and_chapters() {
        let out_dir = std::env::temp_dir().join("replayrs_hw_e2e_discord_chapters");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);

        let mut cfg = config::AppConfig::default();
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.organize_by_app = false;
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::DxgiDuplication;
        cfg.resolution_preset = ResolutionPreset::Native;
        cfg.fps = 60;
        cfg.codec = VideoCodec::Hevc;
        cfg.encoder_preference = EncoderPreference::HardwareOnly;
        cfg.video_bitrate_mbps = 30;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 5;
        cfg.capture_system_audio = true;
        cfg.capture_mic_audio = false;
        cfg.audio_track_mode = AudioTrackMode::MixedSingleTrack;
        cfg.filename_prefix = "ChapterClip".to_string();

        let eng = ReplayEngine::start(cfg, None).expect("start ReplayEngine");
        thread::sleep(Duration::from_millis(1200));
        sound::play_save_chime(1.0);
        eng.add_bookmark("Intro Highlight".to_string())
            .expect("add_bookmark 1");
        thread::sleep(Duration::from_millis(1500));
        sound::play_save_chime(1.0);
        eng.add_bookmark("Final Clutch 勝利".to_string())
            .expect("add_bookmark 2");
        thread::sleep(Duration::from_millis(1400));

        let (src_path, dur) = eng.save_replay().expect("save_replay with chapters");
        eng.stop();
        assert!(dur >= 3.0, "Expected >=3s clip, got {:.2}s", dur);
        verify_mp4_with_ffmpeg(&src_path);

        // Verify ffmpeg actually parses the embedded QuickTime/MP4 chapters!
        let ffmpeg = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffmpeg.exe");
        if ffmpeg.exists() {
            let probe = std::process::Command::new(ffmpeg)
                .args(["-i"])
                .arg(&src_path)
                .output()
                .expect("run ffmpeg -i");
            let info = String::from_utf8_lossy(&probe.stderr);
            assert!(
                info.contains("Chapter #") && info.contains("Intro Highlight") && info.contains("Final Clutch 勝利"),
                "Expected ffmpeg to parse embedded MP4 chapters, got:\n{}",
                info
            );
            println!("ffmpeg parsed MP4 chapters OK!");
        }

        // Now run 1-click Discord 10 MiB auto-compression on this real 1440p60 HEVC clip!
        let dst_path = discord_compress::make_discord_output_path(&src_path, 10);
        let t0 = Instant::now();
        let rep = discord_compress::compress_mp4_for_discord(
            &src_path,
            &dst_path,
            10,
            None,
            |_| {},
        )
        .expect("compress_mp4_for_discord(10 MiB)");
        let elapsed_ms = t0.elapsed().as_millis();
        println!(
            "Discord 10 MiB compression OK: {:.2} MiB ({}x{} @ {}fps, retried={}) in {} ms",
            rep.output_bytes as f64 / (1024.0 * 1024.0),
            rep.out_width,
            rep.out_height,
            rep.out_fps,
            rep.retried_for_size,
            elapsed_ms
        );
        assert!(
            rep.output_bytes > 50_000 && rep.output_bytes <= 10 * 1024 * 1024,
            "Compressed clip must be >50KB and <=10 MiB, got {} bytes",
            rep.output_bytes
        );
        assert!(muxer::verify_mp4_is_faststart(&dst_path).unwrap());
        verify_mp4_with_ffmpeg(&dst_path);

        let _ = fs::remove_dir_all(&out_dir);
    }

    /// Headless CI E2E Test (runs automatically on GitHub Actions `windows-latest` x64 & x86 with
    /// ZERO physical GPU or display required!):
    ///   WARP D3D11 NV12 -> Microsoft CPU H.264 MFT -> ReplayRingBuffer (3-track AAC + chapters)
    ///   -> 1-pass FastStart MP4 (`mp4_fast`)
    ///   -> Crash-resilient Hybrid MP4 + simulated power-loss truncation + `repair_hybrid_mp4`
    ///   -> Lossless GOP trim (`mp4_trim`)
    ///   -> 1-click Discord 10 MiB auto-compression (`discord_compress`)
    ///   -> Verify every single output MP4 parses cleanly AND decodes frames via `IMFSourceReader`!
    #[test]
    fn headless_cpu_mft_full_pipeline_e2e() {
        use crate::capture::{SlotLease, TrackedNv12Frame};
        use crate::compat::GpuVendor;
        use crate::config::{EncoderQualityPreset, RateControlMode};
        use crate::hybrid_mp4::{repair_hybrid_mp4, HybridMp4Writer};
        use crate::ring_buffer::{
            EncodedAudioPacket, PacketBytes, ReplayRingBuffer, StreamMeta,
        };
        use crate::video_enc::{EncoderStartOptions, GpuVideoFrame, HardwareVideoEncoder};
        use std::sync::atomic::AtomicU32;
        use std::sync::{Arc, Mutex};
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        use windows::Win32::Media::MediaFoundation::{
            IMFDXGIDeviceManager, MFCreateDXGIDeviceManager,
        };

        let out_dir = std::env::temp_dir().join(format!(
            "replayrs_headless_cpu_mft_e2e_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&out_dir);
        fs::create_dir_all(&out_dir).expect("create headless e2e dir");

        let (w, h, fps) = (320u32, 240u32, 30u32);
        let aac_user_data = vec![0u8, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90];

        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
            if !mf_ok {
                if com_ok {
                    CoUninitialize();
                }
                panic!("MFStartup failed in headless CI");
            }

            let res = (|| -> Result<(), String> {
                let mut dev_opt: Option<ID3D11Device> = None;
                let mut ctx_opt: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut dev_opt),
                    None,
                    Some(&mut ctx_opt),
                )
                .map_err(|e| format!("WARP D3D11CreateDevice: {}", e))?;
                let dev = dev_opt.ok_or("WARP device null")?;
                let ctx = ctx_opt.ok_or("WARP ctx null")?;

                let mut reset_token = 0u32;
                let mut dxgi_mgr_opt: Option<IMFDXGIDeviceManager> = None;
                MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr_opt)
                    .map_err(|e| format!("MFCreateDXGIDeviceManager: {}", e))?;
                let dxgi_mgr = dxgi_mgr_opt.ok_or("dxgi_mgr null")?;
                dxgi_mgr
                    .ResetDevice(&dev, reset_token)
                    .map_err(|e| format!("ResetDevice: {}", e))?;

                // Build a synthetic NV12 color-bar frame on WARP D3D11
                let mut nv12 = vec![128u8; (w as usize) * (h as usize) * 3 / 2];
                for y in 0..(h as usize) {
                    for x in 0..(w as usize) {
                        nv12[y * (w as usize) + x] = (32 + ((x * 180) / w as usize)) as u8;
                    }
                }
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: 0,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: nv12.as_ptr() as *const _,
                    SysMemPitch: w,
                    SysMemSlicePitch: 0,
                };
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex_opt))
                    .map_err(|e| format!("CreateTexture2D(NV12): {}", e))?;
                let tex = tex_opt.ok_or("NV12 tex null")?;

                let ring = Arc::new(Mutex::new(ReplayRingBuffer::new(
                    StreamMeta {
                        width: w,
                        height: h,
                        fps,
                        codec: VideoCodec::H264,
                        video_bitrate_bps: 1_500_000,
                        video_seq_header: Vec::new(),
                        audio_tracks: 3,
                        audio_bitrate_bps: 128_000,
                        audio_user_data: aac_user_data.clone(),
                    },
                    5,
                    1,
                )));

                let enc = HardwareVideoEncoder::start(
                    dxgi_mgr,
                    dev,
                    ctx,
                    EncoderStartOptions {
                        codec: VideoCodec::H264,
                        encoder_preference: EncoderPreference::Software,
                        auto_codec_fallback: true,
                        allow_software_fallback: true,
                        quality_preset: EncoderQualityPreset::Speed,
                        low_vram_dpb: false,
                        rate_control: RateControlMode::Vbr,
                        adapter_vendor: GpuVendor::Microsoft,
                        width: w,
                        height: h,
                        fps,
                        bitrate_bps: 1_500_000,
                        gop_sec: 1,
                    },
                    ring.clone(),
                )?;

                // Push 60 frames (2.0s @ 30fps) through the real Microsoft CPU H.264 MFT
                let slot_counter = Arc::new(AtomicU32::new(0));
                let frame_dur = (10_000_000u64 / fps as u64) as i64;
                for f in 0..60i64 {
                    let pts = ((f as u128 * 10_000_000) / fps as u128) as i64;
                    if f == 30 {
                        enc.request_keyframe();
                    }
                    for _ in 0..40 {
                        let frame = GpuVideoFrame {
                            tracked: TrackedNv12Frame {
                                texture: tex.clone(),
                                lease: SlotLease::acquire(&slot_counter),
                            },
                            pts_100ns: pts,
                            duration_100ns: frame_dur,
                        };
                        if enc.submit_frame(frame) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                enc.stop();

                // Populate 3-track AAC-LC packets + 2 chapter bookmarks into the ring buffer
                let mut snap = {
                    let mut rb = ring.lock().unwrap();
                    // Minimal valid silent AAC-LC raw frame (stereo 48kHz)
                    let silent_aac: &[u8] = &[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];
                    for a in 0..93i64 {
                        let pts = ((a as u128 * 1024 * 10_000_000) / 48_000) as i64;
                        for trk in 0..3 {
                            rb.push_audio(
                                trk,
                                EncodedAudioPacket {
                                    data: PacketBytes::from(silent_aac),
                                    pts_100ns: pts,
                                    duration_100ns: 213_333,
                                },
                            );
                        }
                    }
                    rb.push_bookmark("CI Midpoint".to_string(), 10_000_000);
                    rb.snapshot(5).ok_or("Empty snapshot after CPU H.264 MFT encode")?
                };
                if snap.video.len() < 30 {
                    return Err(format!(
                        "Expected >=30 encoded CPU H.264 frames, got {}",
                        snap.video.len()
                    ));
                }
                // Ensure second bookmark sits cleanly at 1.0s inside snapshot
                snap.bookmarks = vec![
                    crate::ring_buffer::BookmarkEvent {
                        pts_100ns: 10_000_000,
                        label: "CI Midpoint".to_string(),
                    },
                ];

                // 1. Single-pass 3-track FastStart MP4 + Chapters
                let snap_path = out_dir.join("headless_3track_chapters.mp4");
                mp4_fast::write_snapshot_mp4_single_pass(&snap, &snap_path)?;
                assert!(muxer::verify_mp4_is_faststart(&snap_path)?);
                let sum = mp4_trim::inspect_mp4_summary(&snap_path)?;
                assert_eq!(sum.audio_tracks, 3, "Expected 3 audio tracks in snapshot MP4");
                assert_eq!(sum.chapter_count, 2, "Expected Start + CI Midpoint chapters");
                let (vf, _, _, _, _, _, _) = inspect_mp4(&snap_path)?;
                assert!(vf >= 30, "IMFSourceReader decoded {} frames from CPU H.264 MP4", vf);

                // 2. Hybrid MP4 3-track live write -> simulated crash truncation -> in-place repair
                let hyb_path = out_dir.join("headless_hybrid_3track.mp4");
                {
                    let mut hw =
                        HybridMp4Writer::create(&hyb_path, snap.meta.clone(), &snap.video[0])?;
                    for v in &snap.video {
                        hw.push_video(v, v.pts_100ns)?;
                    }
                    for a in &snap.audio_track1 {
                        hw.push_audio(0, a, a.pts_100ns)?;
                    }
                    for a in &snap.audio_track2 {
                        hw.push_audio(1, a, a.pts_100ns)?;
                    }
                    for a in &snap.audio_track3 {
                        hw.push_audio(2, a, a.pts_100ns)?;
                    }
                    hw.flush_fragment()?;
                    // Drop without finalize() -> simulates sudden power loss!
                }
                // Append corrupt trailing crash debris to test atomic rollback during repair
                {
                    use std::io::Write;
                    let mut f = fs::OpenOptions::new()
                        .append(true)
                        .open(&hyb_path)
                        .map_err(|e| format!("append debris: {e}"))?;
                    f.write_all(&[0, 0, 0, 64, b'm', b'o', b'o', b'f', 0xDE, 0xAD, 0xBE, 0xEF])
                        .map_err(|e| format!("write debris: {e}"))?;
                }
                let rep = repair_hybrid_mp4(&hyb_path)?;
                assert!(rep.video_frames >= 30);
                let rep_sum = mp4_trim::inspect_mp4_summary(&hyb_path)?;
                assert_eq!(rep_sum.audio_tracks, 3, "Repaired Hybrid MP4 must keep 3 audio tracks");

                // 3. Lossless GOP trim preserving all 3 audio tracks
                let trim_path = out_dir.join("headless_trimmed.mp4");
                let trim_rep = mp4_trim::trim_mp4_lossless(&snap_path, &trim_path, 0.8, 2.5)?;
                assert!(trim_rep.video_frames >= 15);
                assert!(muxer::verify_mp4_is_faststart(&trim_path)?);
                let trim_sum = mp4_trim::inspect_mp4_summary(&trim_path)?;
                assert_eq!(trim_sum.audio_tracks, 3);

                // 4. Discord 10 MiB auto-compression (with automatic SW H.264 MFT fallback)
                let disc_path = discord_compress::make_discord_output_path(&snap_path, 10);
                let drep = discord_compress::compress_mp4_for_discord(
                    &snap_path,
                    &disc_path,
                    10,
                    None,
                    |_| {},
                )?;
                assert!(drep.output_bytes > 1024 && drep.output_bytes <= 10 * 1024 * 1024);
                assert!(muxer::verify_mp4_is_faststart(&disc_path)?);
                let (dvf, _, _, _, _, _, _) = inspect_mp4(&disc_path)?;
                assert!(dvf >= 15, "Compressed Discord MP4 must decode cleanly ({} frames)", dvf);

                // 5. Long-clip / retry 64 kbps MONO + CBR Discord transcode path (regression guard
                //    against Microsoft AAC MFT 0xC00D36B4 rejection of 64 kbps stereo!)
                let mono_plan = discord_compress::plan_discord_compression(w, h, 30.0, 200.0, true, 10);
                assert_eq!(mono_plan.audio_bitrate_bps, 64_000);
                assert_eq!(mono_plan.audio_channels, 1);
                let disc_mono_path = out_dir.join("headless_discord_64k_mono_cbr.mp4");
                let mono_bytes = discord_compress::transcode_with_plan_for_test(
                    &snap_path,
                    &disc_mono_path,
                    mono_plan,
                    true,
                )?;
                assert!(mono_bytes > 1024, "64k mono CBR output must be non-empty");
                assert!(muxer::verify_mp4_is_faststart(&disc_mono_path)?);
                let (mvf, _, _, _, _, _, _) = inspect_mp4(&disc_mono_path)?;
                assert!(mvf >= 15, "64k mono CBR MP4 must decode cleanly ({} frames)", mvf);

                Ok(())
            })();

            let _ = MFShutdown();
            if com_ok {
                CoUninitialize();
            }
            let _ = fs::remove_dir_all(&out_dir);
            res.expect("headless_cpu_mft_full_pipeline_e2e failed");
        }
    }

    #[test]
    #[ignore = "Live HW E2E test: Win11 24H2+ Process Loopback + 3-Track MP4 (Mixed+Sys+Mic) + RNNoise + GPU VP Discord 10 MiB"]
    fn hw_e2e_v240_process_loopback_three_track_rnnoise() {
        let out_dir = std::env::temp_dir().join("replayrs_hw_e2e_v240_full");
        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::create_dir_all(&out_dir);

        // 1. Live Win11 24H2+ Process Loopback activation check (ExcludeProcess on svchost)
        let (pl_sup, pl_24h2) = audio::process_loopback_supported_build();
        println!("Process Loopback OS probe: supported={}, official_24h2={}", pl_sup, pl_24h2);
        if pl_sup {
            let target_pid = audio::find_process_pid_by_exe_stem("svchost")
                .or_else(|| audio::find_process_pid_by_exe_stem("explorer"))
                .expect("find standard OS process PID without OpenProcess");
            unsafe {
                let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                let client = audio::activate_process_loopback_client(
                    target_pid,
                    config::ProcessLoopbackMode::ExcludeProcess,
                )
                .expect("Live Win11 Process Loopback activation must succeed");
                drop(client);
                if com_ok {
                    CoUninitialize();
                }
            }
            println!("Live Process Loopback ActivateAudioInterfaceAsync(PID={}) OK!", target_pid);
        }

        // 2. Live 1440p60 HEVC 3-Track MP4 (Mixed default + System + Mic w/ Pure-Rust RNNoise + Process Loopback Exclude)
        let mut cfg = config::AppConfig::default();
        cfg.output_dir = out_dir.to_string_lossy().to_string();
        cfg.organize_by_app = false;
        cfg.capture_target = CaptureTargetMode::Monitor;
        cfg.capture_backend = CaptureBackend::DxgiDuplication;
        cfg.resolution_preset = ResolutionPreset::Native;
        cfg.fps = 60;
        cfg.codec = VideoCodec::Hevc;
        cfg.encoder_preference = EncoderPreference::HardwareOnly;
        cfg.video_bitrate_mbps = 30;
        cfg.keyframe_interval_sec = 1;
        cfg.replay_duration_sec = 4;
        cfg.capture_system_audio = true;
        cfg.process_loopback_mode = config::ProcessLoopbackMode::ExcludeProcess;
        cfg.process_loopback_target_exe = "svchost".to_string();
        cfg.capture_mic_audio = true;
        cfg.mic_dsp_enabled = true;
        cfg.mic_rnnoise_enabled = true;
        cfg.audio_track_mode = AudioTrackMode::MixedPlusSeparateThreeTracks;
        cfg.filename_prefix = "ThreeTrackPL".to_string();

        let eng = ReplayEngine::start(cfg, None).expect("start 3-track + ProcessLoopback + RNNoise engine");
        thread::sleep(Duration::from_millis(1200));
        sound::play_save_chime(1.0);
        eng.add_bookmark("3-Track Highlight".to_string()).expect("add bookmark");
        thread::sleep(Duration::from_millis(2200));

        let (src_path, dur) = eng.save_replay().expect("save 3-track replay");
        eng.stop();
        assert!(dur >= 2.5, "Expected >=2.5s clip, got {:.2}s", dur);
        verify_mp4_with_ffmpeg(&src_path);

        let sum = mp4_trim::inspect_mp4_summary(&src_path).expect("inspect 3-track mp4");
        assert_eq!(sum.audio_tracks, 3, "Expected 3 audio tracks");
        assert!(sum.chapter_count >= 2, "Expected embedded chapter markers");

        // Verify ffprobe sees exact 3 audio tracks: Track 1 Mixed Audio (default=1), Track 2 System Audio (0), Track 3 Microphone (0)
        let ffprobe = std::path::Path::new(r"C:\Program Files\LosslessCut\resources\ffprobe.exe");
        if ffprobe.exists() {
            let out = std::process::Command::new(ffprobe)
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    "a",
                    "-show_entries",
                    "stream=index:stream_disposition=default:stream_tags=handler_name",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&src_path)
                .output()
                .expect("ffprobe 3-track");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<&str> = stdout.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
            println!("ffprobe 3-track streams: {:?}", lines);
            assert_eq!(lines.len(), 3, "ffprobe must detect 3 audio streams: {:?}", lines);
            assert!(lines[0].contains(",1,") && lines[0].contains("Mixed Audio"), "Track 1 must be default Mixed Audio: {:?}", lines);
            assert!(lines[1].contains(",0,") && lines[1].contains("System Audio"), "Track 2 must be System Audio: {:?}", lines);
            assert!(lines[2].contains(",0,") && lines[2].contains("Microphone"), "Track 3 must be Microphone: {:?}", lines);
        }

        // 3. GPU ID3D11VideoProcessor Discord 10 MiB Auto-Compression benchmark on the 1440p60 3-track clip!
        let dst_path = discord_compress::make_discord_output_path(&src_path, 10);
        let t0 = Instant::now();
        let drep = discord_compress::compress_mp4_for_discord(&src_path, &dst_path, 10, None, |_| {})
            .expect("GPU VP Discord 10 MiB compress");
        println!(
            "GPU VP Discord 10 MiB compress OK: {:.2} MiB ({}x{} @ {}fps) in {} ms",
            drep.output_bytes as f64 / (1024.0 * 1024.0),
            drep.out_width,
            drep.out_height,
            drep.out_fps,
            t0.elapsed().as_millis()
        );
        assert!(drep.output_bytes > 50_000 && drep.output_bytes <= 10 * 1024 * 1024);
        assert!(muxer::verify_mp4_is_faststart(&dst_path).unwrap());
        verify_mp4_with_ffmpeg(&dst_path);

        let _ = fs::remove_dir_all(&out_dir);
    }
}

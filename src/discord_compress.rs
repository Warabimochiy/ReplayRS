//! Pure-Win32 / Media Foundation 1-Click Discord 10 MiB / 20 MiB Auto-Compressor.
//!
//! Runs strictly inside the isolated `--settings` UI process (0% daemon CPU/RAM impact, zero
//! FFmpeg or external dependencies, zero `VCRUNTIME140.dll`).
//!
//! Pipeline:
//!   `IMFSourceReader` (HW-accelerated decode -> NV12 + 48kHz PCM)
//!   -> smart resolution/FPS/bitrate budget planner (4% container safety margin)
//!   -> stride-aware pure-Rust bilinear NV12 downscaler (when downscaling is needed)
//!   -> `IMFSinkWriter` (HW H.264 MFT w/ automatic SW fallback + AAC-LC)
//!   -> automatic single retry if VBR overshoot ever exceeds hard MiB limit
//!   -> FastStart (`moov`-before-`mdat`) relocation for instant Discord playback.

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};
use crate::muxer::apply_mp4_faststart_safe;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{Interface, GUID, PCWSTR, VARIANT};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_Main, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMF2DBuffer, IMFAttributes, IMFMediaType, IMFSample,
    IMFSinkWriter, IMFSourceReader, MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio,
    MFMediaType_Video, MFNominalRange_16_235, MFShutdown, MFStartup,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransferMatrix_BT709,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_TRANSCODE_CONTAINERTYPE, MF_VERSION, MFVideoTransFunc_709,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscordCompressPlan {
    pub target_limit_bytes: u64,
    pub budget_bytes: u64,
    pub out_width: u32,
    pub out_height: u32,
    pub out_fps: u32,
    pub video_bitrate_bps: u32,
    pub audio_bitrate_bps: u32,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DiscordCompressReport {
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub out_width: u32,
    pub out_height: u32,
    pub out_fps: u32,
    pub duration_sec: f64,
    pub retried_for_size: bool,
}

/// Compute a balanced resolution, FPS, video bitrate, and audio bitrate plan to fit `duration_sec`
/// cleanly inside `target_mib` MiB with a 4% container/VBR safety margin (9.60 / 19.20 MiB).
pub fn plan_discord_compression(
    src_width: u32,
    src_height: u32,
    src_fps: f64,
    duration_sec: f64,
    has_audio: bool,
    target_mib: u32,
) -> DiscordCompressPlan {
    let target_mib = target_mib.clamp(2, 500);
    let target_limit_bytes = (target_mib as u64) * 1024 * 1024;
    // 4% margin for MP4 container overhead + HW VBR overshoot
    let budget_bytes = (target_limit_bytes * 96) / 100;
    let safe_dur = duration_sec.max(0.5);
    let total_bps = ((budget_bytes as f64 * 8.0) / safe_dur).floor() as u64;

    let audio_bitrate_bps = if !has_audio {
        0
    } else if total_bps >= 1_200_000 {
        128_000
    } else if total_bps >= 550_000 {
        96_000
    } else {
        64_000
    };

    let video_bitrate_bps = total_bps
        .saturating_sub(audio_bitrate_bps as u64)
        .clamp(160_000, 18_000_000) as u32;

    let clean_src_fps = if src_fps.is_finite() && src_fps >= 10.0 {
        src_fps.min(120.0)
    } else {
        60.0
    };
    let out_fps = if clean_src_fps > 45.0 && video_bitrate_bps >= 2_400_000 {
        60
    } else if clean_src_fps > 26.0 {
        30
    } else {
        clean_src_fps.round().clamp(15.0, 30.0) as u32
    };

    // Scale resolution down gracefully so bits-per-pixel stays crisp instead of macroblocking
    let max_h = if (out_fps >= 50 && video_bitrate_bps >= 4_500_000)
        || (out_fps <= 30 && video_bitrate_bps >= 2_400_000)
    {
        1080
    } else if (out_fps >= 50 && video_bitrate_bps >= 2_200_000)
        || (out_fps <= 30 && video_bitrate_bps >= 1_000_000)
    {
        720
    } else if video_bitrate_bps >= 550_000 {
        540
    } else if video_bitrate_bps >= 320_000 {
        480
    } else {
        360
    };

    let sw = src_width.max(64);
    let sh = src_height.max(64);
    let (out_width, out_height) = if sh > max_h {
        let scale = max_h as f64 / sh as f64;
        let nw = (((sw as f64 * scale).round() as u32) / 2 * 2).max(64);
        let nh = ((max_h / 2) * 2).max(64);
        (nw, nh)
    } else {
        (((sw / 2) * 2).max(64), ((sh / 2) * 2).max(64))
    };

    DiscordCompressPlan {
        target_limit_bytes,
        budget_bytes,
        out_width,
        out_height,
        out_fps,
        video_bitrate_bps,
        audio_bitrate_bps,
    }
}

/// Build sibling destination path `<stem>_discord10MB.mp4` (auto-suffixing if it already exists).
pub fn make_discord_output_path(src_path: &Path, target_mib: u32) -> PathBuf {
    let parent = src_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let mut dst = parent.join(format!("{}_discord{}MB.mp4", stem, target_mib));
    if dst.exists() {
        for n in 1..=99u32 {
            let cand = parent.join(format!("{}_discord{}MB_{:02}.mp4", stem, target_mib, n));
            if !cand.exists() {
                dst = cand;
                break;
            }
        }
    }
    dst
}

/// Compress `src_path` to fit cleanly inside `target_mib` MiB (e.g. 10 or 20 MiB) for Discord.
/// `on_progress` receives progress in `0.0..=1.0`.
pub fn compress_mp4_for_discord<F>(
    src_path: &Path,
    dst_path: &Path,
    target_mib: u32,
    cancel: Option<Arc<AtomicBool>>,
    mut on_progress: F,
) -> Result<DiscordCompressReport, String>
where
    F: FnMut(f32),
{
    if src_path == dst_path {
        return Err("Output path must differ from source path".to_string());
    }
    if !src_path.is_file() {
        return Err("Source MP4 file does not exist".to_string());
    }

    // Fast inspection via our pure-Rust MP4 parser for accurate duration & native dimensions
    let summary = crate::mp4_trim::inspect_mp4_summary(src_path).ok();
    let duration_sec = summary
        .as_ref()
        .map(|s| s.duration_sec)
        .filter(|&d| d.is_finite() && d > 0.05)
        .unwrap_or(10.0);

    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
        if !mf_ok {
            if com_ok {
                CoUninitialize();
            }
            return Err("Media Foundation initialization failed".to_string());
        }

        let result = (|| -> Result<DiscordCompressReport, String> {
            let probe = probe_source_media(src_path)?;
            let src_w = probe.width.max(summary.as_ref().map(|s| s.width).unwrap_or(1280));
            let src_h = probe.height.max(summary.as_ref().map(|s| s.height).unwrap_or(720));
            let eff_dur = if probe.duration_sec > 0.05 {
                probe.duration_sec
            } else {
                duration_sec
            };

            let mut plan = plan_discord_compression(
                src_w,
                src_h,
                probe.fps,
                eff_dur,
                probe.has_audio,
                target_mib,
            );

            let mut retried = false;
            for attempt in 0..2 {
                let use_cbr = attempt == 1;
                let progress_base = if attempt == 0 { 0.0 } else { 0.5 };
                let progress_span = if attempt == 0 { 0.92 } else { 0.45 };

                transcode_once(
                    src_path,
                    dst_path,
                    src_w,
                    src_h,
                    probe.has_audio,
                    eff_dur,
                    plan,
                    use_cbr,
                    cancel.as_deref(),
                    |p| on_progress((progress_base + p * progress_span).clamp(0.0, 0.96)),
                )?;

                if let Some(ref c) = cancel {
                    if c.load(Ordering::Relaxed) {
                        let _ = fs::remove_file(dst_path);
                        return Err("Cancelled".to_string());
                    }
                }

                // Relocate `moov` before `mdat` so Discord starts playback immediately
                let _ = apply_mp4_faststart_safe(dst_path);
                let out_bytes = fs::metadata(dst_path)
                    .map_err(|e| format!("stat compressed mp4: {}", e))?
                    .len();

                if out_bytes <= plan.target_limit_bytes || attempt == 1 {
                    on_progress(1.0);
                    return Ok(DiscordCompressReport {
                        output_path: dst_path.to_path_buf(),
                        output_bytes: out_bytes,
                        out_width: plan.out_width,
                        out_height: plan.out_height,
                        out_fps: plan.out_fps,
                        duration_sec: eff_dur,
                        retried_for_size: retried,
                    });
                }

                // VBR overshoot above hard MiB ceiling: recalculate tighter CBR bitrate and retry once
                retried = true;
                let ratio = (plan.budget_bytes as f64 / out_bytes.max(1) as f64) * 0.90;
                plan.video_bitrate_bps = ((plan.video_bitrate_bps as f64 * ratio) as u32).max(120_000);
                if plan.audio_bitrate_bps > 64_000 {
                    plan.audio_bitrate_bps = 64_000;
                }
                let _ = fs::remove_file(dst_path);
            }

            Err("Unexpected compression loop termination".to_string())
        })();

        let _ = MFShutdown();
        if com_ok {
            CoUninitialize();
        }
        if result.is_err() {
            let _ = fs::remove_file(dst_path);
        }
        result
    }
}

struct SourceMediaProbe {
    width: u32,
    height: u32,
    fps: f64,
    has_audio: bool,
    duration_sec: f64,
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

unsafe fn open_source_reader(src_path: &Path) -> Result<IMFSourceReader, String> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 2).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let attrs = attrs.ok_or("MFCreateAttributes null")?;
    let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);

    let wide: Vec<u16> = src_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
        .map_err(|e| format!("MFCreateSourceReaderFromURL: {}", e))
}

unsafe fn probe_source_media(src_path: &Path) -> Result<SourceMediaProbe, String> {
    let reader = open_source_reader(src_path)?;
    let v_native = reader
        .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
        .map_err(|e| format!("No readable video stream: {}", e))?;

    let (width, height) = v_native
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .map(unpack_u64)
        .unwrap_or((1920, 1080));
    let fps = v_native
        .GetUINT64(&MF_MT_FRAME_RATE)
        .map(|v| {
            let (num, den) = unpack_u64(v);
            if den > 0 {
                num as f64 / den as f64
            } else {
                60.0
            }
        })
        .unwrap_or(60.0);

    let has_audio = reader
        .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
        .is_ok();

    let duration_sec = crate::mp4_trim::inspect_mp4_summary(src_path)
        .map(|s| s.duration_sec)
        .unwrap_or(0.0);

    Ok(SourceMediaProbe {
        width,
        height,
        fps,
        has_audio,
        duration_sec,
    })
}

#[allow(clippy::too_many_arguments)]
unsafe fn transcode_once<F>(
    src_path: &Path,
    dst_path: &Path,
    src_w: u32,
    src_h: u32,
    has_audio: bool,
    duration_sec: f64,
    plan: DiscordCompressPlan,
    force_cbr: bool,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(f32),
{
    let reader = open_source_reader(src_path)?;

    // Configure video stream -> NV12
    let v_dec_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
    v_dec_type
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("{e}"))?;
    v_dec_type
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
        .map_err(|e| format!("{e}"))?;
    reader
        .SetCurrentMediaType(
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
            None,
            &v_dec_type,
        )
        .map_err(|e| format!("SetCurrentMediaType(video NV12): {}", e))?;

    // Actual decoded NV12 dimensions (may include decoder alignment)
    let cur_v = reader
        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
        .map_err(|e| format!("GetCurrentMediaType(video): {}", e))?;
    let (dec_w, dec_h) = cur_v
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .map(unpack_u64)
        .unwrap_or((src_w, src_h));

    // Configure audio stream -> 48kHz stereo 16-bit PCM (if audio exists & planned)
    let encode_audio = has_audio && plan.audio_bitrate_bps > 0;
    let audio_stream_sel = if encode_audio {
        let a_dec_type: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        a_dec_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("{e}"))?;
        a_dec_type
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("{e}"))?;
        a_dec_type
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("{e}"))?;
        a_dec_type
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("{e}"))?;
        a_dec_type
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
            .map_err(|e| format!("{e}"))?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                None,
                &a_dec_type,
            )
            .is_ok()
    } else {
        false
    };

    // Disable any extra streams (e.g. Track 2 Mic or Chapter text track) so reader only decodes primary video + audio
    let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    let _ = reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true);
    if audio_stream_sel {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true);
    }

    // Create SinkWriter with HW transforms enabled (auto HW H.264 -> SW H.264 fallback)
    let mut w_attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut w_attrs, 4).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let w_attrs = w_attrs.ok_or("MFCreateAttributes null")?;
    let _ = w_attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
    let _ = w_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    let _ = w_attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);

    let dst_wide: Vec<u16> = dst_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let writer: IMFSinkWriter =
        MFCreateSinkWriterFromURL(PCWSTR(dst_wide.as_ptr()), None, &w_attrs)
            .map_err(|e| format!("MFCreateSinkWriterFromURL: {}", e))?;

    // Output H.264 type
    let v_out: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
    v_out
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetUINT32(&MF_MT_AVG_BITRATE, plan.video_bitrate_bps)
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(plan.out_width, plan.out_height))
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(plan.out_fps, 1))
        .map_err(|e| format!("{e}"))?;
    v_out
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
        .map_err(|e| format!("{e}"))?;
    let _ = v_out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32);
    let _ = v_out.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
    let _ = v_out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    let _ = v_out.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    let _ = v_out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);

    let v_stream_idx = writer
        .AddStream(&v_out)
        .map_err(|e| format!("AddStream(H.264): {}", e))?;

    // Input NV12 type for SinkWriter
    let v_in: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
    v_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("{e}"))?;
    v_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
        .map_err(|e| format!("{e}"))?;
    v_in.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| format!("{e}"))?;
    v_in.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(plan.out_width, plan.out_height))
        .map_err(|e| format!("{e}"))?;
    v_in.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(plan.out_fps, 1))
        .map_err(|e| format!("{e}"))?;
    v_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
        .map_err(|e| format!("{e}"))?;
    let _ = v_in.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
    let _ = v_in.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    let _ = v_in.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    let _ = v_in.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);

    writer
        .SetInputMediaType(v_stream_idx, &v_in, None)
        .map_err(|e| format!("SetInputMediaType(NV12): {}", e))?;

    // Best-effort ICodecAPI rate control tuning (strict bitrate ceiling for Discord limit)
    let mut raw_codec_api: *mut std::ffi::c_void = std::ptr::null_mut();
    if writer
        .GetServiceForStream(
            v_stream_idx,
            &GUID::zeroed(),
            &ICodecAPI::IID,
            &mut raw_codec_api,
        )
        .is_ok()
        && !raw_codec_api.is_null()
    {
        let codec_api = ICodecAPI::from_raw(raw_codec_api);
        let rc_mode = if force_cbr {
            eAVEncCommonRateControlMode_CBR.0 as u32
        } else {
            eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32
        };
        let _ = codec_api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &VARIANT::from(rc_mode));
        let _ = codec_api.SetValue(
            &CODECAPI_AVEncCommonMeanBitRate,
            &VARIANT::from(plan.video_bitrate_bps),
        );
        let max_bps = if force_cbr {
            plan.video_bitrate_bps
        } else {
            ((plan.video_bitrate_bps as u64 * 108) / 100).min(u32::MAX as u64) as u32
        };
        let _ = codec_api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(max_bps));
        let _ = codec_api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
        let _ = codec_api.SetValue(
            &CODECAPI_AVEncMPVGOPSize,
            &VARIANT::from((plan.out_fps * 2).max(30)),
        );
    }

    // Audio stream (AAC output <- 48kHz stereo PCM input)
    let a_stream_idx = if audio_stream_sel {
        let a_out: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        a_out
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, plan.audio_bitrate_bps / 8)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
            .map_err(|e| format!("{e}"))?;
        a_out
            .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
            .map_err(|e| format!("{e}"))?;

        let idx = writer
            .AddStream(&a_out)
            .map_err(|e| format!("AddStream(AAC): {}", e))?;

        let a_in: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
        a_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("{e}"))?;
        a_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (AUDIO_CHANNELS * 2) as u32)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * (AUDIO_CHANNELS as u32) * 2,
        )
        .map_err(|e| format!("{e}"))?;

        writer
            .SetInputMediaType(idx, &a_in, None)
            .map_err(|e| format!("SetInputMediaType(PCM): {}", e))?;
        Some(idx)
    } else {
        None
    };

    writer
        .BeginWriting()
        .map_err(|e| format!("SinkWriter BeginWriting: {}", e))?;

    let need_scale = dec_w != plan.out_width || dec_h != plan.out_height;
    let out_nv12_bytes = (plan.out_width as usize) * (plan.out_height as usize) * 3 / 2;
    let mut scaled_nv12 = if need_scale {
        vec![0u8; out_nv12_bytes]
    } else {
        Vec::new()
    };

    let min_v_step_100ns = (10_000_000i64 / plan.out_fps.max(1) as i64) * 9 / 10;
    let dur_100ns_total = (duration_sec.max(0.5) * 10_000_000.0) as f64;
    let mut last_written_v_pts: i64 = i64::MIN / 2;
    let mut video_done = false;
    let mut audio_done = a_stream_idx.is_none();
    let mut wrote_any_video = false;
    let mut wrote_any_audio = false;

    // Interleaved read-from-video / read-from-audio pump so memory stays O(1)
    let mut next_v_ts: i64 = 0;
    let mut next_a_ts: i64 = 0;

    while !video_done || !audio_done {
        if let Some(c) = cancel {
            if c.load(Ordering::Relaxed) {
                return Err("Cancelled".to_string());
            }
        }

        let pull_video = !video_done && (audio_done || next_v_ts <= next_a_ts);
        let stream_req = if pull_video {
            MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
        } else {
            MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32
        };

        let mut flags = 0u32;
        let mut ts = 0i64;
        let mut sample_opt: Option<IMFSample> = None;
        reader
            .ReadSample(
                stream_req,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )
            .map_err(|e| format!("ReadSample: {}", e))?;

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            if pull_video {
                video_done = true;
            } else {
                audio_done = true;
            }
            continue;
        }

        let Some(sample) = sample_opt else {
            continue;
        };

        if pull_video {
            next_v_ts = ts;
            // Frame-rate decimation when down-converting 60fps -> 30fps
            if wrote_any_video && ts - last_written_v_pts < min_v_step_100ns {
                continue;
            }

            let out_sample = if need_scale {
                scale_nv12_sample(
                    &sample,
                    dec_w,
                    dec_h,
                    plan.out_width,
                    plan.out_height,
                    &mut scaled_nv12,
                    ts,
                    10_000_000 / plan.out_fps.max(1) as i64,
                )?
            } else {
                // Ensure tight contiguous NV12 packing (some decoders output padded stride > width)
                repack_nv12_if_padded(&sample, dec_w, dec_h, ts)?
            };

            writer
                .WriteSample(v_stream_idx, &out_sample)
                .map_err(|e| format!("WriteSample(video): {}", e))?;
            last_written_v_pts = ts;
            wrote_any_video = true;
            on_progress((ts.max(0) as f64 / dur_100ns_total) as f32);
        } else if let Some(a_idx) = a_stream_idx {
            next_a_ts = ts;
            writer
                .WriteSample(a_idx, &sample)
                .map_err(|e| format!("WriteSample(audio): {}", e))?;
            wrote_any_audio = true;
        }
    }

    if !wrote_any_video {
        return Err("No video frames could be decoded from source MP4".to_string());
    }
    if let Some(a_idx) = a_stream_idx {
        if !wrote_any_audio {
            let _ = writer.SendStreamTick(a_idx, last_written_v_pts.max(0));
        }
    }

    writer
        .Finalize()
        .map_err(|e| format!("SinkWriter Finalize: {}", e))?;
    Ok(())
}

/// Extract `(ptr, stride, len)` from an `IMFSample`, handling both `IMF2DBuffer` (pitched DXVA/NV12)
/// and contiguous `IMFMediaBuffer`, and scale to tight `(dst_w, dst_h)` NV12.
#[allow(clippy::too_many_arguments)]
unsafe fn scale_nv12_sample(
    src_sample: &IMFSample,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    dst_buf: &mut [u8],
    ts_100ns: i64,
    dur_100ns: i64,
) -> Result<IMFSample, String> {
    let mb = src_sample
        .ConvertToContiguousBuffer()
        .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;

    if let Ok(buf2d) = mb.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        buf2d
            .Lock2D(&mut scan0, &mut pitch)
            .map_err(|e| format!("Lock2D: {}", e))?;
        let stride = pitch.unsigned_abs() as usize;
        let total_needed = stride * (src_h as usize) * 3 / 2;
        if !scan0.is_null() && stride >= src_w as usize {
            let slice = std::slice::from_raw_parts(scan0, total_needed);
            scale_nv12_bilinear(
                slice,
                src_w as usize,
                src_h as usize,
                stride,
                dst_buf,
                dst_w as usize,
                dst_h as usize,
            );
        }
        let _ = buf2d.Unlock2D();
    } else {
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        mb.Lock(&mut ptr, None, Some(&mut cur_len))
            .map_err(|e| format!("Lock: {}", e))?;
        let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
        let stride = src_w as usize;
        if slice.len() >= stride * (src_h as usize) * 3 / 2 {
            scale_nv12_bilinear(
                slice,
                src_w as usize,
                src_h as usize,
                stride,
                dst_buf,
                dst_w as usize,
                dst_h as usize,
            );
        }
        let _ = mb.Unlock();
    }

    make_nv12_sample(dst_buf, ts_100ns, dur_100ns)
}

unsafe fn repack_nv12_if_padded(
    src_sample: &IMFSample,
    w: u32,
    h: u32,
    ts_100ns: i64,
) -> Result<IMFSample, String> {
    let mb = src_sample
        .ConvertToContiguousBuffer()
        .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;
    if let Ok(buf2d) = mb.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
            let stride = pitch.unsigned_abs() as usize;
            let uw = w as usize;
            let uh = h as usize;
            if stride == uw {
                let _ = buf2d.Unlock2D();
                return Ok(src_sample.clone());
            }
            if !scan0.is_null() && stride > uw {
                let src = std::slice::from_raw_parts(scan0, stride * uh * 3 / 2);
                let mut tight = vec![0u8; uw * uh * 3 / 2];
                for y in 0..uh {
                    tight[y * uw..(y + 1) * uw].copy_from_slice(&src[y * stride..y * stride + uw]);
                }
                let src_uv = &src[stride * uh..];
                let dst_uv = &mut tight[uw * uh..];
                for y in 0..(uh / 2) {
                    dst_uv[y * uw..(y + 1) * uw]
                        .copy_from_slice(&src_uv[y * stride..y * stride + uw]);
                }
                let _ = buf2d.Unlock2D();
                let dur = src_sample.GetSampleDuration().unwrap_or(166_667);
                return make_nv12_sample(&tight, ts_100ns, dur);
            }
            let _ = buf2d.Unlock2D();
        }
    }
    Ok(src_sample.clone())
}

unsafe fn make_nv12_sample(
    nv12: &[u8],
    ts_100ns: i64,
    dur_100ns: i64,
) -> Result<IMFSample, String> {
    let buf =
        MFCreateMemoryBuffer(nv12.len() as u32).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
    let mut ptr = std::ptr::null_mut();
    buf.Lock(&mut ptr, None, None)
        .map_err(|e| format!("Lock out nv12: {e}"))?;
    std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
    let _ = buf.Unlock();
    let _ = buf.SetCurrentLength(nv12.len() as u32);

    let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
    sample
        .AddBuffer(&buf)
        .map_err(|e| format!("AddBuffer: {e}"))?;
    let _ = sample.SetSampleTime(ts_100ns);
    let _ = sample.SetSampleDuration(dur_100ns.max(1));
    Ok(sample)
}

/// Fast pure-Rust fixed-point bilinear NV12 scaler (Y plane + interleaved UV plane).
pub fn scale_nv12_bilinear(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    if src_w < 2 || src_h < 2 || dst_w < 2 || dst_h < 2 || src_stride < src_w {
        return;
    }
    if src.len() < src_stride * src_h * 3 / 2 || dst.len() < dst_w * dst_h * 3 / 2 {
        return;
    }

    // 1. Luma Y plane (16.16 fixed point)
    let x_step = (((src_w - 1) as u64) << 16) / (dst_w - 1).max(1) as u64;
    let y_step = (((src_h - 1) as u64) << 16) / (dst_h - 1).max(1) as u64;

    for dy in 0..dst_h {
        let sy_fp = (dy as u64) * y_step;
        let sy0 = (sy_fp >> 16) as usize;
        let sy1 = (sy0 + 1).min(src_h - 1);
        let wy1 = (sy_fp & 0xFFFF) as u32;
        let wy0 = 65536 - wy1;
        let row0 = &src[sy0 * src_stride..sy0 * src_stride + src_w];
        let row1 = &src[sy1 * src_stride..sy1 * src_stride + src_w];
        let out_row = &mut dst[dy * dst_w..(dy + 1) * dst_w];

        let mut sx_fp = 0u64;
        for px in out_row.iter_mut() {
            let sx0 = (sx_fp >> 16) as usize;
            let sx1 = (sx0 + 1).min(src_w - 1);
            let wx1 = (sx_fp & 0xFFFF) as u32;
            let wx0 = 65536 - wx1;
            let top = row0[sx0] as u32 * wx0 + row0[sx1] as u32 * wx1;
            let bot = row1[sx0] as u32 * wx0 + row1[sx1] as u32 * wx1;
            let val = ((top as u64 * wy0 as u64 + bot as u64 * wy1 as u64 + (1u64 << 31)) >> 32)
                .min(255) as u8;
            *px = val;
            sx_fp += x_step;
        }
    }

    // 2. Chroma UV plane (interleaved pairs, half width & height)
    let src_uv = &src[src_stride * src_h..];
    let dst_uv = &mut dst[dst_w * dst_h..];
    let src_cw = src_w / 2;
    let src_ch = src_h / 2;
    let dst_cw = dst_w / 2;
    let dst_ch = dst_h / 2;
    let cx_step = (((src_cw.saturating_sub(1)) as u64) << 16) / (dst_cw.saturating_sub(1)).max(1) as u64;
    let cy_step = (((src_ch.saturating_sub(1)) as u64) << 16) / (dst_ch.saturating_sub(1)).max(1) as u64;

    for dy in 0..dst_ch {
        let sy_fp = (dy as u64) * cy_step;
        let sy0 = (sy_fp >> 16) as usize;
        let sy1 = (sy0 + 1).min(src_ch - 1);
        let wy1 = (sy_fp & 0xFFFF) as u32;
        let wy0 = 65536 - wy1;
        let row0 = &src_uv[sy0 * src_stride..sy0 * src_stride + src_w];
        let row1 = &src_uv[sy1 * src_stride..sy1 * src_stride + src_w];
        let out_row = &mut dst_uv[dy * dst_w..(dy + 1) * dst_w];

        let mut sx_fp = 0u64;
        for dx in 0..dst_cw {
            let sx0 = ((sx_fp >> 16) as usize).min(src_cw - 1);
            let sx1 = (sx0 + 1).min(src_cw - 1);
            let wx1 = (sx_fp & 0xFFFF) as u32;
            let wx0 = 65536 - wx1;
            for ch in 0..2 {
                let top = row0[sx0 * 2 + ch] as u32 * wx0 + row0[sx1 * 2 + ch] as u32 * wx1;
                let bot = row1[sx0 * 2 + ch] as u32 * wx0 + row1[sx1 * 2 + ch] as u32 * wx1;
                let val =
                    ((top as u64 * wy0 as u64 + bot as u64 * wy1 as u64 + (1u64 << 31)) >> 32)
                        .min(255) as u8;
                out_row[dx * 2 + ch] = val;
            }
            sx_fp += cx_step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_planner_scales_gracefully_for_10mib_and_20mib() {
        // 15s 1440p60 clip into 10 MiB (~5.37 Mbps budget) -> 1080p60 with 128k audio
        let p15 = plan_discord_compression(2560, 1440, 60.0, 15.0, true, 10);
        assert_eq!(p15.target_limit_bytes, 10 * 1024 * 1024);
        assert_eq!(p15.out_width, 1920);
        assert_eq!(p15.out_height, 1080);
        assert_eq!(p15.out_fps, 60);
        assert_eq!(p15.audio_bitrate_bps, 128_000);
        assert!(p15.video_bitrate_bps > 4_800_000 && p15.video_bitrate_bps < 5_400_000);

        // 60s 1440p60 clip into 10 MiB (~1.34 Mbps budget) -> 720p30 with 128k audio
        let p60 = plan_discord_compression(2560, 1440, 60.0, 60.0, true, 10);
        assert_eq!(p60.out_width, 1280);
        assert_eq!(p60.out_height, 720);
        assert_eq!(p60.out_fps, 30);
        assert!(p60.video_bitrate_bps > 1_100_000 && p60.video_bitrate_bps < 1_300_000);

        // 180s 1080p60 clip into 10 MiB (~447 kbps budget) -> 480p30 with 64k audio
        let p180 = plan_discord_compression(1920, 1080, 60.0, 180.0, true, 10);
        assert_eq!(p180.out_height, 480);
        assert_eq!(p180.out_width % 2, 0);
        assert_eq!(p180.out_fps, 30);
        assert_eq!(p180.audio_bitrate_bps, 64_000);

        // 60s 1440p60 clip into 20 MiB (~2.68 Mbps budget) -> 1080p30 or 720p60
        let p60_20 = plan_discord_compression(2560, 1440, 60.0, 60.0, true, 20);
        assert_eq!(p60_20.target_limit_bytes, 20 * 1024 * 1024);
        assert!(p60_20.video_bitrate_bps > 2_400_000);

        // Never upscales a 720p source
        let p720 = plan_discord_compression(1280, 720, 60.0, 10.0, true, 10);
        assert_eq!((p720.out_width, p720.out_height), (1280, 720));
    }

    #[test]
    fn nv12_bilinear_scaler_preserves_uniform_color_and_handles_padded_stride() {
        let (sw, sh, stride) = (16usize, 12usize, 32usize);
        let (dw, dh) = (8usize, 6usize);
        let mut src = vec![0u8; stride * sh * 3 / 2];
        // Fill Y=200 inside active area, garbage 0x00 in padding
        for y in 0..sh {
            for x in 0..sw {
                src[y * stride + x] = 200;
            }
        }
        // Fill U=90, V=170 in UV plane
        let uv_off = stride * sh;
        for y in 0..(sh / 2) {
            for x in 0..(sw / 2) {
                src[uv_off + y * stride + x * 2] = 90;
                src[uv_off + y * stride + x * 2 + 1] = 170;
            }
        }

        let mut dst = vec![0u8; dw * dh * 3 / 2];
        scale_nv12_bilinear(&src, sw, sh, stride, &mut dst, dw, dh);
        assert!(dst[..dw * dh].iter().all(|&v| v == 200));
        let dst_uv = &dst[dw * dh..];
        for pair in dst_uv.chunks_exact(2) {
            assert_eq!(pair, &[90, 170]);
        }
    }
}

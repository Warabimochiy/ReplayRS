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
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_Main, CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, ICodecAPI, IMF2DBuffer, IMF2DBuffer2, IMFAttributes, IMFMediaType,
    IMFSample, IMFSinkWriter, IMFSourceReader, MF2DBuffer_LockFlags_Read, MFCreateAttributes,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFNominalRange_16_235,
    MFShutdown, MFStartup, MFTranscodeContainerType_MPEG4, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransferMatrix_BT709,
    MFAudioFormat_AAC, MFAudioFormat_PCM, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_TRANSCODE_CONTAINERTYPE, MF_VERSION,
    MFVideoTransFunc_709,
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
    /// AAC channel count matching Microsoft AAC MFT's supported bitrate table:
    /// `2` (stereo) for 96/128/160/192 kbps; `1` (mono) for 64 kbps (64k stereo fails `0xC00D36B4`!).
    pub audio_channels: u16,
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

    // Microsoft's Windows AAC Encoder MFT supports 96/128/160/192 kbps for 48 kHz stereo (2ch)
    // and 48/64/96/128/160/192 kbps for 48 kHz mono (1ch). Requesting 64 kbps stereo fails with
    // MF_E_INVALIDMEDIATYPE (0xC00D36B4), so low-budget long clips cleanly switch to 64 kbps mono!
    let (audio_bitrate_bps, audio_channels) = if !has_audio {
        (0, 0)
    } else if total_bps >= 1_200_000 {
        (128_000, AUDIO_CHANNELS)
    } else if total_bps >= 550_000 {
        (96_000, AUDIO_CHANNELS)
    } else {
        (64_000, 1)
    };

    let video_bitrate_bps = total_bps
        .saturating_sub(audio_bitrate_bps as u64)
        .clamp(64_000, 18_000_000) as u32;

    let clean_src_fps = if src_fps.is_finite() && src_fps >= 10.0 {
        src_fps.min(120.0)
    } else {
        60.0
    };
    let out_fps = if clean_src_fps > 45.0 && video_bitrate_bps >= 2_400_000 {
        60
    } else if video_bitrate_bps < 220_000 {
        clean_src_fps.round().clamp(15.0, 20.0) as u32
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
    } else if video_bitrate_bps >= 180_000 {
        360
    } else {
        240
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
        audio_channels,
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

#[cfg(test)]
pub fn transcode_with_plan_for_test(
    src_path: &Path,
    dst_path: &Path,
    plan: DiscordCompressPlan,
    force_cbr: bool,
) -> Result<u64, String> {
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
        if !mf_ok {
            if com_ok {
                CoUninitialize();
            }
            return Err("MFStartup failed".to_string());
        }
        let res = (|| -> Result<u64, String> {
            let probe = probe_source_media(src_path)?;
            transcode_once(
                src_path,
                dst_path,
                probe.width,
                probe.height,
                probe.has_audio,
                probe.duration_sec.max(1.0),
                plan,
                force_cbr,
                false,
                None,
                |_| {},
            )?;
            let _ = apply_mp4_faststart_safe(dst_path);
            Ok(fs::metadata(dst_path)
                .map_err(|e| format!("stat: {e}"))?
                .len())
        })();
        let _ = MFShutdown();
        if com_ok {
            CoUninitialize();
        }
        res
    }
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
            // Prefer MP4 display dimensions (capped by decoded frame size) so 1080p clips whose
            // SPS reports macroblock-aligned 1088px crop cleanly, while smaller clips (e.g. 640x360)
            // never get inflated when summary metadata is unavailable.
            let (src_w, src_h) = match summary.as_ref().filter(|s| s.width >= 2 && s.height >= 2) {
                Some(s) => (
                    if probe.width >= 2 {
                        s.width.min(probe.width)
                    } else {
                        s.width
                    },
                    if probe.height >= 2 {
                        s.height.min(probe.height)
                    } else {
                        s.height
                    },
                ),
                None => (probe.width.max(2), probe.height.max(2)),
            };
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

                // Try HW transforms first; automatically fall back to pure SW H.264 MFT on
                // headless VMs or drivers that reject the target profile/resolution.
                let hw_res = transcode_once(
                    src_path,
                    dst_path,
                    src_w,
                    src_h,
                    probe.has_audio,
                    eff_dur,
                    plan,
                    use_cbr,
                    true,
                    cancel.as_deref(),
                    |p| on_progress((progress_base + p * progress_span).clamp(0.0, 0.96)),
                );
                if let Err(hw_err) = hw_res {
                    if cancel.as_deref().map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
                        let _ = fs::remove_file(dst_path);
                        return Err("Cancelled".to_string());
                    }
                    let _ = fs::remove_file(dst_path);
                    crate::diag::log_warn(
                        "discord_compress",
                        &format!("HW transcode failed ({}); retrying with SW H.264 MFT", hw_err),
                    );
                    transcode_once(
                        src_path,
                        dst_path,
                        src_w,
                        src_h,
                        probe.has_audio,
                        eff_dur,
                        plan,
                        use_cbr,
                        false,
                        cancel.as_deref(),
                        |p| on_progress((progress_base + p * progress_span).clamp(0.0, 0.96)),
                    )?;
                }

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

                if out_bytes <= plan.target_limit_bytes {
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
                if attempt == 1 {
                    return Err(format!(
                        "Compressed clip ({:.2} MiB) still exceeds {} MiB Discord limit (trim clip shorter first)",
                        out_bytes as f64 / (1024.0 * 1024.0),
                        target_mib
                    ));
                }

                // VBR overshoot above hard MiB ceiling: recalculate tighter CBR bitrate and retry once
                // (dropping audio to 64 kbps MONO — supported by Windows AAC MFT, unlike 64k stereo!)
                retried = true;
                let ratio = (plan.budget_bytes as f64 / out_bytes.max(1) as f64) * 0.90;
                plan.video_bitrate_bps = ((plan.video_bitrate_bps as f64 * ratio) as u32).max(48_000);
                if plan.audio_bitrate_bps > 64_000 {
                    plan.audio_bitrate_bps = 64_000;
                    plan.audio_channels = 1;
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

unsafe fn open_source_reader(src_path: &Path, allow_hw: bool) -> Result<IMFSourceReader, String> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 2).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let attrs = attrs.ok_or("MFCreateAttributes null")?;
    let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, u32::from(allow_hw));

    let wide: Vec<u16> = src_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
        .map_err(|e| format!("MFCreateSourceReaderFromURL: {}", e))
}

unsafe fn probe_source_media(src_path: &Path) -> Result<SourceMediaProbe, String> {
    let reader = open_source_reader(src_path, true)
        .or_else(|_| open_source_reader(src_path, false))?;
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

/// Hardware-accelerated GPU `ID3D11VideoProcessor` NV12 downscaler (automatically falls back to
/// pure-Rust bilinear CPU scaling on headless VMs or systems lacking D3D11 VideoProcessor).
struct D3d11Nv12Scaler {
    ctx: ID3D11DeviceContext,
    vctx: ID3D11VideoContext,
    vp: ID3D11VideoProcessor,
    _vpenum: ID3D11VideoProcessorEnumerator,
    _vdev: ID3D11VideoDevice,
    _dev: ID3D11Device,
    in_staging: ID3D11Texture2D,
    in_gpu: ID3D11Texture2D,
    in_view: ID3D11VideoProcessorInputView,
    out_gpu: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    out_staging: ID3D11Texture2D,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

impl D3d11Nv12Scaler {
    unsafe fn new(
        src_w: u32,
        src_h: u32,
        vis_w: u32,
        vis_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Self, String> {
        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            None,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            Some(&mut ctx_opt),
        )
        .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
        let dev = dev_opt.ok_or("D3D11 device null")?;
        let ctx = ctx_opt.ok_or("D3D11 ctx null")?;
        let vdev: ID3D11VideoDevice = dev.cast().map_err(|e| format!("ID3D11VideoDevice: {e}"))?;
        let vctx: ID3D11VideoContext = ctx.cast().map_err(|e| format!("ID3D11VideoContext: {e}"))?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: dst_w,
            OutputHeight: dst_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let vpenum = vdev
            .CreateVideoProcessorEnumerator(&content_desc)
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
        let vp = vdev
            .CreateVideoProcessor(&vpenum, 0)
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

        // Disable implicit driver auto-enhancement so brightness/colors stay faithful
        vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: ((vis_w.min(src_w) / 2) * 2).max(2) as i32,
            bottom: ((vis_h.min(src_h) / 2) * 2).max(2) as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: dst_w as i32,
            bottom: dst_h as i32,
        };
        vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
        vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
        vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));

        let make_tex = |w: u32, h: u32, usage, bind, cpu| -> Result<ID3D11Texture2D, String> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            dev.CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| format!("CreateTexture2D({w}x{h}): {e}"))?;
            tex.ok_or_else(|| "Texture2D null".to_string())
        };

        let in_staging = make_tex(src_w, src_h, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_WRITE.0 as u32)?;
        let in_gpu = make_tex(src_w, src_h, D3D11_USAGE_DEFAULT, 0, 0)?;
        let out_gpu = make_tex(dst_w, dst_h, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0)?;
        let out_staging = make_tex(dst_w, dst_h, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?;

        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        vdev.CreateVideoProcessorInputView(&in_gpu, &vpenum, &iv_desc, Some(&mut in_view_opt))
            .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        let in_view = in_view_opt.ok_or("InputView null")?;

        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
        vdev.CreateVideoProcessorOutputView(&out_gpu, &vpenum, &ov_desc, Some(&mut out_view_opt))
            .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
        let out_view = out_view_opt.ok_or("OutputView null")?;

        Ok(Self {
            ctx,
            vctx,
            vp,
            _vpenum: vpenum,
            _vdev: vdev,
            _dev: dev,
            in_staging,
            in_gpu,
            in_view,
            out_gpu,
            out_view,
            out_staging,
            src_w,
            src_h,
            dst_w,
            dst_h,
        })
    }

    unsafe fn scale_nv12(&self, src: &[u8], src_stride: usize, dst: &mut [u8]) -> Result<(), String> {
        let sw = self.src_w as usize;
        let sh = self.src_h as usize;
        let dw = self.dst_w as usize;
        let dh = self.dst_h as usize;
        if src.len() < src_stride * sh * 3 / 2 || dst.len() < dw * dh * 3 / 2 {
            return Err("Buffer too small for GPU NV12 scale".to_string());
        }

        // Upload NV12 into staging texture
        let mut mapped_in = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx
            .Map(&self.in_staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped_in))
            .map_err(|e| format!("Map in_staging: {e}"))?;
        let in_pitch = mapped_in.RowPitch as usize;
        let in_ptr = mapped_in.pData as *mut u8;
        if in_ptr.is_null() || in_pitch < sw {
            self.ctx.Unmap(&self.in_staging, 0);
            return Err("Map in_staging returned invalid pointer/pitch".to_string());
        }
        for y in 0..sh {
            std::ptr::copy_nonoverlapping(
                src.as_ptr().add(y * src_stride),
                in_ptr.add(y * in_pitch),
                sw,
            );
        }
        let src_uv = src.as_ptr().add(src_stride * sh);
        let dst_uv = in_ptr.add(in_pitch * sh);
        for y in 0..(sh / 2) {
            std::ptr::copy_nonoverlapping(
                src_uv.add(y * src_stride),
                dst_uv.add(y * in_pitch),
                sw,
            );
        }
        self.ctx.Unmap(&self.in_staging, 0);

        self.ctx.CopyResource(&self.in_gpu, &self.in_staging);
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(self.in_view.clone())),
            ..Default::default()
        };
        let blt_res = self
            .vctx
            .VideoProcessorBlt(&self.vp, &self.out_view, 0, std::slice::from_ref(&stream));
        // Release the cloned COM input view reference explicitly so refcount never leaks!
        std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
        std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
        if let Err(e) = blt_res {
            return Err(format!("VideoProcessorBlt: {e}"));
        }
        self.ctx.CopyResource(&self.out_staging, &self.out_gpu);

        // Readback tightly packed NV12
        let mut mapped_out = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx
            .Map(&self.out_staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped_out))
            .map_err(|e| format!("Map out_staging: {e}"))?;
        let out_pitch = mapped_out.RowPitch as usize;
        let out_ptr = mapped_out.pData as *const u8;
        if out_ptr.is_null() || out_pitch < dw {
            self.ctx.Unmap(&self.out_staging, 0);
            return Err("Map out_staging returned invalid pointer/pitch".to_string());
        }
        for y in 0..dh {
            std::ptr::copy_nonoverlapping(
                out_ptr.add(y * out_pitch),
                dst.as_mut_ptr().add(y * dw),
                dw,
            );
        }
        let src_uv = out_ptr.add(out_pitch * dh);
        let dst_uv = dst.as_mut_ptr().add(dw * dh);
        for y in 0..(dh / 2) {
            std::ptr::copy_nonoverlapping(
                src_uv.add(y * out_pitch),
                dst_uv.add(y * dw),
                dw,
            );
        }
        self.ctx.Unmap(&self.out_staging, 0);
        Ok(())
    }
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
    allow_hw: bool,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(f32),
{
    let reader = open_source_reader(src_path, allow_hw)?;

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

    // Actual decoded NV12 dimensions (may include 16px macroblock alignment such as 1088 for 1080p)
    let cur_v = reader
        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
        .map_err(|e| format!("GetCurrentMediaType(video): {}", e))?;
    let (mut dec_w, mut dec_h) = cur_v
        .GetUINT64(&MF_MT_FRAME_SIZE)
        .map(unpack_u64)
        .unwrap_or((src_w, src_h));
    let mut vis_w = src_w.min(dec_w).max(2);
    let mut vis_h = src_h.min(dec_h).max(2);

    // Configure audio stream -> 48kHz 16-bit PCM matching planned channel count (1ch mono for 64k,
    // 2ch stereo for 96k/128k). If the source decoder declines 1ch directly, decode 2ch PCM and
    // fold stereo -> mono cleanly in Rust before feeding the AAC MFT!
    let target_a_ch = plan.audio_channels.clamp(1, AUDIO_CHANNELS) as u32;
    let encode_audio = has_audio && plan.audio_bitrate_bps > 0 && plan.audio_channels > 0;
    let mut downmix_stereo_to_mono = false;
    let audio_stream_sel = if encode_audio {
        let try_set_audio_ch = |ch: u32| -> bool {
            let Ok(a_dec_type) = MFCreateMediaType() else {
                return false;
            };
            a_dec_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .is_ok()
                && a_dec_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .is_ok()
                && a_dec_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).is_ok()
                && a_dec_type
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
                    .is_ok()
                && a_dec_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch).is_ok()
                && reader
                    .SetCurrentMediaType(
                        MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                        None,
                        &a_dec_type,
                    )
                    .is_ok()
        };
        if try_set_audio_ch(target_a_ch) {
            true
        } else if target_a_ch == 1 && try_set_audio_ch(AUDIO_CHANNELS as u32) {
            downmix_stereo_to_mono = true;
            true
        } else {
            false
        }
    } else {
        false
    };

    // Disable any extra streams (e.g. Track 2 Mic or Chapter text track) so reader only decodes primary video + audio
    let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    let _ = reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true);
    if audio_stream_sel {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true);
    }

    // Create SinkWriter with HW transforms enabled when allow_hw=true (else SW H.264 MFT)
    let mut w_attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut w_attrs, 4).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let w_attrs = w_attrs.ok_or("MFCreateAttributes null")?;
    let _ = w_attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
    let _ = w_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, u32::from(allow_hw));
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

    // Audio stream (AAC output <- 48kHz 1ch/2ch PCM input)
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
            .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, target_a_ch)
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
        a_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, target_a_ch)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, target_a_ch * 2)
            .map_err(|e| format!("{e}"))?;
        a_in.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * target_a_ch * 2,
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

    let mut need_scale =
        dec_w != plan.out_width || dec_h != plan.out_height || vis_w != dec_w || vis_h != dec_h;
    let out_nv12_bytes = (plan.out_width as usize) * (plan.out_height as usize) * 3 / 2;
    let mut scaled_nv12 = vec![0u8; out_nv12_bytes];
    let mut scratch_contig: Vec<u8> = Vec::new();
    let mut gpu_scaler = if allow_hw && need_scale {
        D3d11Nv12Scaler::new(dec_w, dec_h, vis_w, vis_h, plan.out_width, plan.out_height).ok()
    } else {
        None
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

        if pull_video
            && (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0
        {
            // Media Foundation H.264/HEVC decoders frequently update aligned NV12 dimensions
            // (e.g. 1920x1080 -> 1920x1088) after parsing SPS on frame 0; refresh cleanly so
            // UV plane offset (`stride * dec_h`) never shifts or creates green bars!
            if let Ok(mt) =
                reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            {
                if let Ok((nw, nh)) = mt.GetUINT64(&MF_MT_FRAME_SIZE).map(unpack_u64) {
                    if nw >= 2 && nh >= 2 && (nw != dec_w || nh != dec_h) {
                        dec_w = nw;
                        dec_h = nh;
                        vis_w = src_w.min(dec_w).max(2);
                        vis_h = src_h.min(dec_h).max(2);
                        need_scale = dec_w != plan.out_width
                            || dec_h != plan.out_height
                            || vis_w != dec_w
                            || vis_h != dec_h;
                        gpu_scaler = if allow_hw && need_scale {
                            D3d11Nv12Scaler::new(
                                dec_w,
                                dec_h,
                                vis_w,
                                vis_h,
                                plan.out_width,
                                plan.out_height,
                            )
                            .ok()
                        } else {
                            None
                        };
                    }
                }
            }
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
                    vis_w,
                    vis_h,
                    plan.out_width,
                    plan.out_height,
                    gpu_scaler.as_ref(),
                    &mut scratch_contig,
                    &mut scaled_nv12,
                    ts,
                    10_000_000 / plan.out_fps.max(1) as i64,
                )?
            } else {
                // Ensure tight contiguous NV12 packing (reusing scratch_contig, zero per-frame alloc)
                repack_nv12_if_padded(&sample, dec_w, dec_h, &mut scratch_contig, ts)?
            };

            writer
                .WriteSample(v_stream_idx, &out_sample)
                .map_err(|e| format!("WriteSample(video): {}", e))?;
            last_written_v_pts = ts;
            wrote_any_video = true;
            on_progress((ts.max(0) as f64 / dur_100ns_total) as f32);
        } else if let Some(a_idx) = a_stream_idx {
            next_a_ts = ts;
            if downmix_stereo_to_mono {
                let mono_sample = fold_stereo_pcm_sample_to_mono(&sample, ts)?;
                writer
                    .WriteSample(a_idx, &mono_sample)
                    .map_err(|e| format!("WriteSample(audio mono): {}", e))?;
            } else {
                writer
                    .WriteSample(a_idx, &sample)
                    .map_err(|e| format!("WriteSample(audio): {}", e))?;
            }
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

/// Extract `(ptr, stride, len)` from an `IMFSample`, handling both `IMF2DBuffer` (pitched DXVA/NV12,
/// safely guarding negative/bottom-up pitches via `ContiguousCopyTo`) and contiguous `IMFMediaBuffer`,
/// and scale via GPU `D3d11Nv12Scaler` (falling back to pure-Rust bilinear NV12 scaling).
#[allow(clippy::too_many_arguments)]
unsafe fn scale_nv12_sample(
    src_sample: &IMFSample,
    dec_w: u32,
    dec_h: u32,
    vis_w: u32,
    vis_h: u32,
    dst_w: u32,
    dst_h: u32,
    gpu_scaler: Option<&D3d11Nv12Scaler>,
    contig_scratch: &mut Vec<u8>,
    dst_buf: &mut [u8],
    ts_100ns: i64,
    dur_100ns: i64,
) -> Result<IMFSample, String> {
    let mb = src_sample
        .ConvertToContiguousBuffer()
        .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;

    let do_scale = |slice: &[u8], stride: usize, dst: &mut [u8]| {
        if let Some(gs) = gpu_scaler {
            if gs.scale_nv12(slice, stride, dst).is_ok() {
                return;
            }
        }
        scale_nv12_bilinear_cropped(
            slice,
            dec_w as usize,
            dec_h as usize,
            vis_w as usize,
            vis_h as usize,
            stride,
            dst,
            dst_w as usize,
            dst_h as usize,
        );
    };

    if let Ok(buf2d2) = mb.cast::<IMF2DBuffer2>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        let mut buf_start = std::ptr::null_mut();
        let mut buf_len = 0u32;
        buf2d2
            .Lock2DSize(
                MF2DBuffer_LockFlags_Read,
                &mut scan0,
                &mut pitch,
                &mut buf_start,
                &mut buf_len,
            )
            .map_err(|e| format!("Lock2DSize: {}", e))?;
        let stride_ok = !scan0.is_null()
            && !buf_start.is_null()
            && pitch > 0
            && (pitch as usize) >= dec_w as usize
            && (scan0 as usize) >= (buf_start as usize);
        if stride_ok {
            let stride = pitch as usize;
            let total_needed = stride * (dec_h as usize) * 3 / 2;
            let avail_from_scan0 =
                (buf_len as usize).saturating_sub((scan0 as usize) - (buf_start as usize));
            if total_needed <= avail_from_scan0 {
                let slice = std::slice::from_raw_parts(scan0, total_needed);
                do_scale(slice, stride, dst_buf);
                let _ = buf2d2.Unlock2D();
                return make_nv12_sample(dst_buf, ts_100ns, dur_100ns);
            }
        }
        let _ = buf2d2.Unlock2D();
        let tight_len = (dec_w as usize) * (dec_h as usize) * 3 / 2;
        if contig_scratch.len() < tight_len {
            contig_scratch.resize(tight_len, 0);
        }
        if buf2d2
            .ContiguousCopyTo(&mut contig_scratch[..tight_len])
            .is_ok()
        {
            do_scale(&contig_scratch[..tight_len], dec_w as usize, dst_buf);
        }
    } else if let Ok(buf2d) = mb.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        buf2d
            .Lock2D(&mut scan0, &mut pitch)
            .map_err(|e| format!("Lock2D: {}", e))?;
        if !scan0.is_null() && pitch > 0 && (pitch as usize) >= dec_w as usize {
            let stride = pitch as usize;
            let total_needed = stride * (dec_h as usize) * 3 / 2;
            let slice = std::slice::from_raw_parts(scan0, total_needed);
            do_scale(slice, stride, dst_buf);
            let _ = buf2d.Unlock2D();
        } else {
            // Guard against negative/bottom-up pitch (never read forward past bottom scanline!)
            let _ = buf2d.Unlock2D();
            let tight_len = (dec_w as usize) * (dec_h as usize) * 3 / 2;
            if contig_scratch.len() < tight_len {
                contig_scratch.resize(tight_len, 0);
            }
            if buf2d
                .ContiguousCopyTo(&mut contig_scratch[..tight_len])
                .is_ok()
            {
                do_scale(&contig_scratch[..tight_len], dec_w as usize, dst_buf);
            }
        }
    } else {
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        mb.Lock(&mut ptr, None, Some(&mut cur_len))
            .map_err(|e| format!("Lock: {}", e))?;
        let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
        let stride = dec_w as usize;
        if slice.len() >= stride * (dec_h as usize) * 3 / 2 {
            do_scale(slice, stride, dst_buf);
        }
        let _ = mb.Unlock();
    }

    make_nv12_sample(dst_buf, ts_100ns, dur_100ns)
}

unsafe fn repack_nv12_if_padded(
    src_sample: &IMFSample,
    w: u32,
    h: u32,
    scratch: &mut Vec<u8>,
    ts_100ns: i64,
) -> Result<IMFSample, String> {
    let mb = src_sample
        .ConvertToContiguousBuffer()
        .map_err(|e| format!("ConvertToContiguousBuffer: {}", e))?;
    if let Ok(buf2d) = mb.cast::<IMF2DBuffer>() {
        let mut scan0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
            let uw = w as usize;
            let uh = h as usize;
            if pitch > 0 && (pitch as usize) == uw {
                let _ = buf2d.Unlock2D();
                return Ok(src_sample.clone());
            }
            let tight_len = uw * uh * 3 / 2;
            if scratch.len() < tight_len {
                scratch.resize(tight_len, 0);
            }
            if !scan0.is_null() && pitch > 0 && (pitch as usize) > uw {
                let stride = pitch as usize;
                let src = std::slice::from_raw_parts(scan0, stride * uh * 3 / 2);
                let tight = &mut scratch[..tight_len];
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
                return make_nv12_sample(&scratch[..tight_len], ts_100ns, dur);
            }
            let _ = buf2d.Unlock2D();
            if pitch < 0
                && buf2d
                    .ContiguousCopyTo(&mut scratch[..tight_len])
                    .is_ok()
            {
                let dur = src_sample.GetSampleDuration().unwrap_or(166_667);
                return make_nv12_sample(&scratch[..tight_len], ts_100ns, dur);
            }
        }
    }
    Ok(src_sample.clone())
}

/// Downmix a 16-bit stereo interleaved PCM `IMFSample` to 16-bit mono PCM for 64 kbps mono AAC.
unsafe fn fold_stereo_pcm_sample_to_mono(
    src_sample: &IMFSample,
    ts_100ns: i64,
) -> Result<IMFSample, String> {
    let mb = src_sample
        .ConvertToContiguousBuffer()
        .map_err(|e| format!("PCM ConvertToContiguousBuffer: {}", e))?;
    let mut ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    mb.Lock(&mut ptr, None, Some(&mut cur_len))
        .map_err(|e| format!("PCM Lock: {}", e))?;
    let frames = (cur_len as usize) / 4;
    let out_bytes = (frames * 2) as u32;
    let out_buf = MFCreateMemoryBuffer(out_bytes.max(2))
        .map_err(|e| format!("MFCreateMemoryBuffer(mono PCM): {}", e))?;
    let mut out_ptr = std::ptr::null_mut();
    if out_buf.Lock(&mut out_ptr, None, None).is_ok() {
        if !ptr.is_null() && !out_ptr.is_null() && frames > 0 {
            let src_i16 = std::slice::from_raw_parts(ptr as *const i16, frames * 2);
            let dst_i16 = std::slice::from_raw_parts_mut(out_ptr as *mut i16, frames);
            for i in 0..frames {
                let avg = (src_i16[i * 2] as i32 + src_i16[i * 2 + 1] as i32) >> 1;
                dst_i16[i] = avg.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        }
        let _ = out_buf.Unlock();
    }
    let _ = mb.Unlock();
    let _ = out_buf.SetCurrentLength(out_bytes);

    let sample = MFCreateSample().map_err(|e| format!("MFCreateSample(mono PCM): {}", e))?;
    sample
        .AddBuffer(&out_buf)
        .map_err(|e| format!("AddBuffer(mono PCM): {}", e))?;
    let _ = sample.SetSampleTime(ts_100ns);
    if let Ok(dur) = src_sample.GetSampleDuration() {
        let _ = sample.SetSampleDuration(dur);
    }
    Ok(sample)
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
#[cfg(test)]
pub fn scale_nv12_bilinear(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    scale_nv12_bilinear_cropped(src, src_w, src_h, src_w, src_h, src_stride, dst, dst_w, dst_h);
}

/// Bilinear NV12 scaler supporting macroblock-aligned decoded heights (`dec_h >= vis_h`, e.g.
/// 1088 decoded height for 1080p) so UV plane offset uses `src_stride * dec_h` while sampling only
/// the active visible `[0..vis_w, 0..vis_h]` area.
#[allow(clippy::too_many_arguments)]
pub fn scale_nv12_bilinear_cropped(
    src: &[u8],
    dec_w: usize,
    dec_h: usize,
    vis_w: usize,
    vis_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    let src_w = vis_w.min(dec_w);
    let src_h = vis_h.min(dec_h);
    if src_w < 2 || src_h < 2 || dst_w < 2 || dst_h < 2 || src_stride < dec_w {
        return;
    }
    if src.len() < src_stride * dec_h * 3 / 2 || dst.len() < dst_w * dst_h * 3 / 2 {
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

    // 2. Chroma UV plane (starts at `src_stride * dec_h`!)
    let src_uv = &src[src_stride * dec_h..];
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

        // 180s 1080p60 clip into 10 MiB (~447 kbps budget) -> 480p30 with 64k MONO audio (Windows AAC MFT safe!)
        let p180 = plan_discord_compression(1920, 1080, 60.0, 180.0, true, 10);
        assert_eq!(p180.out_height, 480);
        assert_eq!(p180.out_width % 2, 0);
        assert_eq!(p180.out_fps, 30);
        assert_eq!(p180.audio_bitrate_bps, 64_000);
        assert_eq!(p180.audio_channels, 1, "64 kbps must use mono (1ch) for Windows AAC MFT!");

        // 400s (~6.7m) clip into 10 MiB (~201 kbps budget) -> drops cleanly to 240p/15-20fps with 64k mono
        let p400 = plan_discord_compression(1920, 1080, 60.0, 400.0, true, 10);
        assert_eq!(p400.audio_bitrate_bps, 64_000);
        assert_eq!(p400.audio_channels, 1);
        assert!(p400.out_fps <= 20);
        assert!(p400.video_bitrate_bps < 160_000);

        // 60s 1440p60 clip into 20 MiB (~2.68 Mbps budget) -> 1080p30 or 720p60 with 128k stereo
        let p60_20 = plan_discord_compression(2560, 1440, 60.0, 60.0, true, 20);
        assert_eq!(p60_20.target_limit_bytes, 20 * 1024 * 1024);
        assert_eq!(p60_20.audio_channels, 2);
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

    #[test]
    fn windows_aac_mft_accepts_all_planned_discord_audio_profiles_including_64k_mono() {
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let mf_ok = MFStartup(MF_VERSION, 0).is_ok();
            assert!(mf_ok);
            let tmp = std::env::temp_dir().join(format!(
                "replayrs_aac_profiles_{}.mp4",
                std::process::id()
            ));
            for dur in [15.0, 90.0, 180.0, 400.0] {
                let plan = plan_discord_compression(1920, 1080, 60.0, dur, true, 10);
                let ch = plan.audio_channels as u32;
                let br = plan.audio_bitrate_bps;
                let _ = fs::remove_file(&tmp);
                let mut attrs: Option<IMFAttributes> = None;
                MFCreateAttributes(&mut attrs, 2).expect("MFCreateAttributes");
                let attrs = attrs.unwrap();
                let _ = attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
                let wide: Vec<u16> = tmp
                    .to_string_lossy()
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let writer =
                    MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, &attrs).expect("writer");
                let a_out: IMFMediaType = MFCreateMediaType().unwrap();
                a_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
                a_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).unwrap();
                a_out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
                a_out
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
                    .unwrap();
                a_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch).unwrap();
                a_out
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, br / 8)
                    .unwrap();
                a_out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).unwrap();
                a_out
                    .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
                    .unwrap();
                let idx = writer
                    .AddStream(&a_out)
                    .unwrap_or_else(|e| panic!("AddStream(dur={dur}s {br}bps/{ch}ch): {e}"));
                let a_in: IMFMediaType = MFCreateMediaType().unwrap();
                a_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).unwrap();
                a_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).unwrap();
                a_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).unwrap();
                a_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
                    .unwrap();
                a_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, ch).unwrap();
                a_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, ch * 2).unwrap();
                a_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_SAMPLE_RATE * ch * 2)
                    .unwrap();
                writer
                    .SetInputMediaType(idx, &a_in, None)
                    .unwrap_or_else(|e| {
                        panic!("SetInputMediaType(dur={dur}s {br}bps/{ch}ch): {e}")
                    });
                drop(writer);
                let _ = fs::remove_file(&tmp);
            }
            let _ = MFShutdown();
            if com_ok {
                CoUninitialize();
            }
        }
    }
}

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};
use crate::config::VideoCodec;
use crate::diag;
use crate::hybrid_mp4::HybridMp4Writer;
use crate::i18n::{self, ResolvedLang};
use crate::mp4_fast;
use crate::ring_buffer::{
    EncodedVideoPacket, LivePacket, ReplayRingBuffer, ReplaySnapshot, StreamMeta,
};
use crate::video_enc::packet_has_parameter_sets;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSinkWriter, MFCreateAttributes, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Audio,
    MFMediaType_Video, MFNominalRange_16_235, MFShutdown, MFStartup,
    MFTranscodeContainerType_MPEG4, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransferMatrix_BT709,
    MFAudioFormat_AAC, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_USER_DATA, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_READWRITE_DISABLE_CONVERTERS,
    MF_SINK_WRITER_DISABLE_THROTTLING, MF_TRANSCODE_CONTAINERTYPE, MF_VERSION,
    MFSampleExtension_CleanPoint, MFVideoTransFunc_709,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

/// RAII guard keeping COM and Media Foundation initialized for the full muxer worker lifetime.
struct MfThreadGuard {
    com_inited: bool,
    mf_inited: bool,
}

impl MfThreadGuard {
    unsafe fn enter() -> Result<Self, String> {
        let com_inited = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mf_inited = MFStartup(MF_VERSION, 0).is_ok();
        if !mf_inited {
            if com_inited {
                CoUninitialize();
            }
            return Err("Media Foundation initialization failed".to_string());
        }
        Ok(Self {
            com_inited,
            mf_inited,
        })
    }
}

impl Drop for MfThreadGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_inited {
                let _ = MFShutdown();
            }
            if self.com_inited {
                CoUninitialize();
            }
        }
    }
}

unsafe fn write_sample(
    writer: &IMFSinkWriter,
    stream_idx: u32,
    data: &[u8],
    pts_100ns: i64,
    dur_100ns: i64,
    is_keyframe: bool,
) -> Result<(), String> {
    let len = data.len() as u32;
    let buf = MFCreateMemoryBuffer(len).map_err(|e| format!("MFCreateMemoryBuffer: {}", e))?;
    let mut ptr = std::ptr::null_mut();
    buf.Lock(&mut ptr, None, None)
        .map_err(|e| format!("Buffer Lock: {}", e))?;
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    let _ = buf.Unlock();
    let _ = buf.SetCurrentLength(len);

    let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {}", e))?;
    sample
        .AddBuffer(&buf)
        .map_err(|e| format!("AddBuffer: {}", e))?;
    sample
        .SetSampleTime(pts_100ns)
        .map_err(|e| format!("SetSampleTime: {}", e))?;
    sample
        .SetSampleDuration(dur_100ns)
        .map_err(|e| format!("SetSampleDuration: {}", e))?;
    if is_keyframe {
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
    }

    writer
        .WriteSample(stream_idx, &sample)
        .map_err(|e| format!("WriteSample(stream {}): {}", stream_idx, e))?;
    Ok(())
}

fn free_disk_bytes(dir: &Path) -> Option<u64> {
    let wide: Vec<u16> = dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail: u64 = 0;
    let ok =
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_avail), None, None) };
    if ok.is_ok() {
        Some(free_avail)
    } else {
        None
    }
}

fn check_disk_space(dir: &Path, required_bytes: u64, lang: ResolvedLang) -> Result<(), String> {
    if let Some(free_avail) = free_disk_bytes(dir) {
        if free_avail < required_bytes {
            let free_mb = free_avail as f64 / (1024.0 * 1024.0);
            let req_mb = required_bytes as f64 / (1024.0 * 1024.0);
            return Err(i18n::fmt_low_disk(lang, free_mb, req_mb));
        }
    }
    Ok(())
}

fn resolve_output_dir_and_head(
    output_dir: &str,
    default_head: &str,
    app_subfolder: Option<&str>,
) -> (PathBuf, String) {
    let head = if default_head.trim().is_empty() {
        "Replay".to_string()
    } else {
        default_head.trim().to_string()
    };
    let target_dir = match app_subfolder {
        Some(app) if !app.trim().is_empty() => Path::new(output_dir).join(app.trim()),
        _ => PathBuf::from(output_dir),
    };
    (target_dir, head)
}

/// Zero-reencode passthrough remux of RAM ReplaySnapshot directly into an MP4 file,
/// with optional Web/SNS FastStart (`moov`-before-`mdat`) optimization.
pub fn save_snapshot_to_mp4(
    snapshot: &ReplaySnapshot,
    output_dir: &str,
    prefix: &str,
    app_subfolder: Option<&str>,
    faststart: bool,
    lang: ResolvedLang,
) -> Result<PathBuf, String> {
    if snapshot.video.is_empty() {
        return Err("Replay buffer has no video frames yet".to_string());
    }

    let (target_dir, file_head) = resolve_output_dir_and_head(output_dir, prefix, app_subfolder);

    fs::create_dir_all(&target_dir).map_err(|e| format!("Failed to create output folder: {}", e))?;

    let payload_bytes: u64 = snapshot
        .video
        .iter()
        .map(|p| p.data.len() as u64)
        .sum::<u64>()
        + snapshot
            .audio_track1
            .iter()
            .map(|p| p.data.len() as u64)
            .sum::<u64>()
        + snapshot
            .audio_track2
            .iter()
            .map(|p| p.data.len() as u64)
            .sum::<u64>()
        + snapshot
            .audio_track3
            .iter()
            .map(|p| p.data.len() as u64)
            .sum::<u64>();
    check_disk_space(&target_dir, payload_bytes + 64 * 1024 * 1024, lang)?;

    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut out_path = target_dir.join(format!("{}_{}.mp4", file_head, stamp));
    if out_path.exists() {
        for n in 1..=99u32 {
            let candidate = target_dir.join(format!("{}_{}_{:02}.mp4", file_head, stamp, n));
            if !candidate.exists() {
                out_path = candidate;
                break;
            }
        }
    }

    // Fast path: Single-pass native FastStart MP4 writer (ftyp + moov + 4MB-buffered mdat).
    // Eliminates 10k-40k COM IMFSample allocations AND eliminates the multi-second 2nd-pass
    // FastStart file copy on NVMe/SSD drives. Falls back seamlessly to IMFSinkWriter if needed.
    match mp4_fast::write_snapshot_mp4_single_pass(snapshot, &out_path) {
        Ok(()) => {
            return Ok(out_path);
        }
        Err(reason) => {
            let _ = fs::remove_file(&out_path);
            diag::log_info(
                "muxer",
                &format!("Single-pass FastStart muxer fallback to IMFSinkWriter: {}", reason),
            );
        }
    }

    unsafe {
        let _guard = MfThreadGuard::enter()?;
        let res = write_mp4_passthrough(snapshot, &out_path);
        if let Err(e) = res {
            let _ = fs::remove_file(&out_path);
            diag::log_error("muxer", &format!("save_snapshot_to_mp4 failed: {}", e));
            return Err(e);
        }
    }

    if faststart {
        if let Err(e) = apply_mp4_faststart_safe(&out_path) {
            diag::log_warn(
                "muxer",
                &format!("FastStart skipped (MP4 remains intact): {}", e),
            );
        }
    }

    Ok(out_path)
}

unsafe fn write_mp4_passthrough(snapshot: &ReplaySnapshot, out_path: &Path) -> Result<(), String> {
    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 4).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let attrs = attrs.ok_or("MFCreateAttributes null")?;
    let _ = attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
    let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
    let _ = attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1);

    let wide_path: Vec<u16> = out_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let writer: IMFSinkWriter =
        MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, &attrs)
            .map_err(|e| format!("MFCreateSinkWriterFromURL: {}", e))?;

    let meta = &snapshot.meta;
    let vtype = build_video_media_type(meta)?;

    let video_stream_idx = writer
        .AddStream(&vtype)
        .map_err(|e| format!("SinkWriter AddStream(video {:?}): {}", meta.codec, e))?;
    writer
        .SetInputMediaType(video_stream_idx, &vtype, None)
        .map_err(|e| format!("SinkWriter SetInputMediaType(video): {}", e))?;

    let mut audio1_stream_idx: Option<u32> = None;
    let mut audio2_stream_idx: Option<u32> = None;
    let mut audio3_stream_idx: Option<u32> = None;

    // Standard ISO/IEC 14496-12 & FFmpeg/OBS order: add Audio Track 1 before Track 2 & Track 3.
    if !snapshot.audio_track1.is_empty() {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("SinkWriter AddStream(audio1): {}", e))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SinkWriter SetInputMediaType(audio1): {}", e))?;
        audio1_stream_idx = Some(idx);
    }

    if !snapshot.audio_track2.is_empty() {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("SinkWriter AddStream(audio2): {}", e))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SinkWriter SetInputMediaType(audio2): {}", e))?;
        audio2_stream_idx = Some(idx);
    }

    if !snapshot.audio_track3.is_empty() {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("SinkWriter AddStream(audio3): {}", e))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SinkWriter SetInputMediaType(audio3): {}", e))?;
        audio3_stream_idx = Some(idx);
    }

    writer
        .BeginWriting()
        .map_err(|e| format!("SinkWriter BeginWriting: {}", e))?;

    let max_audio_end_pts = snapshot
        .audio_track1
        .last()
        .map(|p| p.pts_100ns + p.duration_100ns.max(1))
        .unwrap_or(0)
        .max(
            snapshot
                .audio_track2
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0),
        )
        .max(
            snapshot
                .audio_track3
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0),
        );

    let mut vi = 0usize;
    let mut a1i = 0usize;
    let mut a2i = 0usize;
    let mut a3i = 0usize;
    let mut last_v_pts: i64 = -1;
    let mut last_a1_pts: i64 = -1;
    let mut last_a2_pts: i64 = -1;
    let mut last_a3_pts: i64 = -1;

    loop {
        let v_pts = snapshot.video.get(vi).map(|p| p.pts_100ns);
        let a1_pts = if audio1_stream_idx.is_some() {
            snapshot.audio_track1.get(a1i).map(|p| p.pts_100ns)
        } else {
            None
        };
        let a2_pts = if audio2_stream_idx.is_some() {
            snapshot.audio_track2.get(a2i).map(|p| p.pts_100ns)
        } else {
            None
        };
        let a3_pts = if audio3_stream_idx.is_some() {
            snapshot.audio_track3.get(a3i).map(|p| p.pts_100ns)
        } else {
            None
        };

        let next = [
            v_pts.map(|t| (t, 0u8)),
            a1_pts.map(|t| (t, 1u8)),
            a2_pts.map(|t| (t, 2u8)),
            a3_pts.map(|t| (t, 3u8)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(t, _)| *t);

        match next {
            None => break,
            Some((_, 0)) => {
                let is_first_video = vi == 0;
                let pkt = &snapshot.video[vi];
                vi += 1;
                let pts = pkt.pts_100ns.max(last_v_pts + 1);
                last_v_pts = pts;
                let base_dur = pkt.duration_100ns.max(1);
                let dur = if let Some(next_v) = snapshot.video.get(vi) {
                    let delta = next_v.pts_100ns - pts;
                    if (delta - base_dur).abs() <= 10_000 {
                        base_dur
                    } else {
                        delta.clamp(1, 30_000_000)
                    }
                } else if max_audio_end_pts > pts {
                    (max_audio_end_pts - pts).clamp(base_dur, 30_000_000)
                } else {
                    base_dur
                };
                // Guard against ring-buffer wraparound where HW MFT omitted inline SPS/PPS/VPS
                // on periodic IDR frames: prepend cached sequence header to the leading keyframe.
                if is_first_video
                    && !meta.video_seq_header.is_empty()
                    && !packet_has_parameter_sets(meta.codec, &pkt.data)
                {
                    let mut combined =
                        Vec::with_capacity(meta.video_seq_header.len() + pkt.data.len());
                    combined.extend_from_slice(&meta.video_seq_header);
                    combined.extend_from_slice(&pkt.data);
                    write_sample(&writer, video_stream_idx, &combined, pts, dur, pkt.is_keyframe)?;
                } else {
                    write_sample(
                        &writer,
                        video_stream_idx,
                        &pkt.data,
                        pts,
                        dur,
                        pkt.is_keyframe,
                    )?;
                }
            }
            Some((_, 1)) => {
                let pkt = &snapshot.audio_track1[a1i];
                a1i += 1;
                if let Some(idx) = audio1_stream_idx {
                    let pts = pkt.pts_100ns.max(last_a1_pts + 1);
                    last_a1_pts = pts;
                    write_sample(
                        &writer,
                        idx,
                        &pkt.data,
                        pts,
                        pkt.duration_100ns.max(1),
                        false,
                    )?;
                }
            }
            Some((_, 2)) => {
                let pkt = &snapshot.audio_track2[a2i];
                a2i += 1;
                if let Some(idx) = audio2_stream_idx {
                    let pts = pkt.pts_100ns.max(last_a2_pts + 1);
                    last_a2_pts = pts;
                    write_sample(
                        &writer,
                        idx,
                        &pkt.data,
                        pts,
                        pkt.duration_100ns.max(1),
                        false,
                    )?;
                }
            }
            Some((_, _)) => {
                let pkt = &snapshot.audio_track3[a3i];
                a3i += 1;
                if let Some(idx) = audio3_stream_idx {
                    let pts = pkt.pts_100ns.max(last_a3_pts + 1);
                    last_a3_pts = pts;
                    write_sample(
                        &writer,
                        idx,
                        &pkt.data,
                        pts,
                        pkt.duration_100ns.max(1),
                        false,
                    )?;
                }
            }
        }
    }

    writer
        .Finalize()
        .map_err(|e| format!("SinkWriter Finalize: {}", e))?;
    Ok(())
}

unsafe fn build_video_media_type(meta: &StreamMeta) -> Result<IMFMediaType, String> {
    let subtype = match meta.codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    };

    let vtype: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
    vtype
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetGUID(&MF_MT_SUBTYPE, &subtype)
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetUINT32(&MF_MT_AVG_BITRATE, meta.video_bitrate_bps)
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(meta.width, meta.height))
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(meta.fps, 1))
        .map_err(|e| format!("{e}"))?;
    vtype
        .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))
        .map_err(|e| format!("{e}"))?;
    let _ = vtype.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
    let _ = vtype.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    let _ = vtype.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    let _ = vtype.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);

    if !meta.video_seq_header.is_empty() {
        let _ = vtype.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &meta.video_seq_header);
    }
    Ok(vtype)
}

unsafe fn build_aac_media_type(bitrate_bps: u32, user_data: &[u8]) -> Result<IMFMediaType, String> {
    let atype: IMFMediaType = MFCreateMediaType().map_err(|e| format!("{e}"))?;
    atype
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_SAMPLE_RATE)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate_bps / 8)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
        .map_err(|e| format!("{e}"))?;
    atype
        .SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
        .map_err(|e| format!("{e}"))?;
    if !user_data.is_empty() {
        let _ = atype.SetBlob(&MF_MT_USER_DATA, user_data);
    }
    Ok(atype)
}

/// Zero-extra-encode streaming MP4 recorder for manual full-length recordings.
#[allow(clippy::too_many_arguments)]
pub fn run_live_mp4_recording(
    ring: Arc<Mutex<ReplayRingBuffer>>,
    initial_meta: StreamMeta,
    output_dir: &str,
    app_subfolder: Option<&str>,
    faststart: bool,
    lang: ResolvedLang,
    rx: Receiver<LivePacket>,
) -> Result<(PathBuf, f64), String> {
    let (target_dir, file_head) =
        resolve_output_dir_and_head(output_dir, "Recording", app_subfolder);

    fs::create_dir_all(&target_dir).map_err(|e| format!("Failed to create output folder: {}", e))?;
    check_disk_space(&target_dir, 256 * 1024 * 1024, lang)?;

    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut out_path = target_dir.join(format!("{}_{}.mp4", file_head, stamp));
    if out_path.exists() {
        for n in 1..=99u32 {
            let candidate = target_dir.join(format!("{}_{}_{:02}.mp4", file_head, stamp, n));
            if !candidate.exists() {
                out_path = candidate;
                break;
            }
        }
    }

    let first_video = loop {
        match rx.recv() {
            Ok(LivePacket::Video(v)) if v.is_keyframe => break v,
            Ok(_) => continue,
            Err(_) => {
                return Err(i18n::strings(lang).err_rec_too_short.to_string());
            }
        }
    };

    let meta = ring
        .lock()
        .map(|rb| rb.meta.clone())
        .unwrap_or(initial_meta);

    // Primary crash-resilient Pure-Rust Hybrid MP4 path: flushes every GOP fragment to disk
    // so BSOD / GPU crash / power loss never destroys an active recording, then completes via
    // ms-level zero-copy progressive Soft-Remux on clean stop!
    match HybridMp4Writer::create(&out_path, meta.clone(), &first_video) {
        Ok(mut hybrid) => {
            let base_pts = first_video.pts_100ns;
            let mut last_v_pts: i64 = 0;
            let mut last_a1_pts: i64 = -1;
            let mut last_a2_pts: i64 = -1;
            let mut last_a3_pts: i64 = -1;

            if let Err(e) = hybrid.push_video(&first_video, 0) {
                diag::log_error("muxer", &format!("Hybrid MP4 first frame failed: {}", e));
                return Err(e);
            }
            while let Ok(pkt) = rx.recv() {
                match pkt {
                    LivePacket::Video(v) => {
                        let rel = (v.pts_100ns - base_pts).max(last_v_pts + 1);
                        last_v_pts = rel;
                        if let Err(e) = hybrid.push_video(&v, rel) {
                            diag::log_error(
                                "muxer",
                                &format!("Hybrid MP4 write error (preserving flushed fragments): {}", e),
                            );
                            return Err(e);
                        }
                    }
                    LivePacket::Audio { track: 0, pkt: a } => {
                        if a.pts_100ns >= base_pts {
                            let rel = (a.pts_100ns - base_pts).max(last_a1_pts + 1);
                            last_a1_pts = rel;
                            let _ = hybrid.push_audio(0, &a, rel);
                        }
                    }
                    LivePacket::Audio { track: 1, pkt: a } => {
                        if a.pts_100ns >= base_pts {
                            let rel = (a.pts_100ns - base_pts).max(last_a2_pts + 1);
                            last_a2_pts = rel;
                            let _ = hybrid.push_audio(1, &a, rel);
                        }
                    }
                    LivePacket::Audio { track: 2, pkt: a } => {
                        if a.pts_100ns >= base_pts {
                            let rel = (a.pts_100ns - base_pts).max(last_a3_pts + 1);
                            last_a3_pts = rel;
                            let _ = hybrid.push_audio(2, &a, rel);
                        }
                    }
                    LivePacket::Bookmark(b) => {
                        let rel = (b.pts_100ns - base_pts).max(0);
                        hybrid.push_bookmark(rel, b.label);
                    }
                    _ => {}
                }
            }
            let dur = hybrid.finalize()?;
            diag::log_info(
                "muxer",
                &format!("Hybrid MP4 live recording finalized via zero-copy Soft-Remux ({:.2}s)", dur),
            );
            return Ok((out_path, dur));
        }
        Err(reason) => {
            let _ = fs::remove_file(&out_path);
            diag::log_warn(
                "muxer",
                &format!("Hybrid MP4 init fallback to IMFSinkWriter: {}", reason),
            );
        }
    }

    let dur = unsafe {
        let _guard = MfThreadGuard::enter()?;
        match stream_live_packets_to_mp4(first_video, meta, &out_path, rx) {
            Ok(d) => d,
            Err(e) => {
                let _ = fs::remove_file(&out_path);
                diag::log_error("muxer", &format!("run_live_mp4_recording failed: {}", e));
                return Err(e);
            }
        }
    };

    if faststart {
        if let Err(e) = apply_mp4_faststart_safe(&out_path) {
            diag::log_warn(
                "muxer",
                &format!("FastStart skipped on live recording (MP4 intact): {}", e),
            );
        }
    }

    Ok((out_path, dur))
}

unsafe fn stream_live_packets_to_mp4(
    first_video: EncodedVideoPacket,
    meta: StreamMeta,
    out_path: &Path,
    rx: Receiver<LivePacket>,
) -> Result<f64, String> {

    let base_pts = first_video.pts_100ns;

    let mut attrs: Option<IMFAttributes> = None;
    MFCreateAttributes(&mut attrs, 4).map_err(|e| format!("MFCreateAttributes: {}", e))?;
    let attrs = attrs.ok_or("MFCreateAttributes null")?;
    let _ = attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4);
    let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
    let _ = attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1);

    let wide_path: Vec<u16> = out_path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let writer: IMFSinkWriter =
        MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, &attrs)
            .map_err(|e| format!("MFCreateSinkWriterFromURL: {}", e))?;

    let vtype = build_video_media_type(&meta)?;
    let video_idx = writer
        .AddStream(&vtype)
        .map_err(|e| format!("AddStream(v): {e}"))?;
    writer
        .SetInputMediaType(video_idx, &vtype, None)
        .map_err(|e| format!("SetInputMediaType(v): {e}"))?;

    let mut audio1_idx: Option<u32> = None;
    let mut audio2_idx: Option<u32> = None;
    let mut audio3_idx: Option<u32> = None;
    let audio_ready = !meta.audio_user_data.is_empty();
    // Standard ISO/IEC 14496-12 & FFmpeg/OBS order: Track 1 before Track 2 & Track 3.
    if meta.audio_tracks >= 1 && audio_ready {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("AddStream(a1): {e}"))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SetInputMediaType(a1): {e}"))?;
        audio1_idx = Some(idx);
    }
    if meta.audio_tracks >= 2 && audio_ready {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("AddStream(a2): {e}"))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SetInputMediaType(a2): {e}"))?;
        audio2_idx = Some(idx);
    }
    if meta.audio_tracks >= 3 && audio_ready {
        let atype = build_aac_media_type(meta.audio_bitrate_bps, &meta.audio_user_data)?;
        let idx = writer
            .AddStream(&atype)
            .map_err(|e| format!("AddStream(a3): {e}"))?;
        writer
            .SetInputMediaType(idx, &atype, None)
            .map_err(|e| format!("SetInputMediaType(a3): {e}"))?;
        audio3_idx = Some(idx);
    }

    writer
        .BeginWriting()
        .map_err(|e| format!("BeginWriting: {e}"))?;

    let mut last_v_pts: i64 = 0;
    let mut last_a1_pts: i64 = -1;
    let mut last_a2_pts: i64 = -1;
    let mut last_a3_pts: i64 = -1;
    let mut last_a1_end: i64 = 0;
    let mut last_a2_end: i64 = 0;
    let mut last_a3_end: i64 = 0;
    let mut pending_v = Some((first_video, 0i64));
    let mut is_first_live_video = true;

    while let Ok(pkt) = rx.recv() {
        match pkt {
            LivePacket::Video(v) => {
                let rel = (v.pts_100ns - base_pts).max(last_v_pts + 1);
                if let Some((prev_v, prev_rel)) = pending_v.take() {
                    let base_dur = prev_v.duration_100ns.max(1);
                    let delta = rel - prev_rel;
                    let dur = if (delta - base_dur).abs() <= 10_000 {
                        base_dur
                    } else {
                        delta.clamp(1, 30_000_000)
                    };
                    if is_first_live_video
                        && !meta.video_seq_header.is_empty()
                        && !packet_has_parameter_sets(meta.codec, &prev_v.data)
                    {
                        let mut combined =
                            Vec::with_capacity(meta.video_seq_header.len() + prev_v.data.len());
                        combined.extend_from_slice(&meta.video_seq_header);
                        combined.extend_from_slice(&prev_v.data);
                        write_sample(&writer, video_idx, &combined, prev_rel, dur, prev_v.is_keyframe)?;
                    } else {
                        write_sample(
                            &writer,
                            video_idx,
                            &prev_v.data,
                            prev_rel,
                            dur,
                            prev_v.is_keyframe,
                        )?;
                    }
                    is_first_live_video = false;
                }
                last_v_pts = rel;
                pending_v = Some((v, rel));
            }
            LivePacket::Audio { track: 0, pkt: a } => {
                if let Some(idx) = audio1_idx {
                    if a.pts_100ns >= base_pts {
                        let rel = (a.pts_100ns - base_pts).max(last_a1_pts + 1);
                        let dur = a.duration_100ns.max(1);
                        last_a1_pts = rel;
                        last_a1_end = rel + dur;
                        write_sample(&writer, idx, &a.data, rel, dur, false)?;
                    }
                }
            }
            LivePacket::Audio { track: 1, pkt: a } => {
                if let Some(idx) = audio2_idx {
                    if a.pts_100ns >= base_pts {
                        let rel = (a.pts_100ns - base_pts).max(last_a2_pts + 1);
                        let dur = a.duration_100ns.max(1);
                        last_a2_pts = rel;
                        last_a2_end = rel + dur;
                        write_sample(&writer, idx, &a.data, rel, dur, false)?;
                    }
                }
            }
            LivePacket::Audio { track: 2, pkt: a } => {
                if let Some(idx) = audio3_idx {
                    if a.pts_100ns >= base_pts {
                        let rel = (a.pts_100ns - base_pts).max(last_a3_pts + 1);
                        let dur = a.duration_100ns.max(1);
                        last_a3_pts = rel;
                        last_a3_end = rel + dur;
                        write_sample(&writer, idx, &a.data, rel, dur, false)?;
                    }
                }
            }
            _ => {}
        }
    }

    let mut final_end_pts = last_v_pts;
    if let Some((prev_v, prev_rel)) = pending_v.take() {
        let base_dur = prev_v.duration_100ns.max(1);
        let tail_end = last_a1_end
            .max(last_a2_end)
            .max(last_a3_end)
            .max(prev_rel + base_dur);
        let dur = (tail_end - prev_rel).clamp(base_dur, 30_000_000);
        write_sample(
            &writer,
            video_idx,
            &prev_v.data,
            prev_rel,
            dur,
            prev_v.is_keyframe,
        )?;
        final_end_pts = (prev_rel + dur).max(tail_end);
    }

    // Guard against IMFSinkWriter::Finalize() stall/error if an audio stream was added
    // (e.g. a very short clip) before any audio packet arrived on that stream.
    if let Some(idx) = audio1_idx {
        if last_a1_pts < 0 {
            let _ = writer.SendStreamTick(idx, final_end_pts.max(0));
        }
    }
    if let Some(idx) = audio2_idx {
        if last_a2_pts < 0 {
            let _ = writer.SendStreamTick(idx, final_end_pts.max(0));
        }
    }
    if let Some(idx) = audio3_idx {
        if last_a3_pts < 0 {
            let _ = writer.SendStreamTick(idx, final_end_pts.max(0));
        }
    }

    writer.Finalize().map_err(|e| format!("Finalize: {e}"))?;
    Ok(final_end_pts as f64 / 10_000_000.0)
}

// =========================================================================
// MP4 FastStart (moov-before-mdat) Streaming Relocator (ISO/IEC 14496-12)
// =========================================================================

#[derive(Debug, Clone, Copy)]
struct TopBox {
    kind: [u8; 4],
    offset: u64,
    size: u64,
}

/// Safely relocate the MP4 `moov` atom directly after `ftyp` and patch all `stco`/`co64` chunk offsets.
/// Streams `mdat` in 256 KB chunks to a sibling temporary file and atomically replaces the target.
/// If free disk space is insufficient or the file is already faststart, leaves the original MP4 intact.
pub fn apply_mp4_faststart_safe(mp4_path: &Path) -> Result<bool, String> {
    let file_len = fs::metadata(mp4_path)
        .map_err(|e| format!("stat: {}", e))?
        .len();
    if file_len < 32 {
        return Ok(false);
    }

    // Check disk headroom before duplicating file during atomic rewrite
    if let Some(parent) = mp4_path.parent() {
        if let Some(free) = free_disk_bytes(parent) {
            if free < file_len.saturating_add(128 * 1024 * 1024) {
                return Err("Insufficient temporary free space for FastStart".to_string());
            }
        }
    }

    let mut f = File::open(mp4_path).map_err(|e| format!("open: {}", e))?;
    let boxes = scan_top_level_boxes(&mut f, file_len)?;

    let ftyp = boxes.iter().find(|b| &b.kind == b"ftyp").copied();
    let moov = boxes.iter().find(|b| &b.kind == b"moov").copied();
    let mdat = boxes.iter().find(|b| &b.kind == b"mdat").copied();

    let (Some(ftyp), Some(moov), Some(mdat)) = (ftyp, moov, mdat) else {
        return Ok(false);
    };

    // Already FastStart (moov precedes mdat)
    if moov.offset < mdat.offset {
        return Ok(false);
    }

    // Sanity limit: never load >128MB moov into memory
    if moov.size > 128 * 1024 * 1024 || moov.size < 16 {
        return Ok(false);
    }

    let insert_pos = ftyp.offset + ftyp.size;
    if insert_pos > moov.offset {
        return Ok(false);
    }

    // Read moov box and patch stco/co64 chunk offsets
    f.seek(SeekFrom::Start(moov.offset))
        .map_err(|e| format!("seek moov: {}", e))?;
    let mut moov_bytes = vec![0u8; moov.size as usize];
    f.read_exact(&mut moov_bytes)
        .map_err(|e| format!("read moov: {}", e))?;

    // If moov used size32 == 0 ("extends to EOF"), write its concrete size before moving ahead of mdat
    if u32::from_be_bytes([moov_bytes[0], moov_bytes[1], moov_bytes[2], moov_bytes[3]]) == 0 {
        moov_bytes[0..4].copy_from_slice(&(moov.size as u32).to_be_bytes());
    }

    let patched_tables =
        patch_moov_chunk_offsets(&mut moov_bytes, insert_pos, moov.offset, moov.size)?;
    if patched_tables == 0 {
        return Ok(false);
    }

    // Stream relocated layout to temp file: [0..insert_pos] + [patched moov] + [insert_pos..moov.offset] + [moov.end..EOF]
    let tmp_path = mp4_path.with_extension(format!("mp4.fs.{}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let out_file = File::create(&tmp_path).map_err(|e| format!("create tmp: {}", e))?;
        const FASTSTART_IO_BUF: usize = 4 * 1024 * 1024;
        let mut writer = BufWriter::with_capacity(FASTSTART_IO_BUF, out_file);
        let mut reader = BufReader::with_capacity(FASTSTART_IO_BUF, f);
        let mut copy_buf = vec![0u8; FASTSTART_IO_BUF];

        // 1. Copy [0 .. insert_pos] (ftyp)
        reader
            .seek(SeekFrom::Start(0))
            .map_err(|e| format!("seek 0: {}", e))?;
        stream_copy_exact(&mut reader, &mut writer, insert_pos, &mut copy_buf)?;

        // 2. Write patched moov
        writer
            .write_all(&moov_bytes)
            .map_err(|e| format!("write moov: {}", e))?;

        // 3. Copy [insert_pos .. moov.offset] (mdat & any boxes before moov)
        reader
            .seek(SeekFrom::Start(insert_pos))
            .map_err(|e| format!("seek insert_pos: {}", e))?;
        stream_copy_exact(
            &mut reader,
            &mut writer,
            moov.offset - insert_pos,
            &mut copy_buf,
        )?;

        // 4. Copy any trailing boxes after moov
        let moov_end = moov.offset + moov.size;
        if moov_end < file_len {
            reader
                .seek(SeekFrom::Start(moov_end))
                .map_err(|e| format!("seek moov_end: {}", e))?;
            stream_copy_exact(&mut reader, &mut writer, file_len - moov_end, &mut copy_buf)?;
        }

        writer.flush().map_err(|e| format!("flush: {}", e))?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Replace original MP4 cleanly
    if let Err(rename_err) = fs::rename(&tmp_path, mp4_path) {
        // On Windows, fs::rename may fail if destination exists in certain FS configurations;
        // fallback via backup swap so original MP4 is NEVER lost even on failure!
        let bak_path = mp4_path.with_extension(format!("mp4.bak.{}", std::process::id()));
        if fs::rename(mp4_path, &bak_path).is_ok() {
            if fs::rename(&tmp_path, mp4_path).is_ok() {
                let _ = fs::remove_file(&bak_path);
                return Ok(true);
            } else {
                // Restore original
                let _ = fs::rename(&bak_path, mp4_path);
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("atomic replace failed: {}", rename_err));
    }

    Ok(true)
}

fn scan_top_level_boxes(f: &mut File, file_len: u64) -> Result<Vec<TopBox>, String> {
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 8];
    let mut ext = [0u8; 8];

    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek top box: {}", e))?;
        f.read_exact(&mut hdr)
            .map_err(|e| format!("read top box hdr: {}", e))?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let size = if size32 == 1 {
            if pos + 16 > file_len {
                return Err("Truncated 64-bit box header".to_string());
            }
            f.read_exact(&mut ext)
                .map_err(|e| format!("read ext size: {}", e))?;
            u64::from_be_bytes(ext)
        } else if size32 == 0 {
            file_len - pos
        } else {
            size32
        };

        if size < 8 || pos.saturating_add(size) > file_len {
            return Err(format!("Invalid box size {} at {}", size, pos));
        }
        boxes.push(TopBox {
            kind,
            offset: pos,
            size,
        });
        pos += size;
    }
    Ok(boxes)
}

fn patch_moov_chunk_offsets(
    moov_bytes: &mut [u8],
    insert_pos: u64,
    moov_orig_offset: u64,
    delta: u64,
) -> Result<usize, String> {
    if moov_bytes.len() < 8 {
        return Ok(0);
    }
    let hdr_len = if u32::from_be_bytes([moov_bytes[0], moov_bytes[1], moov_bytes[2], moov_bytes[3]]) == 1 {
        16usize
    } else {
        8usize
    };
    if hdr_len > moov_bytes.len() {
        return Ok(0);
    }
    patch_container_children(&mut moov_bytes[hdr_len..], insert_pos, moov_orig_offset, delta)
}

fn patch_container_children(
    buf: &mut [u8],
    insert_pos: u64,
    moov_orig_offset: u64,
    delta: u64,
) -> Result<usize, String> {
    let mut pos = 0usize;
    let mut patched = 0usize;

    while pos + 8 <= buf.len() {
        let size32 = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as u64;
        let kind = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
        let (hdr_len, box_size) = if size32 == 1 {
            if pos + 16 > buf.len() {
                return Err("Truncated child 64-bit box".to_string());
            }
            let s64 = u64::from_be_bytes([
                buf[pos + 8],
                buf[pos + 9],
                buf[pos + 10],
                buf[pos + 11],
                buf[pos + 12],
                buf[pos + 13],
                buf[pos + 14],
                buf[pos + 15],
            ]);
            let box_sz = usize::try_from(s64)
                .map_err(|_| "moov child box exceeds addressable memory".to_string())?;
            (16usize, box_sz)
        } else if size32 == 0 {
            (8usize, buf.len() - pos)
        } else {
            (8usize, size32 as usize)
        };

        let box_end = pos
            .checked_add(box_size)
            .ok_or_else(|| "Corrupt child box offset overflow inside moov".to_string())?;
        if box_size < hdr_len || box_end > buf.len() {
            return Err("Corrupt child box size inside moov".to_string());
        }

        let body = &mut buf[pos + hdr_len..box_end];
        match &kind {
            b"trak" | b"mdia" | b"minf" | b"stbl" => {
                patched += patch_container_children(body, insert_pos, moov_orig_offset, delta)?;
            }
            b"stco" => {
                if body.len() >= 8 {
                    let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                    if count
                        .checked_mul(4)
                        .and_then(|n| n.checked_add(8))
                        .map(|end| end <= body.len())
                        .unwrap_or(false)
                    {
                        for i in 0..count {
                            let off_idx = 8 + i * 4;
                            let orig = u32::from_be_bytes([
                                body[off_idx],
                                body[off_idx + 1],
                                body[off_idx + 2],
                                body[off_idx + 3],
                            ]) as u64;
                            if orig >= insert_pos && orig < moov_orig_offset {
                                let shifted = orig
                                    .checked_add(delta)
                                    .ok_or_else(|| "stco offset overflow".to_string())?;
                                if shifted > u32::MAX as u64 {
                                    return Err("32-bit stco overflow (>4GB); skipping FastStart".to_string());
                                }
                                let b = (shifted as u32).to_be_bytes();
                                body[off_idx..off_idx + 4].copy_from_slice(&b);
                            }
                        }
                        patched += 1;
                    }
                }
            }
            b"co64" => {
                if body.len() >= 8 {
                    let count = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                    if count
                        .checked_mul(8)
                        .and_then(|n| n.checked_add(8))
                        .map(|end| end <= body.len())
                        .unwrap_or(false)
                    {
                        for i in 0..count {
                            let off_idx = 8 + i * 8;
                            let orig = u64::from_be_bytes([
                                body[off_idx],
                                body[off_idx + 1],
                                body[off_idx + 2],
                                body[off_idx + 3],
                                body[off_idx + 4],
                                body[off_idx + 5],
                                body[off_idx + 6],
                                body[off_idx + 7],
                            ]);
                            if orig >= insert_pos && orig < moov_orig_offset {
                                let shifted = orig
                                    .checked_add(delta)
                                    .ok_or_else(|| "co64 offset overflow".to_string())?;
                                body[off_idx..off_idx + 8].copy_from_slice(&shifted.to_be_bytes());
                            }
                        }
                        patched += 1;
                    }
                }
            }
            _ => {}
        }

        pos += box_size;
    }

    Ok(patched)
}

fn stream_copy_exact(
    reader: &mut BufReader<File>,
    writer: &mut BufWriter<File>,
    mut remaining: u64,
    buf: &mut [u8],
) -> Result<(), String> {
    while remaining > 0 {
        let to_read = remaining.min(buf.len() as u64) as usize;
        reader
            .read_exact(&mut buf[..to_read])
            .map_err(|e| format!("read copy: {}", e))?;
        writer
            .write_all(&buf[..to_read])
            .map_err(|e| format!("write copy: {}", e))?;
        remaining -= to_read as u64;
    }
    Ok(())
}

/// Inspect whether an MP4 file has `moov` placed before `mdat` (FastStart verified).
#[cfg(test)]
pub fn verify_mp4_is_faststart(mp4_path: &Path) -> Result<bool, String> {
    let file_len = fs::metadata(mp4_path)
        .map_err(|e| format!("{e}"))?
        .len();
    let mut f = File::open(mp4_path).map_err(|e| format!("{e}"))?;
    let boxes = scan_top_level_boxes(&mut f, file_len)?;
    let moov = boxes.iter().find(|b| &b.kind == b"moov");
    let mdat = boxes.iter().find(|b| &b.kind == b"mdat");
    Ok(matches!((moov, mdat), (Some(mv), Some(md)) if mv.offset < md.offset))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn faststart_relocates_moov_and_patches_stco_and_co64() {
        let dir = std::env::temp_dir().join("replayrs_faststart_unit_test");
        let _ = fs::create_dir_all(&dir);
        let mp4 = dir.join("sample.mp4");

        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");
        let mdat_payload = vec![0xABu8; 1024];
        let mdat = make_box(b"mdat", &mdat_payload);

        let orig_chunk_offset = (ftyp.len() + 8) as u32;
        let mut stco_body = Vec::new();
        stco_body.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        stco_body.extend_from_slice(&1u32.to_be_bytes()); // 1 entry
        stco_body.extend_from_slice(&orig_chunk_offset.to_be_bytes());
        let stco = make_box(b"stco", &stco_body);

        let mut co64_body = Vec::new();
        co64_body.extend_from_slice(&0u32.to_be_bytes());
        co64_body.extend_from_slice(&1u32.to_be_bytes());
        co64_body.extend_from_slice(&((orig_chunk_offset + 512) as u64).to_be_bytes());
        let co64 = make_box(b"co64", &co64_body);

        let mut stbl_body = Vec::new();
        stbl_body.extend_from_slice(&stco);
        stbl_body.extend_from_slice(&co64);
        let stbl = make_box(b"stbl", &stbl_body);
        let minf = make_box(b"minf", &stbl);
        let mdia = make_box(b"mdia", &minf);
        let trak = make_box(b"trak", &mdia);
        let moov = make_box(b"moov", &trak);

        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&ftyp);
        file_bytes.extend_from_slice(&mdat);
        file_bytes.extend_from_slice(&moov);
        fs::write(&mp4, &file_bytes).unwrap();

        assert!(!verify_mp4_is_faststart(&mp4).unwrap());
        let relocated = apply_mp4_faststart_safe(&mp4).unwrap();
        assert!(relocated);
        assert!(verify_mp4_is_faststart(&mp4).unwrap());

        // Second call must be a clean no-op
        assert!(!apply_mp4_faststart_safe(&mp4).unwrap());

        // Verify file length unchanged and chunk offset shifted by exact moov.len()
        let after = fs::read(&mp4).unwrap();
        assert_eq!(after.len(), file_bytes.len());
        let expected_stco = orig_chunk_offset + moov.len() as u32;
        let expected_co64 = (orig_chunk_offset + 512) as u64 + moov.len() as u64;
        assert!(after.windows(4).any(|w| w == expected_stco.to_be_bytes()));
        assert!(after.windows(8).any(|w| w == expected_co64.to_be_bytes()));

        // Also test size32 == 0 ("extends to EOF") moov relocation: must write concrete size so mdat isn't swallowed!
        let mp4_eof = dir.join("sample_eof_moov.mp4");
        let mut moov_eof = moov.clone();
        moov_eof[0..4].copy_from_slice(&0u32.to_be_bytes());
        let mut eof_bytes = Vec::new();
        eof_bytes.extend_from_slice(&ftyp);
        eof_bytes.extend_from_slice(&mdat);
        eof_bytes.extend_from_slice(&moov_eof);
        fs::write(&mp4_eof, &eof_bytes).unwrap();
        assert!(apply_mp4_faststart_safe(&mp4_eof).unwrap());
        assert!(verify_mp4_is_faststart(&mp4_eof).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_output_dir_and_head_avoids_repeating_app_name() {
        let (dir, head) = resolve_output_dir_and_head("F:\\Video", "Replay", Some("VALORANT"));
        assert_eq!(dir, Path::new("F:\\Video").join("VALORANT"));
        assert_eq!(head, "Replay");

        let (dir_live, head_live) =
            resolve_output_dir_and_head("F:\\Video", "Recording", Some(" VALORANT "));
        assert_eq!(dir_live, Path::new("F:\\Video").join("VALORANT"));
        assert_eq!(head_live, "Recording");

        let (dir_flat, head_flat) = resolve_output_dir_and_head("F:\\Video", "MyClip", None);
        assert_eq!(dir_flat, PathBuf::from("F:\\Video"));
        assert_eq!(head_flat, "MyClip");

        let (dir_empty, head_empty) = resolve_output_dir_and_head("F:\\Video", "   ", Some("   "));
        assert_eq!(dir_empty, PathBuf::from("F:\\Video"));
        assert_eq!(head_empty, "Replay");
    }
}

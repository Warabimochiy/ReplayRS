//! Single-pass FastStart (`ftyp` + `moov` + `mdat`) ISO BMFF MP4 muxer for RAM `ReplaySnapshot`.
//!
//! Why this exists:
//! Standard `IMFSinkWriter` + post-hoc FastStart writes the entire 500MB..1.5GB clip to disk once,
//! allocates tens of thousands of COM `IMFSample` objects, and then re-reads and re-writes the
//! entire file a second time in 256KB chunks (2..5+ seconds of wall-clock save latency!).
//!
//! Because `ReplaySnapshot` already holds every compressed video/audio packet in memory, this
//! muxer computes exact sample sizes and 1-second interleaved chunk offsets up front, writes
//! `ftyp` + `moov` (already FastStart!) + `mdat` in ONE sequential 4MB-buffered pass, and
//! cuts save latency by 4x..8x (typically <0.4s for a 500MB clip on NVMe).

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};
use crate::config::VideoCodec;
use crate::ring_buffer::{BookmarkEvent, EncodedAudioPacket, EncodedVideoPacket, ReplaySnapshot};
use crate::video_enc::{
    for_each_annex_b_nalu_range, iter_annex_b_nalus, trim_param_set_trailing_zeros,
};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

pub(crate) const MOVIE_TIMESCALE: u32 = 90_000;
const IO_BUF_BYTES: usize = 4 * 1024 * 1024; // 4 MiB sequential write buffer

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
pub struct WriteProfile {
    pub index_ms: f64,
    pub moov_ms: f64,
    pub set_len_ms: f64,
    pub write_flush_ms: f64,
    pub total_ms: f64,
    pub file_bytes: u64,
}

/// Write a `ReplaySnapshot` directly into a FastStart (`moov`-before-`mdat`) MP4 file in one pass.
/// Returns `Ok(())` on success, or `Err(reason)` if the bitstream/codec configuration is unusual
/// (caller should gracefully fall back to `IMFSinkWriter`).
pub fn write_snapshot_mp4_single_pass(
    snapshot: &ReplaySnapshot,
    out_path: &Path,
) -> Result<(), String> {
    write_snapshot_mp4_inner(
        snapshot,
        out_path,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
pub fn write_snapshot_mp4_single_pass_profiled(
    snapshot: &ReplaySnapshot,
    out_path: &Path,
) -> Result<WriteProfile, String> {
    let mut prof = WriteProfile::default();
    write_snapshot_mp4_inner(snapshot, out_path, Some(&mut prof))?;
    Ok(prof)
}

fn write_snapshot_mp4_inner(
    snapshot: &ReplaySnapshot,
    out_path: &Path,
    #[cfg(test)] mut profile: Option<&mut WriteProfile>,
) -> Result<(), String> {
    #[cfg(test)]
    let t_total = std::time::Instant::now();

    if snapshot.video.is_empty() {
        return Err("Empty video snapshot".to_string());
    }

    let codec = snapshot.meta.codec;
    let width = snapshot.meta.width.max(2);
    let height = snapshot.meta.height.max(2);
    let fps = snapshot.meta.fps.max(1);

    // 1. Build codec configuration box (avcC / hvcC / av1C) from cached seq_header or first keyframe.
    let video_cfg_box = build_video_config_box(codec, &snapshot.meta.video_seq_header, &snapshot.video)?;

    // 2. Single-pass index of exact transformed payload spans & sizes for every video packet.
    //    Caches NALU/OBU byte ranges so the disk write pass never rescans the bitstream!
    #[cfg(test)]
    let t_index = std::time::Instant::now();
    let payload_idx = index_video_payloads(codec, &snapshot.video)?;
    #[cfg(test)]
    if let Some(ref mut p) = profile {
        p.index_ms = t_index.elapsed().as_secs_f64() * 1000.0;
    }

    #[cfg(test)]
    let t_moov = std::time::Instant::now();

    // 3. Compute exact monotonic timestamps, edit-list offsets & durations for video (90kHz) and audio (48kHz).
    let (video_deltas, video_dur_90k, video_keyframes) = compute_video_timing(
        &snapshot.video,
        &snapshot.audio_track1,
        &snapshot.audio_track2,
        &snapshot.audio_track3,
        fps,
    );

    let base_v_100ns = snapshot.video[0].pts_100ns.max(0);
    let has_a1 = !snapshot.audio_track1.is_empty();
    let has_a2 = !snapshot.audio_track2.is_empty();
    let has_a3 = !snapshot.audio_track3.is_empty();
    let a1_timing = compute_audio_timing(&snapshot.audio_track1, base_v_100ns);
    let a2_timing = compute_audio_timing(&snapshot.audio_track2, base_v_100ns);
    let a3_timing = compute_audio_timing(&snapshot.audio_track3, base_v_100ns);

    let a1_track_dur_90k = a1_timing.track_dur_90k();
    let a2_track_dur_90k = a2_timing.track_dur_90k();
    let a3_track_dur_90k = a3_timing.track_dur_90k();
    let movie_dur_90k = video_dur_90k
        .max(a1_track_dur_90k)
        .max(a2_track_dur_90k)
        .max(a3_track_dur_90k)
        .max(1);

    let asc = extract_audio_specific_config(&snapshot.meta.audio_user_data);

    // 4. Plan 1-second interleaved chunks in `mdat` for optimal sequential streaming & small `moov`.
    let plan = plan_interleaved_chunks(
        &snapshot.video,
        &payload_idx.sizes,
        &snapshot.audio_track1,
        &snapshot.audio_track2,
        &snapshot.audio_track3,
    );

    let chapters = prepare_chapters(&snapshot.bookmarks, movie_dur_90k);
    let chapter_rel_offset = plan.total_mdat_bytes;
    let chapter_bytes_len = chapters
        .as_ref()
        .map(|c| c.mdat_bytes.len() as u64)
        .unwrap_or(0);

    let ftyp = build_ftyp(codec);
    let mdat_payload_len = plan.total_mdat_bytes.saturating_add(chapter_bytes_len);
    let mdat_hdr_len: u64 = if mdat_payload_len.saturating_add(8) > u32::MAX as u64 {
        16
    } else {
        8
    };

    // Determine whether 64-bit `co64` chunk offsets are required.
    let mut use_co64 = mdat_payload_len > (u32::MAX as u64) - 64 * 1024 * 1024;
    let trial_moov = build_moov(
        codec,
        width,
        height,
        movie_dur_90k,
        &video_cfg_box,
        &video_deltas,
        video_dur_90k,
        &video_keyframes,
        &payload_idx.sizes,
        &plan.v_chunks,
        has_a1,
        &a1_timing,
        &snapshot.audio_track1,
        &plan.a1_chunks,
        has_a2,
        &a2_timing,
        &snapshot.audio_track2,
        &plan.a2_chunks,
        has_a3,
        &a3_timing,
        &snapshot.audio_track3,
        &plan.a3_chunks,
        &asc,
        snapshot.meta.audio_bitrate_bps,
        chapters.as_ref(),
        chapter_rel_offset,
        0,
        use_co64,
    );

    let mut base_mdat_data_offset = ftyp.len() as u64 + trial_moov.len() as u64 + mdat_hdr_len;
    if !use_co64 && base_mdat_data_offset.saturating_add(mdat_payload_len) > u32::MAX as u64 {
        use_co64 = true;
        let trial_moov64 = build_moov(
            codec,
            width,
            height,
            movie_dur_90k,
            &video_cfg_box,
            &video_deltas,
            video_dur_90k,
            &video_keyframes,
            &payload_idx.sizes,
            &plan.v_chunks,
            has_a1,
            &a1_timing,
            &snapshot.audio_track1,
            &plan.a1_chunks,
            has_a2,
            &a2_timing,
            &snapshot.audio_track2,
            &plan.a2_chunks,
            has_a3,
            &a3_timing,
            &snapshot.audio_track3,
            &plan.a3_chunks,
            &asc,
            snapshot.meta.audio_bitrate_bps,
            chapters.as_ref(),
            chapter_rel_offset,
            0,
            true,
        );
        base_mdat_data_offset = ftyp.len() as u64 + trial_moov64.len() as u64 + mdat_hdr_len;
    }

    let final_moov = build_moov(
        codec,
        width,
        height,
        movie_dur_90k,
        &video_cfg_box,
        &video_deltas,
        video_dur_90k,
        &video_keyframes,
        &payload_idx.sizes,
        &plan.v_chunks,
        has_a1,
        &a1_timing,
        &snapshot.audio_track1,
        &plan.a1_chunks,
        has_a2,
        &a2_timing,
        &snapshot.audio_track2,
        &plan.a2_chunks,
        has_a3,
        &a3_timing,
        &snapshot.audio_track3,
        &plan.a3_chunks,
        &asc,
        snapshot.meta.audio_bitrate_bps,
        chapters.as_ref(),
        chapter_rel_offset,
        base_mdat_data_offset,
        use_co64,
    );

    if ftyp.len() as u64 + final_moov.len() as u64 + mdat_hdr_len != base_mdat_data_offset {
        return Err("Internal moov length mismatch".to_string());
    }

    #[cfg(test)]
    if let Some(ref mut p) = profile {
        p.moov_ms = t_moov.elapsed().as_secs_f64() * 1000.0;
    }

    // 5. Single sequential pass to disk (4 MiB buffered) with best-effort NTFS extent pre-sizing!
    let file = File::create(out_path).map_err(|e| format!("create mp4: {}", e))?;
    let total_file_size = base_mdat_data_offset.saturating_add(mdat_payload_len);
    #[cfg(test)]
    let t_set_len = std::time::Instant::now();
    let _ = file.set_len(total_file_size);
    #[cfg(test)]
    if let Some(ref mut p) = profile {
        p.set_len_ms = t_set_len.elapsed().as_secs_f64() * 1000.0;
    }

    #[cfg(test)]
    let t_write = std::time::Instant::now();
    let mut w = BufWriter::with_capacity(IO_BUF_BYTES, file);
    w.write_all(&ftyp).map_err(|e| format!("write ftyp: {}", e))?;
    w.write_all(&final_moov)
        .map_err(|e| format!("write moov: {}", e))?;

    if mdat_hdr_len == 8 {
        let total = (mdat_payload_len + 8) as u32;
        w.write_all(&total.to_be_bytes())
            .map_err(|e| format!("write mdat hdr: {}", e))?;
        w.write_all(b"mdat")
            .map_err(|e| format!("write mdat tag: {}", e))?;
    } else {
        w.write_all(&1u32.to_be_bytes())
            .map_err(|e| format!("write mdat64 hdr: {}", e))?;
        w.write_all(b"mdat")
            .map_err(|e| format!("write mdat64 tag: {}", e))?;
        w.write_all(&(mdat_payload_len + 16).to_be_bytes())
            .map_err(|e| format!("write mdat64 size: {}", e))?;
    }

    let length_prefixed = matches!(codec, VideoCodec::H264 | VideoCodec::Hevc);
    for step in &plan.order {
        match *step {
            ChunkRef::Video(start, end) => {
                for pkt_idx in start..end {
                    let pkt_data = &snapshot.video[pkt_idx].data;
                    let (r0, r1) = payload_idx.ranges[pkt_idx];
                    for &(s, e) in &payload_idx.spans[r0 as usize..r1 as usize] {
                        let slice = &pkt_data[s as usize..e as usize];
                        if length_prefixed {
                            w.write_all(&(slice.len() as u32).to_be_bytes())
                                .map_err(|err| format!("write video nal len: {}", err))?;
                        }
                        w.write_all(slice)
                            .map_err(|err| format!("write video mdat: {}", err))?;
                    }
                }
            }
            ChunkRef::Audio1(start, end) => {
                for pkt in &snapshot.audio_track1[start..end] {
                    w.write_all(&pkt.data)
                        .map_err(|e| format!("write audio1 mdat: {}", e))?;
                }
            }
            ChunkRef::Audio2(start, end) => {
                for pkt in &snapshot.audio_track2[start..end] {
                    w.write_all(&pkt.data)
                        .map_err(|e| format!("write audio2 mdat: {}", e))?;
                }
            }
            ChunkRef::Audio3(start, end) => {
                for pkt in &snapshot.audio_track3[start..end] {
                    w.write_all(&pkt.data)
                        .map_err(|e| format!("write audio3 mdat: {}", e))?;
                }
            }
        }
    }

    if let Some(ref ch) = chapters {
        w.write_all(&ch.mdat_bytes)
            .map_err(|e| format!("write chapters mdat: {}", e))?;
    }

    w.flush().map_err(|e| format!("flush mp4: {}", e))?;
    #[cfg(test)]
    if let Some(ref mut p) = profile {
        p.write_flush_ms = t_write.elapsed().as_secs_f64() * 1000.0;
        p.total_ms = t_total.elapsed().as_secs_f64() * 1000.0;
        p.file_bytes = total_file_size;
    }
    Ok(())
}

// =========================================================================
// Interleaved Chunk Planner
// =========================================================================

#[derive(Debug, Clone, Copy)]
struct TrackChunk {
    sample_count: u32,
    rel_mdat_offset: u64,
}

#[derive(Debug, Clone, Copy)]
enum ChunkRef {
    Video(usize, usize),
    Audio1(usize, usize),
    Audio2(usize, usize),
    Audio3(usize, usize),
}

struct InterleavePlan {
    v_chunks: Vec<TrackChunk>,
    a1_chunks: Vec<TrackChunk>,
    a2_chunks: Vec<TrackChunk>,
    a3_chunks: Vec<TrackChunk>,
    order: Vec<ChunkRef>,
    total_mdat_bytes: u64,
}

fn plan_interleaved_chunks(
    video: &[EncodedVideoPacket],
    video_sizes: &[u32],
    audio1: &[EncodedAudioPacket],
    audio2: &[EncodedAudioPacket],
    audio3: &[EncodedAudioPacket],
) -> InterleavePlan {
    const CHUNK_SPAN_100NS: i64 = 10_000_000; // 1.0 second chunks

    let mut v_chunks = Vec::new();
    let mut a1_chunks = Vec::new();
    let mut a2_chunks = Vec::new();
    let mut a3_chunks = Vec::new();
    let mut order = Vec::new();
    let mut offset = 0u64;

    let mut vi = 0usize;
    let mut a1i = 0usize;
    let mut a2i = 0usize;
    let mut a3i = 0usize;
    let mut window_end = CHUNK_SPAN_100NS;

    while vi < video.len() || a1i < audio1.len() || a2i < audio2.len() || a3i < audio3.len() {
        let mut progressed = false;

        if vi < video.len() {
            let start = vi;
            while vi < video.len() && video[vi].pts_100ns < window_end {
                vi += 1;
            }
            if vi > start {
                let bytes: u64 = video_sizes[start..vi].iter().map(|&s| s as u64).sum();
                v_chunks.push(TrackChunk {
                    sample_count: (vi - start) as u32,
                    rel_mdat_offset: offset,
                });
                order.push(ChunkRef::Video(start, vi));
                offset += bytes;
                progressed = true;
            }
        }

        if a1i < audio1.len() {
            let start = a1i;
            while a1i < audio1.len() && audio1[a1i].pts_100ns < window_end {
                a1i += 1;
            }
            if a1i > start {
                let bytes: u64 = audio1[start..a1i].iter().map(|p| p.data.len() as u64).sum();
                a1_chunks.push(TrackChunk {
                    sample_count: (a1i - start) as u32,
                    rel_mdat_offset: offset,
                });
                order.push(ChunkRef::Audio1(start, a1i));
                offset += bytes;
                progressed = true;
            }
        }

        if a2i < audio2.len() {
            let start = a2i;
            while a2i < audio2.len() && audio2[a2i].pts_100ns < window_end {
                a2i += 1;
            }
            if a2i > start {
                let bytes: u64 = audio2[start..a2i].iter().map(|p| p.data.len() as u64).sum();
                a2_chunks.push(TrackChunk {
                    sample_count: (a2i - start) as u32,
                    rel_mdat_offset: offset,
                });
                order.push(ChunkRef::Audio2(start, a2i));
                offset += bytes;
                progressed = true;
            }
        }

        if a3i < audio3.len() {
            let start = a3i;
            while a3i < audio3.len() && audio3[a3i].pts_100ns < window_end {
                a3i += 1;
            }
            if a3i > start {
                let bytes: u64 = audio3[start..a3i].iter().map(|p| p.data.len() as u64).sum();
                a3_chunks.push(TrackChunk {
                    sample_count: (a3i - start) as u32,
                    rel_mdat_offset: offset,
                });
                order.push(ChunkRef::Audio3(start, a3i));
                offset += bytes;
                progressed = true;
            }
        }

        if !progressed {
            // Advance window directly to the earliest remaining packet
            let next_pts = [
                video.get(vi).map(|p| p.pts_100ns),
                audio1.get(a1i).map(|p| p.pts_100ns),
                audio2.get(a2i).map(|p| p.pts_100ns),
                audio3.get(a3i).map(|p| p.pts_100ns),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(window_end);
            window_end = next_pts.saturating_add(CHUNK_SPAN_100NS);
        } else {
            window_end = window_end.saturating_add(CHUNK_SPAN_100NS);
        }
    }

    InterleavePlan {
        v_chunks,
        a1_chunks,
        a2_chunks,
        a3_chunks,
        order,
        total_mdat_bytes: offset,
    }
}

// =========================================================================
// Timing Computation (Zero-Jitter Rational Timescales)
// =========================================================================

pub(crate) fn pts_100ns_to_90k(pts_100ns: i64) -> u64 {
    if pts_100ns <= 0 {
        return 0;
    }
    ((pts_100ns as u128 * MOVIE_TIMESCALE as u128 + 5_000_000) / 10_000_000) as u64
}

pub(crate) fn pts_100ns_to_48k(pts_100ns: i64) -> u64 {
    if pts_100ns <= 0 {
        return 0;
    }
    ((pts_100ns as u128 * AUDIO_SAMPLE_RATE as u128 + 5_000_000) / 10_000_000) as u64
}

fn compute_video_timing(
    video: &[EncodedVideoPacket],
    audio1: &[EncodedAudioPacket],
    audio2: &[EncodedAudioPacket],
    audio3: &[EncodedAudioPacket],
    fps: u32,
) -> (Vec<(u32, u32)>, u64, Vec<u32>) {
    const MAX_INTERNAL_GAP_90K: i64 = (MOVIE_TIMESCALE as i64) * 60; // preserve up to 60s VFR pauses
    const MAX_TAIL_GAP_90K: u64 = (MOVIE_TIMESCALE as u64) * 3;

    let fps_safe = fps.max(1);
    let exact_fps = MOVIE_TIMESCALE % fps_safe == 0;
    let nominal_delta = (MOVIE_TIMESCALE / fps_safe).max(1);
    let snap_tol = (MOVIE_TIMESCALE / 1000).max(1) as i64; // ±1ms tolerance

    let max_audio_end_100ns = audio1
        .last()
        .map(|p| p.pts_100ns + p.duration_100ns.max(1))
        .unwrap_or(0)
        .max(
            audio2
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0),
        )
        .max(
            audio3
                .last()
                .map(|p| p.pts_100ns + p.duration_100ns.max(1))
                .unwrap_or(0),
        );
    let max_audio_end_90k = pts_100ns_to_90k(max_audio_end_100ns);

    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut keyframes: Vec<u32> = Vec::new();
    let mut total_dur: u64 = 0;

    let mut prev_pts_100ns: i64 = -1;
    let mut norm_pts_90k = Vec::with_capacity(video.len());
    for (idx, pkt) in video.iter().enumerate() {
        let p100 = pkt.pts_100ns.max(prev_pts_100ns + 1);
        prev_pts_100ns = p100;
        norm_pts_90k.push(pts_100ns_to_90k(p100));
        if idx == 0 || pkt.is_keyframe {
            keyframes.push((idx + 1) as u32);
        }
    }

    let base_v_90k = norm_pts_90k.first().copied().unwrap_or(0);
    let rel_audio_end_90k = max_audio_end_90k.saturating_sub(base_v_90k);

    for i in 0..video.len() {
        // Compute delta against accumulated `total_dur` rather than local `cur` so neither
        // non-divisor refresh rates (e.g. 165Hz) nor sub-ms jitter can ever accumulate drift!
        let delta_u32 = if i + 1 < video.len() {
            let target_next = norm_pts_90k[i + 1].saturating_sub(base_v_90k);
            let raw = target_next.saturating_sub(total_dur) as i64;
            if exact_fps && (raw - nominal_delta as i64).abs() <= snap_tol {
                nominal_delta
            } else {
                raw.clamp(1, MAX_INTERNAL_GAP_90K) as u32
            }
        } else if rel_audio_end_90k > total_dur {
            let tail = rel_audio_end_90k - total_dur;
            // On a pure CFR video stream, do not stretch the last video frame for a normal
            // AAC packet overshoot (<= ~66ms / 4 frames); `movie_dur_90k` already covers the
            // full audio tail, keeping `stts_entries == 1` and max frame delta <= 16.667ms.
            let cfr_tail_tol = (nominal_delta as u64 * 4).max(6_000);
            if stts.len() <= 1 && tail <= cfr_tail_tol {
                nominal_delta
            } else {
                tail.clamp(nominal_delta as u64, MAX_TAIL_GAP_90K) as u32
            }
        } else {
            nominal_delta
        };

        total_dur += delta_u32 as u64;
        if let Some(last) = stts.last_mut() {
            if last.1 == delta_u32 {
                last.0 += 1;
                continue;
            }
        }
        stts.push((1, delta_u32));
    }

    (stts, total_dur, keyframes)
}

struct AudioTrackTiming {
    stts: Vec<(u32, u32)>,
    media_dur_48k: u64,
    media_dur_90k: u64,
    start_offset_90k: u64,
}

impl AudioTrackTiming {
    fn track_dur_90k(&self) -> u64 {
        self.start_offset_90k.saturating_add(self.media_dur_90k)
    }
}

fn compute_audio_timing(audio: &[EncodedAudioPacket], base_v_100ns: i64) -> AudioTrackTiming {
    // Standard AAC-LC frame is strictly 1024 PCM samples @ 48kHz (21.333ms).
    const AAC_FRAME_SAMPLES: u32 = 1024;
    // Emit an empty-edit `elst` delay if audio starts >= 5ms after video t=0.
    const MIN_EDIT_DELAY_90K: u64 = 450;
    // Only stretch an audio sample delta if a genuine mid-stream PTS gap (>30ms) occurred.
    const GAP_THRESHOLD_48K: u64 = AAC_FRAME_SAMPLES as u64 + 1440;
    const MAX_AUDIO_GAP_48K: u64 = (AUDIO_SAMPLE_RATE as u64) * 60;

    if audio.is_empty() {
        return AudioTrackTiming {
            stts: Vec::new(),
            media_dur_48k: 0,
            media_dur_90k: 0,
            start_offset_90k: 0,
        };
    }

    let rel_start_100ns = audio[0].pts_100ns.saturating_sub(base_v_100ns);
    let raw_start_90k = pts_100ns_to_90k(rel_start_100ns);
    let start_offset_90k = if raw_start_90k >= MIN_EDIT_DELAY_90K {
        raw_start_90k
    } else {
        0
    };

    let mut stts: Vec<(u32, u32)> = Vec::new();
    let mut total_48k: u64 = 0;

    for i in 0..audio.len() {
        let delta = if i + 1 < audio.len() {
            let cur = pts_100ns_to_48k(audio[i].pts_100ns);
            let next = pts_100ns_to_48k(audio[i + 1].pts_100ns);
            let raw = next.saturating_sub(cur);
            if raw > GAP_THRESHOLD_48K {
                raw.min(MAX_AUDIO_GAP_48K) as u32
            } else {
                AAC_FRAME_SAMPLES
            }
        } else {
            AAC_FRAME_SAMPLES
        };

        total_48k += delta as u64;
        if let Some(last) = stts.last_mut() {
            if last.1 == delta {
                last.0 += 1;
                continue;
            }
        }
        stts.push((1, delta));
    }

    // Round up so `elst` play segment never clips the final audio sample when a gap delta is non-multiple-of-8.
    let media_dur_90k = ((total_48k as u128 * MOVIE_TIMESCALE as u128
        + (AUDIO_SAMPLE_RATE as u128 - 1))
        / AUDIO_SAMPLE_RATE as u128) as u64;
    AudioTrackTiming {
        stts,
        media_dur_48k: total_48k,
        media_dur_90k,
        start_offset_90k,
    }
}

// =========================================================================
// Bitstream Payload Measurement / Transformation (Annex-B -> AVCC/HVCC)
// =========================================================================

#[inline]
pub(crate) fn is_stripped_nal(codec: VideoCodec, nalu: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            if nalu.is_empty() {
                return true;
            }
            let t = nalu[0] & 0x1F;
            // Strip SPS(7), PPS(8), AUD(9) — parameter sets live in avcC for strict avc1
            matches!(t, 7 | 8 | 9)
        }
        VideoCodec::Hevc => {
            if nalu.len() < 2 {
                return true;
            }
            let t = (nalu[0] >> 1) & 0x3F;
            // Strip VPS(32), SPS(33), PPS(34), AUD(35) — parameter sets live in hvcC for strict hvc1
            matches!(t, 32 | 33 | 34 | 35)
        }
        VideoCodec::Av1 => false,
    }
}

struct VideoPayloadIndex {
    sizes: Vec<u32>,
    spans: Vec<(u32, u32)>,
    ranges: Vec<(u32, u32)>,
}

fn index_video_payloads_chunk(
    codec: VideoCodec,
    video: &[EncodedVideoPacket],
) -> Result<VideoPayloadIndex, String> {
    let mut sizes = Vec::with_capacity(video.len());
    let mut spans = Vec::with_capacity(video.len().saturating_mul(2));
    let mut ranges = Vec::with_capacity(video.len());

    for pkt in video {
        let data = &pkt.data;
        if data.len() > u32::MAX as usize {
            return Err(format!("Video packet exceeds 4 GiB: {}", data.len()));
        }
        let r0 = spans.len() as u32;
        let mut total = 0usize;

        match codec {
            VideoCodec::H264 | VideoCodec::Hevc => {
                for_each_annex_b_nalu_range(data, |s, e| {
                    let nalu = &data[s..e];
                    if !is_stripped_nal(codec, nalu) {
                        spans.push((s as u32, e as u32));
                        total += 4 + (e - s);
                    }
                });
            }
            VideoCodec::Av1 => {
                for_each_av1_obu_range(data, |obu_type, s, e| {
                    // AV1 ISO BMFF strips Temporal Delimiter OBUs (type 2)
                    if obu_type != 2 {
                        spans.push((s as u32, e as u32));
                        total += e - s;
                    }
                });
                if total == 0 && !data.is_empty() {
                    spans.push((0, data.len() as u32));
                    total = data.len();
                }
            }
        }

        if total == 0 || total > u32::MAX as usize {
            return Err(format!("Unsupported video packet payload size: {}", total));
        }
        let r1 = spans.len() as u32;
        sizes.push(total as u32);
        ranges.push((r0, r1));
    }

    Ok(VideoPayloadIndex {
        sizes,
        spans,
        ranges,
    })
}

fn index_video_payloads(
    codec: VideoCodec,
    video: &[EncodedVideoPacket],
) -> Result<VideoPayloadIndex, String> {
    // Only fan out across CPU cores for large clips (>=1024 frames) so small clips pay zero thread overhead.
    let workers = if video.len() >= 1024 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 6)
    } else {
        1
    };
    if workers <= 1 {
        return index_video_payloads_chunk(codec, video);
    }

    let chunk_size = video.len().div_ceil(workers);
    let parts: Vec<Result<VideoPayloadIndex, String>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for slice in video.chunks(chunk_size) {
            handles.push(s.spawn(move || index_video_payloads_chunk(codec, slice)));
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .map_err(|_| "Video payload indexer worker panicked".to_string())?
            })
            .collect()
    });

    let mut sizes = Vec::with_capacity(video.len());
    let mut spans = Vec::with_capacity(video.len().saturating_mul(2));
    let mut ranges = Vec::with_capacity(video.len());
    for part_res in parts {
        let part = part_res?;
        let base_span = spans.len() as u32;
        sizes.extend_from_slice(&part.sizes);
        spans.extend_from_slice(&part.spans);
        ranges.extend(
            part.ranges
                .into_iter()
                .map(|(r0, r1)| (r0 + base_span, r1 + base_span)),
        );
    }

    Ok(VideoPayloadIndex {
        sizes,
        spans,
        ranges,
    })
}

pub(crate) fn for_each_av1_obu_range(data: &[u8], mut f: impl FnMut(u8, usize, usize)) {
    let mut pos = 0usize;
    while pos < data.len() {
        let start = pos;
        let hdr = data[pos];
        let obu_type = (hdr >> 3) & 0x0F;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        pos += 1;
        if has_ext {
            if pos >= data.len() {
                break;
            }
            pos += 1;
        }
        if !has_size {
            f(obu_type, start, data.len());
            break;
        }
        let mut obu_size = 0usize;
        let mut shift = 0u32;
        let mut ok = false;
        while pos < data.len() && shift < 28 {
            let b = data[pos];
            pos += 1;
            obu_size |= ((b & 0x7F) as usize) << shift;
            if (b & 0x80) == 0 {
                ok = true;
                break;
            }
            shift += 7;
        }
        if !ok {
            break;
        }
        let end = pos.saturating_add(obu_size);
        if end > data.len() {
            break;
        }
        f(obu_type, start, end);
        pos = end;
    }
}

fn iter_av1_obus(data: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    for_each_av1_obu_range(data, |t, s, e| out.push((t, &data[s..e])));
    out
}

// =========================================================================
// Codec Configuration Boxes: avcC, hvcC, av1C, esds
// =========================================================================

pub(crate) fn build_video_config_box(
    codec: VideoCodec,
    seq_hdr: &[u8],
    video: &[EncodedVideoPacket],
) -> Result<Vec<u8>, String> {
    let first_kf = video
        .iter()
        .find(|p| p.is_keyframe)
        .or_else(|| video.first())
        .map(|p| p.data.as_ref())
        .unwrap_or(&[]);

    match codec {
        VideoCodec::H264 => {
            let mut sps: Option<Vec<u8>> = None;
            let mut pps: Option<Vec<u8>> = None;
            for src in [seq_hdr, first_kf] {
                for nalu in iter_annex_b_nalus(src) {
                    if !nalu.is_empty() {
                        match nalu[0] & 0x1F {
                            7 if nalu.len() >= 4 && sps.is_none() => {
                                sps = Some(trim_param_set_trailing_zeros(nalu, 4).to_vec());
                            }
                            8 if nalu.len() >= 2 && pps.is_none() => {
                                pps = Some(trim_param_set_trailing_zeros(nalu, 2).to_vec());
                            }
                            _ => {}
                        }
                    }
                }
            }
            let (Some(sps), Some(pps)) = (sps, pps) else {
                return Err("Missing H.264 SPS/PPS for avcC".to_string());
            };
            let profile_idc = sps[1];
            let has_high_ext = matches!(profile_idc, 100 | 110 | 122 | 144);
            let mut body = Vec::with_capacity(15 + sps.len() + pps.len());
            body.push(1); // configurationVersion
            body.push(profile_idc); // AVCProfileIndication
            body.push(sps[2]); // profile_compatibility
            body.push(sps[3]); // AVCLevelIndication
            body.push(0xFF); // 6 reserved 1s + lengthSizeMinusOne=3 (4-byte NAL length)
            body.push(0xE1); // 3 reserved 1s + numOfSequenceParameterSets=1
            body.extend_from_slice(&(sps.len() as u16).to_be_bytes());
            body.extend_from_slice(&sps);
            body.push(1); // numOfPictureParameterSets=1
            body.extend_from_slice(&(pps.len() as u16).to_be_bytes());
            body.extend_from_slice(&pps);
            // ISO/IEC 14496-15 §5.3.3.1.2 High Profile chroma/bit-depth extension
            if has_high_ext {
                let (chroma_fmt, luma_bd, chroma_bd) = parse_h264_high_sps_chroma(&sps);
                body.push(0xFC | (chroma_fmt & 0x03));
                body.push(0xF8 | (luma_bd & 0x07));
                body.push(0xF8 | (chroma_bd & 0x07));
                body.push(0x00); // numOfSequenceParameterSetExt = 0
            }
            Ok(make_box(b"avcC", &body))
        }
        VideoCodec::Hevc => {
            let mut vps: Option<Vec<u8>> = None;
            let mut sps: Option<Vec<u8>> = None;
            let mut pps: Option<Vec<u8>> = None;
            for src in [seq_hdr, first_kf] {
                for nalu in iter_annex_b_nalus(src) {
                    if nalu.len() >= 2 {
                        match (nalu[0] >> 1) & 0x3F {
                            32 if vps.is_none() => {
                                vps = Some(trim_param_set_trailing_zeros(nalu, 2).to_vec());
                            }
                            33 if sps.is_none() => {
                                sps = Some(trim_param_set_trailing_zeros(nalu, 2).to_vec());
                            }
                            34 if pps.is_none() => {
                                pps = Some(trim_param_set_trailing_zeros(nalu, 2).to_vec());
                            }
                            _ => {}
                        }
                    }
                }
            }
            let (Some(vps), Some(sps), Some(pps)) = (vps, sps, pps) else {
                return Err("Missing HEVC VPS/SPS/PPS for hvcC".to_string());
            };
            let parsed = parse_hevc_sps(&sps)?;
            let mut body = Vec::with_capacity(48 + vps.len() + sps.len() + pps.len());
            body.push(1); // configurationVersion
            body.push(
                ((parsed.profile_space & 0x03) << 6)
                    | ((parsed.tier_flag as u8 & 0x01) << 5)
                    | (parsed.profile_idc & 0x1F),
            );
            body.extend_from_slice(&parsed.profile_compat_flags.to_be_bytes());
            body.extend_from_slice(&parsed.constraint_indicator_flags);
            body.push(parsed.level_idc);
            body.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc = 0
            body.push(0xFC); // parallelismType = 0
            body.push(0xFC | (parsed.chroma_format_idc & 0x03));
            body.push(0xF8 | (parsed.bit_depth_luma_minus8 & 0x07));
            body.push(0xF8 | (parsed.bit_depth_chroma_minus8 & 0x07));
            body.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
            // constantFrameRate=0, numTemporalLayers=max_sub_layers, temporalIdNested, lengthSizeMinusOne=3
            let flags = ((parsed.max_sub_layers_minus1 + 1).min(7) << 3)
                | ((parsed.temporal_id_nested as u8) << 2)
                | 0x03;
            body.push(flags);
            body.push(3); // numOfArrays (VPS, SPS, PPS)

            for (nal_type, nalu) in [(32u8, &vps), (33u8, &sps), (34u8, &pps)] {
                body.push(0x80 | nal_type); // array_completeness=1
                body.extend_from_slice(&1u16.to_be_bytes());
                body.extend_from_slice(&(nalu.len() as u16).to_be_bytes());
                body.extend_from_slice(nalu);
            }
            Ok(make_box(b"hvcC", &body))
        }
        VideoCodec::Av1 => {
            let mut seq_obu: Option<Vec<u8>> = None;
            for src in [seq_hdr, first_kf] {
                for (obu_type, slice) in iter_av1_obus(src) {
                    if obu_type == 1 {
                        seq_obu = Some(slice.to_vec());
                        break;
                    }
                }
                if seq_obu.is_some() {
                    break;
                }
            }
            let Some(obu) = seq_obu else {
                return Err("Missing AV1 Sequence Header OBU for av1C".to_string());
            };
            let av1c_hdr = parse_av1_seq_header_for_av1c(&obu)?;
            let mut body = Vec::with_capacity(4 + obu.len());
            body.extend_from_slice(&av1c_hdr);
            body.extend_from_slice(&obu);
            Ok(make_box(b"av1C", &body))
        }
    }
}

struct HevcSpsInfo {
    profile_space: u8,
    tier_flag: bool,
    profile_idc: u8,
    profile_compat_flags: u32,
    constraint_indicator_flags: [u8; 6],
    level_idc: u8,
    max_sub_layers_minus1: u8,
    temporal_id_nested: bool,
    chroma_format_idc: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
}

fn strip_emulation_prevention(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if i + 2 < src.len() && src[i] == 0 && src[i + 1] == 0 && src[i + 2] == 3 {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Option<u64> {
        if count > 64 || self.bit_pos + count > self.data.len() * 8 {
            return None;
        }
        let mut val = 0u64;
        for _ in 0..count {
            let byte = self.data[self.bit_pos / 8];
            let shift = 7 - (self.bit_pos % 8);
            val = (val << 1) | (((byte >> shift) & 1) as u64);
            self.bit_pos += 1;
        }
        Some(val)
    }

    fn read_bit(&mut self) -> Option<bool> {
        self.read_bits(1).map(|v| v != 0)
    }

    fn read_uvlc(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while !self.read_bit()? {
            leading_zeros += 1;
            if leading_zeros >= 32 {
                return Some(u32::MAX);
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let val = self.read_bits(leading_zeros)?;
        Some(((1u64 << leading_zeros) - 1 + val) as u32)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while !self.read_bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some(((1u64 << zeros) - 1 + suffix) as u32)
    }
}

/// Parse `(chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8)` from an
/// H.264 High-Profile SPS NALU, defaulting to standard 8-bit 4:2:0 `(1, 0, 0)` on short inputs.
fn parse_h264_high_sps_chroma(sps_nalu: &[u8]) -> (u8, u8, u8) {
    if sps_nalu.len() < 5 {
        return (1, 0, 0);
    }
    let rbsp = strip_emulation_prevention(&sps_nalu[4..]);
    let mut br = BitReader::new(&rbsp);
    let Some(_sps_id) = br.read_ue() else {
        return (1, 0, 0);
    };
    let Some(chroma_fmt) = br.read_ue() else {
        return (1, 0, 0);
    };
    if chroma_fmt == 3 {
        if br.read_bit().is_none() {
            return (1, 0, 0);
        }
    }
    let Some(luma_bd) = br.read_ue() else {
        return (chroma_fmt.min(3) as u8, 0, 0);
    };
    let Some(chroma_bd) = br.read_ue() else {
        return (chroma_fmt.min(3) as u8, luma_bd.min(7) as u8, 0);
    };
    (
        chroma_fmt.min(3) as u8,
        luma_bd.min(7) as u8,
        chroma_bd.min(7) as u8,
    )
}

fn parse_hevc_sps(sps_nalu: &[u8]) -> Result<HevcSpsInfo, String> {
    if sps_nalu.len() < 16 {
        return Err("HEVC SPS too short".to_string());
    }
    let rbsp = strip_emulation_prevention(&sps_nalu[2..]);
    let mut br = BitReader::new(&rbsp);

    let _vps_id = br.read_bits(4).ok_or("HEVC SPS truncated (vps_id)")?;
    let max_sub_layers_minus1 = br
        .read_bits(3)
        .ok_or("HEVC SPS truncated (max_sub_layers)")? as u8;
    let temporal_id_nested = br.read_bit().ok_or("HEVC SPS truncated (nested)")?;

    // profile_tier_level(1, max_sub_layers_minus1)
    let profile_space = br.read_bits(2).ok_or("HEVC PTL truncated")? as u8;
    let tier_flag = br.read_bit().ok_or("HEVC PTL truncated")?;
    let profile_idc = br.read_bits(5).ok_or("HEVC PTL truncated")? as u8;
    let profile_compat_flags = br.read_bits(32).ok_or("HEVC PTL truncated")? as u32;
    let mut constraint_indicator_flags = [0u8; 6];
    for b in &mut constraint_indicator_flags {
        *b = br.read_bits(8).ok_or("HEVC PTL truncated")? as u8;
    }
    let level_idc = br.read_bits(8).ok_or("HEVC PTL truncated")? as u8;

    let mut sub_prof_present = [false; 8];
    let mut sub_lvl_present = [false; 8];
    for i in 0..(max_sub_layers_minus1 as usize).min(7) {
        sub_prof_present[i] = br.read_bit().ok_or("HEVC sub_layer truncated")?;
        sub_lvl_present[i] = br.read_bit().ok_or("HEVC sub_layer truncated")?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in (max_sub_layers_minus1 as usize)..8 {
            let _ = br.read_bits(2).ok_or("HEVC sub_layer reserved")?;
        }
    }
    for i in 0..(max_sub_layers_minus1 as usize).min(7) {
        if sub_prof_present[i] {
            let _ = br.read_bits(32).ok_or("HEVC sub_layer prof")?;
            let _ = br.read_bits(32).ok_or("HEVC sub_layer prof")?;
            let _ = br.read_bits(24).ok_or("HEVC sub_layer prof")?;
        }
        if sub_lvl_present[i] {
            let _ = br.read_bits(8).ok_or("HEVC sub_layer lvl")?;
        }
    }

    let _sps_id = br.read_ue().ok_or("HEVC sps_id")?;
    let chroma_format_idc = br.read_ue().ok_or("HEVC chroma_format_idc")? as u8;
    if chroma_format_idc == 3 {
        let _ = br.read_bit().ok_or("HEVC separate_colour_plane_flag")?;
    }
    let _pic_w = br.read_ue().ok_or("HEVC pic_width")?;
    let _pic_h = br.read_ue().ok_or("HEVC pic_height")?;
    if br.read_bit().ok_or("HEVC conformance_window_flag")? {
        let _ = br.read_ue().ok_or("HEVC conf_left")?;
        let _ = br.read_ue().ok_or("HEVC conf_right")?;
        let _ = br.read_ue().ok_or("HEVC conf_top")?;
        let _ = br.read_ue().ok_or("HEVC conf_bottom")?;
    }
    let bit_depth_luma_minus8 = br.read_ue().ok_or("HEVC bit_depth_luma")? as u8;
    let bit_depth_chroma_minus8 = br.read_ue().ok_or("HEVC bit_depth_chroma")? as u8;

    Ok(HevcSpsInfo {
        profile_space,
        tier_flag,
        profile_idc,
        profile_compat_flags,
        constraint_indicator_flags,
        level_idc,
        max_sub_layers_minus1,
        temporal_id_nested,
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
    })
}

/// Parse AV1 Sequence Header OBU into the 4-byte `av1C` header (ISO BMFF AV1 spec).
fn parse_av1_seq_header_for_av1c(obu: &[u8]) -> Result<[u8; 4], String> {
    if obu.len() < 4 {
        return Err("AV1 seq OBU too short".to_string());
    }
    let hdr = obu[0];
    let has_ext = (hdr & 0x04) != 0;
    let has_size = (hdr & 0x02) != 0;
    let mut pos = 1usize + usize::from(has_ext);
    if has_size {
        while pos < obu.len() {
            let b = obu[pos];
            pos += 1;
            if (b & 0x80) == 0 {
                break;
            }
        }
    }
    if pos >= obu.len() {
        return Err("AV1 seq OBU payload missing".to_string());
    }

    let mut br = BitReader::new(&obu[pos..]);
    let seq_profile = br.read_bits(3).ok_or("AV1 seq_profile")? as u8;
    let still_picture = br.read_bit().ok_or("AV1 still_picture")?;
    let reduced_still = br.read_bit().ok_or("AV1 reduced_still")?;

    let (seq_level_idx_0, seq_tier_0) = if reduced_still {
        (br.read_bits(5).ok_or("AV1 lvl0")? as u8, 0u8)
    } else {
        let timing_info = br.read_bit().ok_or("AV1 timing_info")?;
        let mut decoder_model_info = false;
        let mut buf_delay_len = 0usize;
        if timing_info {
            let _ = br.read_bits(32).ok_or("AV1 num_units")?;
            let _ = br.read_bits(32).ok_or("AV1 time_scale")?;
            if br.read_bit().ok_or("AV1 equal_pic")? {
                let _ = br.read_uvlc().ok_or("AV1 num_ticks_per_picture_minus_1")?;
            }
            decoder_model_info = br.read_bit().ok_or("AV1 decoder_model")?;
            if decoder_model_info {
                buf_delay_len = br.read_bits(5).ok_or("AV1 buf_delay_len")? as usize + 1;
                let _ = br.read_bits(32).ok_or("AV1 num_units_in_decoding_tick")?;
                let _ = br.read_bits(5).ok_or("AV1 buf_removal_len")?;
                let _ = br.read_bits(5).ok_or("AV1 frame_pres_len")?;
            }
        }
        let initial_display_delay = br.read_bit().ok_or("AV1 init_disp")?;
        let op_cnt_m1 = br.read_bits(5).ok_or("AV1 op_cnt")? as usize;
        let mut lvl0 = 0u8;
        let mut tier0 = 0u8;
        for i in 0..=op_cnt_m1 {
            let _ = br.read_bits(12).ok_or("AV1 op_idc")?;
            let lvl = br.read_bits(5).ok_or("AV1 seq_level")? as u8;
            let tier = if lvl > 7 {
                br.read_bits(1).ok_or("AV1 seq_tier")? as u8
            } else {
                0u8
            };
            if i == 0 {
                lvl0 = lvl;
                tier0 = tier;
                // We already have operating point 0's level & tier for av1C header.
                break;
            }
            if decoder_model_info && br.read_bit().ok_or("AV1 op_dmi")? {
                let _ = br.read_bits(buf_delay_len).ok_or("AV1 dec_buf_delay")?;
                let _ = br.read_bits(buf_delay_len).ok_or("AV1 enc_buf_delay")?;
                let _ = br.read_bit().ok_or("AV1 low_delay_mode")?;
            }
            if initial_display_delay && br.read_bit().ok_or("AV1 idd")? {
                let _ = br.read_bits(4).ok_or("AV1 idd_m1")?;
            }
        }
        (lvl0, tier0)
    };
    let _ = still_picture;

    // For standard 8-bit 4:2:0 screen capture (Main profile 0, 8-bit, 4:2:0):
    // byte0: marker(1)=1 | version(7)=1 -> 0x81
    // byte1: seq_profile(3) | seq_level_idx_0(5)
    // byte2: seq_tier_0(1) | high_bitdepth(1)=0 | twelve_bit(1)=0 | monochrome(1)=0 |
    //        chroma_subsampling_x(1)=1 | chroma_subsampling_y(1)=1 | chroma_sample_position(2)=0
    // byte3: 0x00 (initial_presentation_delay_present=0)
    if seq_profile != 0 {
        return Err("Non-Main AV1 profile -> fallback".to_string());
    }
    Ok([
        0x81,
        ((seq_profile & 0x07) << 5) | (seq_level_idx_0 & 0x1F),
        ((seq_tier_0 & 0x01) << 7) | 0x0C,
        0x00,
    ])
}

/// Extract ISO 14496-3 `AudioSpecificConfig` from MF `MF_MT_USER_DATA` (12-byte HEAACWAVEINFO prefix).
pub(crate) fn extract_audio_specific_config(mf_user_data: &[u8]) -> Vec<u8> {
    if mf_user_data.len() >= 14 && mf_user_data.len() <= 44 {
        mf_user_data[12..].to_vec()
    } else if mf_user_data.len() >= 2 && mf_user_data.len() <= 8 {
        mf_user_data.to_vec()
    } else {
        // Default: AAC-LC (2), 48000 Hz (index 3), Stereo (2 channels) -> 0x11 0x90
        vec![0x11, 0x90]
    }
}

// =========================================================================
// ISO BMFF Box Builders
// =========================================================================

pub(crate) fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

pub(crate) fn make_full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + body.len());
    out.extend_from_slice(&((12 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.push(version);
    out.push(((flags >> 16) & 0xFF) as u8);
    out.push(((flags >> 8) & 0xFF) as u8);
    out.push((flags & 0xFF) as u8);
    out.extend_from_slice(body);
    out
}

fn build_ftyp(codec: VideoCodec) -> Vec<u8> {
    let mut body = Vec::with_capacity(28);
    body.extend_from_slice(b"mp42"); // major_brand
    body.extend_from_slice(&0u32.to_be_bytes()); // minor_version
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(b"mp41");
    match codec {
        VideoCodec::H264 => body.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => body.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => body.extend_from_slice(b"av01"),
    }
    make_box(b"ftyp", &body)
}

#[allow(clippy::too_many_arguments)]
fn build_moov(
    codec: VideoCodec,
    width: u32,
    height: u32,
    movie_dur_90k: u64,
    video_cfg_box: &[u8],
    video_stts: &[(u32, u32)],
    video_dur_90k: u64,
    video_keyframes: &[u32],
    video_sizes: &[u32],
    v_chunks: &[TrackChunk],
    has_a1: bool,
    a1_timing: &AudioTrackTiming,
    a1_pkts: &[EncodedAudioPacket],
    a1_chunks: &[TrackChunk],
    has_a2: bool,
    a2_timing: &AudioTrackTiming,
    a2_pkts: &[EncodedAudioPacket],
    a2_chunks: &[TrackChunk],
    has_a3: bool,
    a3_timing: &AudioTrackTiming,
    a3_pkts: &[EncodedAudioPacket],
    a3_chunks: &[TrackChunk],
    asc: &[u8],
    audio_bitrate_bps: u32,
    chapters: Option<&PreparedChapters>,
    chapter_rel_offset: u64,
    base_mdat_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let mut next_track_id = 2u32;
    // Standard ISO/IEC 14496-12 & FFmpeg/OBS track layout:
    // - 3-track mode (`MixedPlusSeparateThreeTracks`):
    //   Track 1 = "Mixed Audio" (`flags=0x03`, `alternate_group=1`, default=1 for Discord/Chrome/Photos),
    //   Track 2 = "System Audio" (`flags=0x02`, `alternate_group=1`),
    //   Track 3 = "Microphone" (`flags=0x02`, `alternate_group=1`).
    // - 2-track mode (`SeparateTwoTracks`):
    //   Track 1 = "System Audio" (`flags=0x03`, `alternate_group=1`),
    //   Track 2 = "Microphone" (`flags=0x02`, `alternate_group=1`).
    // - 1-track mode: Track 1 = "SoundHandler" (`flags=0x03`, `alternate_group=0`).
    let three_audio = has_a1 && has_a2 && has_a3;
    let two_audio = has_a1 && has_a2 && !has_a3;
    let multi_audio = three_audio || two_audio;
    let a1_tid = if has_a1 {
        let id = next_track_id;
        next_track_id += 1;
        Some(id)
    } else {
        None
    };
    let a2_tid = if has_a2 {
        let id = next_track_id;
        next_track_id += 1;
        Some(id)
    } else {
        None
    };
    let a3_tid = if has_a3 {
        let id = next_track_id;
        next_track_id += 1;
        Some(id)
    } else {
        None
    };
    let chap_tid = if chapters.is_some() {
        let id = next_track_id;
        next_track_id += 1;
        Some(id)
    } else {
        None
    };

    let mut body = Vec::new();
    body.extend_from_slice(&build_mvhd(movie_dur_90k, next_track_id));
    body.extend_from_slice(&build_video_trak(
        1,
        codec,
        width,
        height,
        video_dur_90k,
        video_cfg_box,
        video_stts,
        video_keyframes,
        video_sizes,
        v_chunks,
        chap_tid,
        base_mdat_offset,
        use_co64,
    ));

    if let Some(tid) = a1_tid {
        let a1_label: &[u8] = if three_audio {
            b"Mixed Audio\0"
        } else if two_audio {
            b"System Audio\0"
        } else {
            b"SoundHandler\0"
        };
        body.extend_from_slice(&build_audio_trak(
            tid,
            a1_label,
            0x03, // track_enabled | track_in_movie (default=1)
            if multi_audio { 1 } else { 0 },
            a1_timing,
            a1_pkts,
            a1_chunks,
            asc,
            audio_bitrate_bps,
            base_mdat_offset,
            use_co64,
        ));
    }
    if let Some(tid) = a2_tid {
        let a2_label: &[u8] = if three_audio {
            b"System Audio\0"
        } else if two_audio {
            b"Microphone\0"
        } else {
            b"SoundHandler\0"
        };
        body.extend_from_slice(&build_audio_trak(
            tid,
            a2_label,
            if multi_audio { 0x02 } else { 0x03 },
            if multi_audio { 1 } else { 0 },
            a2_timing,
            a2_pkts,
            a2_chunks,
            asc,
            audio_bitrate_bps,
            base_mdat_offset,
            use_co64,
        ));
    }
    if let Some(tid) = a3_tid {
        body.extend_from_slice(&build_audio_trak(
            tid,
            b"Microphone\0",
            0x02, // track_in_movie (non-default alternate in 3-track)
            1,
            a3_timing,
            a3_pkts,
            a3_chunks,
            asc,
            audio_bitrate_bps,
            base_mdat_offset,
            use_co64,
        ));
    }
    if let (Some(tid), Some(ch)) = (chap_tid, chapters) {
        body.extend_from_slice(&build_chapter_trak(
            tid,
            ch,
            base_mdat_offset + chapter_rel_offset,
            use_co64,
        ));
    }

    make_box(b"moov", &body)
}

pub(crate) fn build_mvhd(duration_90k: u64, next_track_id: u32) -> Vec<u8> {
    let use_v1 = duration_90k > u32::MAX as u64;
    let mut b = Vec::with_capacity(112);
    if use_v1 {
        b.extend_from_slice(&0u64.to_be_bytes()); // creation_time
        b.extend_from_slice(&0u64.to_be_bytes()); // modification_time
        b.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        b.extend_from_slice(&duration_90k.to_be_bytes());
    } else {
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        b.extend_from_slice(&(duration_90k as u32).to_be_bytes());
    }
    b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    b.extend_from_slice(&[0u8; 10]); // reserved
    // Unity matrix
    for v in [
        0x0001_0000u32,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 24]); // pre_defined
    b.extend_from_slice(&next_track_id.to_be_bytes());
    make_full_box(b"mvhd", u8::from(use_v1), 0, &b)
}

pub(crate) fn build_tkhd(
    track_id: u32,
    duration_90k: u64,
    is_audio: bool,
    width: u32,
    height: u32,
    flags: u32,
    alternate_group: u16,
) -> Vec<u8> {
    let use_v1 = duration_90k > u32::MAX as u64;
    let mut b = Vec::with_capacity(96);
    if use_v1 {
        b.extend_from_slice(&0u64.to_be_bytes());
        b.extend_from_slice(&0u64.to_be_bytes());
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&duration_90k.to_be_bytes());
    } else {
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&track_id.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&(duration_90k as u32).to_be_bytes());
    }
    b.extend_from_slice(&[0u8; 8]); // reserved
    b.extend_from_slice(&0u16.to_be_bytes()); // layer
    b.extend_from_slice(&alternate_group.to_be_bytes()); // alternate_group
    b.extend_from_slice(&(if is_audio { 0x0100u16 } else { 0u16 }).to_be_bytes()); // volume
    b.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for v in [
        0x0001_0000u32,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ] {
        b.extend_from_slice(&v.to_be_bytes());
    }
    b.extend_from_slice(&((width & 0xFFFF) << 16).to_be_bytes());
    b.extend_from_slice(&((height & 0xFFFF) << 16).to_be_bytes());
    make_full_box(b"tkhd", u8::from(use_v1), flags, &b)
}

pub(crate) fn build_mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    let use_v1 = duration > u32::MAX as u64;
    let mut b = Vec::with_capacity(36);
    if use_v1 {
        b.extend_from_slice(&0u64.to_be_bytes());
        b.extend_from_slice(&0u64.to_be_bytes());
        b.extend_from_slice(&timescale.to_be_bytes());
        b.extend_from_slice(&duration.to_be_bytes());
    } else {
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes());
        b.extend_from_slice(&timescale.to_be_bytes());
        b.extend_from_slice(&(duration as u32).to_be_bytes());
    }
    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language = "und"
    b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    make_full_box(b"mdhd", u8::from(use_v1), 0, &b)
}

pub(crate) fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(20 + name.len());
    b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    b.extend_from_slice(handler_type);
    b.extend_from_slice(&[0u8; 12]); // reserved
    b.extend_from_slice(name);
    make_full_box(b"hdlr", 0, 0, &b)
}

pub(crate) fn build_dinf() -> Vec<u8> {
    let url = make_full_box(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(4 + url.len());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let dref = make_full_box(b"dref", 0, 0, &dref_body);
    make_box(b"dinf", &dref)
}

pub(crate) fn build_stts(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + entries.len() * 8);
    b.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for &(cnt, delta) in entries {
        b.extend_from_slice(&cnt.to_be_bytes());
        b.extend_from_slice(&delta.to_be_bytes());
    }
    make_full_box(b"stts", 0, 0, &b)
}

pub(crate) fn build_stss(keyframes: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + keyframes.len() * 4);
    b.extend_from_slice(&(keyframes.len() as u32).to_be_bytes());
    for &idx in keyframes {
        b.extend_from_slice(&idx.to_be_bytes());
    }
    make_full_box(b"stss", 0, 0, &b)
}

fn build_stsc(chunks: &[TrackChunk]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        if runs.last().map(|r| r.1) != Some(c.sample_count) {
            runs.push(((i + 1) as u32, c.sample_count));
        }
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 12);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for &(first_chunk, spc) in &runs {
        b.extend_from_slice(&first_chunk.to_be_bytes());
        b.extend_from_slice(&spc.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    }
    make_full_box(b"stsc", 0, 0, &b)
}

pub(crate) fn build_stsz(sizes: &[u32]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + sizes.len() * 4);
    b.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
    b.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        b.extend_from_slice(&sz.to_be_bytes());
    }
    make_full_box(b"stsz", 0, 0, &b)
}

fn build_chunk_offsets(chunks: &[TrackChunk], base_mdat_offset: u64, use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut b = Vec::with_capacity(4 + chunks.len() * 8);
        b.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
        for c in chunks {
            b.extend_from_slice(&(base_mdat_offset + c.rel_mdat_offset).to_be_bytes());
        }
        make_full_box(b"co64", 0, 0, &b)
    } else {
        let mut b = Vec::with_capacity(4 + chunks.len() * 4);
        b.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
        for c in chunks {
            b.extend_from_slice(&((base_mdat_offset + c.rel_mdat_offset) as u32).to_be_bytes());
        }
        make_full_box(b"stco", 0, 0, &b)
    }
}

pub(crate) fn build_colr_bt709() -> Vec<u8> {
    let mut b = Vec::with_capacity(11);
    b.extend_from_slice(b"nclx");
    b.extend_from_slice(&1u16.to_be_bytes()); // colour_primaries = BT.709
    b.extend_from_slice(&1u16.to_be_bytes()); // transfer_characteristics = BT.709
    b.extend_from_slice(&1u16.to_be_bytes()); // matrix_coefficients = BT.709
    b.push(0x00); // full_range_flag = 0 (16-235 studio range)
    make_box(b"colr", &b)
}

pub(crate) fn build_pasp_1_1() -> Vec<u8> {
    let mut b = Vec::with_capacity(8);
    b.extend_from_slice(&1u32.to_be_bytes()); // hSpacing = 1
    b.extend_from_slice(&1u32.to_be_bytes()); // vSpacing = 1
    make_box(b"pasp", &b)
}

#[allow(clippy::too_many_arguments)]
fn build_video_trak(
    track_id: u32,
    codec: VideoCodec,
    width: u32,
    height: u32,
    video_dur_90k: u64,
    video_cfg_box: &[u8],
    video_stts: &[(u32, u32)],
    video_keyframes: &[u32],
    video_sizes: &[u32],
    v_chunks: &[TrackChunk],
    chapter_track_id: Option<u32>,
    base_mdat_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let sample_tag: &[u8; 4] = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };

    let colr = build_colr_bt709();
    let pasp = build_pasp_1_1();
    let mut entry = Vec::with_capacity(78 + video_cfg_box.len() + colr.len() + pasp.len());
    entry.extend_from_slice(&[0u8; 6]); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    entry.extend_from_slice(&(width as u16).to_be_bytes());
    entry.extend_from_slice(&(height as u16).to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72dpi
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72dpi
    entry.extend_from_slice(&0u32.to_be_bytes()); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    entry.extend_from_slice(&[0u8; 32]); // compressorname
    entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    entry.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
    entry.extend_from_slice(video_cfg_box);
    entry.extend_from_slice(&colr);
    entry.extend_from_slice(&pasp);
    let sample_entry = make_box(sample_tag, &entry);

    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    let stsd = make_full_box(b"stsd", 0, 0, &stsd_body);

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&build_stts(video_stts));
    stbl_body.extend_from_slice(&build_stss(video_keyframes));
    stbl_body.extend_from_slice(&build_stsc(v_chunks));
    stbl_body.extend_from_slice(&build_stsz(video_sizes));
    stbl_body.extend_from_slice(&build_chunk_offsets(v_chunks, base_mdat_offset, use_co64));
    let stbl = make_box(b"stbl", &stbl_body);

    let vmhd = make_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&build_dinf());
    minf_body.extend_from_slice(&stbl);
    let minf = make_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&build_mdhd(MOVIE_TIMESCALE, video_dur_90k));
    mdia_body.extend_from_slice(&build_hdlr(b"vide", b"VideoHandler\0"));
    mdia_body.extend_from_slice(&minf);
    let mdia = make_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&build_tkhd(track_id, video_dur_90k, false, width, height, 0x03, 0));
    if let Some(chap_tid) = chapter_track_id {
        trak_body.extend_from_slice(&build_tref_chap(chap_tid));
    }
    trak_body.extend_from_slice(&mdia);
    make_box(b"trak", &trak_body)
}

// =========================================================================
// QuickTime / ISO BMFF `text` Chapter Track (`tref/chap`) Support
// =========================================================================

pub(crate) struct PreparedChapters {
    pub mdat_bytes: Vec<u8>,
    pub sample_sizes: Vec<u32>,
    pub stts: Vec<(u32, u32)>,
    pub total_dur_90k: u64,
}

pub(crate) fn prepare_chapters(
    bookmarks: &[BookmarkEvent],
    movie_dur_90k: u64,
) -> Option<PreparedChapters> {
    if bookmarks.is_empty() || movie_dur_90k == 0 {
        return None;
    }
    let max_start = movie_dur_90k.saturating_sub(1);
    let mut entries: Vec<(u64, String)> = bookmarks
        .iter()
        .map(|b| {
            let t = pts_100ns_to_90k(b.pts_100ns).min(max_start);
            let lbl = if b.label.trim().is_empty() {
                "Bookmark".to_string()
            } else {
                b.label.trim().to_string()
            };
            (t, lbl)
        })
        .collect();
    entries.sort_by_key(|(t, _)| *t);

    // Deduplicate markers closer than 50ms (4500 ticks @ 90kHz)
    let mut dedup: Vec<(u64, String)> = Vec::with_capacity(entries.len() + 1);
    for (t, lbl) in entries {
        if let Some((prev_t, _)) = dedup.last() {
            if t.saturating_sub(*prev_t) < 4_500 {
                continue;
            }
        }
        dedup.push((t, lbl));
    }
    if dedup.is_empty() {
        return None;
    }
    if dedup[0].0 > 0 {
        dedup.insert(0, (0, "Start".to_string()));
    }

    let mut mdat_bytes = Vec::new();
    let mut sample_sizes = Vec::with_capacity(dedup.len());
    let mut stts = Vec::with_capacity(dedup.len());
    let mut total_dur_90k = 0u64;

    for i in 0..dedup.len() {
        let start = dedup[i].0;
        let end = if i + 1 < dedup.len() {
            dedup[i + 1].0
        } else {
            movie_dur_90k
        };
        let dur = end.saturating_sub(start).clamp(1, u32::MAX as u64) as u32;
        total_dur_90k = total_dur_90k.saturating_add(dur as u64);
        stts.push((1, dur));

        // Truncate safely on UTF-8 char boundary to <= 255 bytes
        let mut text_bytes = dedup[i].1.as_bytes();
        if text_bytes.len() > 255 {
            let mut end_idx = 255;
            while end_idx > 0 && !dedup[i].1.is_char_boundary(end_idx) {
                end_idx -= 1;
            }
            text_bytes = &dedup[i].1.as_bytes()[..end_idx];
        }
        let sample_start = mdat_bytes.len();
        mdat_bytes.extend_from_slice(&(text_bytes.len() as u16).to_be_bytes());
        mdat_bytes.extend_from_slice(text_bytes);
        // QuickTime UTF-8 text encoding modifier box (`encd` = 0x00000100)
        mdat_bytes.extend_from_slice(&[0, 0, 0, 12, b'e', b'n', b'c', b'd', 0, 0, 1, 0]);
        sample_sizes.push((mdat_bytes.len() - sample_start) as u32);
    }

    Some(PreparedChapters {
        mdat_bytes,
        sample_sizes,
        stts,
        total_dur_90k,
    })
}

pub(crate) fn build_tref_chap(chapter_track_id: u32) -> Vec<u8> {
    let chap = make_box(b"chap", &chapter_track_id.to_be_bytes());
    make_box(b"tref", &chap)
}

pub(crate) fn build_chapter_trak(
    track_id: u32,
    chapters: &PreparedChapters,
    chunk_abs_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    // QuickTime `text` sample entry (51-byte payload inside `text` box)
    let mut text_entry = Vec::with_capacity(51);
    text_entry.extend_from_slice(&[0u8; 6]); // reserved
    text_entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    text_entry.extend_from_slice(&0u32.to_be_bytes()); // displayFlags
    text_entry.extend_from_slice(&1i32.to_be_bytes()); // textJustification (center)
    text_entry.extend_from_slice(&[0u8; 6]); // bgColor (RGB16)
    text_entry.extend_from_slice(&[0u8; 8]); // defaultTextBox
    text_entry.extend_from_slice(&[0u8; 8]); // reserved
    text_entry.extend_from_slice(&0u16.to_be_bytes()); // fontNumber
    text_entry.extend_from_slice(&0u16.to_be_bytes()); // fontFace
    text_entry.push(0); // reserved
    text_entry.extend_from_slice(&0u16.to_be_bytes()); // reserved
    text_entry.extend_from_slice(&[0u8; 6]); // fgColor (RGB16)
    text_entry.push(0); // fontName (empty Pascal string)
    let sample_entry = make_box(b"text", &text_entry);

    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    let stsd = make_full_box(b"stsd", 0, 0, &stsd_body);

    let mut stsc_b = Vec::with_capacity(16);
    stsc_b.extend_from_slice(&1u32.to_be_bytes());
    stsc_b.extend_from_slice(&1u32.to_be_bytes());
    stsc_b.extend_from_slice(&(chapters.sample_sizes.len() as u32).to_be_bytes());
    stsc_b.extend_from_slice(&1u32.to_be_bytes());
    let stsc = make_full_box(b"stsc", 0, 0, &stsc_b);

    let chunk_off_box = if use_co64 {
        let mut b = Vec::with_capacity(12);
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&chunk_abs_offset.to_be_bytes());
        make_full_box(b"co64", 0, 0, &b)
    } else {
        let mut b = Vec::with_capacity(8);
        b.extend_from_slice(&1u32.to_be_bytes());
        b.extend_from_slice(&(chunk_abs_offset as u32).to_be_bytes());
        make_full_box(b"stco", 0, 0, &b)
    };

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&build_stts(&chapters.stts));
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&build_stsz(&chapters.sample_sizes));
    stbl_body.extend_from_slice(&chunk_off_box);
    let stbl = make_box(b"stbl", &stbl_body);

    // QuickTime Base Media Information Header (`gmhd` -> `gmin` + `text`)
    let gmin = make_full_box(
        b"gmin",
        0,
        0,
        &[
            0x00, 0x40, // graphicsMode = ditherCopy
            0x80, 0x00, 0x80, 0x00, 0x80, 0x00, // opColor
            0x00, 0x00, // balance
            0x00, 0x00, // reserved
        ],
    );
    let mut gmhd_text = Vec::with_capacity(36);
    for v in [
        0x0001_0000u32,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ] {
        gmhd_text.extend_from_slice(&v.to_be_bytes());
    }
    let mut gmhd_body = Vec::with_capacity(gmin.len() + 8 + gmhd_text.len());
    gmhd_body.extend_from_slice(&gmin);
    gmhd_body.extend_from_slice(&make_box(b"text", &gmhd_text));
    let gmhd = make_box(b"gmhd", &gmhd_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&gmhd);
    minf_body.extend_from_slice(&build_dinf());
    minf_body.extend_from_slice(&stbl);
    let minf = make_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&build_mdhd(MOVIE_TIMESCALE, chapters.total_dur_90k));
    mdia_body.extend_from_slice(&build_hdlr(b"text", b"Chapters\0"));
    mdia_body.extend_from_slice(&minf);
    let mdia = make_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    // flags = 0x00 (disabled for visual display so players don't open a separate text window)
    trak_body.extend_from_slice(&build_tkhd(
        track_id,
        chapters.total_dur_90k,
        false,
        0,
        0,
        0x00,
        0,
    ));
    trak_body.extend_from_slice(&mdia);
    make_box(b"trak", &trak_body)
}

pub(crate) fn build_esds(asc: &[u8], bitrate_bps: u32) -> Vec<u8> {
    // Guard 1-byte MPEG-4 descriptor length encoding against abnormally large AudioSpecificConfig blobs.
    let safe_asc = if asc.len() > 64 {
        &[0x11u8, 0x90u8][..]
    } else {
        asc
    };
    let dec_spec_len = safe_asc.len() as u8;
    let dec_cfg_len = (13 + 2 + safe_asc.len()) as u8;
    let es_desc_len = (3 + 2 + dec_cfg_len as usize + 3) as u8;

    let mut b = Vec::with_capacity(32 + safe_asc.len());
    // ES_Descriptor (tag 0x03)
    b.push(0x03);
    b.push(es_desc_len);
    b.extend_from_slice(&0u16.to_be_bytes()); // ES_ID
    b.push(0x00); // flags

    // DecoderConfigDescriptor (tag 0x04)
    b.push(0x04);
    b.push(dec_cfg_len);
    b.push(0x40); // objectTypeIndication = Audio ISO/IEC 14496-3 (AAC)
    b.push(0x15); // streamType = 5 (Audio) << 2 | 1
    b.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    let max_br = bitrate_bps.max(128_000);
    b.extend_from_slice(&max_br.to_be_bytes());
    b.extend_from_slice(&bitrate_bps.to_be_bytes());

    // DecoderSpecificInfo (tag 0x05)
    b.push(0x05);
    b.push(dec_spec_len);
    b.extend_from_slice(safe_asc);

    // SLConfigDescriptor (tag 0x06)
    b.push(0x06);
    b.push(0x01);
    b.push(0x02);

    make_full_box(b"esds", 0, 0, &b)
}

/// Build an ISO 14496-12 `edts` + `elst` edit list encoding an initial empty-edit delay
/// (`start_offset_90k`) followed by normal playback of `media_dur_90k`.
pub(crate) fn build_edts_delay(start_offset_90k: u64, media_dur_90k: u64) -> Vec<u8> {
    let play_dur = media_dur_90k.max(1);
    let use_v1 = start_offset_90k > u32::MAX as u64 || play_dur > u32::MAX as u64;
    let mut b = Vec::with_capacity(if use_v1 { 44 } else { 28 });
    b.extend_from_slice(&2u32.to_be_bytes()); // entry_count = 2
    if use_v1 {
        // Entry 0: empty edit (initial audio delay)
        b.extend_from_slice(&start_offset_90k.to_be_bytes());
        b.extend_from_slice(&(-1i64).to_be_bytes());
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        // Entry 1: play media from 0
        b.extend_from_slice(&play_dur.to_be_bytes());
        b.extend_from_slice(&0i64.to_be_bytes());
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    } else {
        b.extend_from_slice(&(start_offset_90k as u32).to_be_bytes());
        b.extend_from_slice(&(-1i32).to_be_bytes());
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes());

        b.extend_from_slice(&(play_dur as u32).to_be_bytes());
        b.extend_from_slice(&0i32.to_be_bytes());
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    }
    let elst = make_full_box(b"elst", u8::from(use_v1), 0, &b);
    make_box(b"edts", &elst)
}

#[allow(clippy::too_many_arguments)]
fn build_audio_trak(
    track_id: u32,
    hdlr_name: &[u8],
    tkhd_flags: u32,
    alternate_group: u16,
    timing: &AudioTrackTiming,
    pkts: &[EncodedAudioPacket],
    chunks: &[TrackChunk],
    asc: &[u8],
    audio_bitrate_bps: u32,
    base_mdat_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let esds = build_esds(asc, audio_bitrate_bps);
    let mut entry = Vec::with_capacity(28 + esds.len());
    entry.extend_from_slice(&[0u8; 6]); // reserved
    entry.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    entry.extend_from_slice(&[0u8; 8]); // reserved
    entry.extend_from_slice(&AUDIO_CHANNELS.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes()); // samplesize
    entry.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    entry.extend_from_slice(&0u16.to_be_bytes()); // reserved
    entry.extend_from_slice(&(AUDIO_SAMPLE_RATE << 16).to_be_bytes());
    entry.extend_from_slice(&esds);
    let sample_entry = make_box(b"mp4a", &entry);

    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    let stsd = make_full_box(b"stsd", 0, 0, &stsd_body);

    let sizes: Vec<u32> = pkts.iter().map(|p| p.data.len() as u32).collect();

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&build_stts(&timing.stts));
    stbl_body.extend_from_slice(&build_stsc(chunks));
    stbl_body.extend_from_slice(&build_stsz(&sizes));
    stbl_body.extend_from_slice(&build_chunk_offsets(chunks, base_mdat_offset, use_co64));
    let stbl = make_box(b"stbl", &stbl_body);

    let smhd = make_full_box(b"smhd", 0, 0, &[0u8; 4]);
    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&build_dinf());
    minf_body.extend_from_slice(&stbl);
    let minf = make_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&build_mdhd(AUDIO_SAMPLE_RATE, timing.media_dur_48k));
    mdia_body.extend_from_slice(&build_hdlr(b"soun", hdlr_name));
    mdia_body.extend_from_slice(&minf);
    let mdia = make_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&build_tkhd(
        track_id,
        timing.track_dur_90k(),
        true,
        0,
        0,
        tkhd_flags,
        alternate_group,
    ));
    if timing.start_offset_90k > 0 {
        trak_body.extend_from_slice(&build_edts_delay(
            timing.start_offset_90k,
            timing.media_dur_90k,
        ));
    }
    trak_body.extend_from_slice(&mdia);
    make_box(b"trak", &trak_body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::muxer::verify_mp4_is_faststart;
    use crate::ring_buffer::{PacketBytes, StreamMeta};

    #[test]
    fn hevc_sps_rbsp_parser_extracts_main_profile_420_8bit() {
        // Minimal valid HEVC Main Profile 4:2:0 8-bit 1920x1080 Level 4.1 SPS NALU
        // Header: 0x42 0x01 (NAL type 33 = SPS)
        // vps_id=0 (4b), max_sub_layers_minus1=0 (3b), nested=1 (1b) -> 0x01
        // profile_space=0, tier=0, profile_idc=1 (Main) -> 0x01
        // compat_flags = 0x60000000
        // constraint_flags = 0x90 0x00 0x00 0x00 0x00 0x00
        // level_idc = 123 (Level 4.1) -> 0x7B
        // ue(0)=sps_id (1), ue(1)=chroma_420 (010), ue(1920), ue(1080), conf=0, ue(0)=luma8 (1), ue(0)=chroma8 (1)
        let mut bits = Vec::<bool>::new();
        let push_bits = |v: &mut Vec<bool>, val: u64, n: usize| {
            for i in (0..n).rev() {
                v.push(((val >> i) & 1) != 0);
            }
        };
        let push_ue = |v: &mut Vec<bool>, val: u32| {
            let code = val as u64 + 1;
            let len = 64 - code.leading_zeros() as usize;
            for _ in 0..(len - 1) {
                v.push(false);
            }
            push_bits(v, code, len);
        };
        push_bits(&mut bits, 0, 4); // vps_id
        push_bits(&mut bits, 0, 3); // max_sub_layers_minus1
        push_bits(&mut bits, 1, 1); // temporal_id_nesting_flag
        push_bits(&mut bits, 0, 2); // profile_space
        push_bits(&mut bits, 0, 1); // tier_flag
        push_bits(&mut bits, 1, 5); // profile_idc = Main
        push_bits(&mut bits, 0x6000_0000, 32);
        push_bits(&mut bits, 0x9000_0000_0000, 48);
        push_bits(&mut bits, 123, 8); // level 4.1
        push_ue(&mut bits, 0); // sps_id
        push_ue(&mut bits, 1); // chroma_format_idc = 1 (4:2:0)
        push_ue(&mut bits, 1920);
        push_ue(&mut bits, 1080);
        push_bits(&mut bits, 0, 1); // conformance_window_flag = 0
        push_ue(&mut bits, 0); // bit_depth_luma_minus8 = 0
        push_ue(&mut bits, 0); // bit_depth_chroma_minus8 = 0

        let mut nalu = vec![0x42u8, 0x01u8];
        for chunk in bits.chunks(8) {
            let mut byte = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                if bit {
                    byte |= 1 << (7 - i);
                }
            }
            nalu.push(byte);
        }

        let info = parse_hevc_sps(&nalu).expect("HEVC SPS parse should succeed");
        assert_eq!(info.profile_idc, 1);
        assert_eq!(info.level_idc, 123);
        assert_eq!(info.chroma_format_idc, 1);
        assert_eq!(info.bit_depth_luma_minus8, 0);
        assert_eq!(info.bit_depth_chroma_minus8, 0);
    }

    #[test]
    fn single_pass_faststart_writes_valid_h264_and_2track_aac_mp4() {
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_unit");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("fast.mp4");

        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        let mut idr = sps_pps.clone();
        idr.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33]);
        let p_frame: Vec<u8> = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x11];

        let mut video = Vec::new();
        for i in 0..120i64 {
            let is_kf = i % 60 == 0;
            video.push(EncodedVideoPacket {
                data: PacketBytes::from(if is_kf { idr.as_slice() } else { p_frame.as_slice() }),
                pts_100ns: i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: is_kf,
            });
        }
        let mut a1 = Vec::new();
        let mut a2 = Vec::new();
        for i in 0..94i64 {
            let pkt = EncodedAudioPacket {
                data: PacketBytes::from([0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C].as_slice()),
                pts_100ns: i * 213_333,
                duration_100ns: 213_333,
            };
            a1.push(pkt.clone());
            a2.push(pkt);
        }

        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 2,
                video_seq_header: sps_pps,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: a1,
            audio_track2: a2,
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };

        write_snapshot_mp4_single_pass(&snap, &out).expect("single-pass write should succeed");
        assert!(verify_mp4_is_faststart(&out).unwrap(), "Output must already be FastStart!");
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"avcC"));
        assert!(bytes.windows(4).any(|w| w == b"colr"));
        assert!(bytes.windows(4).any(|w| w == b"esds"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edge_cases_empty_wraparound_co64_and_short_pps() {
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_edge");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("edge.mp4");

        // 1. Empty snapshot returns Err cleanly without panic
        let empty = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 0,
                video_seq_header: Vec::new(),
                audio_user_data: Vec::new(),
            },
            video: Vec::new(),
            audio_track1: Vec::new(),
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        assert!(write_snapshot_mp4_single_pass(&empty, &out).is_err());

        // 2. Ring-buffer wraparound: leading keyframe has NO inline SPS/PPS, and PPS is 3 bytes
        let cached_seq = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, // 3-byte PPS
        ];
        let bare_idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33];
        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 0,
                video_seq_header: cached_seq,
                audio_user_data: vec![0xFF; 200], // malformed oversized blob -> safe fallback
            },
            video: vec![EncodedVideoPacket {
                data: PacketBytes::from(bare_idr.as_slice()),
                pts_100ns: 0,
                duration_100ns: 166_667,
                is_keyframe: true,
            }],
            audio_track1: Vec::new(),
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap, &out)
            .expect("wraparound bare IDR + cached seq_hdr must succeed");
        assert!(verify_mp4_is_faststart(&out).unwrap());

        // 3. >4GB 64-bit co64 chunk offset builder
        let big_offset = (u32::MAX as u64) + 12345;
        let co64 = build_chunk_offsets(
            &[TrackChunk {
                sample_count: 60,
                rel_mdat_offset: big_offset,
            }],
            1024,
            true,
        );
        assert_eq!(&co64[4..8], b"co64");
        let encoded_off = u64::from_be_bytes(co64[16..24].try_into().unwrap());
        assert_eq!(encoded_off, big_offset + 1024);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timing_and_edit_list_handle_165hz_vfr_gaps_and_audio_offset_without_drift() {
        // 1. 165Hz video (non-divisor of 90kHz) over 10 seconds -> zero cumulative drift!
        let mut v165 = Vec::new();
        for i in 0..1650i64 {
            v165.push(EncodedVideoPacket {
                data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88].as_slice()),
                pts_100ns: (i * 10_000_000) / 165,
                duration_100ns: 10_000_000 / 165,
                is_keyframe: i == 0,
            });
        }
        let (_stts165, dur165, _kf) = compute_video_timing(&v165, &[], &[], &[], 165);
        // Expected: 10.0s = 900,000 ticks (allow ±1 frame = ±546 ticks)
        assert!(
            (dur165 as i64 - 900_000).abs() <= 600,
            "165Hz timing drifted! got {} ticks (expected ~900,000)",
            dur165
        );

        // 2. VFR 8-second idle pause must NOT be truncated to 3 seconds
        let v_vfr = vec![
            EncodedVideoPacket {
                data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88].as_slice()),
                pts_100ns: 0,
                duration_100ns: 166_667,
                is_keyframe: true,
            },
            EncodedVideoPacket {
                data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A].as_slice()),
                pts_100ns: 80_000_000, // 8.0s pause
                duration_100ns: 166_667,
                is_keyframe: false,
            },
        ];
        let (stts_vfr, dur_vfr, _) = compute_video_timing(&v_vfr, &[], &[], &[], 60);
        assert_eq!(stts_vfr[0], (1, 720_000), "8s VFR gap must be preserved");
        assert!(dur_vfr >= 721_500);

        // 3. Audio starting 250ms late + mid-stream 500ms discontinuity gap -> edts/elst + gap stts
        let mut a_off = Vec::new();
        for i in 0..10i64 {
            let gap = if i >= 5 { 5_000_000 } else { 0 }; // 500ms gap before packet 5
            a_off.push(EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: 2_500_000 + i * 213_333 + gap,
                duration_100ns: 213_333,
            });
        }
        let at = compute_audio_timing(&a_off, 0);
        assert_eq!(at.start_offset_90k, 22_500, "250ms start offset = 22500 @ 90kHz");
        assert!(
            at.stts.iter().any(|&(_, d)| d > 20_000),
            "500ms mid-stream audio gap must be preserved in stts: {:?}",
            at.stts
        );

        // Verify actual MP4 file contains `edts` + `elst` and High Profile 4-byte `avcC` suffix
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_elst");
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("elst_high.mp4");
        let sps_pps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40, 0x00, 0x00, // padded High Profile SPS
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0x00, // padded PPS
        ];
        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 1,
                video_seq_header: sps_pps.clone(),
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video: v_vfr,
            audio_track1: a_off,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap, &out).expect("write with elst + High avcC");
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"edts"), "MP4 must contain edts box");
        assert!(bytes.windows(4).any(|w| w == b"elst"), "MP4 must contain elst box");
        // Verify avcC includes 4-byte High Profile suffix (0xFD, 0xF8, 0xF8, 0x00) and stripped zero padding
        let avcc_pos = bytes.windows(4).position(|w| w == b"avcC").unwrap();
        let avcc_len = u32::from_be_bytes(bytes[avcc_pos - 4..avcc_pos].try_into().unwrap()) as usize;
        let avcc_box = &bytes[avcc_pos - 4..avcc_pos - 4 + avcc_len];
        assert_eq!(&avcc_box[avcc_box.len() - 4..], &[0xFD, 0xF8, 0xF8, 0x00]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn av1_seq_header_with_timing_info_and_equal_picture_interval_parses_for_av1c() {
        // Construct AV1 Sequence Header OBU with timing_info_present_flag=1,
        // equal_picture_interval=1 (uvlc=0 -> bit 1), decoder_model_info=0,
        // initial_display_delay=0, op_cnt_m1=0, op_idc=0, seq_level_idx_0=13 (5.1), seq_tier_0=0
        let mut bits = Vec::<bool>::new();
        let push_bits = |v: &mut Vec<bool>, val: u64, n: usize| {
            for i in (0..n).rev() {
                v.push(((val >> i) & 1) != 0);
            }
        };
        push_bits(&mut bits, 0, 3); // seq_profile = 0 (Main)
        push_bits(&mut bits, 0, 1); // still_picture = 0
        push_bits(&mut bits, 0, 1); // reduced_still = 0
        push_bits(&mut bits, 1, 1); // timing_info_present_flag = 1
        push_bits(&mut bits, 1, 32); // num_units_in_display_tick = 1
        push_bits(&mut bits, 60, 32); // time_scale = 60
        push_bits(&mut bits, 1, 1); // equal_picture_interval = 1
        push_bits(&mut bits, 1, 1); // uvlc(0) -> '1'
        push_bits(&mut bits, 0, 1); // decoder_model_info_present_flag = 0
        push_bits(&mut bits, 0, 1); // initial_display_delay_present_flag = 0
        push_bits(&mut bits, 0, 5); // operating_points_cnt_minus_1 = 0
        push_bits(&mut bits, 0, 12); // operating_point_idc[0] = 0
        push_bits(&mut bits, 13, 5); // seq_level_idx[0] = 13 (Level 5.1)
        push_bits(&mut bits, 0, 1); // seq_tier[0] = 0

        let mut payload = Vec::new();
        for chunk in bits.chunks(8) {
            let mut b = 0u8;
            for (i, &bit) in chunk.iter().enumerate() {
                if bit {
                    b |= 1 << (7 - i);
                }
            }
            payload.push(b);
        }
        let mut obu = vec![0x0Au8, payload.len() as u8]; // OBU_SEQUENCE_HEADER with has_size=1
        obu.extend_from_slice(&payload);

        let av1c = parse_av1_seq_header_for_av1c(&obu)
            .expect("AV1 seq header with timing_info + equal_picture_interval must parse cleanly");
        assert_eq!(av1c, [0x81, 13, 0x0C, 0x00]);
    }

    #[test]
    fn audio_timing_rebases_to_nonzero_video_origin() {
        let base_v: i64 = 10_000_000; // video starts at t = 1.0s

        // Case 1: audio aligned with non-zero video origin -> 0 delay, no edts box!
        let a_aligned: Vec<EncodedAudioPacket> = (0..5i64)
            .map(|i| EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: base_v + i * 213_333,
                duration_100ns: 213_333,
            })
            .collect();
        let t_aligned = compute_audio_timing(&a_aligned, base_v);
        assert_eq!(
            t_aligned.start_offset_90k, 0,
            "Audio aligned with non-zero video origin must not emit an elst delay"
        );

        // Case 2: audio starts +250ms after non-zero video origin -> exact 22,500 (not 112,500!)
        let a_late: Vec<EncodedAudioPacket> = (0..5i64)
            .map(|i| EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: base_v + 2_500_000 + i * 213_333,
                duration_100ns: 213_333,
            })
            .collect();
        let t_late = compute_audio_timing(&a_late, base_v);
        assert_eq!(
            t_late.start_offset_90k, 22_500,
            "Audio +250ms after non-zero video origin must rebase to 22,500 ticks"
        );

        // Case 3: audio starts slightly before non-zero video origin -> clamped to 0
        let a_early = vec![EncodedAudioPacket {
            data: PacketBytes::from([0x21u8; 8].as_slice()),
            pts_100ns: base_v - 100_000,
            duration_100ns: 213_333,
        }];
        let t_early = compute_audio_timing(&a_early, base_v);
        assert_eq!(t_early.start_offset_90k, 0);

        // Case 4: end-to-end MP4 write with video[0].pts_100ns > 0 and aligned audio emits NO edts box
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_origin");
        let _ = std::fs::create_dir_all(&dir);
        let sps_pps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        let v_nonzero = vec![
            EncodedVideoPacket {
                data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84].as_slice()),
                pts_100ns: base_v,
                duration_100ns: 166_667,
                is_keyframe: true,
            },
            EncodedVideoPacket {
                data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x22].as_slice()),
                pts_100ns: base_v + 166_667,
                duration_100ns: 166_667,
                is_keyframe: false,
            },
        ];

        let out_aligned = dir.join("aligned_nonzero.mp4");
        let snap_aligned = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 1,
                video_seq_header: sps_pps.clone(),
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video: v_nonzero.clone(),
            audio_track1: a_aligned,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap_aligned, &out_aligned).unwrap();
        let bytes_aligned = std::fs::read(&out_aligned).unwrap();
        assert!(
            !bytes_aligned.windows(4).any(|w| w == b"edts"),
            "Aligned audio at non-zero video origin must not contain an edts box"
        );

        let out_late = dir.join("late_nonzero.mp4");
        let snap_late = ReplaySnapshot {
            meta: snap_aligned.meta,
            video: v_nonzero,
            audio_track1: a_late,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap_late, &out_late).unwrap();
        let bytes_late = std::fs::read(&out_late).unwrap();
        let elst_pos = bytes_late
            .windows(4)
            .position(|w| w == b"elst")
            .expect("Late audio at non-zero video origin must contain elst");
        // elst layout: [4B tag "elst"][1B version=0][3B flags][4B entry_count=2][4B seg_dur_0]
        let seg_dur_0 = u32::from_be_bytes(
            bytes_late[elst_pos + 12..elst_pos + 16].try_into().unwrap(),
        );
        assert_eq!(
            seg_dur_0, 22_500,
            "elst empty-edit delay must be rebased to 22,500 (250ms), not raw audio PTS"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_payload_index_matches_single_threaded_exactly() {
        let kf: PacketBytes = PacketBytes::from(
            [
                0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, // SPS (stripped)
                0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, // PPS (stripped)
                0, 0, 0, 1, 0x06, 0x05, 0x01, 0xAA, // SEI (kept)
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22, // IDR (kept)
            ]
            .as_slice(),
        );
        let pf: PacketBytes = PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x33].as_slice());
        let video: Vec<EncodedVideoPacket> = (0..1500i64)
            .map(|i| EncodedVideoPacket {
                data: if i % 60 == 0 { kf.clone() } else { pf.clone() },
                pts_100ns: i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: i % 60 == 0,
            })
            .collect();

        let single = index_video_payloads_chunk(VideoCodec::H264, &video).unwrap();
        let par = index_video_payloads(VideoCodec::H264, &video).unwrap();
        assert_eq!(par.sizes, single.sizes);
        assert_eq!(par.spans, single.spans);
        assert_eq!(par.ranges, single.ranges);
    }

    #[test]
    fn elst_v1_64bit_and_two_track_asymmetric_audio_offsets() {
        // 1. elst version 1 (64-bit) when start_offset_90k > u32::MAX (>13.25 hours)
        let huge_offset_90k: u64 = (u32::MAX as u64) + 90_000;
        let media_dur_90k: u64 = 180_000;
        let edts_v1 = build_edts_delay(huge_offset_90k, media_dur_90k);
        // Layout: [4B edts size][4B "edts"][4B elst size][4B "elst"][1B version=1][3B flags][4B entry_count=2]
        // Entry 0: [8B seg_dur][8B media_time=-1][4B rate]
        // Entry 1: [8B play_dur][8B media_time=0][4B rate]
        assert_eq!(&edts_v1[4..8], b"edts");
        assert_eq!(&edts_v1[12..16], b"elst");
        assert_eq!(edts_v1[16], 1, "elst version must be 1 for >u32::MAX offset");
        assert_eq!(
            u32::from_be_bytes(edts_v1[20..24].try_into().unwrap()),
            2,
            "entry_count must be 2"
        );
        assert_eq!(
            u64::from_be_bytes(edts_v1[24..32].try_into().unwrap()),
            huge_offset_90k
        );
        assert_eq!(
            i64::from_be_bytes(edts_v1[32..40].try_into().unwrap()),
            -1i64
        );
        assert_eq!(
            u64::from_be_bytes(edts_v1[44..52].try_into().unwrap()),
            media_dur_90k
        );
        assert_eq!(
            i64::from_be_bytes(edts_v1[52..60].try_into().unwrap()),
            0i64
        );

        // 2. Two audio tracks with DIFFERENT start offsets (+250ms vs +750ms) relative to non-zero video origin
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_2track_edts");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("asymmetric_2track.mp4");

        let base_v: i64 = 5_000_000; // 0.5s origin
        let sps_pps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        let video: Vec<EncodedVideoPacket> = (0..60i64)
            .map(|i| EncodedVideoPacket {
                data: PacketBytes::from(
                    if i == 0 {
                        [0, 0, 0, 1, 0x65, 0x88, 0x84].as_slice()
                    } else {
                        [0, 0, 0, 1, 0x41, 0x9A, 0x22].as_slice()
                    },
                ),
                pts_100ns: base_v + i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: i == 0,
            })
            .collect();
        let a1: Vec<EncodedAudioPacket> = (0..10i64)
            .map(|i| EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: base_v + 2_500_000 + i * 213_333, // +250ms = 22,500 @ 90kHz
                duration_100ns: 213_333,
            })
            .collect();
        let a2: Vec<EncodedAudioPacket> = (0..10i64)
            .map(|i| EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: base_v + 7_500_000 + i * 213_333, // +750ms = 67,500 @ 90kHz
                duration_100ns: 213_333,
            })
            .collect();

        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 2,
                video_seq_header: sps_pps,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: a1,
            audio_track2: a2,
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap, &out).unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let elst_offsets: Vec<u32> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| {
                if w == b"elst" && i + 16 <= bytes.len() {
                    Some(u32::from_be_bytes(bytes[i + 12..i + 16].try_into().unwrap()))
                } else {
                    None
                }
            })
            .collect();
        // Audio Track 1 (System, +250ms = 22,500) is emitted BEFORE Audio Track 2 (Mic, +750ms = 67,500)
        // per ISO/IEC 14496-12 & FFmpeg/OBS standard, with distinct hdlr names & tkhd alternate_group=1.
        assert_eq!(elst_offsets, vec![22_500, 67_500]);
        assert!(
            bytes.windows(b"System Audio\0".len()).any(|w| w == b"System Audio\0"),
            "2-track MP4 must label Track 1 as System Audio"
        );
        assert!(
            bytes.windows(b"Microphone\0".len()).any(|w| w == b"Microphone\0"),
            "2-track MP4 must label Track 2 as Microphone"
        );
        let tkhd_meta: Vec<(u32, u32, u16)> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| {
                if w == b"tkhd" && i + 40 <= bytes.len() {
                    let flags = ((bytes[i + 5] as u32) << 16)
                        | ((bytes[i + 6] as u32) << 8)
                        | (bytes[i + 7] as u32);
                    let tid = u32::from_be_bytes(bytes[i + 16..i + 20].try_into().unwrap());
                    let alt = u16::from_be_bytes(bytes[i + 38..i + 40].try_into().unwrap());
                    Some((tid, flags, alt))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(tkhd_meta, vec![(1, 0x03, 0), (2, 0x03, 1), (3, 0x02, 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cfr_with_trailing_audio_overshoot_keeps_single_stts_entry_and_pasp() {
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_cfr_pasp");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("cfr_pasp.mp4");

        let sps_pps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        // 60 frames @ 60fps = 1.000s exactly
        let video: Vec<EncodedVideoPacket> = (0..60i64)
            .map(|i| EncodedVideoPacket {
                data: PacketBytes::from(
                    if i == 0 {
                        [0, 0, 0, 1, 0x65, 0x88, 0x84].as_slice()
                    } else {
                        [0, 0, 0, 1, 0x41, 0x9A, 0x22].as_slice()
                    },
                ),
                pts_100ns: ((i as u128 * 10_000_000) / 60) as i64,
                duration_100ns: 166_666,
                is_keyframe: i == 0,
            })
            .collect();
        // Audio extends 35ms past 1.000s (normal AAC packet boundary overshoot)
        let audio: Vec<EncodedAudioPacket> = (0..49i64)
            .map(|i| EncodedAudioPacket {
                data: PacketBytes::from([0x21u8; 8].as_slice()),
                pts_100ns: ((i as u128 * 1024 * 10_000_000) / 48_000) as i64,
                duration_100ns: 213_333,
            })
            .collect();

        let (v_stts, v_dur, _) = compute_video_timing(&video, &audio, &[], &[], 60);
        assert_eq!(v_stts, vec![(60, 1500)], "CFR clip with 35ms AAC tail must keep stts_entries == 1");
        assert_eq!(v_dur, 90_000);

        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 1,
                video_seq_header: sps_pps,
                audio_user_data: vec![0x01; 128], // intentionally oversized -> safely falls back to [0x11, 0x90]
            },
            video,
            audio_track1: audio,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap, &out).expect("CFR pasp write should succeed");
        assert!(verify_mp4_is_faststart(&out).unwrap());
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"avcC"));
        assert!(bytes.windows(4).any(|w| w == b"colr"));
        assert!(bytes.windows(4).any(|w| w == b"pasp"));
        assert!(bytes.windows(4).any(|w| w == b"esds"));
        assert!(!bytes.windows(4).any(|w| w == b"tref"), "No chapters => no tref box");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quicktime_chapter_markers_embed_tref_chap_and_text_track() {
        let dir = std::env::temp_dir().join("replayrs_mp4_fast_chapters");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("chapters.mp4");

        let sps_pps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        // 3.0s @ 60fps
        let video: Vec<EncodedVideoPacket> = (0..180i64)
            .map(|i| EncodedVideoPacket {
                data: PacketBytes::from(
                    if i % 60 == 0 {
                        [0, 0, 0, 1, 0x65, 0x88, 0x84].as_slice()
                    } else {
                        [0, 0, 0, 1, 0x41, 0x9A, 0x22].as_slice()
                    },
                ),
                pts_100ns: ((i as u128 * 10_000_000) / 60) as i64,
                duration_100ns: 166_667,
                is_keyframe: i % 60 == 0,
            })
            .collect();

        let snap = ReplaySnapshot {
            meta: StreamMeta {
                codec: VideoCodec::H264,
                width: 1920,
                height: 1080,
                fps: 60,
                video_bitrate_bps: 20_000_000,
                audio_bitrate_bps: 192_000,
                audio_tracks: 0,
                video_seq_header: sps_pps,
                audio_user_data: Vec::new(),
            },
            video,
            audio_track1: Vec::new(),
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: vec![
                BookmarkEvent {
                    pts_100ns: 10_000_000, // 1.0s
                    label: "Clutch Kill".to_string(),
                },
                BookmarkEvent {
                    pts_100ns: 22_000_000, // 2.2s
                    label: "Victory! 勝利".to_string(),
                },
            ],
        };

        write_snapshot_mp4_single_pass(&snap, &out).expect("chaptered mp4 write");
        assert!(verify_mp4_is_faststart(&out).unwrap());
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"tref"), "Must contain tref box");
        assert!(bytes.windows(4).any(|w| w == b"chap"), "Must contain chap reference");
        assert!(bytes.windows(4).any(|w| w == b"gmhd"), "Must contain QuickTime gmhd");
        assert!(bytes.windows(4).any(|w| w == b"encd"), "Must contain UTF-8 encd marker");
        assert!(
            bytes.windows(b"Clutch Kill".len()).any(|w| w == b"Clutch Kill"),
            "Chapter title must be embedded in mdat"
        );
        assert!(
            bytes
                .windows("Victory! 勝利".as_bytes().len())
                .any(|w| w == "Victory! 勝利".as_bytes()),
            "UTF-8 chapter title must be preserved"
        );

        // Verify mp4_trim can inspect a chaptered MP4 cleanly without tripping over text track
        let summary = crate::mp4_trim::inspect_mp4_summary(&out).expect("inspect chaptered mp4");
        assert_eq!(summary.video_frames, 180);
        assert!((summary.duration_sec - 3.0).abs() < 0.05);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

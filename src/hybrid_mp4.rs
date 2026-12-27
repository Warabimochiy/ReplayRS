//! Pure-Rust Crash-Resilient Hybrid MP4 Live Recorder & Crash Repair Tool (ISO/IEC 14496-12).
//!
//! Layout on disk during live recording:
//!   `[ftyp (mp42/isom/iso2/iso5/mp41/<codec>)]`
//!   `[free (16 bytes reserved for 64-bit mdat header)]`
//!   `[init moov (empty stbl + mvex/trex)]`
//!   `[moof + mdat] [moof + mdat] ...` (flushed sequentially on every GOP / 1-2s!)
//!
//! On clean stop (ms-level Soft-Remux, ZERO file copy):
//!   1. Appends a complete progressive `moov` (`co64` for >4 GiB safety, exact `stts`/`stss`/`stsc`/`stsz`/`co64`) at EOF.
//!   2. Overwrites the 16-byte `free` box with a 64-bit `mdat` header spanning `[free..final_moov]`.
//!   -> Standard progressive MP4 immediately readable by Explorer, Premiere, DaVinci Resolve, VLC, Discord, FFmpeg!
//!
//! On crash / power loss / BSOD:
//!   All completed GOP fragments remain intact on disk as a playable fragmented MP4, and
//!   `repair_hybrid_mp4()` scans intact `moof+mdat` fragments, trims any truncated trailing bytes,
//!   and completes the progressive Soft-Remux in milliseconds.

use crate::audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};
use crate::config::VideoCodec;
use crate::mp4_fast::{
    build_chapter_trak, build_colr_bt709, build_dinf, build_edts_delay, build_esds, build_hdlr,
    build_mdhd, build_mvhd, build_pasp_1_1, build_stss, build_stsz, build_stts, build_tkhd,
    build_tref_chap, build_video_config_box, extract_audio_specific_config,
    for_each_av1_obu_range, is_stripped_nal, make_box, make_full_box, prepare_chapters,
    pts_100ns_to_48k, pts_100ns_to_90k, PreparedChapters, MOVIE_TIMESCALE,
};
use crate::ring_buffer::{BookmarkEvent, EncodedAudioPacket, EncodedVideoPacket, StreamMeta};
use crate::video_enc::for_each_annex_b_nalu_range;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const IO_BUF_BYTES: usize = 2 * 1024 * 1024;
const FREE_HEADER_SIZE: u64 = 16;

// ISO/IEC 14496-12 sample_flags for `trun`:
// Sync (IDR): sample_depends_on=2 (does not depend on others), sample_is_non_sync_sample=0 -> 0x0200_0000
// Non-sync:   sample_depends_on=1 (depends on others), sample_is_non_sync_sample=1         -> 0x0101_0000
const SAMPLE_FLAGS_SYNC: u32 = 0x0200_0000;
const SAMPLE_FLAGS_NON_SYNC: u32 = 0x0101_0000;

#[derive(Debug, Clone, Copy)]
struct TrackChunkAbs {
    sample_count: u32,
    file_offset: u64,
}

#[derive(Default)]
struct TrackProgressiveIndex {
    chunks: Vec<TrackChunkAbs>,
    sizes: Vec<u32>,
    stts: Vec<(u32, u32)>,
    keyframes: Vec<u32>,
    total_samples: u32,
    total_duration: u64,
    first_pts_100ns: Option<i64>,
    first_tfdt: Option<u64>,
}

impl TrackProgressiveIndex {
    fn push_stts(&mut self, delta: u32) {
        self.total_duration = self.total_duration.saturating_add(delta as u64);
        if let Some(last) = self.stts.last_mut() {
            if last.1 == delta {
                last.0 += 1;
                return;
            }
        }
        self.stts.push((1, delta));
    }

    /// Extend the last emitted sample's `stts` delta (e.g. when a genuine mid-stream audio gap
    /// straddles a GOP fragment flush boundary or is reconstructed from `tfdt` during crash repair).
    fn extend_last_stts(&mut self, extra_delta: u32) {
        if extra_delta == 0 {
            return;
        }
        let Some(last) = self.stts.last_mut() else {
            return;
        };
        self.total_duration = self.total_duration.saturating_add(extra_delta as u64);
        if last.0 == 1 {
            last.1 = last.1.saturating_add(extra_delta);
        } else {
            let new_dur = last.1.saturating_add(extra_delta);
            last.0 -= 1;
            self.stts.push((1, new_dur));
        }
    }
}

struct PendingVideoSample {
    payload: Vec<u8>,
    duration_90k: u32,
    is_keyframe: bool,
}

struct PendingAudioSample {
    data: Vec<u8>,
    duration_48k: u32,
}

pub struct HybridMp4Writer {
    writer: BufWriter<File>,
    meta: StreamMeta,
    video_stsd: Vec<u8>,
    audio_stsd: Option<Vec<u8>>,
    has_a1: bool,
    has_a2: bool,
    has_a3: bool,
    free_offset: u64,
    current_pos: u64,
    seq_number: u32,

    v_decode_time_90k: u64,
    a1_decode_time_48k: u64,
    a2_decode_time_48k: u64,
    a3_decode_time_48k: u64,

    // Buffered current GOP (flushed on every keyframe)
    pending_v: Vec<PendingVideoSample>,
    pending_a1: Vec<PendingAudioSample>,
    pending_a2: Vec<PendingAudioSample>,
    pending_a3: Vec<PendingAudioSample>,
    last_v_pts_90k: Option<u64>,
    last_a1_pts_48k: Option<u64>,
    last_a2_pts_48k: Option<u64>,
    last_a3_pts_48k: Option<u64>,

    // Compact progressive index accumulated across all flushed fragments
    v_index: TrackProgressiveIndex,
    a1_index: TrackProgressiveIndex,
    a2_index: TrackProgressiveIndex,
    a3_index: TrackProgressiveIndex,
    bookmarks: Vec<BookmarkEvent>,
    nominal_v_delta_90k: u32,
    exact_fps: bool,
    finalized: bool,
}

impl HybridMp4Writer {
    /// Create a new Hybrid MP4 file and write `ftyp` + 16-byte `free` + fragmented init `moov`.
    /// `first_keyframe` is used alongside `meta.video_seq_header` to guarantee valid `avcC`/`hvcC`/`av1C`.
    pub fn create(
        out_path: &Path,
        meta: StreamMeta,
        first_keyframe: &EncodedVideoPacket,
    ) -> Result<Self, String> {
        let video_cfg_box = build_video_config_box(
            meta.codec,
            &meta.video_seq_header,
            std::slice::from_ref(first_keyframe),
        )?;

        let video_stsd = build_video_stsd(meta.codec, meta.width.max(2), meta.height.max(2), &video_cfg_box);
        let has_a1 = meta.audio_tracks >= 1 && !meta.audio_user_data.is_empty();
        let has_a2 = meta.audio_tracks >= 2 && !meta.audio_user_data.is_empty();
        let has_a3 = meta.audio_tracks >= 3 && !meta.audio_user_data.is_empty();
        let audio_stsd = if has_a1 {
            let asc = extract_audio_specific_config(&meta.audio_user_data);
            Some(build_audio_stsd(&asc, meta.audio_bitrate_bps))
        } else {
            None
        };

        let ftyp = build_hybrid_ftyp(meta.codec);
        let mut free_box = [0u8; 16];
        free_box[0..4].copy_from_slice(&(FREE_HEADER_SIZE as u32).to_be_bytes());
        free_box[4..8].copy_from_slice(b"free");

        let init_moov = build_init_moov(
            meta.width.max(2),
            meta.height.max(2),
            &video_stsd,
            audio_stsd.as_deref(),
            has_a1,
            has_a2,
            has_a3,
        );

        let file = File::create(out_path).map_err(|e| format!("create hybrid mp4: {}", e))?;
        let mut writer = BufWriter::with_capacity(IO_BUF_BYTES, file);
        writer
            .write_all(&ftyp)
            .map_err(|e| format!("write ftyp: {}", e))?;
        let free_offset = ftyp.len() as u64;
        writer
            .write_all(&free_box)
            .map_err(|e| format!("write free: {}", e))?;
        writer
            .write_all(&init_moov)
            .map_err(|e| format!("write init moov: {}", e))?;
        writer.flush().map_err(|e| format!("flush init: {}", e))?;

        let current_pos = free_offset + FREE_HEADER_SIZE + init_moov.len() as u64;
        let fps_safe = meta.fps.max(1);
        let nominal_v_delta_90k = (MOVIE_TIMESCALE / fps_safe).max(1);
        let exact_fps = MOVIE_TIMESCALE % fps_safe == 0;

        Ok(Self {
            writer,
            meta,
            video_stsd,
            audio_stsd,
            has_a1,
            has_a2,
            has_a3,
            free_offset,
            current_pos,
            seq_number: 1,
            v_decode_time_90k: 0,
            a1_decode_time_48k: 0,
            a2_decode_time_48k: 0,
            a3_decode_time_48k: 0,
            pending_v: Vec::with_capacity(128),
            pending_a1: Vec::with_capacity(64),
            pending_a2: Vec::with_capacity(64),
            pending_a3: Vec::with_capacity(if has_a3 { 64 } else { 0 }),
            last_v_pts_90k: None,
            last_a1_pts_48k: None,
            last_a2_pts_48k: None,
            last_a3_pts_48k: None,
            v_index: TrackProgressiveIndex::default(),
            a1_index: TrackProgressiveIndex::default(),
            a2_index: TrackProgressiveIndex::default(),
            a3_index: TrackProgressiveIndex::default(),
            bookmarks: Vec::new(),
            nominal_v_delta_90k,
            exact_fps,
            finalized: false,
        })
    }

    /// Push a video packet (relative PTS starting at 0). Flushes the previous GOP fragment cleanly
    /// whenever a new keyframe arrives so at most ~1-2s of data is ever buffered in RAM.
    pub fn push_video(&mut self, pkt: &EncodedVideoPacket, rel_pts_100ns: i64) -> Result<(), String> {
        let payload = transform_video_payload(self.meta.codec, &pkt.data)?;
        if payload.is_empty() {
            // Parameter-set-only / AUD-only packet with no video slice NAL; skip cleanly
            return Ok(());
        }
        let cur_pts_90k = pts_100ns_to_90k(rel_pts_100ns.max(0));

        // Update previous video sample's exact duration before potentially flushing the GOP
        if let Some(prev_pts) = self.last_v_pts_90k {
            let raw = cur_pts_90k.saturating_sub(prev_pts) as i64;
            let snap_tol = (MOVIE_TIMESCALE / 1000).max(1) as i64;
            let delta = if self.exact_fps && (raw - self.nominal_v_delta_90k as i64).abs() <= snap_tol
            {
                self.nominal_v_delta_90k
            } else {
                raw.clamp(1, (MOVIE_TIMESCALE as i64) * 60) as u32
            };
            if let Some(prev) = self.pending_v.last_mut() {
                prev.duration_90k = delta;
            } else if delta > self.nominal_v_delta_90k {
                // Previous frame was already flushed with nominal_v_delta_90k (e.g. 4 s safety flush);
                // extend its progressive stts & advance next fragment's tfdt so VFR gaps never desync A/V.
                let extra = delta - self.nominal_v_delta_90k;
                self.v_index.extend_last_stts(extra);
                self.v_decode_time_90k = self.v_decode_time_90k.saturating_add(extra as u64);
            }
        }

        // Flush completed GOP fragment right before starting the new keyframe GOP
        if pkt.is_keyframe && !self.pending_v.is_empty() {
            self.flush_fragment()?;
        }

        if self.v_index.first_pts_100ns.is_none() {
            self.v_index.first_pts_100ns = Some(rel_pts_100ns.max(0));
        }

        self.last_v_pts_90k = Some(cur_pts_90k);
        self.pending_v.push(PendingVideoSample {
            payload,
            duration_90k: self.nominal_v_delta_90k,
            is_keyframe: pkt.is_keyframe,
        });

        // Safety flush if an encoder omits keyframes for >4s or pending fragment exceeds 256 MiB
        let pending_bytes: usize = self.pending_v.iter().map(|s| s.payload.len()).sum();
        if self.pending_v.len() >= (self.meta.fps.max(15) as usize) * 4
            || pending_bytes >= 256 * 1024 * 1024
        {
            self.flush_fragment()?;
        }
        Ok(())
    }

    pub fn push_audio(
        &mut self,
        track_idx: usize,
        pkt: &EncodedAudioPacket,
        rel_pts_100ns: i64,
    ) -> Result<(), String> {
        if pkt.data.is_empty() {
            return Ok(());
        }
        let rel = rel_pts_100ns.max(0);
        let cur_48k = pts_100ns_to_48k(rel);
        const AAC_FRAME_SAMPLES: u32 = 1024;
        const MIN_INIT_OFFSET_48K: u64 = 240; // >= 5ms initial audio delay encoded in tfdt + elst
        const GAP_THRESHOLD_48K: u64 = AAC_FRAME_SAMPLES as u64 + 1440;
        const MAX_AUDIO_GAP_48K: u64 = (AUDIO_SAMPLE_RATE as u64) * 60;

        if track_idx == 0 && self.has_a1 {
            if self.a1_index.first_pts_100ns.is_none() {
                self.a1_index.first_pts_100ns = Some(rel);
                self.a1_decode_time_48k = if cur_48k >= MIN_INIT_OFFSET_48K {
                    cur_48k
                } else {
                    0
                };
            }
            if let Some(prev_48k) = self.last_a1_pts_48k {
                let raw = cur_48k.saturating_sub(prev_48k);
                if let Some(prev) = self.pending_a1.last_mut() {
                    prev.duration_48k = if raw > GAP_THRESHOLD_48K {
                        raw.min(MAX_AUDIO_GAP_48K) as u32
                    } else {
                        AAC_FRAME_SAMPLES
                    };
                } else if raw > GAP_THRESHOLD_48K {
                    // Gap straddled a GOP fragment flush: stretch flushed sample's stts & advance tfdt
                    let extra = (raw.min(MAX_AUDIO_GAP_48K) as u32).saturating_sub(AAC_FRAME_SAMPLES);
                    self.a1_index.extend_last_stts(extra);
                    self.a1_decode_time_48k =
                        self.a1_decode_time_48k.saturating_add(extra as u64);
                }
            }
            self.last_a1_pts_48k = Some(cur_48k);
            self.pending_a1.push(PendingAudioSample {
                data: pkt.data.to_vec(),
                duration_48k: AAC_FRAME_SAMPLES,
            });
        } else if track_idx == 1 && self.has_a2 {
            if self.a2_index.first_pts_100ns.is_none() {
                self.a2_index.first_pts_100ns = Some(rel);
                self.a2_decode_time_48k = if cur_48k >= MIN_INIT_OFFSET_48K {
                    cur_48k
                } else {
                    0
                };
            }
            if let Some(prev_48k) = self.last_a2_pts_48k {
                let raw = cur_48k.saturating_sub(prev_48k);
                if let Some(prev) = self.pending_a2.last_mut() {
                    prev.duration_48k = if raw > GAP_THRESHOLD_48K {
                        raw.min(MAX_AUDIO_GAP_48K) as u32
                    } else {
                        AAC_FRAME_SAMPLES
                    };
                } else if raw > GAP_THRESHOLD_48K {
                    let extra = (raw.min(MAX_AUDIO_GAP_48K) as u32).saturating_sub(AAC_FRAME_SAMPLES);
                    self.a2_index.extend_last_stts(extra);
                    self.a2_decode_time_48k =
                        self.a2_decode_time_48k.saturating_add(extra as u64);
                }
            }
            self.last_a2_pts_48k = Some(cur_48k);
            self.pending_a2.push(PendingAudioSample {
                data: pkt.data.to_vec(),
                duration_48k: AAC_FRAME_SAMPLES,
            });
        } else if track_idx == 2 && self.has_a3 {
            if self.a3_index.first_pts_100ns.is_none() {
                self.a3_index.first_pts_100ns = Some(rel);
                self.a3_decode_time_48k = if cur_48k >= MIN_INIT_OFFSET_48K {
                    cur_48k
                } else {
                    0
                };
            }
            if let Some(prev_48k) = self.last_a3_pts_48k {
                let raw = cur_48k.saturating_sub(prev_48k);
                if let Some(prev) = self.pending_a3.last_mut() {
                    prev.duration_48k = if raw > GAP_THRESHOLD_48K {
                        raw.min(MAX_AUDIO_GAP_48K) as u32
                    } else {
                        AAC_FRAME_SAMPLES
                    };
                } else if raw > GAP_THRESHOLD_48K {
                    let extra = (raw.min(MAX_AUDIO_GAP_48K) as u32).saturating_sub(AAC_FRAME_SAMPLES);
                    self.a3_index.extend_last_stts(extra);
                    self.a3_decode_time_48k =
                        self.a3_decode_time_48k.saturating_add(extra as u64);
                }
            }
            self.last_a3_pts_48k = Some(cur_48k);
            self.pending_a3.push(PendingAudioSample {
                data: pkt.data.to_vec(),
                duration_48k: AAC_FRAME_SAMPLES,
            });
        }
        Ok(())
    }

    /// Record a timeline chapter bookmark (relative PTS in 100ns ticks from recording start).
    pub fn push_bookmark(&mut self, rel_pts_100ns: i64, label: String) {
        if self.bookmarks.len() < 512 {
            self.bookmarks.push(BookmarkEvent {
                pts_100ns: rel_pts_100ns.max(0),
                label,
            });
        }
    }

    /// Flush all pending video & audio samples in the current GOP as a self-contained `moof`+`mdat`.
    pub fn flush_fragment(&mut self) -> Result<(), String> {
        if self.pending_v.is_empty()
            && self.pending_a1.is_empty()
            && self.pending_a2.is_empty()
            && self.pending_a3.is_empty()
        {
            return Ok(());
        }

        let v_bytes: u64 = self.pending_v.iter().map(|s| s.payload.len() as u64).sum();
        let a1_bytes: u64 = self.pending_a1.iter().map(|s| s.data.len() as u64).sum();
        let a2_bytes: u64 = self.pending_a2.iter().map(|s| s.data.len() as u64).sum();
        let a3_bytes: u64 = self.pending_a3.iter().map(|s| s.data.len() as u64).sum();
        let mdat_payload = v_bytes + a1_bytes + a2_bytes + a3_bytes;
        if mdat_payload == 0 {
            return Ok(());
        }

        // Build `moof` twice (pass 1 with data_offset=0 to know exact `moof` size, pass 2 with exact offsets).
        let trial_moof = self.build_moof(0, 0, 0, 0);
        let moof_len = trial_moof.len() as u64;
        let mdat_hdr_len: u64 = if mdat_payload.saturating_add(8) > u32::MAX as u64 {
            16
        } else {
            8
        };
        let v_off_u64 = moof_len.saturating_add(mdat_hdr_len);
        let a1_off_u64 = v_off_u64.saturating_add(v_bytes);
        let a2_off_u64 = a1_off_u64.saturating_add(a1_bytes);
        let a3_off_u64 = a2_off_u64.saturating_add(a2_bytes);
        if a3_off_u64 > i32::MAX as u64 {
            return Err("Single Hybrid MP4 fragment exceeds 2 GiB trun data_offset limit".to_string());
        }
        let v_rel_off = v_off_u64 as i32;
        let a1_rel_off = a1_off_u64 as i32;
        let a2_rel_off = a2_off_u64 as i32;
        let a3_rel_off = a3_off_u64 as i32;
        let moof = self.build_moof(v_rel_off, a1_rel_off, a2_rel_off, a3_rel_off);
        debug_assert_eq!(moof.len() as u64, moof_len);

        let mdat_data_file_offset = self.current_pos + moof_len + mdat_hdr_len;

        // Write `moof` + `mdat` sequentially
        self.writer
            .write_all(&moof)
            .map_err(|e| format!("write moof: {}", e))?;
        if mdat_hdr_len == 8 {
            let mdat_total = (mdat_payload + 8) as u32;
            self.writer
                .write_all(&mdat_total.to_be_bytes())
                .map_err(|e| format!("write mdat size: {}", e))?;
            self.writer
                .write_all(b"mdat")
                .map_err(|e| format!("write mdat tag: {}", e))?;
        } else {
            self.writer
                .write_all(&1u32.to_be_bytes())
                .map_err(|e| format!("write mdat64 size marker: {}", e))?;
            self.writer
                .write_all(b"mdat")
                .map_err(|e| format!("write mdat64 tag: {}", e))?;
            self.writer
                .write_all(&(mdat_payload + 16).to_be_bytes())
                .map_err(|e| format!("write mdat64 size: {}", e))?;
        }

        // Write video samples and record progressive index
        if !self.pending_v.is_empty() {
            self.v_index.chunks.push(TrackChunkAbs {
                sample_count: self.pending_v.len() as u32,
                file_offset: mdat_data_file_offset,
            });
            for s in &self.pending_v {
                self.writer
                    .write_all(&s.payload)
                    .map_err(|e| format!("write v payload: {}", e))?;
                self.v_index.total_samples += 1;
                if self.v_index.total_samples == 1 || s.is_keyframe {
                    self.v_index.keyframes.push(self.v_index.total_samples);
                }
                self.v_index.sizes.push(s.payload.len() as u32);
                self.v_index.push_stts(s.duration_90k);
                self.v_decode_time_90k = self.v_decode_time_90k.saturating_add(s.duration_90k as u64);
            }
        }

        // Write audio track 1 samples
        if !self.pending_a1.is_empty() {
            self.a1_index.chunks.push(TrackChunkAbs {
                sample_count: self.pending_a1.len() as u32,
                file_offset: mdat_data_file_offset + v_bytes,
            });
            for s in &self.pending_a1 {
                self.writer
                    .write_all(&s.data)
                    .map_err(|e| format!("write a1 payload: {}", e))?;
                self.a1_index.total_samples += 1;
                self.a1_index.sizes.push(s.data.len() as u32);
                self.a1_index.push_stts(s.duration_48k);
                self.a1_decode_time_48k =
                    self.a1_decode_time_48k.saturating_add(s.duration_48k as u64);
            }
        }

        // Write audio track 2 samples
        if !self.pending_a2.is_empty() {
            self.a2_index.chunks.push(TrackChunkAbs {
                sample_count: self.pending_a2.len() as u32,
                file_offset: mdat_data_file_offset + v_bytes + a1_bytes,
            });
            for s in &self.pending_a2 {
                self.writer
                    .write_all(&s.data)
                    .map_err(|e| format!("write a2 payload: {}", e))?;
                self.a2_index.total_samples += 1;
                self.a2_index.sizes.push(s.data.len() as u32);
                self.a2_index.push_stts(s.duration_48k);
                self.a2_decode_time_48k =
                    self.a2_decode_time_48k.saturating_add(s.duration_48k as u64);
            }
        }

        // Write audio track 3 samples
        if !self.pending_a3.is_empty() {
            self.a3_index.chunks.push(TrackChunkAbs {
                sample_count: self.pending_a3.len() as u32,
                file_offset: mdat_data_file_offset + v_bytes + a1_bytes + a2_bytes,
            });
            for s in &self.pending_a3 {
                self.writer
                    .write_all(&s.data)
                    .map_err(|e| format!("write a3 payload: {}", e))?;
                self.a3_index.total_samples += 1;
                self.a3_index.sizes.push(s.data.len() as u32);
                self.a3_index.push_stts(s.duration_48k);
                self.a3_decode_time_48k =
                    self.a3_decode_time_48k.saturating_add(s.duration_48k as u64);
            }
        }

        self.writer
            .flush()
            .map_err(|e| format!("flush fragment: {}", e))?;
        self.current_pos = mdat_data_file_offset + mdat_payload;
        self.seq_number = self.seq_number.wrapping_add(1);
        self.pending_v.clear();
        self.pending_a1.clear();
        self.pending_a2.clear();
        self.pending_a3.clear();
        Ok(())
    }

    fn build_moof(
        &self,
        v_data_offset: i32,
        a1_data_offset: i32,
        a2_data_offset: i32,
        a3_data_offset: i32,
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&make_full_box(
            b"mfhd",
            0,
            0,
            &self.seq_number.to_be_bytes(),
        ));

        if !self.pending_v.is_empty() {
            body.extend_from_slice(&build_video_traf(
                1,
                self.v_decode_time_90k,
                v_data_offset,
                &self.pending_v,
            ));
        }
        if !self.pending_a1.is_empty() {
            body.extend_from_slice(&build_audio_traf(
                2,
                self.a1_decode_time_48k,
                a1_data_offset,
                &self.pending_a1,
            ));
        }
        if !self.pending_a2.is_empty() {
            body.extend_from_slice(&build_audio_traf(
                3,
                self.a2_decode_time_48k,
                a2_data_offset,
                &self.pending_a2,
            ));
        }
        if !self.pending_a3.is_empty() {
            body.extend_from_slice(&build_audio_traf(
                4,
                self.a3_decode_time_48k,
                a3_data_offset,
                &self.pending_a3,
            ));
        }
        make_box(b"moof", &body)
    }

    /// Complete the Hybrid MP4 in milliseconds with zero file copy:
    /// appends the full progressive `moov` (`co64`) at EOF and patches the leading 16-byte `free`
    /// box into a 64-bit `mdat` header covering all fragments.
    pub fn finalize(mut self) -> Result<f64, String> {
        self.flush_fragment()?;
        if self.v_index.total_samples == 0 {
            return Err("No video frames recorded".to_string());
        }

        let v_dur_90k = self.v_index.total_duration;
        let a1_dur_90k = ((self.a1_index.total_duration as u128 * MOVIE_TIMESCALE as u128
            + (AUDIO_SAMPLE_RATE as u128 - 1))
            / AUDIO_SAMPLE_RATE as u128) as u64;
        let a2_dur_90k = ((self.a2_index.total_duration as u128 * MOVIE_TIMESCALE as u128
            + (AUDIO_SAMPLE_RATE as u128 - 1))
            / AUDIO_SAMPLE_RATE as u128) as u64;
        let a3_dur_90k = ((self.a3_index.total_duration as u128 * MOVIE_TIMESCALE as u128
            + (AUDIO_SAMPLE_RATE as u128 - 1))
            / AUDIO_SAMPLE_RATE as u128) as u64;
        let movie_dur_90k = v_dur_90k
            .max(a1_dur_90k)
            .max(a2_dur_90k)
            .max(a3_dur_90k)
            .max(1);

        let chapters = prepare_chapters(&self.bookmarks, movie_dur_90k);
        let chapter_abs_offset = self.current_pos;
        if let Some(ref ch) = chapters {
            self.writer
                .write_all(&ch.mdat_bytes)
                .map_err(|e| format!("write chapters payload: {}", e))?;
            self.current_pos = self.current_pos.saturating_add(ch.mdat_bytes.len() as u64);
        }

        let final_moov_offset = self.current_pos;
        let final_moov = build_progressive_moov(
            self.meta.width.max(2),
            self.meta.height.max(2),
            &self.video_stsd,
            &self.v_index,
            self.audio_stsd.as_deref(),
            &self.a1_index,
            &self.a2_index,
            &self.a3_index,
            chapters.as_ref().map(|c| (c, chapter_abs_offset)),
        );

        self.writer
            .write_all(&final_moov)
            .map_err(|e| format!("write final moov: {}", e))?;
        self.writer
            .flush()
            .map_err(|e| format!("flush final moov: {}", e))?;

        let mut file = self
            .writer
            .into_inner()
            .map_err(|e| format!("into_inner: {}", e))?;

        // Patch the 16-byte `free` placeholder directly into a 64-bit `mdat` header
        let mdat64_size = final_moov_offset
            .checked_sub(self.free_offset)
            .ok_or("Invalid Hybrid MP4 mdat span")?;
        let mut mdat_hdr = [0u8; 16];
        mdat_hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
        mdat_hdr[4..8].copy_from_slice(b"mdat");
        mdat_hdr[8..16].copy_from_slice(&mdat64_size.to_be_bytes());

        file.seek(SeekFrom::Start(self.free_offset))
            .map_err(|e| format!("seek free header: {}", e))?;
        file.write_all(&mdat_hdr)
            .map_err(|e| format!("patch mdat64 header: {}", e))?;
        file.flush().map_err(|e| format!("final flush: {}", e))?;
        self.finalized = true;

        let v_sec = self.v_index.total_duration as f64 / MOVIE_TIMESCALE as f64;
        let a1_sec = self.a1_index.total_duration as f64 / AUDIO_SAMPLE_RATE as f64;
        let a2_sec = self.a2_index.total_duration as f64 / AUDIO_SAMPLE_RATE as f64;
        let a3_sec = self.a3_index.total_duration as f64 / AUDIO_SAMPLE_RATE as f64;
        Ok(v_sec.max(a1_sec).max(a2_sec).max(a3_sec))
    }
}

// =========================================================================
// Crash Recovery: Repair Unfinished Hybrid MP4 In-Place (Zero Copy)
// =========================================================================

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct HybridRepairReport {
    pub fragments_recovered: u32,
    pub video_frames: u32,
    pub audio_samples: u32,
    pub duration_sec: f64,
    pub truncated_tail_bytes: u64,
}

#[derive(Clone)]
struct InitTrackTemplate {
    track_id: u32,
    handler_type: [u8; 4],
    handler_name: Vec<u8>,
    timescale: u32,
    width: u32,
    height: u32,
    tkhd_flags: u32,
    alternate_group: u16,
    stsd_box: Vec<u8>,
}

/// Scan an unfinished / crash-truncated Hybrid MP4 file, recover every intact `moof+mdat`
/// fragment, trim any half-written trailing crash debris, append a full progressive `moov` (`co64`),
/// and overwrite the leading 16-byte `free` box with the 64-bit `mdat` header.
pub fn repair_hybrid_mp4(path: &Path) -> Result<HybridRepairReport, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("open mp4 for repair: {}", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("stat mp4: {}", e))?
        .len();
    if file_len < 64 {
        return Err("File is too small to be a Hybrid MP4".to_string());
    }

    // 1. Validate top-level prefix: [ftyp] [free(16)] [init moov]
    let (ftyp_kind, ftyp_end) = read_box_header_at(&mut file, 0, file_len)?;
    if &ftyp_kind != b"ftyp" {
        return Err("Not a valid MP4 file (missing ftyp)".to_string());
    }
    let free_offset = ftyp_end;
    let (free_kind, free_end) = read_box_header_at(&mut file, free_offset, file_len)?;
    if &free_kind == b"mdat" {
        return Err("This MP4 is already finalized (no repair needed)".to_string());
    }
    if &free_kind != b"free" || free_end - free_offset != FREE_HEADER_SIZE {
        return Err("File is not an unfinished ReplayRS Hybrid MP4 (missing 16-byte free reservation)".to_string());
    }

    let init_moov_offset = free_end;
    let (moov_kind, init_moov_end) = read_box_header_at(&mut file, init_moov_offset, file_len)?;
    if &moov_kind != b"moov" || init_moov_end > file_len {
        return Err("Missing or truncated init moov box".to_string());
    }
    let init_moov_len = (init_moov_end - init_moov_offset) as usize;
    if init_moov_len > 16 * 1024 * 1024 {
        return Err("Init moov exceeds sanity size".to_string());
    }
    file.seek(SeekFrom::Start(init_moov_offset))
        .map_err(|e| format!("seek init moov: {}", e))?;
    let mut init_moov_bytes = vec![0u8; init_moov_len];
    file.read_exact(&mut init_moov_bytes)
        .map_err(|e| format!("read init moov: {}", e))?;

    let templates = parse_init_moov_tracks(&init_moov_bytes)?;
    if templates.is_empty() {
        return Err("No tracks found in init moov".to_string());
    }

    // 2. Scan intact (moof, mdat) fragment pairs sequentially
    let mut indices: Vec<TrackProgressiveIndex> = templates
        .iter()
        .map(|_| TrackProgressiveIndex::default())
        .collect();
    let mut cursor = init_moov_end;
    let mut valid_end = init_moov_end;
    let mut fragments_recovered: u32 = 0;

    while cursor + 8 <= file_len {
        let Ok((kind1, end1)) = read_box_header_at(&mut file, cursor, file_len) else {
            break;
        };
        if end1 > file_len || end1 <= cursor {
            break;
        }
        if &kind1 != b"moof" {
            // Skip any benign padding boxes; stop on unknown/corrupt data
            if &kind1 == b"free" || &kind1 == b"skip" {
                cursor = end1;
                valid_end = end1;
                continue;
            }
            break;
        }
        let moof_offset = cursor;
        let moof_len = (end1 - cursor) as usize;
        if moof_len > 32 * 1024 * 1024 {
            break;
        }
        let Ok((kind2, mdat_hdr_len, end2)) =
            read_box_header_with_hdr_len_at(&mut file, end1, file_len)
        else {
            break;
        };
        if &kind2 != b"mdat" || end2 > file_len || end2 <= end1 + mdat_hdr_len {
            break;
        }
        let mdat_data_start = end1 + mdat_hdr_len;
        let mdat_end = end2;

        file.seek(SeekFrom::Start(moof_offset))
            .map_err(|e| format!("seek moof: {}", e))?;
        let mut moof_bytes = vec![0u8; moof_len];
        if file.read_exact(&mut moof_bytes).is_err() {
            break;
        }

        if apply_moof_to_indices(
            &moof_bytes,
            moof_offset,
            mdat_data_start,
            mdat_end,
            &templates,
            &mut indices,
        )
        .is_err()
        {
            break;
        }

        fragments_recovered += 1;
        cursor = mdat_end;
        valid_end = mdat_end;
    }

    let video_idx_pos = templates
        .iter()
        .position(|t| &t.handler_type == b"vide")
        .ok_or("No video track in init moov")?;
    if indices[video_idx_pos].total_samples == 0 {
        return Err("No intact video fragments could be recovered".to_string());
    }

    // 3. Truncate any partial trailing crash debris and append full progressive `moov` (`co64`)
    let truncated_tail_bytes = file_len.saturating_sub(valid_end);
    if truncated_tail_bytes > 0 {
        file.set_len(valid_end)
            .map_err(|e| format!("truncate crashed tail: {}", e))?;
    }

    let prog_moov = build_progressive_moov_from_templates(&templates, &indices);
    file.seek(SeekFrom::Start(valid_end))
        .map_err(|e| format!("seek valid_end: {}", e))?;
    file.write_all(&prog_moov)
        .map_err(|e| format!("write repaired moov: {}", e))?;

    // 4. Patch the leading 16-byte `free` box into a 64-bit `mdat` header
    let mdat64_size = valid_end
        .checked_sub(free_offset)
        .ok_or("Invalid repaired mdat span")?;
    let mut mdat_hdr = [0u8; 16];
    mdat_hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
    mdat_hdr[4..8].copy_from_slice(b"mdat");
    mdat_hdr[8..16].copy_from_slice(&mdat64_size.to_be_bytes());

    file.seek(SeekFrom::Start(free_offset))
        .map_err(|e| format!("seek free box: {}", e))?;
    file.write_all(&mdat_hdr)
        .map_err(|e| format!("patch repaired mdat64: {}", e))?;
    file.flush().map_err(|e| format!("flush repair: {}", e))?;

    let video_frames = indices[video_idx_pos].total_samples;
    let audio_samples: u32 = templates
        .iter()
        .enumerate()
        .filter(|(_, t)| &t.handler_type == b"soun")
        .map(|(i, _)| indices[i].total_samples)
        .sum();
    let duration_sec =
        indices[video_idx_pos].total_duration as f64 / templates[video_idx_pos].timescale.max(1) as f64;

    Ok(HybridRepairReport {
        fragments_recovered,
        video_frames,
        audio_samples,
        duration_sec,
        truncated_tail_bytes,
    })
}

// =========================================================================
// Bitstream & ISO BMFF Box Builders / Parsers
// =========================================================================

fn transform_video_payload(codec: VideoCodec, data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(data.len() + 16);
    match codec {
        VideoCodec::H264 | VideoCodec::Hevc => {
            for_each_annex_b_nalu_range(data, |s, e| {
                let nalu = &data[s..e];
                if !is_stripped_nal(codec, nalu) {
                    out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                    out.extend_from_slice(nalu);
                }
            });
        }
        VideoCodec::Av1 => {
            for_each_av1_obu_range(data, |obu_type, s, e| {
                if obu_type != 2 {
                    out.extend_from_slice(&data[s..e]);
                }
            });
            if out.is_empty() && !data.is_empty() {
                out.extend_from_slice(data);
            }
        }
    }
    Ok(out)
}

fn build_hybrid_ftyp(codec: VideoCodec) -> Vec<u8> {
    let mut body = Vec::with_capacity(32);
    body.extend_from_slice(b"mp42");
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(b"iso5");
    body.extend_from_slice(b"mp41");
    match codec {
        VideoCodec::H264 => body.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => body.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => body.extend_from_slice(b"av01"),
    }
    make_box(b"ftyp", &body)
}

fn build_video_stsd(codec: VideoCodec, width: u32, height: u32, video_cfg_box: &[u8]) -> Vec<u8> {
    let sample_tag: &[u8; 4] = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };
    let colr = build_colr_bt709();
    let pasp = build_pasp_1_1();
    let mut entry = Vec::with_capacity(78 + video_cfg_box.len() + colr.len() + pasp.len());
    entry.extend_from_slice(&[0u8; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 16]);
    entry.extend_from_slice(&(width as u16).to_be_bytes());
    entry.extend_from_slice(&(height as u16).to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    entry.extend_from_slice(&0u32.to_be_bytes());
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 32]);
    entry.extend_from_slice(&0x0018u16.to_be_bytes());
    entry.extend_from_slice(&0xFFFFu16.to_be_bytes());
    entry.extend_from_slice(video_cfg_box);
    entry.extend_from_slice(&colr);
    entry.extend_from_slice(&pasp);
    let sample_entry = make_box(sample_tag, &entry);

    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    make_full_box(b"stsd", 0, 0, &stsd_body)
}

fn build_audio_stsd(asc: &[u8], audio_bitrate_bps: u32) -> Vec<u8> {
    let esds = build_esds(asc, audio_bitrate_bps);
    let mut entry = Vec::with_capacity(28 + esds.len());
    entry.extend_from_slice(&[0u8; 6]);
    entry.extend_from_slice(&1u16.to_be_bytes());
    entry.extend_from_slice(&[0u8; 8]);
    entry.extend_from_slice(&AUDIO_CHANNELS.to_be_bytes());
    entry.extend_from_slice(&16u16.to_be_bytes());
    entry.extend_from_slice(&0u16.to_be_bytes());
    entry.extend_from_slice(&0u16.to_be_bytes());
    entry.extend_from_slice(&(AUDIO_SAMPLE_RATE << 16).to_be_bytes());
    entry.extend_from_slice(&esds);
    let sample_entry = make_box(b"mp4a", &entry);

    let mut stsd_body = Vec::with_capacity(4 + sample_entry.len());
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&sample_entry);
    make_full_box(b"stsd", 0, 0, &stsd_body)
}

fn build_empty_stbl(stsd: &[u8]) -> Vec<u8> {
    let mut stbl_body = Vec::with_capacity(stsd.len() + 64);
    stbl_body.extend_from_slice(stsd);
    stbl_body.extend_from_slice(&make_full_box(b"stts", 0, 0, &0u32.to_be_bytes()));
    stbl_body.extend_from_slice(&make_full_box(b"stsc", 0, 0, &0u32.to_be_bytes()));
    stbl_body.extend_from_slice(&make_full_box(b"stsz", 0, 0, &[0u8; 8]));
    stbl_body.extend_from_slice(&make_full_box(b"stco", 0, 0, &0u32.to_be_bytes()));
    make_box(b"stbl", &stbl_body)
}

fn build_trex(track_id: u32) -> Vec<u8> {
    let mut b = Vec::with_capacity(20);
    b.extend_from_slice(&track_id.to_be_bytes());
    b.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
    b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    b.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
    make_full_box(b"trex", 0, 0, &b)
}

fn build_init_moov(
    width: u32,
    height: u32,
    video_stsd: &[u8],
    audio_stsd: Option<&[u8]>,
    has_a1: bool,
    has_a2: bool,
    has_a3: bool,
) -> Vec<u8> {
    let three_audio = has_a1 && has_a2 && has_a3;
    let two_audio = has_a1 && has_a2 && !has_a3;
    let multi_audio = three_audio || two_audio;
    let next_tid = if has_a3 {
        5
    } else if has_a2 {
        4
    } else if has_a1 {
        3
    } else {
        2
    };

    let mut body = Vec::new();
    body.extend_from_slice(&build_mvhd(0, next_tid));

    // Video track (id=1)
    let vmhd = make_full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let mut v_minf = Vec::new();
    v_minf.extend_from_slice(&vmhd);
    v_minf.extend_from_slice(&build_dinf());
    v_minf.extend_from_slice(&build_empty_stbl(video_stsd));
    let mut v_mdia = Vec::new();
    v_mdia.extend_from_slice(&build_mdhd(MOVIE_TIMESCALE, 0));
    v_mdia.extend_from_slice(&build_hdlr(b"vide", b"VideoHandler\0"));
    v_mdia.extend_from_slice(&make_box(b"minf", &v_minf));
    let mut v_trak = Vec::new();
    v_trak.extend_from_slice(&build_tkhd(1, 0, false, width, height, 0x03, 0));
    v_trak.extend_from_slice(&make_box(b"mdia", &v_mdia));
    body.extend_from_slice(&make_box(b"trak", &v_trak));

    let mut mvex_body = Vec::new();
    mvex_body.extend_from_slice(&build_trex(1));

    if has_a1 {
        if let Some(a_stsd) = audio_stsd {
            let label: &[u8] = if three_audio {
                b"Mixed Audio\0"
            } else if two_audio {
                b"System Audio\0"
            } else {
                b"SoundHandler\0"
            };
            body.extend_from_slice(&build_empty_audio_trak(
                2,
                label,
                0x03,
                if multi_audio { 1 } else { 0 },
                a_stsd,
            ));
            mvex_body.extend_from_slice(&build_trex(2));
        }
    }
    if has_a2 {
        if let Some(a_stsd) = audio_stsd {
            let label: &[u8] = if three_audio {
                b"System Audio\0"
            } else {
                b"Microphone\0"
            };
            body.extend_from_slice(&build_empty_audio_trak(
                3,
                label,
                0x02,
                1,
                a_stsd,
            ));
            mvex_body.extend_from_slice(&build_trex(3));
        }
    }
    if has_a3 {
        if let Some(a_stsd) = audio_stsd {
            body.extend_from_slice(&build_empty_audio_trak(
                4,
                b"Microphone\0",
                0x02,
                1,
                a_stsd,
            ));
            mvex_body.extend_from_slice(&build_trex(4));
        }
    }

    body.extend_from_slice(&make_box(b"mvex", &mvex_body));
    make_box(b"moov", &body)
}

fn build_empty_audio_trak(
    track_id: u32,
    hdlr_name: &[u8],
    tkhd_flags: u32,
    alternate_group: u16,
    audio_stsd: &[u8],
) -> Vec<u8> {
    let smhd = make_full_box(b"smhd", 0, 0, &[0u8; 4]);
    let mut minf = Vec::new();
    minf.extend_from_slice(&smhd);
    minf.extend_from_slice(&build_dinf());
    minf.extend_from_slice(&build_empty_stbl(audio_stsd));
    let mut mdia = Vec::new();
    mdia.extend_from_slice(&build_mdhd(AUDIO_SAMPLE_RATE, 0));
    mdia.extend_from_slice(&build_hdlr(b"soun", hdlr_name));
    mdia.extend_from_slice(&make_box(b"minf", &minf));
    let mut trak = Vec::new();
    trak.extend_from_slice(&build_tkhd(track_id, 0, true, 0, 0, tkhd_flags, alternate_group));
    trak.extend_from_slice(&make_box(b"mdia", &mdia));
    make_box(b"trak", &trak)
}

fn build_video_traf(
    track_id: u32,
    base_decode_time: u64,
    data_offset: i32,
    samples: &[PendingVideoSample],
) -> Vec<u8> {
    let tfhd = make_full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes());
    let tfdt = make_full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());

    // trun flags: data-offset(0x1) | duration(0x100) | size(0x200) | sample-flags(0x400) = 0x701
    let mut trun_body = Vec::with_capacity(8 + samples.len() * 12);
    trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for s in samples {
        trun_body.extend_from_slice(&s.duration_90k.to_be_bytes());
        trun_body.extend_from_slice(&(s.payload.len() as u32).to_be_bytes());
        let flags = if s.is_keyframe {
            SAMPLE_FLAGS_SYNC
        } else {
            SAMPLE_FLAGS_NON_SYNC
        };
        trun_body.extend_from_slice(&flags.to_be_bytes());
    }
    let trun = make_full_box(b"trun", 0, 0x000701, &trun_body);

    let mut body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    body.extend_from_slice(&tfhd);
    body.extend_from_slice(&tfdt);
    body.extend_from_slice(&trun);
    make_box(b"traf", &body)
}

fn build_audio_traf(
    track_id: u32,
    base_decode_time: u64,
    data_offset: i32,
    samples: &[PendingAudioSample],
) -> Vec<u8> {
    let tfhd = make_full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes());
    let tfdt = make_full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());

    // trun flags: data-offset(0x1) | duration(0x100) | size(0x200) = 0x301
    let mut trun_body = Vec::with_capacity(8 + samples.len() * 8);
    trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for s in samples {
        trun_body.extend_from_slice(&s.duration_48k.to_be_bytes());
        trun_body.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    let trun = make_full_box(b"trun", 0, 0x000301, &trun_body);

    let mut body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    body.extend_from_slice(&tfhd);
    body.extend_from_slice(&tfdt);
    body.extend_from_slice(&trun);
    make_box(b"traf", &body)
}

fn build_stsc_abs(chunks: &[TrackChunkAbs]) -> Vec<u8> {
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
        b.extend_from_slice(&1u32.to_be_bytes());
    }
    make_full_box(b"stsc", 0, 0, &b)
}

fn build_co64_abs(chunks: &[TrackChunkAbs]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + chunks.len() * 8);
    b.extend_from_slice(&(chunks.len() as u32).to_be_bytes());
    for c in chunks {
        b.extend_from_slice(&c.file_offset.to_be_bytes());
    }
    make_full_box(b"co64", 0, 0, &b)
}

#[allow(clippy::too_many_arguments)]
fn build_progressive_moov(
    width: u32,
    height: u32,
    video_stsd: &[u8],
    v_index: &TrackProgressiveIndex,
    audio_stsd: Option<&[u8]>,
    a1_index: &TrackProgressiveIndex,
    a2_index: &TrackProgressiveIndex,
    a3_index: &TrackProgressiveIndex,
    chapters: Option<(&PreparedChapters, u64)>,
) -> Vec<u8> {
    let has_a1 = a1_index.total_samples > 0 && audio_stsd.is_some();
    let has_a2 = a2_index.total_samples > 0 && audio_stsd.is_some();
    let has_a3 = a3_index.total_samples > 0 && audio_stsd.is_some();
    let three_audio = has_a1 && has_a2 && has_a3;
    let two_audio = has_a1 && has_a2 && !has_a3;
    let multi_audio = three_audio || two_audio;

    let mut templates = vec![InitTrackTemplate {
        track_id: 1,
        handler_type: *b"vide",
        handler_name: b"VideoHandler\0".to_vec(),
        timescale: MOVIE_TIMESCALE,
        width,
        height,
        tkhd_flags: 0x03,
        alternate_group: 0,
        stsd_box: video_stsd.to_vec(),
    }];
    let mut idxs = vec![v_index];

    if has_a1 {
        templates.push(InitTrackTemplate {
            track_id: 2,
            handler_type: *b"soun",
            handler_name: if three_audio {
                b"Mixed Audio\0".to_vec()
            } else if two_audio {
                b"System Audio\0".to_vec()
            } else {
                b"SoundHandler\0".to_vec()
            },
            timescale: AUDIO_SAMPLE_RATE,
            width: 0,
            height: 0,
            tkhd_flags: 0x03,
            alternate_group: if multi_audio { 1 } else { 0 },
            stsd_box: audio_stsd.unwrap().to_vec(),
        });
        idxs.push(a1_index);
    }
    if has_a2 {
        templates.push(InitTrackTemplate {
            track_id: 3,
            handler_type: *b"soun",
            handler_name: if three_audio {
                b"System Audio\0".to_vec()
            } else {
                b"Microphone\0".to_vec()
            },
            timescale: AUDIO_SAMPLE_RATE,
            width: 0,
            height: 0,
            tkhd_flags: 0x02,
            alternate_group: 1,
            stsd_box: audio_stsd.unwrap().to_vec(),
        });
        idxs.push(a2_index);
    }
    if has_a3 {
        templates.push(InitTrackTemplate {
            track_id: 4,
            handler_type: *b"soun",
            handler_name: b"Microphone\0".to_vec(),
            timescale: AUDIO_SAMPLE_RATE,
            width: 0,
            height: 0,
            tkhd_flags: 0x02,
            alternate_group: 1,
            stsd_box: audio_stsd.unwrap().to_vec(),
        });
        idxs.push(a3_index);
    }

    build_progressive_moov_from_refs(&templates, &idxs, chapters)
}

fn build_progressive_moov_from_templates(
    templates: &[InitTrackTemplate],
    indices: &[TrackProgressiveIndex],
) -> Vec<u8> {
    let refs: Vec<&TrackProgressiveIndex> = indices.iter().collect();
    build_progressive_moov_from_refs(templates, &refs, None)
}

fn build_progressive_moov_from_refs(
    templates: &[InitTrackTemplate],
    indices: &[&TrackProgressiveIndex],
    chapters: Option<(&PreparedChapters, u64)>,
) -> Vec<u8> {
    let base_v_100ns = templates
        .iter()
        .enumerate()
        .find(|(_, t)| &t.handler_type == b"vide")
        .and_then(|(i, _)| indices[i].first_pts_100ns)
        .unwrap_or(0);

    let mut max_movie_dur_90k: u64 = 1;
    let mut next_tid: u32 = 1;
    for (t, idx) in templates.iter().zip(indices.iter()) {
        if idx.total_samples == 0 {
            continue;
        }
        next_tid = next_tid.max(t.track_id + 1);
        let ts = t.timescale.max(1) as u128;
        let media_90k =
            ((idx.total_duration as u128 * MOVIE_TIMESCALE as u128 + (ts - 1)) / ts) as u64;
        let start_off_90k = if &t.handler_type == b"soun" {
            let rel = idx.first_pts_100ns.unwrap_or(0).saturating_sub(base_v_100ns);
            let raw = pts_100ns_to_90k(rel);
            if raw >= 450 { raw } else { 0 }
        } else {
            0
        };
        max_movie_dur_90k = max_movie_dur_90k.max(start_off_90k.saturating_add(media_90k));
    }

    let chap_tid = if chapters.is_some() {
        let id = next_tid;
        next_tid += 1;
        Some(id)
    } else {
        None
    };

    let mut body = Vec::new();
    body.extend_from_slice(&build_mvhd(max_movie_dur_90k, next_tid));

    for (t, idx) in templates.iter().zip(indices.iter()) {
        if idx.total_samples == 0 {
            continue;
        }
        let is_audio = &t.handler_type == b"soun";
        let is_video = &t.handler_type == b"vide";
        let ts = t.timescale.max(1) as u128;
        let media_90k =
            ((idx.total_duration as u128 * MOVIE_TIMESCALE as u128 + (ts - 1)) / ts) as u64;
        let start_off_90k = if is_audio {
            let rel = idx.first_pts_100ns.unwrap_or(0).saturating_sub(base_v_100ns);
            let raw = pts_100ns_to_90k(rel);
            if raw >= 450 { raw } else { 0 }
        } else {
            0
        };
        let track_dur_90k = start_off_90k.saturating_add(media_90k).max(1);

        let mut stbl = Vec::new();
        stbl.extend_from_slice(&t.stsd_box);
        stbl.extend_from_slice(&build_stts(&idx.stts));
        if !is_audio && !idx.keyframes.is_empty() {
            stbl.extend_from_slice(&build_stss(&idx.keyframes));
        }
        stbl.extend_from_slice(&build_stsc_abs(&idx.chunks));
        stbl.extend_from_slice(&build_stsz(&idx.sizes));
        stbl.extend_from_slice(&build_co64_abs(&idx.chunks));

        let mhd = if is_audio {
            make_full_box(b"smhd", 0, 0, &[0u8; 4])
        } else {
            make_full_box(b"vmhd", 0, 1, &[0u8; 8])
        };
        let mut minf = Vec::new();
        minf.extend_from_slice(&mhd);
        minf.extend_from_slice(&build_dinf());
        minf.extend_from_slice(&make_box(b"stbl", &stbl));

        let mut mdia = Vec::new();
        mdia.extend_from_slice(&build_mdhd(t.timescale, idx.total_duration));
        mdia.extend_from_slice(&build_hdlr(&t.handler_type, &t.handler_name));
        mdia.extend_from_slice(&make_box(b"minf", &minf));

        let mut trak = Vec::new();
        trak.extend_from_slice(&build_tkhd(
            t.track_id,
            track_dur_90k,
            is_audio,
            t.width,
            t.height,
            t.tkhd_flags,
            t.alternate_group,
        ));
        if is_video {
            if let Some(ctid) = chap_tid {
                trak.extend_from_slice(&build_tref_chap(ctid));
            }
        }
        if start_off_90k > 0 {
            trak.extend_from_slice(&build_edts_delay(start_off_90k, media_90k));
        }
        trak.extend_from_slice(&make_box(b"mdia", &mdia));
        body.extend_from_slice(&make_box(b"trak", &trak));
    }

    if let (Some(ctid), Some((ch, ch_off))) = (chap_tid, chapters) {
        body.extend_from_slice(&build_chapter_trak(ctid, ch, ch_off, true));
    }

    make_box(b"moov", &body)
}

// =========================================================================
// Lightweight ISO BMFF Box Reader for Crash Recovery
// =========================================================================

fn read_box_header_at(file: &mut File, offset: u64, file_len: u64) -> Result<([u8; 4], u64), String> {
    let (kind, _hdr_len, end) = read_box_header_with_hdr_len_at(file, offset, file_len)?;
    Ok((kind, end))
}

fn read_box_header_with_hdr_len_at(
    file: &mut File,
    offset: u64,
    file_len: u64,
) -> Result<([u8; 4], u64, u64), String> {
    if offset + 8 > file_len {
        return Err("EOF reading box header".to_string());
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| format!("seek: {}", e))?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr)
        .map_err(|e| format!("read hdr: {}", e))?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
    let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (hdr_len, end) = if size32 == 1 {
        if offset + 16 > file_len {
            return Err("EOF reading extended box size".to_string());
        }
        let mut ext = [0u8; 8];
        file.read_exact(&mut ext)
            .map_err(|e| format!("read ext: {}", e))?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 {
            return Err("Invalid box size64".to_string());
        }
        (16u64, offset.saturating_add(size64))
    } else if size32 == 0 {
        (8u64, file_len)
    } else if size32 < 8 {
        return Err("Invalid box size32".to_string());
    } else {
        (8u64, offset.saturating_add(size32))
    };
    Ok((kind, hdr_len, end))
}

/// Returns `(box_kind, box_start, body_start, box_end)` for every child box in `slice`.
fn iter_child_boxes(slice: &[u8]) -> Vec<([u8; 4], usize, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= slice.len() {
        let size32 = u32::from_be_bytes([slice[pos], slice[pos + 1], slice[pos + 2], slice[pos + 3]])
            as usize;
        let kind = [slice[pos + 4], slice[pos + 5], slice[pos + 6], slice[pos + 7]];
        let (hdr_len, total_len) = if size32 == 1 {
            if pos + 16 > slice.len() {
                break;
            }
            let sz64 = u64::from_be_bytes(slice[pos + 8..pos + 16].try_into().unwrap()) as usize;
            if sz64 < 16 {
                break;
            }
            (16, sz64)
        } else if size32 == 0 {
            (8, slice.len() - pos)
        } else if size32 < 8 {
            break;
        } else {
            (8, size32)
        };
        let end = pos.saturating_add(total_len);
        if end > slice.len() {
            break;
        }
        out.push((kind, pos, pos + hdr_len, end));
        pos = end;
    }
    out
}

fn parse_init_moov_tracks(moov_box: &[u8]) -> Result<Vec<InitTrackTemplate>, String> {
    if moov_box.len() < 8 {
        return Err("moov too short".to_string());
    }
    let moov_hdr = if u32::from_be_bytes(moov_box[0..4].try_into().unwrap()) == 1 {
        16usize
    } else {
        8usize
    };
    if moov_box.len() < moov_hdr {
        return Err("moov header truncated".to_string());
    }
    let mut out = Vec::new();
    for (kind, _bstart, body_s, body_e) in iter_child_boxes(&moov_box[moov_hdr..]) {
        if &kind != b"trak" {
            continue;
        }
        let trak_body = &moov_box[moov_hdr + body_s..moov_hdr + body_e];
        let mut track_id = 0u32;
        let mut tkhd_flags = 0x03u32;
        let mut alternate_group = 0u16;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut timescale = MOVIE_TIMESCALE;
        let mut handler_type = *b"vide";
        let mut handler_name = b"Handler\0".to_vec();
        let mut stsd_box: Option<Vec<u8>> = None;

        for (ck, _cstart, cs, ce) in iter_child_boxes(trak_body) {
            let cbody = &trak_body[cs..ce];
            if &ck == b"tkhd" && cbody.len() >= 84 {
                let ver = cbody[0];
                tkhd_flags =
                    ((cbody[1] as u32) << 16) | ((cbody[2] as u32) << 8) | (cbody[3] as u32);
                let (tid_off, alt_off, w_off) = if ver == 1 { (20, 46, 88) } else { (12, 34, 76) };
                if cbody.len() >= w_off + 8 {
                    track_id =
                        u32::from_be_bytes(cbody[tid_off..tid_off + 4].try_into().unwrap());
                    alternate_group =
                        u16::from_be_bytes(cbody[alt_off..alt_off + 2].try_into().unwrap());
                    width = u32::from_be_bytes(cbody[w_off..w_off + 4].try_into().unwrap()) >> 16;
                    height =
                        u32::from_be_bytes(cbody[w_off + 4..w_off + 8].try_into().unwrap()) >> 16;
                }
            } else if &ck == b"mdia" {
                for (mk, _mstart, ms, me) in iter_child_boxes(cbody) {
                    let mbody = &cbody[ms..me];
                    if &mk == b"mdhd" && mbody.len() >= 20 {
                        let ver = mbody[0];
                        let ts_off = if ver == 1 { 20 } else { 12 };
                        if mbody.len() >= ts_off + 4 {
                            timescale =
                                u32::from_be_bytes(mbody[ts_off..ts_off + 4].try_into().unwrap());
                        }
                    } else if &mk == b"hdlr" && mbody.len() >= 24 {
                        handler_type = [mbody[8], mbody[9], mbody[10], mbody[11]];
                        let name_slice = &mbody[24..];
                        handler_name = if name_slice.is_empty() {
                            b"Handler\0".to_vec()
                        } else {
                            name_slice.to_vec()
                        };
                    } else if &mk == b"minf" {
                        for (ik, _istart, is, ie) in iter_child_boxes(mbody) {
                            if &ik == b"stbl" {
                                let stbl_body = &mbody[is..ie];
                                for (sk, s_box_start, _ss, se) in iter_child_boxes(stbl_body) {
                                    if &sk == b"stsd" {
                                        // Preserve full `stsd` box including its exact 8- or 16-byte header
                                        stsd_box = Some(stbl_body[s_box_start..se].to_vec());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if track_id > 0 {
            if let Some(stsd) = stsd_box {
                out.push(InitTrackTemplate {
                    track_id,
                    handler_type,
                    handler_name,
                    timescale: timescale.max(1),
                    width,
                    height,
                    tkhd_flags,
                    alternate_group,
                    stsd_box: stsd,
                });
            }
        }
    }
    Ok(out)
}

/// Validate and stage every `traf` in `moof_box` BEFORE mutating `indices` (atomic per-fragment
/// rollback so a partially corrupted `moof` can never leave dangling `co64` offsets past `mdat`).
/// Also parses `tfdt` to reconstruct initial audio `edts`/`elst` delays and cross-fragment gaps.
fn apply_moof_to_indices(
    moof_box: &[u8],
    moof_offset: u64,
    mdat_data_start: u64,
    mdat_end: u64,
    templates: &[InitTrackTemplate],
    indices: &mut [TrackProgressiveIndex],
) -> Result<(), String> {
    if moof_box.len() < 8 {
        return Err("moof too short".to_string());
    }
    let moof_hdr = if u32::from_be_bytes(moof_box[0..4].try_into().unwrap()) == 1 {
        16usize
    } else {
        8usize
    };
    if moof_box.len() < moof_hdr {
        return Err("moof header truncated".to_string());
    }

    struct StagedTraf {
        pos: usize,
        is_video: bool,
        tfdt: Option<u64>,
        chunk_offset: u64,
        sample_durs: Vec<u32>,
        sample_sizes: Vec<u32>,
        sample_sync: Vec<bool>,
    }

    let mut staged_list: Vec<StagedTraf> = Vec::new();

    for (kind, _bstart, bs, be) in iter_child_boxes(&moof_box[moof_hdr..]) {
        if &kind != b"traf" {
            continue;
        }
        let traf = &moof_box[moof_hdr + bs..moof_hdr + be];
        let mut track_id = 0u32;
        let mut default_dur = 0u32;
        let mut default_size = 0u32;
        let mut default_flags = 0u32;
        let mut tfdt_val: Option<u64> = None;
        let mut trun_body_opt: Option<&[u8]> = None;

        for (tk, _tstart, ts, te) in iter_child_boxes(traf) {
            let tbody = &traf[ts..te];
            if &tk == b"tfhd" && tbody.len() >= 8 {
                let flags =
                    ((tbody[1] as u32) << 16) | ((tbody[2] as u32) << 8) | (tbody[3] as u32);
                track_id = u32::from_be_bytes(tbody[4..8].try_into().unwrap());
                let mut p = 8usize;
                if (flags & 0x000001) != 0 {
                    p += 8; // base_data_offset
                }
                if (flags & 0x000002) != 0 {
                    p += 4; // sample_description_index
                }
                if (flags & 0x000008) != 0 && p + 4 <= tbody.len() {
                    default_dur = u32::from_be_bytes(tbody[p..p + 4].try_into().unwrap());
                    p += 4;
                }
                if (flags & 0x000010) != 0 && p + 4 <= tbody.len() {
                    default_size = u32::from_be_bytes(tbody[p..p + 4].try_into().unwrap());
                    p += 4;
                }
                if (flags & 0x000020) != 0 && p + 4 <= tbody.len() {
                    default_flags = u32::from_be_bytes(tbody[p..p + 4].try_into().unwrap());
                }
            } else if &tk == b"tfdt" && tbody.len() >= 8 {
                let ver = tbody[0];
                if ver == 1 && tbody.len() >= 12 {
                    tfdt_val = Some(u64::from_be_bytes(tbody[4..12].try_into().unwrap()));
                } else if ver == 0 {
                    tfdt_val = Some(u32::from_be_bytes(tbody[4..8].try_into().unwrap()) as u64);
                }
            } else if &tk == b"trun" && tbody.len() >= 8 {
                trun_body_opt = Some(tbody);
            }
        }

        let Some(pos) = templates.iter().position(|t| t.track_id == track_id) else {
            continue;
        };
        let Some(trun) = trun_body_opt else {
            continue;
        };
        let flags = ((trun[1] as u32) << 16) | ((trun[2] as u32) << 8) | (trun[3] as u32);
        let sample_count = u32::from_be_bytes(trun[4..8].try_into().unwrap()) as usize;
        if sample_count == 0 {
            continue;
        }
        let mut p = 8usize;
        let data_offset: i64 = if (flags & 0x000001) != 0 {
            if p + 4 > trun.len() {
                return Err("truncated trun data_offset".to_string());
            }
            let off = i32::from_be_bytes(trun[p..p + 4].try_into().unwrap()) as i64;
            p += 4;
            off
        } else {
            return Err("trun missing data_offset".to_string());
        };
        let first_sample_flags = if (flags & 0x000004) != 0 {
            if p + 4 > trun.len() {
                return Err("truncated trun first_sample_flags".to_string());
            }
            let f = u32::from_be_bytes(trun[p..p + 4].try_into().unwrap());
            p += 4;
            Some(f)
        } else {
            None
        };

        let chunk_offset = moof_offset
            .checked_add_signed(data_offset)
            .ok_or("Fragment data_offset underflow/overflow")?;
        if chunk_offset < mdat_data_start {
            return Err("Fragment data_offset points before mdat payload".to_string());
        }

        let has_dur = (flags & 0x000100) != 0;
        let has_size = (flags & 0x000200) != 0;
        let has_sflags = (flags & 0x000400) != 0;
        let has_cto = (flags & 0x000800) != 0;
        let per_sample_bytes = (usize::from(has_dur)
            + usize::from(has_size)
            + usize::from(has_sflags)
            + usize::from(has_cto))
            * 4;
        if per_sample_bytes > 0
            && sample_count > trun.len().saturating_sub(p) / per_sample_bytes
        {
            return Err("truncated trun sample table".to_string());
        }
        if sample_count > 1_000_000 {
            return Err("trun sample_count exceeds per-fragment sanity limit".to_string());
        }

        let is_video = &templates[pos].handler_type == b"vide";
        let mut total_chunk_bytes = 0u64;
        let mut sample_durs = Vec::with_capacity(sample_count);
        let mut sample_sizes = Vec::with_capacity(sample_count);
        let mut sample_sync = Vec::with_capacity(sample_count);

        for i in 0..sample_count {
            let dur = if has_dur {
                let v = u32::from_be_bytes(trun[p..p + 4].try_into().unwrap());
                p += 4;
                v
            } else {
                default_dur.max(1)
            };
            let sz = if has_size {
                let v = u32::from_be_bytes(trun[p..p + 4].try_into().unwrap());
                p += 4;
                v
            } else {
                default_size
            };
            let sf = if has_sflags {
                let v = u32::from_be_bytes(trun[p..p + 4].try_into().unwrap());
                p += 4;
                v
            } else if i == 0 {
                first_sample_flags.unwrap_or(default_flags)
            } else {
                default_flags
            };
            if has_cto {
                p += 4;
            }
            total_chunk_bytes = total_chunk_bytes.saturating_add(sz as u64);
            sample_durs.push(dur.max(1));
            sample_sizes.push(sz);
            sample_sync.push((sf & 0x0001_0000) == 0);
        }

        if chunk_offset.saturating_add(total_chunk_bytes) > mdat_end {
            return Err("Fragment sample payload exceeds mdat bounds".to_string());
        }

        staged_list.push(StagedTraf {
            pos,
            is_video,
            tfdt: tfdt_val,
            chunk_offset,
            sample_durs,
            sample_sizes,
            sample_sync,
        });
    }

    // Atomic commit: every traf in this moof validated cleanly, so commit all together!
    for st in staged_list {
        let idx = &mut indices[st.pos];
        let ts = templates[st.pos].timescale.max(1) as u128;
        if idx.total_samples == 0 {
            if let Some(base_dt) = st.tfdt {
                idx.first_tfdt = Some(base_dt);
                let pts_100ns = ((base_dt as u128 * 10_000_000 + ts / 2) / ts) as i64;
                idx.first_pts_100ns = Some(pts_100ns);
            }
        } else if let (Some(base_dt), Some(init_dt)) = (st.tfdt, idx.first_tfdt) {
            let expected_dt = init_dt.saturating_add(idx.total_duration);
            if base_dt > expected_dt {
                let gap = (base_dt - expected_dt).min(u32::MAX as u64) as u32;
                idx.extend_last_stts(gap);
            }
        }

        idx.chunks.push(TrackChunkAbs {
            sample_count: st.sample_sizes.len() as u32,
            file_offset: st.chunk_offset,
        });
        for i in 0..st.sample_sizes.len() {
            idx.total_samples += 1;
            if st.is_video && (idx.total_samples == 1 || st.sample_sync[i]) {
                idx.keyframes.push(idx.total_samples);
            }
            idx.sizes.push(st.sample_sizes[i]);
            idx.push_stts(st.sample_durs[i]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring_buffer::PacketBytes;

    fn sample_meta(tracks: usize) -> StreamMeta {
        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        StreamMeta {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::H264,
            video_bitrate_bps: 20_000_000,
            video_seq_header: sps_pps,
            audio_tracks: tracks,
            audio_bitrate_bps: 192_000,
            audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
        }
    }

    #[test]
    fn hybrid_mp4_clean_finalize_soft_remux_and_two_track_labels() {
        let dir = std::env::temp_dir().join("replayrs_hybrid_mp4_clean_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("live_clean.mp4");

        let meta = sample_meta(2);
        let kf_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: true,
        };
        let p_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x33, 0x44].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };
        let a_pkt = EncodedAudioPacket {
            data: PacketBytes::from([0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C].as_slice()),
            pts_100ns: 0,
            duration_100ns: 213_333,
        };

        let mut writer = HybridMp4Writer::create(&out, meta, &kf_pkt).expect("create hybrid");
        // Write 3 seconds (3 GOPs = 180 video frames + ~140 audio packets on 2 tracks)
        for f in 0..180i64 {
            let pts = ((f as u128 * 10_000_000) / 60) as i64;
            let pkt = if f % 60 == 0 { &kf_pkt } else { &p_pkt };
            writer.push_video(pkt, pts).expect("push_video");
        }
        for a in 0..140i64 {
            let pts = ((a as u128 * 1024 * 10_000_000) / 48_000) as i64;
            writer.push_audio(0, &a_pkt, pts).expect("push_audio 0");
            writer.push_audio(1, &a_pkt, pts).expect("push_audio 1");
        }

        let dur = writer.finalize().expect("finalize hybrid");
        assert!((dur - 3.0).abs() < 0.1, "Expected ~3.0s duration, got {:.3}s", dur);

        // Verify top-level box sequence is strictly [ftyp] [mdat(64-bit)] [moov]
        let mut f = File::open(&out).unwrap();
        let len = f.metadata().unwrap().len();
        let (k0, e0) = read_box_header_at(&mut f, 0, len).unwrap();
        let (k1, e1) = read_box_header_at(&mut f, e0, len).unwrap();
        let (k2, e2) = read_box_header_at(&mut f, e1, len).unwrap();
        assert_eq!(&k0, b"ftyp");
        assert_eq!(&k1, b"mdat");
        assert_eq!(&k2, b"moov");
        assert_eq!(e2, len);

        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"co64"));
        assert!(bytes.windows(b"System Audio\0".len()).any(|w| w == b"System Audio\0"));
        assert!(bytes.windows(b"Microphone\0".len()).any(|w| w == b"Microphone\0"));

        // Re-running repair on an already-finalized file must safely refuse without modifying it
        assert!(repair_hybrid_mp4(&out).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_mp4_survives_simulated_crash_and_repairs_cleanly() {
        let dir = std::env::temp_dir().join("replayrs_hybrid_mp4_crash_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("crashed_live.mp4");

        let meta = sample_meta(1);
        let kf_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: true,
        };
        let p_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x33, 0x44].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };
        let a_pkt = EncodedAudioPacket {
            data: PacketBytes::from([0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C].as_slice()),
            pts_100ns: 0,
            duration_100ns: 213_333,
        };

        {
            let mut writer = HybridMp4Writer::create(&out, meta, &kf_pkt).expect("create");
            // Push 3 full GOPs (180 frames -> first 2 GOPs = 120 frames flushed to disk when frame 120 arrives)
            for f in 0..125i64 {
                let pts = ((f as u128 * 10_000_000) / 60) as i64;
                let pkt = if f % 60 == 0 { &kf_pkt } else { &p_pkt };
                writer.push_video(pkt, pts).unwrap();
                if f % 2 == 0 {
                    writer.push_audio(0, &a_pkt, pts).unwrap();
                }
            }
            // SIMULATE SUDDEN POWER LOSS / CRASH: drop writer WITHOUT calling finalize()!
        }

        // Append 173 bytes of garbage crash debris at EOF (simulating partial interrupted fragment write)
        {
            let mut f = OpenOptions::new().append(true).open(&out).unwrap();
            f.write_all(&[0x00, 0x00, 0x99, 0x99, b'm', b'o', b'o', b'f'])
                .unwrap();
            f.write_all(&[0xDEu8; 165]).unwrap();
        }

        let report = repair_hybrid_mp4(&out).expect("repair_hybrid_mp4 must succeed");
        assert_eq!(report.fragments_recovered, 2);
        assert_eq!(report.video_frames, 120);
        assert!(report.audio_samples >= 58);
        assert!((report.duration_sec - 2.0).abs() < 0.1);
        assert_eq!(report.truncated_tail_bytes, 173);

        // Verify repaired file is now a clean progressive [ftyp][mdat64][moov] MP4
        let mut f = File::open(&out).unwrap();
        let len = f.metadata().unwrap().len();
        let (k0, e0) = read_box_header_at(&mut f, 0, len).unwrap();
        let (k1, e1) = read_box_header_at(&mut f, e0, len).unwrap();
        let (k2, e2) = read_box_header_at(&mut f, e1, len).unwrap();
        assert_eq!(&k0, b"ftyp");
        assert_eq!(&k1, b"mdat");
        assert_eq!(&k2, b"moov");
        assert_eq!(e2, len);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_mp4_repair_reconstructs_late_audio_elst_cross_fragment_gap_and_rolls_back_corrupt_moof() {
        let dir = std::env::temp_dir().join("replayrs_hybrid_mp4_tfdt_rollback_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("late_audio_corrupt_tail.mp4");

        let meta = sample_meta(2);
        let kf_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: true,
        };
        let p_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x33, 0x44].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };
        let sps_only_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };
        let a_pkt = EncodedAudioPacket {
            data: PacketBytes::from([0x21u8, 0x10, 0x04, 0x60, 0x8C, 0x1C].as_slice()),
            pts_100ns: 0,
            duration_100ns: 213_333,
        };

        let mut last_moof_offset = 0u64;
        {
            let mut writer = HybridMp4Writer::create(&out, meta, &kf_pkt).expect("create");
            // Parameter-set-only packet must be skipped cleanly without aborting recording
            writer.push_video(&sps_only_pkt, 1000).expect("skip sps-only");

            // Push 3 full GOPs (180 frames -> 3 fragments flushed when frame 180 arrives):
            // - Track 1 audio starts at t=0s, then has a 600ms gap right across GOP 1->2 boundary!
            // - Track 2 audio starts 500ms late (t=0.500s -> elst delay = 45,000 @ 90kHz)
            for f in 0..181i64 {
                let pts = ((f as u128 * 10_000_000) / 60) as i64;
                if f == 180 {
                    // Snapshot file offset right before fragment 3 is flushed by keyframe f=180
                    last_moof_offset = writer.current_pos;
                }
                let pkt = if f % 60 == 0 { &kf_pkt } else { &p_pkt };
                writer.push_video(pkt, pts).unwrap();

                if f < 60 && f % 2 == 0 {
                    writer.push_audio(0, &a_pkt, pts).unwrap();
                } else if f >= 96 && f < 180 && f % 2 == 0 {
                    // 600ms gap across GOP 1->2 boundary (f=60..96)
                    writer.push_audio(0, &a_pkt, pts).unwrap();
                }
                if f >= 30 && f < 180 && f % 2 == 0 {
                    // Track 2 starts at t = 0.500s
                    writer.push_audio(1, &a_pkt, pts).unwrap();
                }
            }
            // Drop without finalize -> 3 flushed fragments on disk
        }

        // Corrupt the 2nd traf's trun data_offset inside fragment 3 so traf 1 (video) is valid
        // while traf 2 (audio) points out of bounds -> atomic rollback MUST discard fragment 3
        // completely (including its video!) rather than leaving dangling co64 offsets!
        let mut raw = std::fs::read(&out).unwrap();
        let frag3_start = last_moof_offset as usize;
        // Locate the second "trun" inside fragment 3's moof and poison its data_offset to 0x7FFF0000
        let trun_positions: Vec<usize> = raw[frag3_start..]
            .windows(4)
            .enumerate()
            .filter_map(|(i, w)| if w == b"trun" { Some(frag3_start + i) } else { None })
            .collect();
        assert!(trun_positions.len() >= 2, "Expected >=2 trun boxes in fragment 3");
        let bad_trun = trun_positions[1];
        // trun layout: [type:4][ver+flags:4][sample_count:4][data_offset:4]
        raw[bad_trun + 12..bad_trun + 16].copy_from_slice(&0x7FFF_0000u32.to_be_bytes());
        std::fs::write(&out, &raw).unwrap();

        let rep = repair_hybrid_mp4(&out).expect("repair must succeed via atomic rollback");
        assert_eq!(
            rep.fragments_recovered, 2,
            "Fragment 3 with corrupt traf 2 must be rolled back atomically"
        );
        assert_eq!(
            rep.video_frames, 120,
            "Video frames from rolled-back fragment 3 must NOT leak into repaired moov"
        );

        // Verify repaired MP4 parses cleanly with mp4_trim (which validates every sample offset <= file_len!)
        // and verify Track 2 reconstructed ~500ms elst empty-edit delay from tfdt!
        let summary = crate::mp4_trim::inspect_mp4_summary(&out).expect("repaired mp4 must parse cleanly");
        assert_eq!(summary.video_frames, 120);
        assert_eq!(summary.audio_tracks, 2);

        let repaired_bytes = std::fs::read(&out).unwrap();
        assert!(
            repaired_bytes.windows(4).any(|w| w == b"elst"),
            "Repaired 2-track MP4 must reconstruct elst box for 500ms-late Track 2 from tfdt"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_mp4_preserves_video_vfr_gap_after_safety_flush() {
        let dir = std::env::temp_dir().join("replayrs_hybrid_mp4_safety_flush_gap_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out_clean = dir.join("clean.mp4");
        let out_crash = dir.join("crash.mp4");

        let meta = sample_meta(0);
        let kf_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: true,
        };
        let p_pkt = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x33, 0x44].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };

        // 1. Clean finalize path: 240 frames without a second keyframe triggers the 4s safety flush,
        //    followed immediately by a 500 ms VFR keepalive gap and 60 more frames -> expected total ~5.50 s.
        let mut writer = HybridMp4Writer::create(&out_clean, meta.clone(), &kf_pkt).expect("create");
        for f in 0..240i64 {
            let pts = ((f as u128 * 10_000_000) / 60) as i64;
            let pkt = if f == 0 { &kf_pkt } else { &p_pkt };
            writer.push_video(pkt, pts).unwrap();
        }
        // pending_v is now empty due to 4s (240-frame) safety flush!
        assert!(writer.pending_v.is_empty());
        let gap_base_pts = ((239u128 * 10_000_000) / 60) as i64 + 5_000_000; // +500 ms VFR gap
        for f in 0..60i64 {
            let pts = gap_base_pts + ((f as u128 * 10_000_000) / 60) as i64;
            writer.push_video(&p_pkt, pts).unwrap();
        }
        let dur_clean = writer.finalize().expect("finalize");
        assert!(
            (dur_clean - 5.4833).abs() < 0.05,
            "Expected ~5.48s including post-safety-flush 500ms VFR gap, got {:.4}s",
            dur_clean
        );

        // 2. Crash repair path must ALSO reconstruct the same 500 ms gap from next fragment's tfdt!
        {
            let mut w = HybridMp4Writer::create(&out_crash, meta, &kf_pkt).expect("create crash");
            for f in 0..240i64 {
                let pts = ((f as u128 * 10_000_000) / 60) as i64;
                let pkt = if f == 0 { &kf_pkt } else { &p_pkt };
                w.push_video(pkt, pts).unwrap();
            }
            for f in 0..60i64 {
                let pts = gap_base_pts + ((f as u128 * 10_000_000) / 60) as i64;
                w.push_video(&p_pkt, pts).unwrap();
            }
            w.flush_fragment().unwrap();
            // Drop without finalize to simulate crash
        }
        let rep = repair_hybrid_mp4(&out_crash).expect("repair");
        assert_eq!(rep.video_frames, 300);
        assert!(
            (rep.duration_sec - 5.4833).abs() < 0.05,
            "Expected repaired duration ~5.48s from tfdt gap, got {:.4}s",
            rep.duration_sec
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hybrid_mp4_embeds_quicktime_chapters_in_soft_remux() {
        let dir = std::env::temp_dir().join("replayrs_hybrid_chapters");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("live_chapters.mp4");

        let meta = sample_meta(0);
        let kf = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: true,
        };
        let pf = EncodedVideoPacket {
            data: PacketBytes::from([0, 0, 0, 1, 0x41, 0x9A, 0x33, 0x44].as_slice()),
            pts_100ns: 0,
            duration_100ns: 166_667,
            is_keyframe: false,
        };

        let mut writer = HybridMp4Writer::create(&out, meta, &kf).expect("create");
        for f in 0..120i64 {
            let pts = ((f as u128 * 10_000_000) / 60) as i64;
            writer
                .push_video(if f % 60 == 0 { &kf } else { &pf }, pts)
                .unwrap();
        }
        writer.push_bookmark(5_000_000, "Boss Phase 2".to_string());
        writer.push_bookmark(15_000_000, "GG! 勝利".to_string());
        let dur = writer.finalize().expect("finalize");
        assert!((dur - 2.0).abs() < 0.05);

        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.windows(4).any(|w| w == b"tref"));
        assert!(bytes.windows(4).any(|w| w == b"chap"));
        assert!(bytes.windows(4).any(|w| w == b"gmhd"));
        assert!(bytes.windows(b"Boss Phase 2".len()).any(|w| w == b"Boss Phase 2"));
        assert!(bytes
            .windows("GG! 勝利".as_bytes().len())
            .any(|w| w == "GG! 勝利".as_bytes()));

        let sum = crate::mp4_trim::inspect_mp4_summary(&out).expect("inspect hybrid chapters");
        assert_eq!(sum.video_frames, 120);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

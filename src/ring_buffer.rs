use crate::config::VideoCodec;
pub use replayrs_core::{PacketBytes, SlabPool, SlabStats, DEFAULT_SLAB_BYTES};
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkEvent {
    pub pts_100ns: i64,
    pub label: String,
}

#[derive(Debug, Clone)]
pub enum LivePacket {
    Video(EncodedVideoPacket),
    Audio { track: usize, pkt: EncodedAudioPacket },
    Bookmark(BookmarkEvent),
}

#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub data: PacketBytes,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: PacketBytes,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
}

#[derive(Debug, Clone)]
pub struct StreamMeta {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub video_bitrate_bps: u32,
    pub video_seq_header: Vec<u8>,
    pub audio_tracks: usize, // 0, 1, 2, or 3
    pub audio_bitrate_bps: u32,
    pub audio_user_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub meta: StreamMeta,
    pub video: Vec<EncodedVideoPacket>,
    pub audio_track1: Vec<EncodedAudioPacket>,
    pub audio_track2: Vec<EncodedAudioPacket>,
    pub audio_track3: Vec<EncodedAudioPacket>,
    pub bookmarks: Vec<BookmarkEvent>,
}

#[derive(Debug, Clone, Default)]
pub struct BufferStats {
    pub buffered_seconds: f64,
    pub ram_bytes: usize,
    #[allow(dead_code)]
    pub video_packets: usize,
    pub encoded_frames_total: u64,
    pub dropped_frames_total: u64,
}

pub struct ReplayRingBuffer {
    pub meta: StreamMeta,
    max_duration_100ns: i64,
    video: VecDeque<EncodedVideoPacket>,
    /// Monotonic queue of keyframe PTS values so trimming is O(1) amortized instead of scanning
    /// every frame in the oldest GOP on every push_video!
    keyframe_pts: VecDeque<i64>,
    audio1: VecDeque<EncodedAudioPacket>,
    audio2: VecDeque<EncodedAudioPacket>,
    audio3: VecDeque<EncodedAudioPacket>,
    bookmarks: VecDeque<BookmarkEvent>,
    slab_pool: SlabPool,
    ram_bytes: usize,
    live_tap: Option<SyncSender<LivePacket>>,
    pub encoded_frames_total: u64,
    pub dropped_frames_total: u64,
}

impl ReplayRingBuffer {
    pub fn new(meta: StreamMeta, replay_duration_sec: u32, gop_sec: u32) -> Self {
        Self::with_slab_chunk_size(meta, replay_duration_sec, gop_sec, DEFAULT_SLAB_BYTES)
    }

    pub fn with_slab_chunk_size(
        meta: StreamMeta,
        replay_duration_sec: u32,
        gop_sec: u32,
        slab_chunk_bytes: usize,
    ) -> Self {
        let keep_sec = (replay_duration_sec + gop_sec.max(2) + 2) as i64;
        let v_cap = ((keep_sec as usize) * (meta.fps.max(15) as usize)).min(65536);
        let a1_cap = if meta.audio_tracks >= 1 {
            ((keep_sec as usize) * 48).min(32768)
        } else {
            0
        };
        let a2_cap = if meta.audio_tracks >= 2 {
            ((keep_sec as usize) * 48).min(32768)
        } else {
            0
        };
        let a3_cap = if meta.audio_tracks >= 3 {
            ((keep_sec as usize) * 48).min(32768)
        } else {
            0
        };
        let kf_cap = ((keep_sec as usize) / (gop_sec.max(1) as usize) + 8).min(1024);
        Self {
            meta,
            max_duration_100ns: keep_sec * 10_000_000,
            video: VecDeque::with_capacity(v_cap),
            keyframe_pts: VecDeque::with_capacity(kf_cap),
            audio1: VecDeque::with_capacity(a1_cap),
            audio2: VecDeque::with_capacity(a2_cap),
            audio3: VecDeque::with_capacity(a3_cap),
            bookmarks: VecDeque::new(),
            slab_pool: SlabPool::new(slab_chunk_bytes),
            ram_bytes: 0,
            live_tap: None,
            encoded_frames_total: 0,
            dropped_frames_total: 0,
        }
    }

    #[allow(dead_code)]
    pub fn slab_stats(&self) -> SlabStats {
        self.slab_pool.stats()
    }

    pub fn set_live_tap(&mut self, tap: Option<SyncSender<LivePacket>>) {
        self.live_tap = tap;
    }

    pub fn update_video_seq_header(&mut self, hdr: Vec<u8>) {
        if !hdr.is_empty() {
            self.meta.video_seq_header = hdr;
        }
    }

    pub fn update_audio_user_data(&mut self, ud: Vec<u8>) {
        if !ud.is_empty() && self.meta.audio_user_data.is_empty() {
            self.meta.audio_user_data = ud;
        }
    }

    pub fn clear(&mut self) {
        self.video.clear();
        self.keyframe_pts.clear();
        self.audio1.clear();
        self.audio2.clear();
        self.audio3.clear();
        self.bookmarks.clear();
        self.slab_pool.clear();
        self.ram_bytes = 0;
    }

    /// Record a timeline bookmark marker at the latest buffered video PTS (or `fallback_pts_100ns`).
    /// Forwarded immediately to any active live Hybrid MP4 recording as well.
    pub fn push_bookmark(&mut self, label: String, fallback_pts_100ns: i64) -> BookmarkEvent {
        let pts = self
            .video
            .back()
            .map(|v| v.pts_100ns)
            .unwrap_or(fallback_pts_100ns.max(0));
        let clean_label = if label.trim().is_empty() {
            format!("Bookmark {}", self.bookmarks.len() + 1)
        } else {
            label.trim().chars().take(64).collect()
        };
        let ev = BookmarkEvent {
            pts_100ns: pts,
            label: clean_label,
        };
        if let Some(ref tap) = self.live_tap {
            let _ = tap.try_send(LivePacket::Bookmark(ev.clone()));
        }
        while self.bookmarks.len() >= 512 {
            self.bookmarks.pop_front();
        }
        self.bookmarks.push_back(ev.clone());
        ev
    }

    /// Zero-per-packet-malloc hot path: copies encoded video bytes directly into the fixed-size
    /// reusable `Arc<SlabChunk>` ring slab before pushing into the ring buffer and live tap.
    pub fn push_video_slice(
        &mut self,
        bytes: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
        is_keyframe: bool,
    ) {
        let data = self.slab_pool.alloc_copy(bytes);
        self.push_video(EncodedVideoPacket {
            data,
            pts_100ns,
            duration_100ns,
            is_keyframe,
        });
    }

    /// Zero-per-packet-malloc hot path: copies encoded audio bytes directly into the fixed-size
    /// reusable `Arc<SlabChunk>` ring slab before pushing into the audio queue and live tap.
    pub fn push_audio_slice(
        &mut self,
        track_idx: usize,
        bytes: &[u8],
        pts_100ns: i64,
        duration_100ns: i64,
    ) {
        let data = self.slab_pool.alloc_copy(bytes);
        self.push_audio(
            track_idx,
            EncodedAudioPacket {
                data,
                pts_100ns,
                duration_100ns,
            },
        );
    }

    pub fn push_video(&mut self, pkt: EncodedVideoPacket) {
        if let Some(ref tap) = self.live_tap {
            let _ = tap.try_send(LivePacket::Video(pkt.clone()));
        }
        self.ram_bytes += pkt.data.len();
        self.encoded_frames_total += 1;
        let latest_pts = pkt.pts_100ns;
        if pkt.is_keyframe {
            self.keyframe_pts.push_back(latest_pts);
        }
        self.video.push_back(pkt);
        self.trim_video_and_audio(latest_pts);
    }

    pub fn push_audio(&mut self, track_idx: usize, pkt: EncodedAudioPacket) {
        if let Some(ref tap) = self.live_tap {
            let _ = tap.try_send(LivePacket::Audio {
                track: track_idx,
                pkt: pkt.clone(),
            });
        }
        let latest_pts = pkt.pts_100ns;
        self.ram_bytes += pkt.data.len();
        match track_idx {
            0 => self.audio1.push_back(pkt),
            1 => self.audio2.push_back(pkt),
            _ => self.audio3.push_back(pkt),
        }
        // Always bound audio queues even if video temporarily stalls (e.g., UAC/sleep/window closed)
        let audio_hard_cutoff = latest_pts - (self.max_duration_100ns + 20_000_000);
        self.trim_audio_queues(audio_hard_cutoff);
    }

    fn trim_video_and_audio(&mut self, latest_pts: i64) {
        let cutoff = latest_pts - self.max_duration_100ns;

        // O(1) amortized GOP trim: keep popping oldest keyframe as long as the NEXT keyframe is also <= cutoff.
        let mut target_front_pts: Option<i64> = None;
        while self.keyframe_pts.len() >= 2 && self.keyframe_pts[1] <= cutoff {
            self.keyframe_pts.pop_front();
            target_front_pts = self.keyframe_pts.front().copied();
        }
        // Also if front video frames precede the first keyframe and that keyframe <= cutoff, drop leading orphans
        if target_front_pts.is_none() {
            if let (Some(&first_kf), Some(front_v)) = (self.keyframe_pts.front(), self.video.front()) {
                if first_kf <= cutoff && front_v.pts_100ns < first_kf {
                    target_front_pts = Some(first_kf);
                }
            }
        }

        let mut popped_any = false;
        if let Some(keep_pts) = target_front_pts {
            while let Some(front) = self.video.front() {
                if front.pts_100ns < keep_pts {
                    if let Some(old) = self.video.pop_front() {
                        self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                        popped_any = true;
                    }
                } else {
                    break;
                }
            }
        } else {
            // Defensive hard cap if an encoder ever fails to emit keyframes for an extended period
            let hard_cutoff = latest_pts - (self.max_duration_100ns + 300_000_000);
            while let Some(front) = self.video.front() {
                if front.pts_100ns < hard_cutoff {
                    if let Some(old) = self.video.pop_front() {
                        self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                        if old.is_keyframe {
                            if let Some(&kf) = self.keyframe_pts.front() {
                                if kf <= old.pts_100ns {
                                    self.keyframe_pts.pop_front();
                                }
                            }
                        }
                        popped_any = true;
                    }
                } else {
                    break;
                }
            }
        }

        // Defensive RAM byte ceiling guard: 768 MiB on 32-bit x86 (address-space safety) and
        // 3 GiB on 64-bit (prevents unbounded RAM spikes under Quality/VBR high-motion scenes).
        #[cfg(target_pointer_width = "32")]
        const MAX_RING_BYTES: usize = 768 * 1024 * 1024;
        #[cfg(not(target_pointer_width = "32"))]
        const MAX_RING_BYTES: usize = 3 * 1024 * 1024 * 1024;

        while self.ram_bytes > MAX_RING_BYTES && self.keyframe_pts.len() >= 2 {
            self.keyframe_pts.pop_front();
            if let Some(&keep_pts) = self.keyframe_pts.front() {
                while let Some(front) = self.video.front() {
                    if front.pts_100ns < keep_pts {
                        if let Some(old) = self.video.pop_front() {
                            self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                            popped_any = true;
                        }
                    } else {
                        break;
                    }
                }
            }
        }

        if popped_any {
            let audio_cutoff = self
                .video
                .front()
                .map(|v| v.pts_100ns - 2_000_000)
                .unwrap_or(cutoff);
            self.trim_audio_queues(audio_cutoff);
            self.slab_pool.reclaim_idle();
        }
    }

    fn trim_audio_queues(&mut self, audio_cutoff: i64) {
        while let Some(front) = self.audio1.front() {
            if front.pts_100ns < audio_cutoff {
                if let Some(old) = self.audio1.pop_front() {
                    self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }
        while let Some(front) = self.audio2.front() {
            if front.pts_100ns < audio_cutoff {
                if let Some(old) = self.audio2.pop_front() {
                    self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }
        while let Some(front) = self.audio3.front() {
            if front.pts_100ns < audio_cutoff {
                if let Some(old) = self.audio3.pop_front() {
                    self.ram_bytes = self.ram_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }
        while let Some(front) = self.bookmarks.front() {
            if front.pts_100ns < audio_cutoff {
                self.bookmarks.pop_front();
            } else {
                break;
            }
        }
    }

    /// O(log N) search + zero-copy `PacketBytes` (`Arc<SlabChunk>`) refcount snapshot (fast even for 600s / 36,000-frame buffers).
    pub fn snapshot(&self, target_duration_sec: u32) -> Option<ReplaySnapshot> {
        let latest_pts = self.video.back()?.pts_100ns;
        let target_start = latest_pts - (target_duration_sec as i64) * 10_000_000;

        // Binary search to first packet with pts > target_start, then walk backward to find latest keyframe <= target_start
        let split = self.video.partition_point(|v| v.pts_100ns <= target_start);
        let mut start_idx = (0..split).rev().find(|&i| self.video[i].is_keyframe);
        if start_idx.is_none() {
            // Fallback to first available keyframe anywhere in buffer
            start_idx = (split..self.video.len()).find(|&i| self.video[i].is_keyframe);
        }

        let start_idx = start_idx?;
        let base_pts = self.video[start_idx].pts_100ns;

        let mut video_out = Vec::with_capacity(self.video.len() - start_idx);
        for v in self.video.iter().skip(start_idx) {
            video_out.push(EncodedVideoPacket {
                data: v.data.clone(),
                pts_100ns: (v.pts_100ns - base_pts).max(0),
                duration_100ns: v.duration_100ns,
                is_keyframe: v.is_keyframe,
            });
        }

        // Cover up to 600ms past last video packet so 500ms idle-VFR keepalive never truncates trailing audio
        let end_audio_pts = latest_pts + 6_000_000;
        let a1_start = self.audio1.partition_point(|a| a.pts_100ns < base_pts);
        let a1_end = self.audio1.partition_point(|a| a.pts_100ns <= end_audio_pts);
        let audio1_out: Vec<EncodedAudioPacket> = self
            .audio1
            .iter()
            .skip(a1_start)
            .take(a1_end.saturating_sub(a1_start))
            .map(|a| EncodedAudioPacket {
                data: a.data.clone(),
                pts_100ns: (a.pts_100ns - base_pts).max(0),
                duration_100ns: a.duration_100ns,
            })
            .collect();

        let a2_start = self.audio2.partition_point(|a| a.pts_100ns < base_pts);
        let a2_end = self.audio2.partition_point(|a| a.pts_100ns <= end_audio_pts);
        let audio2_out: Vec<EncodedAudioPacket> = self
            .audio2
            .iter()
            .skip(a2_start)
            .take(a2_end.saturating_sub(a2_start))
            .map(|a| EncodedAudioPacket {
                data: a.data.clone(),
                pts_100ns: (a.pts_100ns - base_pts).max(0),
                duration_100ns: a.duration_100ns,
            })
            .collect();

        let a3_start = self.audio3.partition_point(|a| a.pts_100ns < base_pts);
        let a3_end = self.audio3.partition_point(|a| a.pts_100ns <= end_audio_pts);
        let audio3_out: Vec<EncodedAudioPacket> = self
            .audio3
            .iter()
            .skip(a3_start)
            .take(a3_end.saturating_sub(a3_start))
            .map(|a| EncodedAudioPacket {
                data: a.data.clone(),
                pts_100ns: (a.pts_100ns - base_pts).max(0),
                duration_100ns: a.duration_100ns,
            })
            .collect();

        let bookmarks_out: Vec<BookmarkEvent> = self
            .bookmarks
            .iter()
            .filter(|b| b.pts_100ns >= base_pts && b.pts_100ns <= end_audio_pts)
            .map(|b| BookmarkEvent {
                pts_100ns: (b.pts_100ns - base_pts).max(0),
                label: b.label.clone(),
            })
            .collect();

        Some(ReplaySnapshot {
            meta: self.meta.clone(),
            video: video_out,
            audio_track1: audio1_out,
            audio_track2: audio2_out,
            audio_track3: audio3_out,
            bookmarks: bookmarks_out,
        })
    }

    pub fn stats(&self) -> BufferStats {
        let buffered_seconds = match (self.video.front(), self.video.back()) {
            (Some(f), Some(b)) if b.pts_100ns >= f.pts_100ns => {
                (b.pts_100ns - f.pts_100ns) as f64 / 10_000_000.0
            }
            _ => 0.0,
        };
        BufferStats {
            buffered_seconds,
            ram_bytes: self.ram_bytes,
            video_packets: self.video.len(),
            encoded_frames_total: self.encoded_frames_total,
            dropped_frames_total: self.dropped_frames_total,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta() -> StreamMeta {
        StreamMeta {
            width: 1920,
            height: 1080,
            fps: 60,
            codec: VideoCodec::Hevc,
            video_bitrate_bps: 20_000_000,
            video_seq_header: Vec::new(),
            audio_tracks: 1,
            audio_bitrate_bps: 192_000,
            audio_user_data: Vec::new(),
        }
    }

    #[test]
    fn zero_copy_snapshot_and_audio_bound() {
        let mut rb = ReplayRingBuffer::new(test_meta(), 5, 1);
        for i in 0..5000i64 {
            rb.push_audio_slice(0, &[1u8; 256], i * 200_000, 200_000);
        }
        assert!(rb.ram_bytes < 512 * 1024, "Audio queue should stay bounded");

        rb.clear();
        let payload = PacketBytes::from(vec![0xAAu8; 4096]);
        let ptr_before = payload.as_ptr();
        rb.push_video(EncodedVideoPacket {
            data: payload,
            pts_100ns: 10_000_000,
            duration_100ns: 166_667,
            is_keyframe: true,
        });
        let snap = rb.snapshot(5).expect("snapshot");
        assert_eq!(snap.video.len(), 1);
        assert_eq!(snap.video[0].data.as_ptr(), ptr_before, "Zero-copy ptr mismatch");
        assert_eq!(snap.video[0].pts_100ns, 0);

        // Verify O(1) GOP trimming retains exact IDR boundary and bounds RAM over 30s on 5s buffer
        rb.clear();
        for f in 0..1800i64 {
            rb.push_video_slice(&[0x22u8; 256], f * 166_667, 166_667, f % 60 == 0);
        }
        assert!(rb.video.front().unwrap().is_keyframe, "Trimmed front must remain a keyframe");
        assert!(rb.video.len() <= 660, "Expected bounded GOP window, got {}", rb.video.len());
        let snap2 = rb.snapshot(5).expect("snap2");
        assert!(snap2.video[0].is_keyframe);
        assert!(snap2.video.len() >= 300);

        // Hard cap guard when encoder omits keyframes for 120s on a 5s buffer
        rb.clear();
        for i in 0..7200i64 {
            rb.push_video_slice(&[0x11u8; 512], i * 166_667, 166_667, false);
        }
        assert!(
            rb.video.len() < 2600,
            "Video queue must remain bounded even without keyframes, got {}",
            rb.video.len()
        );
    }

    #[test]
    fn chunked_slab_ring_cuts_allocations_and_recycles_cleanly() {
        // 64 KiB slabs: 2,400 frames * 1 KiB = 2.4 MiB streamed through a 5s (~600 frame = 600 KiB) ring
        let mut rb = ReplayRingBuffer::with_slab_chunk_size(test_meta(), 5, 1, 64 * 1024);
        for f in 0..2400i64 {
            let pat = [(f & 0xFF) as u8; 1024];
            rb.push_video_slice(&pat, f * 166_667, 166_667, f % 60 == 0);
            if f % 2 == 0 {
                rb.push_audio_slice(0, &[(f & 0x7F) as u8; 256], f * 166_667, 213_333);
            }
        }
        let st = rb.slab_stats();
        // 3,600 packets pushed -> should allocate <= ~16 slabs (>99.5% allocation reduction!) and recycle heavily
        assert!(
            st.total_chunks_allocated <= 20,
            "Expected >99% heap allocation reduction vs 3600 packets, got {:?}",
            st
        );
        assert!(
            st.total_chunks_recycled >= 20,
            "Expected active slab recycling across ring wraparound, got {:?}",
            st
        );
        // Zero-copy snapshot pointers must match ring buffer slab pointers directly
        let snap = rb.snapshot(5).expect("slab snapshot");
        assert!(snap.video[0].data.is_slab_backed());
        assert!(snap.video.len() >= 300);
        // Verify data integrity after heavy recycling
        for pkt in &snap.video {
            let first = pkt.data[0];
            assert!(pkt.data.iter().all(|&b| b == first));
        }
    }

    #[test]
    fn bookmark_rebasing_and_pruning_in_ring_buffer() {
        let mut rb = ReplayRingBuffer::new(test_meta(), 5, 1);
        for f in 0..900i64 {
            let pts = f * 166_667;
            rb.push_video_slice(&[0x33u8; 64], pts, 166_667, f % 60 == 0);
            if f == 30 {
                // Early bookmark (~0.5s) -> must be pruned when ring wraps past 15s
                rb.push_bookmark("Old Early".to_string(), pts);
            } else if f == 720 {
                // Recent bookmark (12.0s) -> must survive in 5s snapshot (~10s..15s)
                rb.push_bookmark("Clutch".to_string(), pts);
            }
        }
        let snap = rb.snapshot(5).expect("snapshot");
        assert_eq!(snap.bookmarks.len(), 1, "Only in-window bookmark must remain");
        assert_eq!(snap.bookmarks[0].label, "Clutch");
        assert!(
            snap.bookmarks[0].pts_100ns >= 29_000_000 && snap.bookmarks[0].pts_100ns <= 31_000_000,
            "Rebased bookmark PTS (12.0s relative to 9.0s keyframe) should be ~3.0s, got {}",
            snap.bookmarks[0].pts_100ns
        );
    }
}

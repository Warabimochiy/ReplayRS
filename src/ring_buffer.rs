use crate::config::VideoCodec;
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum LivePacket {
    Video(EncodedVideoPacket),
    Audio { track: usize, pkt: EncodedAudioPacket },
}

#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub data: Arc<[u8]>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub data: Arc<[u8]>,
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
    pub audio_tracks: usize, // 0, 1, or 2
    pub audio_bitrate_bps: u32,
    pub audio_user_data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub meta: StreamMeta,
    pub video: Vec<EncodedVideoPacket>,
    pub audio_track1: Vec<EncodedAudioPacket>,
    pub audio_track2: Vec<EncodedAudioPacket>,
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
    ram_bytes: usize,
    live_tap: Option<SyncSender<LivePacket>>,
    pub encoded_frames_total: u64,
    pub dropped_frames_total: u64,
}

impl ReplayRingBuffer {
    pub fn new(meta: StreamMeta, replay_duration_sec: u32, gop_sec: u32) -> Self {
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
        let kf_cap = ((keep_sec as usize) / (gop_sec.max(1) as usize) + 8).min(1024);
        Self {
            meta,
            max_duration_100ns: keep_sec * 10_000_000,
            video: VecDeque::with_capacity(v_cap),
            keyframe_pts: VecDeque::with_capacity(kf_cap),
            audio1: VecDeque::with_capacity(a1_cap),
            audio2: VecDeque::with_capacity(a2_cap),
            ram_bytes: 0,
            live_tap: None,
            encoded_frames_total: 0,
            dropped_frames_total: 0,
        }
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
        self.ram_bytes = 0;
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
        if track_idx == 0 {
            self.audio1.push_back(pkt);
        } else {
            self.audio2.push_back(pkt);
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

        // On 32-bit x86 builds, enforce a defensive 768 MB virtual-memory ceiling so long high-bitrate
        // buffers gracefully trim oldest GOPs instead of risking address-space exhaustion.
        #[cfg(target_pointer_width = "32")]
        {
            const MAX_RING_BYTES_32BIT: usize = 768 * 1024 * 1024;
            while self.ram_bytes > MAX_RING_BYTES_32BIT && self.keyframe_pts.len() >= 2 {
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
        }

        if popped_any {
            let audio_cutoff = self
                .video
                .front()
                .map(|v| v.pts_100ns - 2_000_000)
                .unwrap_or(cutoff);
            self.trim_audio_queues(audio_cutoff);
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
    }

    /// O(log N) search + zero-copy `Arc<[u8]>` refcount snapshot (fast even for 600s / 36,000-frame buffers).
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
                data: Arc::clone(&v.data),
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
                data: Arc::clone(&a.data),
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
                data: Arc::clone(&a.data),
                pts_100ns: (a.pts_100ns - base_pts).max(0),
                duration_100ns: a.duration_100ns,
            })
            .collect();

        Some(ReplaySnapshot {
            meta: self.meta.clone(),
            video: video_out,
            audio_track1: audio1_out,
            audio_track2: audio2_out,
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
            rb.push_audio(
                0,
                EncodedAudioPacket {
                    data: Arc::from([1u8; 256]),
                    pts_100ns: i * 200_000,
                    duration_100ns: 200_000,
                },
            );
        }
        assert!(rb.ram_bytes < 512 * 1024, "Audio queue should stay bounded");

        rb.clear();
        let payload: Arc<[u8]> = Arc::from(vec![0xAAu8; 4096]);
        let ptr_before = payload.as_ptr();
        rb.push_video(EncodedVideoPacket {
            data: payload,
            pts_100ns: 10_000_000,
            duration_100ns: 166_667,
            is_keyframe: true,
        });
        let snap = rb.snapshot(5).expect("snapshot");
        assert_eq!(snap.video.len(), 1);
        assert_eq!(snap.video[0].data.as_ptr(), ptr_before, "Zero-copy Arc ptr mismatch");
        assert_eq!(snap.video[0].pts_100ns, 0);

        // Verify O(1) GOP trimming retains exact IDR boundary and bounds RAM over 30s on 5s buffer
        rb.clear();
        for f in 0..1800i64 {
            rb.push_video(EncodedVideoPacket {
                data: Arc::from([0x22u8; 256]),
                pts_100ns: f * 166_667,
                duration_100ns: 166_667,
                is_keyframe: f % 60 == 0,
            });
        }
        assert!(rb.video.front().unwrap().is_keyframe, "Trimmed front must remain a keyframe");
        assert!(rb.video.len() <= 660, "Expected bounded GOP window, got {}", rb.video.len());
        let snap2 = rb.snapshot(5).expect("snap2");
        assert!(snap2.video[0].is_keyframe);
        assert!(snap2.video.len() >= 300);

        // Hard cap guard when encoder omits keyframes for 120s on a 5s buffer
        rb.clear();
        for i in 0..7200i64 {
            rb.push_video(EncodedVideoPacket {
                data: Arc::from([0x11u8; 512]),
                pts_100ns: i * 166_667,
                duration_100ns: 166_667,
                is_keyframe: false,
            });
        }
        assert!(
            rb.video.len() < 2600,
            "Video queue must remain bounded even without keyframes, got {}",
            rb.video.len()
        );
    }
}

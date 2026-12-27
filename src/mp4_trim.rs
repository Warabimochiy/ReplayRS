//! Pure-Rust 1-Second GOP Lossless Fast MP4 Trimmer & Windows Clipboard (`CF_HDROP`) Helper.
//!
//! Zero external dependencies (no FFmpeg) and zero daemon overhead (runs strictly inside the
//! isolated `--settings` UI process). Parses any standard progressive ISO BMFF MP4 (`stco` or
//! `co64`, FastStart or EOF `moov`, H.264 / HEVC / AV1, 0/1/2 AAC tracks), snaps the trim start
//! to the nearest preceding IDR keyframe (`stss`), and writes a clean single-pass FastStart MP4.

use crate::mp4_fast::{
    build_dinf, build_edts_delay, build_hdlr, build_mdhd, build_mvhd, build_stss, build_stsz,
    build_stts, build_tkhd, make_box, make_full_box, MOVIE_TIMESCALE,
};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::DROPFILES;

const CF_HDROP_FMT: u32 = 15;
const CF_UNICODETEXT_FMT: u32 = 13;
const COPY_BUF_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Mp4ChapterEntry {
    pub start_sec: f64,
    pub end_sec: f64,
    pub title: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Mp4ClipSummary {
    pub duration_sec: f64,
    pub video_frames: usize,
    pub keyframe_count: usize,
    pub width: u32,
    pub height: u32,
    pub audio_tracks: usize,
    pub chapter_count: usize,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Mp4TrimReport {
    pub actual_start_sec: f64,
    pub actual_end_sec: f64,
    pub duration_sec: f64,
    pub video_frames: usize,
    pub output_bytes: u64,
}

#[derive(Clone)]
struct ParsedTrack {
    track_id: u32,
    handler_type: [u8; 4],
    handler_name: Vec<u8>,
    timescale: u32,
    width: u32,
    height: u32,
    tkhd_flags: u32,
    alternate_group: u16,
    stsd_box: Vec<u8>,
    /// Empty-edit start delay in movie timescale (90 kHz or mvhd timescale), converted to seconds.
    elst_delay_sec: f64,
    sample_sizes: Vec<u32>,
    sample_offsets: Vec<u64>,
    sample_dts: Vec<u64>,
    sample_durs: Vec<u32>,
    /// 0-based keyframe sample indices (empty for audio / all-intra).
    keyframe_indices: Vec<usize>,
    /// Composition time offsets (`ctts`) for external B-frame MP4s (empty for ReplayRS 0-B-frame clips).
    ctts_version: u8,
    sample_ctts: Vec<i32>,
}

struct ParsedMp4 {
    ftyp_box: Vec<u8>,
    tracks: Vec<ParsedTrack>,
}

pub fn inspect_mp4_summary(path: &Path) -> Result<Mp4ClipSummary, String> {
    let mut f = File::open(path).map_err(|e| format!("open mp4: {}", e))?;
    let parsed = parse_mp4_moov(&mut f)?;
    let v = parsed
        .tracks
        .iter()
        .find(|t| &t.handler_type == b"vide")
        .ok_or("No video track found in MP4")?;
    let total_ticks: u64 = v.sample_durs.iter().map(|&d| d as u64).sum();
    let duration_sec = total_ticks as f64 / v.timescale.max(1) as f64;
    let audio_tracks = parsed
        .tracks
        .iter()
        .filter(|t| &t.handler_type == b"soun")
        .count();
    let chapter_count = parsed
        .tracks
        .iter()
        .find(|t| &t.handler_type == b"text" || &t.handler_type == b"sbtl")
        .map(|t| t.sample_sizes.len())
        .unwrap_or(0);
    Ok(Mp4ClipSummary {
        duration_sec,
        video_frames: v.sample_sizes.len(),
        keyframe_count: if v.keyframe_indices.is_empty() {
            v.sample_sizes.len()
        } else {
            v.keyframe_indices.len()
        },
        width: v.width,
        height: v.height,
        audio_tracks,
        chapter_count,
    })
}

/// Extract embedded QuickTime/ISO BMFF `text` chapter markers from an MP4 file.
pub fn extract_mp4_chapters(path: &Path) -> Result<Vec<Mp4ChapterEntry>, String> {
    let mut f = File::open(path).map_err(|e| format!("open mp4: {}", e))?;
    let parsed = parse_mp4_moov(&mut f)?;
    let Some(t) = parsed
        .tracks
        .iter()
        .find(|t| &t.handler_type == b"text" || &t.handler_type == b"sbtl")
    else {
        return Ok(Vec::new());
    };
    let ts = t.timescale.max(1) as f64;
    let cap = t.sample_sizes.len().min(1024);
    let mut out = Vec::with_capacity(cap);
    let mut buf = Vec::new();
    for i in 0..cap {
        let sz = (t.sample_sizes[i] as usize).min(4096);
        if sz < 2 {
            continue;
        }
        buf.resize(sz, 0);
        f.seek(SeekFrom::Start(t.sample_offsets[i]))
            .map_err(|e| format!("seek chapter: {}", e))?;
        f.read_exact(&mut buf)
            .map_err(|e| format!("read chapter: {}", e))?;
        let text_len = u16::from_be_bytes([buf[0], buf[1]]) as usize;
        let clamped = text_len.min(buf.len() - 2);
        let title = String::from_utf8_lossy(&buf[2..2 + clamped])
            .trim()
            .to_string();
        let start_sec = t.sample_dts[i] as f64 / ts;
        let end_sec = (t.sample_dts[i].saturating_add(t.sample_durs[i] as u64)) as f64 / ts;
        out.push(Mp4ChapterEntry {
            start_sec,
            end_sec,
            title: if title.is_empty() {
                format!("Chapter {}", i + 1)
            } else {
                title
            },
        });
    }
    Ok(out)
}

/// Format extracted chapters as YouTube description timestamps (`00:00 Start\n01:23 Clutch`).
pub fn format_chapters_youtube(chapters: &[Mp4ChapterEntry]) -> String {
    let has_hours = chapters.iter().any(|c| c.start_sec >= 3600.0);
    let mut out = String::new();
    for ch in chapters {
        let total = ch.start_sec.max(0.0).floor() as u64;
        let h = total / 3600;
        let m = (total % 3600) / 60;
        let s = total % 60;
        if has_hours {
            out.push_str(&format!("{:02}:{:02}:{:02} {}\n", h, m, s, ch.title));
        } else {
            out.push_str(&format!("{:02}:{:02} {}\n", m, s, ch.title));
        }
    }
    out
}

/// Format extracted chapters as a standard CMX 3600 `.edl` marker sheet for Premiere / DaVinci Resolve.
#[allow(dead_code)]
pub fn format_chapters_edl(title: &str, chapters: &[Mp4ChapterEntry], fps: u32) -> String {
    let fps_safe = fps.clamp(24, 60);
    let fmt_tc = |sec: f64| -> String {
        let total_frames = (sec.max(0.0) * fps_safe as f64).round() as u64;
        let f = total_frames % fps_safe as u64;
        let total_s = total_frames / fps_safe as u64;
        let s = total_s % 60;
        let m = (total_s / 60) % 60;
        let h = (total_s / 3600) % 24;
        format!("{:02}:{:02}:{:02}:{:02}", h, m, s, f)
    };
    let mut out = format!("TITLE: {}\nFCM: NON-DROP FRAME\n\n", title.trim());
    for (idx, ch) in chapters.iter().enumerate() {
        let tc = fmt_tc(ch.start_sec);
        let tc_end = fmt_tc(ch.start_sec + 1.0 / fps_safe as f64);
        out.push_str(&format!(
            "{:03}  001      V     C        {} {} {} {}\n",
            idx + 1,
            tc,
            tc_end,
            tc,
            tc_end
        ));
        out.push_str(&format!(" |C:ResolveColorBlue |M:{} |D:1\n\n", ch.title));
    }
    out
}

/// Copy UTF-8 text onto the Windows clipboard as `CF_UNICODETEXT`.
pub fn copy_text_to_clipboard(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0u16)).collect();
    let total_bytes = wide.len() * 2;
    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total_bytes)
            .map_err(|e| format!("GlobalAlloc(CF_UNICODETEXT): {}", e))?;
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);

        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !opened {
            let _ = GlobalFree(hmem);
            return Err("OpenClipboard failed".to_string());
        }
        let _ = EmptyClipboard();
        let res = SetClipboardData(CF_UNICODETEXT_FMT, HANDLE(hmem.0));
        let _ = CloseClipboard();
        if res.is_err() {
            let _ = GlobalFree(hmem);
            return Err("SetClipboardData(CF_UNICODETEXT) failed".to_string());
        }
    }
    Ok(())
}

/// Keyframe-aligned lossless fast trim of `src_path` over `[start_sec .. end_sec]` into `dst_path`
/// (written as a single-pass FastStart `ftyp + moov + mdat` MP4).
pub fn trim_mp4_lossless(
    src_path: &Path,
    dst_path: &Path,
    start_sec: f64,
    end_sec: f64,
) -> Result<Mp4TrimReport, String> {
    if src_path == dst_path {
        return Err("Output path must be different from source path".to_string());
    }
    let mut src_file = File::open(src_path).map_err(|e| format!("open src mp4: {}", e))?;
    let parsed = parse_mp4_moov(&mut src_file)?;

    let v_idx = parsed
        .tracks
        .iter()
        .position(|t| &t.handler_type == b"vide")
        .ok_or("No video track found")?;
    let v_track = &parsed.tracks[v_idx];
    if v_track.sample_sizes.is_empty() {
        return Err("Video track has no samples".to_string());
    }

    let v_ts = v_track.timescale.max(1) as f64;
    let total_v_dur_sec = v_track.sample_durs.iter().map(|&d| d as u64).sum::<u64>() as f64 / v_ts;
    let req_start = start_sec.clamp(0.0, total_v_dur_sec);
    let req_end = if end_sec <= 0.0 || end_sec > total_v_dur_sec {
        total_v_dur_sec
    } else {
        end_sec.max(req_start + 0.1)
    };
    let req_start_ticks = (req_start * v_ts).round() as u64;
    let req_end_ticks = (req_end * v_ts).round() as u64;

    // Snap start to the latest keyframe at or before req_start_ticks (100% lossless GOP-aligned)
    let v_start_sample = if v_track.keyframe_indices.is_empty() {
        v_track.sample_dts.partition_point(|&t| t < req_start_ticks).min(v_track.sample_sizes.len() - 1)
    } else {
        let mut chosen = v_track.keyframe_indices[0];
        for &kf in &v_track.keyframe_indices {
            if kf < v_track.sample_dts.len() && v_track.sample_dts[kf] <= req_start_ticks {
                chosen = kf;
            } else {
                break;
            }
        }
        chosen
    };

    let mut v_end_sample = v_track
        .sample_dts
        .partition_point(|&t| t < req_end_ticks)
        .clamp(v_start_sample + 1, v_track.sample_sizes.len());
    if v_end_sample <= v_start_sample {
        v_end_sample = (v_start_sample + 1).min(v_track.sample_sizes.len());
    }

    let actual_start_ticks = v_track.sample_dts[v_start_sample];
    let actual_end_ticks = v_track.sample_dts[v_end_sample - 1]
        .saturating_add(v_track.sample_durs[v_end_sample - 1] as u64);
    let actual_start_sec = actual_start_ticks as f64 / v_ts;
    let actual_end_sec = actual_end_ticks as f64 / v_ts;

    // Select sample ranges for every track
    struct TrackSlice<'a> {
        track: &'a ParsedTrack,
        start: usize,
        end: usize,
        start_delay_90k: u64,
        stts: Vec<(u32, u32)>,
        total_media_dur: u64,
        keyframes_1based: Vec<u32>,
        rel_mdat_offset: u64,
    }

    let mut slices: Vec<TrackSlice> = Vec::new();
    let mut mdat_cursor = 0u64;

    for (ti, track) in parsed.tracks.iter().enumerate() {
        let (s, e, start_delay_90k) = if ti == v_idx {
            (v_start_sample, v_end_sample, 0u64)
        } else if &track.handler_type == b"soun" {
            let ts = track.timescale.max(1) as f64;
            // Account for original track elst empty-edit delay when matching absolute clip time
            let rel_start_sec = (actual_start_sec - track.elst_delay_sec).max(0.0);
            let rel_end_sec = (actual_end_sec - track.elst_delay_sec).max(0.0);
            if rel_end_sec <= 0.0 || track.sample_dts.is_empty() {
                continue;
            }
            let a_start_ticks = (rel_start_sec * ts).round() as u64;
            let a_end_ticks = (rel_end_sec * ts).round() as u64;
            let s = track.sample_dts.partition_point(|&t| t < a_start_ticks);
            let e = track
                .sample_dts
                .partition_point(|&t| t < a_end_ticks)
                .min(track.sample_sizes.len());
            if e <= s {
                continue;
            }
            let first_audio_abs_sec = track.elst_delay_sec + (track.sample_dts[s] as f64 / ts);
            let delay_sec = (first_audio_abs_sec - actual_start_sec).max(0.0);
            let delay_90k = if delay_sec >= 0.005 {
                (delay_sec * MOVIE_TIMESCALE as f64).round() as u64
            } else {
                0
            };
            (s, e, delay_90k)
        } else {
            continue;
        };

        let mut stts: Vec<(u32, u32)> = Vec::new();
        let mut total_media_dur = 0u64;
        let mut total_bytes = 0u64;
        for idx in s..e {
            let d = track.sample_durs[idx].max(1);
            total_media_dur = total_media_dur.saturating_add(d as u64);
            total_bytes = total_bytes.saturating_add(track.sample_sizes[idx] as u64);
            if let Some(last) = stts.last_mut() {
                if last.1 == d {
                    last.0 += 1;
                    continue;
                }
            }
            stts.push((1, d));
        }

        let keyframes_1based = if ti == v_idx && !track.keyframe_indices.is_empty() {
            track
                .keyframe_indices
                .iter()
                .filter(|&&kf| kf >= s && kf < e)
                .map(|&kf| (kf - s + 1) as u32)
                .collect()
        } else {
            Vec::new()
        };

        slices.push(TrackSlice {
            track,
            start: s,
            end: e,
            start_delay_90k,
            stts,
            total_media_dur,
            keyframes_1based,
            rel_mdat_offset: mdat_cursor,
        });
        mdat_cursor = mdat_cursor.saturating_add(total_bytes);
    }

    let total_mdat_payload = mdat_cursor;
    let mdat_hdr_len: u64 = if total_mdat_payload + 8 > u32::MAX as u64 {
        16
    } else {
        8
    };

    let build_trimmed_moov = |base_mdat_offset: u64| -> Vec<u8> {
        let mut max_movie_90k = 1u64;
        let mut next_tid = 1u32;
        for sl in &slices {
            next_tid = next_tid.max(sl.track.track_id + 1);
            let ts = sl.track.timescale.max(1) as u128;
            let media_90k =
                ((sl.total_media_dur as u128 * MOVIE_TIMESCALE as u128 + (ts - 1)) / ts) as u64;
            max_movie_90k = max_movie_90k.max(sl.start_delay_90k.saturating_add(media_90k));
        }

        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&build_mvhd(max_movie_90k, next_tid));

        for sl in &slices {
            let is_audio = &sl.track.handler_type == b"soun";
            let ts = sl.track.timescale.max(1) as u128;
            let media_90k =
                ((sl.total_media_dur as u128 * MOVIE_TIMESCALE as u128 + (ts - 1)) / ts) as u64;
            let track_dur_90k = sl.start_delay_90k.saturating_add(media_90k).max(1);
            let sample_count = (sl.end - sl.start) as u32;

            // Single contiguous chunk per track in mdat (compact co64 + fastest sequential read)
            let mut stsc_b = Vec::with_capacity(16);
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&sample_count.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            let stsc = make_full_box(b"stsc", 0, 0, &stsc_b);

            let mut co64_b = Vec::with_capacity(12);
            co64_b.extend_from_slice(&1u32.to_be_bytes());
            co64_b.extend_from_slice(&(base_mdat_offset + sl.rel_mdat_offset).to_be_bytes());
            let co64 = make_full_box(b"co64", 0, 0, &co64_b);

            let mut stbl = Vec::new();
            stbl.extend_from_slice(&sl.track.stsd_box);
            stbl.extend_from_slice(&build_stts(&sl.stts));
            if !sl.track.sample_ctts.is_empty() && sl.end <= sl.track.sample_ctts.len() {
                stbl.extend_from_slice(&build_ctts(
                    sl.track.ctts_version,
                    &sl.track.sample_ctts[sl.start..sl.end],
                ));
            }
            if !is_audio && !sl.keyframes_1based.is_empty() {
                stbl.extend_from_slice(&build_stss(&sl.keyframes_1based));
            }
            stbl.extend_from_slice(&stsc);
            stbl.extend_from_slice(&build_stsz(&sl.track.sample_sizes[sl.start..sl.end]));
            stbl.extend_from_slice(&co64);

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
            mdia.extend_from_slice(&build_mdhd(sl.track.timescale, sl.total_media_dur));
            mdia.extend_from_slice(&build_hdlr(&sl.track.handler_type, &sl.track.handler_name));
            mdia.extend_from_slice(&make_box(b"minf", &minf));

            let mut trak = Vec::new();
            trak.extend_from_slice(&build_tkhd(
                sl.track.track_id,
                track_dur_90k,
                is_audio,
                sl.track.width,
                sl.track.height,
                sl.track.tkhd_flags,
                sl.track.alternate_group,
            ));
            if sl.start_delay_90k > 0 {
                trak.extend_from_slice(&build_edts_delay(sl.start_delay_90k, media_90k));
            }
            trak.extend_from_slice(&make_box(b"mdia", &mdia));
            moov_body.extend_from_slice(&make_box(b"trak", &trak));
        }
        make_box(b"moov", &moov_body)
    };

    let trial_moov = build_trimmed_moov(0);
    let base_mdat_offset =
        parsed.ftyp_box.len() as u64 + trial_moov.len() as u64 + mdat_hdr_len;
    let final_moov = build_trimmed_moov(base_mdat_offset);
    debug_assert_eq!(trial_moov.len(), final_moov.len());

    let total_out_bytes = base_mdat_offset + total_mdat_payload;
    let write_res: Result<(), String> = (|| {
        let out_file = File::create(dst_path).map_err(|e| format!("create trimmed mp4: {}", e))?;
        let _ = out_file.set_len(total_out_bytes);
        let mut w = BufWriter::with_capacity(COPY_BUF_BYTES, out_file);

        w.write_all(&parsed.ftyp_box)
            .map_err(|e| format!("write ftyp: {}", e))?;
        w.write_all(&final_moov)
            .map_err(|e| format!("write moov: {}", e))?;

        if mdat_hdr_len == 8 {
            w.write_all(&((total_mdat_payload + 8) as u32).to_be_bytes())
                .map_err(|e| format!("write mdat hdr: {}", e))?;
            w.write_all(b"mdat")
                .map_err(|e| format!("write mdat tag: {}", e))?;
        } else {
            w.write_all(&1u32.to_be_bytes())
                .map_err(|e| format!("write mdat64 hdr: {}", e))?;
            w.write_all(b"mdat")
                .map_err(|e| format!("write mdat64 tag: {}", e))?;
            w.write_all(&(total_mdat_payload + 16).to_be_bytes())
                .map_err(|e| format!("write mdat64 size: {}", e))?;
        }

        // Stream contiguous runs of samples directly from src_file to dst_path (zero full-clip RAM load)
        let mut copy_buf = vec![0u8; 256 * 1024];
        for sl in &slices {
            let mut idx = sl.start;
            while idx < sl.end {
                let run_start_off = sl.track.sample_offsets[idx];
                let mut run_len = sl.track.sample_sizes[idx] as u64;
                idx += 1;
                // Coalesce adjacent samples into one sequential disk read!
                while idx < sl.end
                    && sl.track.sample_offsets[idx] == run_start_off + run_len
                    && run_len < 4 * 1024 * 1024
                {
                    run_len += sl.track.sample_sizes[idx] as u64;
                    idx += 1;
                }
                src_file
                    .seek(SeekFrom::Start(run_start_off))
                    .map_err(|e| format!("seek src sample: {}", e))?;
                let mut rem = run_len;
                while rem > 0 {
                    let n = (rem as usize).min(copy_buf.len());
                    src_file
                        .read_exact(&mut copy_buf[..n])
                        .map_err(|e| format!("read src sample: {}", e))?;
                    w.write_all(&copy_buf[..n])
                        .map_err(|e| format!("write dst sample: {}", e))?;
                    rem -= n as u64;
                }
            }
        }
        w.flush().map_err(|e| format!("flush trimmed mp4: {}", e))?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(dst_path);
        return Err(e);
    }

    Ok(Mp4TrimReport {
        actual_start_sec,
        actual_end_sec,
        duration_sec: (actual_end_sec - actual_start_sec).max(0.0),
        video_frames: v_end_sample - v_start_sample,
        output_bytes: total_out_bytes,
    })
}

/// Copy a file path onto the Windows clipboard as `CF_HDROP` so the user can immediately
/// press `Ctrl+V` inside Discord, Slack, or Windows Explorer to share/upload the clip.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("File does not exist".to_string());
    }
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let wide: Vec<u16> = clean.encode_utf16().chain([0u16, 0u16]).collect();

    let hdr_size = std::mem::size_of::<DROPFILES>();
    let total_bytes = hdr_size + wide.len() * 2;

    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, total_bytes)
            .map_err(|e| format!("GlobalAlloc(CF_HDROP): {}", e))?;
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return Err("GlobalLock failed".to_string());
        }
        std::ptr::write_bytes(ptr, 0, total_bytes);
        let df = DROPFILES {
            pFiles: hdr_size as u32,
            pt: Default::default(),
            fNC: false.into(),
            fWide: true.into(),
        };
        std::ptr::write_unaligned(ptr as *mut DROPFILES, df);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr() as *const u8,
            ptr.add(hdr_size),
            wide.len() * 2,
        );
        let _ = GlobalUnlock(hmem);

        if OpenClipboard(None).is_err() {
            let _ = GlobalFree(hmem);
            return Err("OpenClipboard failed (clipboard busy)".to_string());
        }
        let _ = EmptyClipboard();
        let set_res = SetClipboardData(CF_HDROP_FMT, HANDLE(hmem.0));
        let _ = CloseClipboard();
        if set_res.is_err() {
            let _ = GlobalFree(hmem);
            return Err("SetClipboardData(CF_HDROP) failed".to_string());
        }
    }
    Ok(())
}

// =========================================================================
// Minimal ISO BMFF `moov` Parser
// =========================================================================

fn parse_mp4_moov(file: &mut File) -> Result<ParsedMp4, String> {
    let file_len = file
        .metadata()
        .map_err(|e| format!("stat mp4: {}", e))?
        .len();
    let mut cursor = 0u64;
    let mut ftyp_box: Option<Vec<u8>> = None;
    let mut moov_box: Option<Vec<u8>> = None;

    while cursor + 8 <= file_len {
        file.seek(SeekFrom::Start(cursor))
            .map_err(|e| format!("seek: {}", e))?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr)
            .map_err(|e| format!("read box hdr: {}", e))?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (min_hdr, size) = if size32 == 1 {
            if cursor + 16 > file_len {
                break;
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext)
                .map_err(|e| format!("read size64: {}", e))?;
            (16u64, u64::from_be_bytes(ext))
        } else if size32 == 0 {
            (8u64, file_len.saturating_sub(cursor))
        } else {
            (8u64, size32)
        };
        if size < min_hdr || cursor.saturating_add(size) > file_len {
            break;
        }
        if &kind == b"ftyp" && size <= 1024 {
            file.seek(SeekFrom::Start(cursor))
                .map_err(|e| format!("seek ftyp: {}", e))?;
            let mut buf = vec![0u8; size as usize];
            file.read_exact(&mut buf)
                .map_err(|e| format!("read ftyp: {}", e))?;
            ftyp_box = Some(buf);
        } else if &kind == b"moov" {
            if size > 128 * 1024 * 1024 {
                return Err("moov box exceeds 128 MiB safety limit".to_string());
            }
            file.seek(SeekFrom::Start(cursor))
                .map_err(|e| format!("seek moov: {}", e))?;
            let mut buf = vec![0u8; size as usize];
            file.read_exact(&mut buf)
                .map_err(|e| format!("read moov: {}", e))?;
            moov_box = Some(buf);
        }
        cursor = cursor.saturating_add(size);
    }

    let moov = moov_box.ok_or("Missing moov box in MP4")?;
    let ftyp = ftyp_box.unwrap_or_else(|| {
        let mut b = Vec::new();
        b.extend_from_slice(b"mp42\0\0\0\0isomiso2mp41");
        make_box(b"ftyp", &b)
    });

    let moov_hdr = if moov.len() >= 16 && u32::from_be_bytes(moov[0..4].try_into().unwrap()) == 1 {
        16usize
    } else {
        8usize
    };
    if moov.len() < moov_hdr {
        return Err("moov box truncated".to_string());
    }
    let moov_body = &moov[moov_hdr..];
    let mut movie_timescale = MOVIE_TIMESCALE;
    for (k, _bs, s, e) in iter_boxes(moov_body) {
        if &k == b"mvhd" && e - s >= 20 {
            let b = &moov_body[s..e];
            let ts_off = if b[0] == 1 { 20 } else { 12 };
            if b.len() >= ts_off + 4 {
                movie_timescale =
                    u32::from_be_bytes(b[ts_off..ts_off + 4].try_into().unwrap()).max(1);
            }
        }
    }

    let mut tracks = Vec::new();
    for (k, _bs, s, e) in iter_boxes(moov_body) {
        if &k == b"trak" {
            if let Ok(tr) = parse_trak(&moov_body[s..e], movie_timescale, file_len) {
                tracks.push(tr);
            }
        }
    }

    Ok(ParsedMp4 {
        ftyp_box: ftyp,
        tracks,
    })
}

fn build_ctts(version: u8, offsets: &[i32]) -> Vec<u8> {
    let mut runs: Vec<(u32, i32)> = Vec::new();
    for &off in offsets {
        if let Some(last) = runs.last_mut() {
            if last.1 == off {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, off));
    }
    let mut b = Vec::with_capacity(4 + runs.len() * 8);
    b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for &(cnt, off) in &runs {
        b.extend_from_slice(&cnt.to_be_bytes());
        b.extend_from_slice(&off.to_be_bytes());
    }
    make_full_box(b"ctts", version, 0, &b)
}

/// Returns `(kind, box_start, body_start, box_end)`.
fn iter_boxes(slice: &[u8]) -> Vec<([u8; 4], usize, usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= slice.len() {
        let size32 =
            u32::from_be_bytes([slice[pos], slice[pos + 1], slice[pos + 2], slice[pos + 3]])
                as usize;
        let kind = [slice[pos + 4], slice[pos + 5], slice[pos + 6], slice[pos + 7]];
        let (hdr, total) = if size32 == 1 {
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
        let end = pos.saturating_add(total);
        if end > slice.len() {
            break;
        }
        out.push((kind, pos, pos + hdr, end));
        pos = end;
    }
    out
}

const MAX_PARSED_SAMPLES: usize = 20_000_000;

fn parse_trak(trak_body: &[u8], movie_timescale: u32, file_len: u64) -> Result<ParsedTrack, String> {
    let mut track_id = 0u32;
    let mut tkhd_flags = 0x03u32;
    let mut alternate_group = 0u16;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut elst_delay_sec = 0.0f64;
    let mut timescale = MOVIE_TIMESCALE;
    let mut handler_type = *b"vide";
    let mut handler_name = b"Handler\0".to_vec();
    let mut stsd_box = Vec::new();
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    let mut ctts_version: u8 = 0;
    let mut ctts_runs: Vec<(u32, i32)> = Vec::new();
    let mut stsc_runs: Vec<(u32, u32)> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();
    let mut sample_sizes: Vec<u32> = Vec::new();
    let mut keyframe_indices: Vec<usize> = Vec::new();

    for (ck, _cstart, cs, ce) in iter_boxes(trak_body) {
        let cb = &trak_body[cs..ce];
        if &ck == b"tkhd" && cb.len() >= 84 {
            let ver = cb[0];
            tkhd_flags = ((cb[1] as u32) << 16) | ((cb[2] as u32) << 8) | (cb[3] as u32);
            let (tid_off, alt_off, w_off) = if ver == 1 { (20, 46, 88) } else { (12, 34, 76) };
            if cb.len() >= w_off + 8 {
                track_id = u32::from_be_bytes(cb[tid_off..tid_off + 4].try_into().unwrap());
                alternate_group = u16::from_be_bytes(cb[alt_off..alt_off + 2].try_into().unwrap());
                width = u32::from_be_bytes(cb[w_off..w_off + 4].try_into().unwrap()) >> 16;
                height = u32::from_be_bytes(cb[w_off + 4..w_off + 8].try_into().unwrap()) >> 16;
            }
        } else if &ck == b"edts" {
            for (ek, _estart, es, ee) in iter_boxes(cb) {
                if &ek == b"elst" && ee - es >= 8 {
                    let eb = &cb[es..ee];
                    let ver = eb[0];
                    let cnt = u32::from_be_bytes(eb[4..8].try_into().unwrap()) as usize;
                    if cnt >= 1 {
                        if ver == 1 && eb.len() >= 28 {
                            let seg_dur = u64::from_be_bytes(eb[8..16].try_into().unwrap());
                            let media_time = i64::from_be_bytes(eb[16..24].try_into().unwrap());
                            if media_time == -1 {
                                elst_delay_sec = seg_dur as f64 / movie_timescale.max(1) as f64;
                            }
                        } else if ver == 0 && eb.len() >= 20 {
                            let seg_dur = u32::from_be_bytes(eb[8..12].try_into().unwrap());
                            let media_time = i32::from_be_bytes(eb[12..16].try_into().unwrap());
                            if media_time == -1 {
                                elst_delay_sec = seg_dur as f64 / movie_timescale.max(1) as f64;
                            }
                        }
                    }
                }
            }
        } else if &ck == b"mdia" {
            for (mk, _mstart, ms, me) in iter_boxes(cb) {
                let mb = &cb[ms..me];
                if &mk == b"mdhd" && mb.len() >= 20 {
                    let ts_off = if mb[0] == 1 { 20 } else { 12 };
                    if mb.len() >= ts_off + 4 {
                        timescale =
                            u32::from_be_bytes(mb[ts_off..ts_off + 4].try_into().unwrap()).max(1);
                    }
                } else if &mk == b"hdlr" && mb.len() >= 24 {
                    handler_type = [mb[8], mb[9], mb[10], mb[11]];
                    handler_name = if mb.len() > 24 {
                        mb[24..].to_vec()
                    } else {
                        b"Handler\0".to_vec()
                    };
                } else if &mk == b"minf" {
                    for (ik, _istart, is, ie) in iter_boxes(mb) {
                        if &ik == b"stbl" {
                            let stbl = &mb[is..ie];
                            for (sk, s_box_start, ss, se) in iter_boxes(stbl) {
                                let sb = &stbl[ss..se];
                                match &sk {
                                    b"stsd" => {
                                        stsd_box = stbl[s_box_start..se].to_vec();
                                    }
                                    b"stts" if sb.len() >= 8 => {
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 8;
                                        let safe_cnt = cnt.min(max_cnt);
                                        stts_runs.reserve(safe_cnt);
                                        for i in 0..safe_cnt {
                                            let p = 8 + i * 8;
                                            let sc = u32::from_be_bytes(
                                                sb[p..p + 4].try_into().unwrap(),
                                            );
                                            let sd = u32::from_be_bytes(
                                                sb[p + 4..p + 8].try_into().unwrap(),
                                            );
                                            stts_runs.push((sc, sd));
                                        }
                                    }
                                    b"ctts" if sb.len() >= 8 => {
                                        ctts_version = sb[0];
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 8;
                                        let safe_cnt = cnt.min(max_cnt);
                                        ctts_runs.reserve(safe_cnt);
                                        for i in 0..safe_cnt {
                                            let p = 8 + i * 8;
                                            let sc = u32::from_be_bytes(
                                                sb[p..p + 4].try_into().unwrap(),
                                            );
                                            let off = i32::from_be_bytes(
                                                sb[p + 4..p + 8].try_into().unwrap(),
                                            );
                                            ctts_runs.push((sc, off));
                                        }
                                    }
                                    b"stsc" if sb.len() >= 8 => {
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 12;
                                        let safe_cnt = cnt.min(max_cnt);
                                        stsc_runs.reserve(safe_cnt);
                                        for i in 0..safe_cnt {
                                            let p = 8 + i * 12;
                                            let fc = u32::from_be_bytes(
                                                sb[p..p + 4].try_into().unwrap(),
                                            );
                                            let spc = u32::from_be_bytes(
                                                sb[p + 4..p + 8].try_into().unwrap(),
                                            );
                                            stsc_runs.push((fc, spc));
                                        }
                                    }
                                    b"stsz" if sb.len() >= 12 => {
                                        let fixed =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap());
                                        let cnt = u32::from_be_bytes(sb[8..12].try_into().unwrap())
                                            as usize;
                                        if cnt > MAX_PARSED_SAMPLES {
                                            return Err("stsz sample count exceeds sanity limit".to_string());
                                        }
                                        if fixed > 0 {
                                            sample_sizes = vec![fixed; cnt];
                                        } else {
                                            let max_cnt = (sb.len() - 12) / 4;
                                            if cnt > max_cnt {
                                                return Err("stsz truncated sample table".to_string());
                                            }
                                            sample_sizes.reserve(cnt);
                                            for i in 0..cnt {
                                                let p = 12 + i * 4;
                                                sample_sizes.push(u32::from_be_bytes(
                                                    sb[p..p + 4].try_into().unwrap(),
                                                ));
                                            }
                                        }
                                    }
                                    b"stco" if sb.len() >= 8 => {
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 4;
                                        if cnt > max_cnt || cnt > MAX_PARSED_SAMPLES {
                                            return Err("stco truncated or oversized chunk table".to_string());
                                        }
                                        chunk_offsets.reserve(cnt);
                                        for i in 0..cnt {
                                            let p = 8 + i * 4;
                                            chunk_offsets.push(u32::from_be_bytes(
                                                sb[p..p + 4].try_into().unwrap(),
                                            )
                                                as u64);
                                        }
                                    }
                                    b"co64" if sb.len() >= 8 => {
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 8;
                                        if cnt > max_cnt || cnt > MAX_PARSED_SAMPLES {
                                            return Err("co64 truncated or oversized chunk table".to_string());
                                        }
                                        chunk_offsets.reserve(cnt);
                                        for i in 0..cnt {
                                            let p = 8 + i * 8;
                                            chunk_offsets.push(u64::from_be_bytes(
                                                sb[p..p + 8].try_into().unwrap(),
                                            ));
                                        }
                                    }
                                    b"stss" if sb.len() >= 8 => {
                                        let cnt =
                                            u32::from_be_bytes(sb[4..8].try_into().unwrap()) as usize;
                                        let max_cnt = (sb.len() - 8) / 4;
                                        let safe_cnt = cnt.min(max_cnt).min(MAX_PARSED_SAMPLES);
                                        keyframe_indices.reserve(safe_cnt);
                                        for i in 0..safe_cnt {
                                            let p = 8 + i * 4;
                                            let one_based = u32::from_be_bytes(
                                                sb[p..p + 4].try_into().unwrap(),
                                            );
                                            if one_based >= 1 {
                                                keyframe_indices.push((one_based - 1) as usize);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if track_id == 0 || stsd_box.is_empty() || sample_sizes.is_empty() || chunk_offsets.is_empty() {
        return Err("Incomplete track tables".to_string());
    }

    // Sanitize keyframe indices so out-of-range stss entries can never panic
    let sample_count = sample_sizes.len();
    keyframe_indices.retain(|&kf| kf < sample_count);
    keyframe_indices.sort_unstable();
    keyframe_indices.dedup();

    // Expand sample DTS and durations from stts
    let mut sample_dts = Vec::with_capacity(sample_count);
    let mut sample_durs = Vec::with_capacity(sample_count);
    let mut cur_t = 0u64;
    for (cnt, delta) in stts_runs {
        for _ in 0..cnt {
            if sample_dts.len() >= sample_count {
                break;
            }
            sample_dts.push(cur_t);
            sample_durs.push(delta.max(1));
            cur_t = cur_t.saturating_add(delta.max(1) as u64);
        }
    }
    while sample_dts.len() < sample_count {
        sample_dts.push(cur_t);
        sample_durs.push(1);
        cur_t += 1;
    }

    // Expand optional composition time offsets (`ctts`) for B-frame external MP4s
    let mut sample_ctts = Vec::new();
    if !ctts_runs.is_empty() {
        sample_ctts.reserve(sample_count);
        for (cnt, off) in ctts_runs {
            for _ in 0..cnt {
                if sample_ctts.len() >= sample_count {
                    break;
                }
                sample_ctts.push(off);
            }
        }
        while sample_ctts.len() < sample_count {
            sample_ctts.push(0);
        }
    }

    // Expand per-sample file offsets from stsc + chunk_offsets with strict bounds checks
    let mut sample_offsets = Vec::with_capacity(sample_count);
    let total_chunks = chunk_offsets.len();
    for run_i in 0..stsc_runs.len() {
        let first_chunk_1 = stsc_runs[run_i].0.max(1) as usize;
        if first_chunk_1 > total_chunks {
            return Err("stsc first_chunk exceeds chunk table length".to_string());
        }
        let spc = stsc_runs[run_i].1 as usize;
        let next_chunk_1 = stsc_runs
            .get(run_i + 1)
            .map(|r| r.0.max(1) as usize)
            .unwrap_or(total_chunks + 1)
            .min(total_chunks + 1);
        if next_chunk_1 < first_chunk_1 {
            return Err("stsc first_chunk is not monotonic".to_string());
        }
        for chunk_1 in first_chunk_1..next_chunk_1 {
            if sample_offsets.len() >= sample_count {
                break;
            }
            let mut off = chunk_offsets[chunk_1 - 1];
            for _ in 0..spc {
                let s_idx = sample_offsets.len();
                if s_idx >= sample_count {
                    break;
                }
                let end_off = off
                    .checked_add(sample_sizes[s_idx] as u64)
                    .ok_or("Sample file offset overflow")?;
                if end_off > file_len {
                    return Err("Sample data range exceeds file length".to_string());
                }
                sample_offsets.push(off);
                off = end_off;
            }
        }
    }
    if sample_offsets.len() != sample_count {
        return Err(format!(
            "Sample offset expansion mismatch: {} vs {}",
            sample_offsets.len(),
            sample_count
        ));
    }

    Ok(ParsedTrack {
        track_id,
        handler_type,
        handler_name,
        timescale,
        width,
        height,
        tkhd_flags,
        alternate_group,
        stsd_box,
        elst_delay_sec,
        sample_sizes,
        sample_offsets,
        sample_dts,
        sample_durs,
        keyframe_indices,
        ctts_version,
        sample_ctts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VideoCodec;
    use crate::mp4_fast::write_snapshot_mp4_single_pass;
    use crate::muxer::verify_mp4_is_faststart;
    use crate::ring_buffer::{EncodedAudioPacket, EncodedVideoPacket, PacketBytes, ReplaySnapshot, StreamMeta};

    #[test]
    fn lossless_trim_snaps_to_gop_keyframe_and_produces_faststart_mp4() {
        let dir = std::env::temp_dir().join("replayrs_mp4_trim_unit");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("src_6s.mp4");
        let dst = dir.join("trimmed_last3s.mp4");

        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        // 6 seconds @ 60fps with 1-second GOPs (keyframes at frames 0, 60, 120, 180, 240, 300)
        let mut video = Vec::new();
        for f in 0..360i64 {
            let is_kf = f % 60 == 0;
            let payload = if is_kf {
                vec![0, 0, 0, 1, 0x65, 0x88, (f / 60) as u8, 0xAA]
            } else {
                vec![0, 0, 0, 1, 0x41, 0x9A, (f & 0xFF) as u8, 0x55]
            };
            video.push(EncodedVideoPacket {
                data: PacketBytes::from(payload),
                pts_100ns: ((f as u128 * 10_000_000) / 60) as i64,
                duration_100ns: 166_667,
                is_keyframe: is_kf,
            });
        }
        let mut a1 = Vec::new();
        for a in 0..281i64 {
            a1.push(EncodedAudioPacket {
                data: PacketBytes::from([0x21u8, (a & 0xFF) as u8, 0x04, 0x60, 0x8C, 0x1C].as_slice()),
                pts_100ns: ((a as u128 * 1024 * 10_000_000) / 48_000) as i64,
                duration_100ns: 213_333,
            });
        }
        let snap = ReplaySnapshot {
            meta: StreamMeta {
                width: 1920,
                height: 1080,
                fps: 60,
                codec: VideoCodec::H264,
                video_bitrate_bps: 20_000_000,
                video_seq_header: sps_pps,
                audio_tracks: 1,
                audio_bitrate_bps: 192_000,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: a1,
            audio_track2: Vec::new(),
            audio_track3: Vec::new(),
            bookmarks: Vec::new(),
        };
        write_snapshot_mp4_single_pass(&snap, &src).expect("write src");

        let sum = inspect_mp4_summary(&src).expect("inspect src");
        assert!((sum.duration_sec - 6.0).abs() < 0.05);
        assert_eq!(sum.video_frames, 360);
        assert_eq!(sum.keyframe_count, 6);
        assert_eq!(sum.audio_tracks, 1);

        // Request trim 3.4s..6.0s -> must snap start cleanly backward to 3.0s keyframe (180 frames)!
        let rep = trim_mp4_lossless(&src, &dst, 3.4, 6.0).expect("trim lossless");
        assert!((rep.actual_start_sec - 3.0).abs() < 0.02);
        assert!((rep.duration_sec - 3.0).abs() < 0.05);
        assert_eq!(rep.video_frames, 180);
        assert!(verify_mp4_is_faststart(&dst).unwrap());

        let dst_sum = inspect_mp4_summary(&dst).expect("inspect trimmed dst");
        assert_eq!(dst_sum.video_frames, 180);
        assert_eq!(dst_sum.keyframe_count, 3);
        assert_eq!(dst_sum.audio_tracks, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp4_trim_rejects_malformed_stsc_stsz_and_preserves_ctts_bframes() {
        let dir = std::env::temp_dir().join("replayrs_mp4_trim_harden_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        // 1. Malformed stsz with absurd count (0x7FFF_FFFF) must return Err without OOM or panic
        let bad_stsz_path = dir.join("bad_stsz.mp4");
        {
            let ftyp = make_box(b"ftyp", b"mp42\0\0\0\0isom");
            let stsd = make_full_box(b"stsd", 0, 0, &1u32.to_be_bytes());
            let mut bad_stsz = Vec::new();
            bad_stsz.extend_from_slice(&0u32.to_be_bytes());
            bad_stsz.extend_from_slice(&0x7FFF_FFFFu32.to_be_bytes());
            let stbl = make_box(
                b"stbl",
                &[stsd, make_full_box(b"stsz", 0, 0, &bad_stsz)].concat(),
            );
            let minf = make_box(b"minf", &stbl);
            let mdia = make_box(
                b"mdia",
                &[build_mdhd(MOVIE_TIMESCALE, 100), build_hdlr(b"vide", b"V\0"), minf].concat(),
            );
            let trak = make_box(
                b"trak",
                &[build_tkhd(1, 100, false, 640, 480, 3, 0), mdia].concat(),
            );
            let moov = make_box(b"moov", &[build_mvhd(100, 2), trak].concat());
            std::fs::write(&bad_stsz_path, [ftyp, moov].concat()).unwrap();
        }
        assert!(inspect_mp4_summary(&bad_stsz_path).is_err());

        // 2. Malformed stsc with first_chunk > total_chunks must return Err without OOB panic
        let bad_stsc_path = dir.join("bad_stsc.mp4");
        {
            let ftyp = make_box(b"ftyp", b"mp42\0\0\0\0isom");
            let stsd = make_full_box(b"stsd", 0, 0, &1u32.to_be_bytes());
            let mut stsc_b = Vec::new();
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&999u32.to_be_bytes()); // first_chunk = 999 > 1 chunk!
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            let stbl = make_box(
                b"stbl",
                &[
                    stsd,
                    build_stts(&[(1, 1500)]),
                    make_full_box(b"stsc", 0, 0, &stsc_b),
                    build_stsz(&[4]),
                    make_full_box(b"stco", 0, 0, &[0, 0, 0, 1, 0, 0, 0, 0]),
                ]
                .concat(),
            );
            let minf = make_box(b"minf", &stbl);
            let mdia = make_box(
                b"mdia",
                &[build_mdhd(MOVIE_TIMESCALE, 1500), build_hdlr(b"vide", b"V\0"), minf].concat(),
            );
            let trak = make_box(
                b"trak",
                &[build_tkhd(1, 1500, false, 640, 480, 3, 0), mdia].concat(),
            );
            let moov = make_box(b"moov", &[build_mvhd(1500, 2), trak].concat());
            std::fs::write(&bad_stsc_path, [ftyp, moov].concat()).unwrap();
        }
        assert!(inspect_mp4_summary(&bad_stsc_path).is_err());

        // 3. External B-frame MP4 with `ctts` preserves exact composition offsets after trimming
        let bframe_src = dir.join("bframe_src.mp4");
        let bframe_dst = dir.join("bframe_dst.mp4");
        {
            let ftyp = make_box(b"ftyp", b"mp42\0\0\0\0isom");
            let stsd = make_full_box(b"stsd", 0, 0, &1u32.to_be_bytes());
            let sample_payload = [0xAAu8; 40]; // 10 samples * 4 bytes
            let ctts_vals = [1500i32, 3000, 0, 1500, 3000, 1500, 3000, 0, 1500, 3000];
            let mut stsc_b = Vec::new();
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            stsc_b.extend_from_slice(&10u32.to_be_bytes());
            stsc_b.extend_from_slice(&1u32.to_be_bytes());
            let build_moov_at = |off: u64| {
                let mut co64_b = Vec::new();
                co64_b.extend_from_slice(&1u32.to_be_bytes());
                co64_b.extend_from_slice(&off.to_be_bytes());
                let stbl = make_box(
                    b"stbl",
                    &[
                        stsd.clone(),
                        build_stts(&[(10, 9000)]), // 0.1s per frame -> 1.0s total
                        build_ctts(1, &ctts_vals),
                        build_stss(&[1, 6]), // keyframes at 0.0s and 0.5s
                        make_full_box(b"stsc", 0, 0, &stsc_b),
                        build_stsz(&[4; 10]),
                        make_full_box(b"co64", 0, 0, &co64_b),
                    ]
                    .concat(),
                );
                let minf = make_box(b"minf", &stbl);
                let mdia = make_box(
                    b"mdia",
                    &[build_mdhd(MOVIE_TIMESCALE, 90_000), build_hdlr(b"vide", b"V\0"), minf]
                        .concat(),
                );
                let trak = make_box(
                    b"trak",
                    &[build_tkhd(1, 90_000, false, 640, 480, 3, 0), mdia].concat(),
                );
                make_box(b"moov", &[build_mvhd(90_000, 2), trak].concat())
            };
            let trial = build_moov_at(0);
            let mdat_off = ftyp.len() as u64 + trial.len() as u64 + 8;
            let moov = build_moov_at(mdat_off);
            let mdat = make_box(b"mdat", &sample_payload);
            std::fs::write(&bframe_src, [ftyp, moov, mdat].concat()).unwrap();
        }
        let rep = trim_mp4_lossless(&bframe_src, &bframe_dst, 0.55, 1.0).expect("trim bframe");
        assert_eq!(rep.video_frames, 5);
        let mut f_dst = File::open(&bframe_dst).unwrap();
        let parsed_dst = parse_mp4_moov(&mut f_dst).expect("re-parse trimmed bframe mp4");
        assert_eq!(parsed_dst.tracks[0].ctts_version, 1);
        assert_eq!(
            parsed_dst.tracks[0].sample_ctts,
            vec![1500, 3000, 0, 1500, 3000],
            "Trimmed B-frame MP4 must preserve exact ctts composition offsets"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mp4_trim_rejects_corrupt_size64_header_under_16_bytes() {
        let dir = std::env::temp_dir().join("replayrs_mp4_trim_size64_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let bad = dir.join("bad_size64.mp4");

        // size32 == 1 (64-bit extended box) with invalid size64 == 10 (< 16-byte header)
        let mut raw = Vec::new();
        raw.extend_from_slice(&1u32.to_be_bytes());
        raw.extend_from_slice(b"moov");
        raw.extend_from_slice(&10u64.to_be_bytes());
        raw.extend_from_slice(&[0u8; 32]);
        std::fs::write(&bad, &raw).unwrap();

        assert!(
            inspect_mp4_summary(&bad).is_err(),
            "Corrupt 64-bit top-level box with size64 < 16 must be rejected cleanly"
        );

        // Deterministic fuzz-style malformed inputs must never panic
        let cases: &[&[u8]] = &[
            &[],
            &[0, 0, 0, 0],
            &[0xFF, 0xFF, 0xFF, 0xFF, b'm', b'o', b'o', b'v'],
            &[0, 0, 0, 8, b'm', b'o', b'o', b'v'],
            &[0, 0, 0, 16, b'm', b'o', b'o', b'v', 0, 0, 0, 8, b't', b'r', b'a', b'k'],
            &[0, 0, 0, 20, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0, 0, 0, 0, 0, 0, 0, 0],
        ];
        for (idx, payload) in cases.iter().enumerate() {
            let p = dir.join(format!("fuzz_{}.mp4", idx));
            std::fs::write(&p, payload).unwrap();
            assert!(
                inspect_mp4_summary(&p).is_err(),
                "Malformed case {} must return Err cleanly",
                idx
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_chapters_and_format_youtube_edl_and_three_track_trim() {
        let dir = std::env::temp_dir().join("replayrs_mp4_trim_chapters_3t_test");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("three_track_chapters.mp4");
        let dst = dir.join("three_track_trimmed.mp4");

        let sps_pps: Vec<u8> = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
        ];
        let video: Vec<EncodedVideoPacket> = (0..180i64)
            .map(|f| EncodedVideoPacket {
                data: PacketBytes::from(if f % 60 == 0 {
                    vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0xAA]
                } else {
                    vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x55]
                }),
                pts_100ns: ((f as u128 * 10_000_000) / 60) as i64,
                duration_100ns: 166_667,
                is_keyframe: f % 60 == 0,
            })
            .collect();
        let make_audio = |tag: u8| -> Vec<EncodedAudioPacket> {
            (0..140i64)
                .map(|a| EncodedAudioPacket {
                    data: PacketBytes::from([0x21u8, tag, (a & 0xFF) as u8, 0x60, 0x8C, 0x1C].as_slice()),
                    pts_100ns: ((a as u128 * 1024 * 10_000_000) / 48_000) as i64,
                    duration_100ns: 213_333,
                })
                .collect()
        };
        let snap = ReplaySnapshot {
            meta: StreamMeta {
                width: 1920,
                height: 1080,
                fps: 60,
                codec: VideoCodec::H264,
                video_bitrate_bps: 20_000_000,
                video_seq_header: sps_pps,
                audio_tracks: 3,
                audio_bitrate_bps: 192_000,
                audio_user_data: vec![0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
            },
            video,
            audio_track1: make_audio(1),
            audio_track2: make_audio(2),
            audio_track3: make_audio(3),
            bookmarks: vec![
                crate::ring_buffer::BookmarkEvent {
                    pts_100ns: 10_000_000,
                    label: "First Kill".to_string(),
                },
                crate::ring_buffer::BookmarkEvent {
                    pts_100ns: 20_000_000,
                    label: "Ace 勝利".to_string(),
                },
            ],
        };
        write_snapshot_mp4_single_pass(&snap, &src).expect("write 3-track chaptered mp4");

        let sum = inspect_mp4_summary(&src).expect("inspect 3-track");
        assert_eq!(sum.audio_tracks, 3);
        assert_eq!(sum.chapter_count, 3); // Start + First Kill + Ace

        let chs = extract_mp4_chapters(&src).expect("extract chapters");
        assert_eq!(chs.len(), 3);
        assert_eq!(chs[0].title, "Start");
        assert_eq!(chs[1].title, "First Kill");
        assert_eq!(chs[2].title, "Ace 勝利");
        let yt = format_chapters_youtube(&chs);
        assert!(yt.contains("00:00 Start\n00:01 First Kill\n00:02 Ace 勝利\n"), "got:\n{}", yt);
        let edl = format_chapters_edl("Clutch", &chs, 60);
        assert!(edl.contains("TITLE: Clutch") && edl.contains("|M:Ace 勝利"));

        // Verify lossless trim preserves all 3 audio tracks cleanly
        let rep = trim_mp4_lossless(&src, &dst, 1.0, 3.0).expect("trim 3-track");
        assert_eq!(rep.video_frames, 120);
        let dst_sum = inspect_mp4_summary(&dst).expect("inspect trimmed 3-track");
        assert_eq!(dst_sum.audio_tracks, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

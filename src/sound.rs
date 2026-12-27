use crate::config::{AppConfig, CustomSoundEntry, SoundEvent};
use crate::diag;
use crate::i18n::{self, ResolvedLang};
use std::f32::consts::PI;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYNC};
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFSourceReader, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFStartup, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_VERSION, MFSTARTUP_LITE,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

const SR: u32 = 48_000;
/// Cap decoded custom sounds to 12 seconds so accidentally selecting a long music track
/// cannot exhaust memory or stall playback.
const MAX_CUSTOM_FRAMES: usize = (SR as usize) * 12;
const CUSTOM_CACHE_CAPACITY: usize = 16;

#[derive(Debug, Clone, Copy)]
pub struct BuiltinSoundMeta {
    pub id: &'static str,
}

pub const BUILTIN_SOUNDS: &[BuiltinSoundMeta] = &[
    BuiltinSoundMeta { id: "builtin:velvet_double" },
    BuiltinSoundMeta { id: "builtin:velvet_single" },
    BuiltinSoundMeta { id: "builtin:crystal_chime" },
    BuiltinSoundMeta { id: "builtin:glass_ping" },
    BuiltinSoundMeta { id: "builtin:soft_marimba" },
    BuiltinSoundMeta { id: "builtin:camera_shutter" },
    BuiltinSoundMeta { id: "builtin:crisp_pop" },
    BuiltinSoundMeta { id: "builtin:retro_coin" },
    BuiltinSoundMeta { id: "builtin:cyber_pulse" },
    BuiltinSoundMeta { id: "builtin:warm_chord" },
    BuiltinSoundMeta { id: "builtin:soft_descend" },
    BuiltinSoundMeta { id: "builtin:error_tone" },
];

pub fn builtin_display_name(id: &str, lang: ResolvedLang) -> Option<&'static str> {
    let tr = i18n::strings(lang);
    match id {
        "builtin:velvet_double" => Some(tr.snd_preset_velvet_double),
        "builtin:velvet_single" => Some(tr.snd_preset_velvet_single),
        "builtin:crystal_chime" => Some(tr.snd_preset_crystal_chime),
        "builtin:glass_ping" => Some(tr.snd_preset_glass_ping),
        "builtin:soft_marimba" => Some(tr.snd_preset_soft_marimba),
        "builtin:camera_shutter" => Some(tr.snd_preset_camera_shutter),
        "builtin:crisp_pop" => Some(tr.snd_preset_crisp_pop),
        "builtin:retro_coin" => Some(tr.snd_preset_retro_coin),
        "builtin:cyber_pulse" => Some(tr.snd_preset_cyber_pulse),
        "builtin:warm_chord" => Some(tr.snd_preset_warm_chord),
        "builtin:soft_descend" => Some(tr.snd_preset_soft_descend),
        "builtin:error_tone" => Some(tr.snd_preset_error_tone),
        _ => None,
    }
}

pub fn resolve_sound_display_name(
    sound_id: &str,
    custom_sounds: &[CustomSoundEntry],
    lang: ResolvedLang,
) -> String {
    if let Some(name) = builtin_display_name(sound_id, lang) {
        return name.to_string();
    }
    if let Some(entry) = custom_sounds.iter().find(|c| c.id == sound_id) {
        let trimmed = entry.name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
        return Path::new(&entry.path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Custom Sound".to_string());
    }
    i18n::strings(lang).snd_preset_velvet_double.to_string()
}

pub fn make_unique_custom_sound_id(existing: &[CustomSoundEntry]) -> String {
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut seq = 1u64;
    loop {
        let cand = format!("custom:{}_{}", ts, seq);
        if !existing.iter().any(|c| c.id == cand) {
            return cand;
        }
        seq += 1;
    }
}

pub fn resolve_custom_sound_path(raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        crate::config::config_dir().join(p)
    }
}

/// Normalize a user-picked custom sound path for config storage.
/// In Portable Mode, files inside `base_dir` are stored as relative paths using Windows
/// case-insensitive prefix matching (handling mixed drive casing, `/` vs `\`, and `\\?\`).
pub fn format_custom_sound_path_for_config(
    path: &Path,
    base_dir: &Path,
    is_portable: bool,
) -> String {
    let strip_verbatim = |s: &str| -> String {
        let s = s.strip_prefix(r"\\?\").unwrap_or(s);
        s.replace('/', r"\")
    };
    if is_portable {
        let raw_p = strip_verbatim(&path.to_string_lossy());
        let raw_b = strip_verbatim(&base_dir.to_string_lossy())
            .trim_end_matches('\\')
            .to_string();
        if !raw_b.is_empty() {
            let p_low = raw_p.to_ascii_lowercase();
            let b_low = raw_b.to_ascii_lowercase();
            if let Some(rest) = p_low.strip_prefix(&b_low) {
                if rest.starts_with('\\') {
                    let rel = &raw_p[raw_b.len() + 1..];
                    if !rel.is_empty() {
                        return rel.to_string();
                    }
                }
            }
        }
    }
    path.to_string_lossy().to_string()
}

/// Self-contained snapshot of everything needed to fire a notification sound outside any lock/RefCell.
#[derive(Debug, Clone)]
pub struct SoundPlaybackSnapshot {
    pub master_enabled: bool,
    pub event_enabled: bool,
    pub volume: f32,
    pub sound_id: String,
    pub fallback_builtin_id: &'static str,
    pub custom_path: Option<PathBuf>,
}

impl SoundPlaybackSnapshot {
    pub fn from_config(cfg: &AppConfig, event: SoundEvent) -> Self {
        let trig = cfg.sound_events.trigger(event);
        let custom_path = cfg
            .custom_sounds
            .iter()
            .find(|c| c.id == trig.sound_id)
            .map(|c| resolve_custom_sound_path(&c.path));
        Self {
            master_enabled: cfg.play_save_sound,
            event_enabled: trig.enabled,
            volume: cfg.save_sound_volume,
            sound_id: trig.sound_id.clone(),
            fallback_builtin_id: event.default_sound_id(),
            custom_path,
        }
    }

    pub fn will_play(&self) -> bool {
        self.master_enabled && self.event_enabled && self.volume.clamp(0.0, 2.0) > 0.001
    }
}

static ACTIVE_WAV: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static PLAYBACK_GEN: AtomicU64 = AtomicU64::new(0);

struct CachedCustomPcm {
    path: PathBuf,
    mtime: Option<SystemTime>,
    len: u64,
    pcm: Arc<Vec<f32>>,
}

static CUSTOM_PCM_CACHE: Mutex<Vec<CachedCustomPcm>> = Mutex::new(Vec::new());

static PCM_VELVET_DOUBLE: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_VELVET_SINGLE: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_CRYSTAL_CHIME: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_GLASS_PING: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_SOFT_MARIMBA: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_CAMERA_SHUTTER: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_CRISP_POP: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_RETRO_COIN: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_CYBER_PULSE: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_WARM_CHORD: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_SOFT_DESCEND: OnceLock<Vec<f32>> = OnceLock::new();
static PCM_ERROR_TONE: OnceLock<Vec<f32>> = OnceLock::new();

fn builtin_pcm(id: &str) -> Option<&'static [f32]> {
    match id {
        "builtin:velvet_double" => Some(PCM_VELVET_DOUBLE.get_or_init(synth_velvet_double_tap)),
        "builtin:velvet_single" => Some(PCM_VELVET_SINGLE.get_or_init(synth_velvet_single_start)),
        "builtin:crystal_chime" => Some(PCM_CRYSTAL_CHIME.get_or_init(synth_crystal_chime)),
        "builtin:glass_ping" => Some(PCM_GLASS_PING.get_or_init(synth_glass_ping)),
        "builtin:soft_marimba" => Some(PCM_SOFT_MARIMBA.get_or_init(synth_soft_marimba)),
        "builtin:camera_shutter" => Some(PCM_CAMERA_SHUTTER.get_or_init(synth_camera_shutter)),
        "builtin:crisp_pop" => Some(PCM_CRISP_POP.get_or_init(synth_crisp_pop)),
        "builtin:retro_coin" => Some(PCM_RETRO_COIN.get_or_init(synth_retro_coin)),
        "builtin:cyber_pulse" => Some(PCM_CYBER_PULSE.get_or_init(synth_cyber_pulse)),
        "builtin:warm_chord" => Some(PCM_WARM_CHORD.get_or_init(synth_warm_chord)),
        "builtin:soft_descend" => Some(PCM_SOFT_DESCEND.get_or_init(synth_soft_descend)),
        "builtin:error_tone" => Some(PCM_ERROR_TONE.get_or_init(synth_error_tone)),
        _ => None,
    }
}

/// Play the configured sound for `event` (non-blocking for custom audio files).
pub fn play_event(cfg: &AppConfig, event: SoundEvent) {
    play_snapshot(SoundPlaybackSnapshot::from_config(cfg, event));
}

/// Play from a detached `SoundPlaybackSnapshot`.
pub fn play_snapshot(snap: SoundPlaybackSnapshot) {
    if !snap.master_enabled || !snap.event_enabled {
        return;
    }
    let vol = snap.volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }

    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;

    if let Some(pcm) = builtin_pcm(&snap.sound_id) {
        play_scaled_pcm(pcm, vol, gen);
        return;
    }

    if let Some(path) = snap.custom_path {
        if let Some(cached) = lookup_cached_custom_pcm(&path) {
            play_scaled_pcm(&cached, vol, gen);
            return;
        }
        let fallback_id = snap.fallback_builtin_id;
        let _ = std::thread::Builder::new()
            .name("sound_custom_play".to_string())
            .spawn(move || match load_or_decode_custom_pcm(&path) {
                Ok(pcm) => play_scaled_pcm(&pcm, vol, gen),
                Err(e) => {
                    diag::log_warn(
                        "sound",
                        &format!(
                            "Custom sound '{}' failed ({}); falling back to {}",
                            path.display(),
                            e,
                            fallback_id
                        ),
                    );
                    if let Some(fb) = builtin_pcm(fallback_id) {
                        play_scaled_pcm(fb, vol, gen);
                    }
                }
            });
        return;
    }

    if let Some(fb) = builtin_pcm(snap.fallback_builtin_id) {
        play_scaled_pcm(fb, vol, gen);
    }
}

/// Preview any built-in or custom sound immediately (returns `Err` for UI toast if custom file is invalid).
pub fn preview_sound(
    sound_id: &str,
    custom_sounds: &[CustomSoundEntry],
    volume: f32,
) -> Result<(), String> {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return Ok(());
    }
    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    if let Some(pcm) = builtin_pcm(sound_id) {
        play_scaled_pcm(pcm, vol, gen);
        return Ok(());
    }
    let Some(entry) = custom_sounds.iter().find(|c| c.id == sound_id) else {
        return Err("Sound not found".to_string());
    };
    let path = resolve_custom_sound_path(&entry.path);
    let pcm = load_or_decode_custom_pcm(&path)?;
    play_scaled_pcm(&pcm, vol, gen);
    Ok(())
}

/// Preview a custom sound file directly by raw config path (resolves portable relative paths too).
pub fn preview_custom_file(path: &Path, volume: f32) -> Result<(), String> {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return Ok(());
    }
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        crate::config::config_dir().join(path)
    };
    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let pcm = load_or_decode_custom_pcm(&resolved)?;
    play_scaled_pcm(&pcm, vol, gen);
    Ok(())
}

/// Legacy/CLI helper: Play Velvet Double Tap confirmation chime scaled by `volume` (0.0..=2.0).
pub fn play_save_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let base = PCM_VELVET_DOUBLE.get_or_init(synth_velvet_double_tap);
    play_scaled_pcm(base, vol, gen);
}

/// Legacy helper: Play single soft Velvet tap when manual recording begins.
#[allow(dead_code)]
pub fn play_rec_start_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let base = PCM_VELVET_SINGLE.get_or_init(synth_velvet_single_start);
    play_scaled_pcm(base, vol, gen);
}

/// Legacy helper: Play subtle downward tone on error scaled by `volume` (0.0..=2.0).
#[allow(dead_code)]
pub fn play_error_chime(volume: f32) {
    let vol = volume.clamp(0.0, 2.0);
    if vol <= 0.001 {
        return;
    }
    let gen = PLAYBACK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let base = PCM_ERROR_TONE.get_or_init(synth_error_tone);
    play_scaled_pcm(base, vol, gen);
}

fn play_scaled_pcm(base_stereo: &[f32], volume: f32, gen: u64) {
    if PLAYBACK_GEN.load(Ordering::Acquire) != gen {
        return;
    }
    let Ok(mut wav_guard) = ACTIVE_WAV.lock() else {
        return;
    };
    if PLAYBACK_GEN.load(Ordering::Acquire) != gen {
        return;
    }
    unsafe {
        // Synchronously stop any active in-memory playback before mutating ACTIVE_WAV
        let _ = PlaySoundW(PCWSTR::null(), None, SND_SYNC);
    }

    encode_scaled_wav(base_stereo, volume, &mut wav_guard);

    unsafe {
        let _ = PlaySoundW(
            PCWSTR(wav_guard.as_ptr() as *const u16),
            None,
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

fn lookup_cached_custom_pcm(path: &Path) -> Option<Arc<Vec<f32>>> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok();
    let len = meta.len();
    let Ok(mut cache) = CUSTOM_PCM_CACHE.lock() else {
        return None;
    };
    if let Some(pos) = cache
        .iter()
        .position(|c| c.path == path && c.mtime == mtime && c.len == len)
    {
        let item = cache.remove(pos);
        let pcm = item.pcm.clone();
        cache.push(item);
        return Some(pcm);
    }
    None
}

fn load_or_decode_custom_pcm(path: &Path) -> Result<Arc<Vec<f32>>, String> {
    if !path.is_file() {
        return Err(format!("Audio file not found: {}", path.display()));
    }
    let meta = fs::metadata(path).map_err(|e| format!("Cannot read file metadata: {}", e))?;
    let mtime = meta.modified().ok();
    let len = meta.len();
    if let Some(hit) = lookup_cached_custom_pcm(path) {
        return Ok(hit);
    }

    let pcm_vec = decode_audio_file_to_stereo_48k(path)?;
    let arc = Arc::new(pcm_vec);

    if let Ok(mut cache) = CUSTOM_PCM_CACHE.lock() {
        cache.retain(|c| c.path != path);
        if cache.len() >= CUSTOM_CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push(CachedCustomPcm {
            path: path.to_path_buf(),
            mtime,
            len,
            pcm: arc.clone(),
        });
    }
    Ok(arc)
}

/// Decode a custom audio file (`.wav`, `.mp3`, `.m4a`, `.aac`, `.flac`, `.wma`, `.ogg`)
/// into 48 kHz interleaved stereo `f32` PCM (capped at 12 seconds).
pub fn decode_audio_file_to_stereo_48k(path: &Path) -> Result<Vec<f32>, String> {
    const MAX_PURE_RUST_WAV_BYTES: u64 = 32 * 1024 * 1024;
    let is_wav = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false);
    if is_wav {
        let within_cap = fs::metadata(path)
            .map(|m| m.len() <= MAX_PURE_RUST_WAV_BYTES)
            .unwrap_or(false);
        if within_cap {
            if let Ok(bytes) = fs::read(path) {
                if let Ok(pcm) = decode_wav_bytes_to_stereo_48k(&bytes) {
                    return Ok(pcm);
                }
            }
        }
    }
    decode_via_media_foundation_to_stereo_48k(path)
}

/// Pure-Rust WAV decoder supporting 8/16/24/32-bit PCM & 32/64-bit IEEE float, mono/stereo/multichannel,
/// arbitrary sample rates (linearly resampled to 48 kHz), and RIFF extra chunks (`JUNK`/`LIST`/`fact`).
pub fn decode_wav_bytes_to_stereo_48k(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Not a valid RIFF/WAVE file".to_string());
    }

    let mut pos = 12usize;
    let mut fmt_found = false;
    let mut format_tag: u16 = 0;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut data_slice: Option<&[u8]> = None;

    while bytes.len().saturating_sub(pos) >= 8 {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(
            bytes[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| "Truncated WAV chunk header")?,
        ) as usize;
        pos += 8;
        let avail = bytes.len().saturating_sub(pos);
        let actual_size = chunk_size.min(avail);

        if chunk_id == b"fmt " && actual_size >= 16 {
            let c = &bytes[pos..pos + actual_size];
            format_tag = u16::from_le_bytes([c[0], c[1]]);
            channels = u16::from_le_bytes([c[2], c[3]]);
            sample_rate = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
            bits_per_sample = u16::from_le_bytes([c[14], c[15]]);
            // WAVE_FORMAT_EXTENSIBLE (0xFFFE): read real SubFormat tag (first 2 bytes of GUID at offset 24)
            if format_tag == 0xFFFE && actual_size >= 26 {
                format_tag = u16::from_le_bytes([c[24], c[25]]);
            }
            fmt_found = true;
            if data_slice.is_some() {
                break;
            }
        } else if chunk_id == b"data" && data_slice.is_none() {
            data_slice = Some(&bytes[pos..pos + actual_size]);
            if fmt_found {
                break;
            }
        }

        // RIFF chunks are word-aligned (padded to even size); saturating_add prevents 32-bit overflow
        let advance = chunk_size.saturating_add(chunk_size & 1);
        pos = pos.saturating_add(advance);
    }

    let data = data_slice.ok_or_else(|| "WAV missing data chunk".to_string())?;
    if !fmt_found || channels == 0 || sample_rate == 0 || sample_rate > 384_000 {
        return Err("Invalid WAV format parameters".to_string());
    }
    if !matches!(
        (format_tag, bits_per_sample),
        (1, 8 | 16 | 24 | 32) | (3, 32 | 64)
    ) {
        return Err(format!(
            "Unsupported WAV encoding (tag={}, bits={})",
            format_tag, bits_per_sample
        ));
    }
    let bytes_per_sample = (bits_per_sample as usize) / 8;
    let frame_bytes = bytes_per_sample * (channels as usize);
    if frame_bytes == 0 || data.len() < frame_bytes {
        return Err("WAV contains no audio frames".to_string());
    }

    // Cap source frames proportionally to MAX_CUSTOM_FRAMES at 48 kHz
    let max_src_frames = ((MAX_CUSTOM_FRAMES as u64) * (sample_rate as u64) / (SR as u64))
        .max(1) as usize;
    let total_frames = (data.len() / frame_bytes).min(max_src_frames);
    let mut src_stereo = Vec::with_capacity(total_frames * 2);

    let decode_sample = |slice: &[u8]| -> f32 {
        match (format_tag, bits_per_sample) {
            (1, 8) => (slice[0] as f32 - 128.0) / 128.0,
            (1, 16) => i16::from_le_bytes([slice[0], slice[1]]) as f32 / 32768.0,
            (1, 24) => {
                let raw = (slice[0] as i32)
                    | ((slice[1] as i32) << 8)
                    | ((slice[2] as i32) << 16);
                let signed = (raw << 8) >> 8;
                signed as f32 / 8_388_608.0
            }
            (1, 32) => {
                i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as f32
                    / 2_147_483_648.0
            }
            (3, 32) => {
                let v = f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                if v.is_finite() { v } else { 0.0 }
            }
            (3, 64) => {
                let v = f64::from_le_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ]);
                if v.is_finite() { v as f32 } else { 0.0 }
            }
            _ => 0.0,
        }
    };

    for f in 0..total_frames {
        let base = f * frame_bytes;
        if channels == 1 {
            let s = decode_sample(&data[base..base + bytes_per_sample]);
            src_stereo.push(s);
            src_stereo.push(s);
        } else {
            let l = decode_sample(&data[base..base + bytes_per_sample]);
            let r = decode_sample(&data[base + bytes_per_sample..base + bytes_per_sample * 2]);
            src_stereo.push(l);
            src_stereo.push(r);
        }
    }

    let mut out = if sample_rate == SR {
        src_stereo
    } else {
        resample_stereo_linear(&src_stereo, sample_rate, SR, MAX_CUSTOM_FRAMES)
    };
    apply_safe_tail_fade(&mut out);
    if out.is_empty() {
        return Err("Decoded WAV was empty".to_string());
    }
    Ok(out)
}

fn decode_via_media_foundation_to_stereo_48k(path: &Path) -> Result<Vec<f32>, String> {
    unsafe {
        let com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let com_inited = com_hr.is_ok();
        let res = decode_mf_inner(path);
        if com_inited {
            CoUninitialize();
        }
        res
    }
}

unsafe fn decode_mf_inner(path: &Path) -> Result<Vec<f32>, String> {
    static MF_INIT: OnceLock<bool> = OnceLock::new();
    let ok = *MF_INIT.get_or_init(|| MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok());
    if !ok {
        return Err("Media Foundation initialization failed".to_string());
    }

    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let reader: IMFSourceReader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None)
        .map_err(|e| format!("Unsupported or unreadable audio file: {}", e))?;

    let req = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {}", e))?;
    req.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
        .map_err(|e| format!("SetGUID major: {}", e))?;
    req.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
        .map_err(|e| format!("SetGUID subtype: {}", e))?;
    req.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
        .map_err(|e| format!("SetUINT32 bits: {}", e))?;

    // Request 48kHz stereo PCM first; if decoder refuses resampling, accept native rate/channels PCM
    let _ = req.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SR);
    let _ = req.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2);
    if reader
        .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &req)
        .is_err()
    {
        let fallback_req = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {}", e))?;
        fallback_req
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("SetGUID major: {}", e))?;
        fallback_req
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
            .map_err(|e| format!("SetGUID subtype: {}", e))?;
        fallback_req
            .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| format!("SetUINT32 bits: {}", e))?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                None,
                &fallback_req,
            )
            .map_err(|e| format!("Audio format unsupported by Media Foundation: {}", e))?;
    }

    let actual_mt = reader
        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)
        .map_err(|e| format!("GetCurrentMediaType: {}", e))?;
    let actual_sr = actual_mt
        .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
        .unwrap_or(SR)
        .clamp(8_000, 384_000);
    let actual_ch = actual_mt
        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
        .unwrap_or(2)
        .clamp(1, 8) as usize;

    let max_src_frames = ((MAX_CUSTOM_FRAMES as u64) * (actual_sr as u64) / (SR as u64))
        .max(1) as usize;
    let mut src_stereo: Vec<f32> = Vec::new();

    loop {
        if src_stereo.len() / 2 >= max_src_frames {
            break;
        }
        let mut flags = 0u32;
        let mut sample_opt = None;
        if reader
            .ReadSample(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                None,
                Some(&mut sample_opt),
            )
            .is_err()
        {
            break;
        }
        // MF_SOURCE_READERF_ENDOFSTREAM = 0x00000002
        if (flags & 0x2) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        let Ok(buf): Result<IMFMediaBuffer, _> = sample.ConvertToContiguousBuffer() else {
            continue;
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut cur_len = 0u32;
        if buf.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() && !ptr.is_null() {
            let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
            let frame_bytes = actual_ch * 2;
            let frames = slice.len() / frame_bytes;
            let remain = max_src_frames.saturating_sub(src_stereo.len() / 2);
            for f in 0..frames.min(remain) {
                let b = f * frame_bytes;
                let s0 = i16::from_le_bytes([slice[b], slice[b + 1]]) as f32 / 32768.0;
                let s1 = if actual_ch >= 2 {
                    i16::from_le_bytes([slice[b + 2], slice[b + 3]]) as f32 / 32768.0
                } else {
                    s0
                };
                src_stereo.push(s0);
                src_stereo.push(s1);
            }
            let _ = buf.Unlock();
        }
    }

    if src_stereo.is_empty() {
        return Err("Audio file contained no decodable audio".to_string());
    }
    let mut out = if actual_sr == SR {
        src_stereo
    } else {
        resample_stereo_linear(&src_stereo, actual_sr, SR, MAX_CUSTOM_FRAMES)
    };
    apply_safe_tail_fade(&mut out);
    Ok(out)
}

fn resample_stereo_linear(
    src_stereo: &[f32],
    src_sr: u32,
    dst_sr: u32,
    max_dst_frames: usize,
) -> Vec<f32> {
    let src_frames = src_stereo.len() / 2;
    if src_frames == 0 || src_sr == 0 {
        return Vec::new();
    }
    let dst_frames = (((src_frames as u64) * (dst_sr as u64)) / (src_sr as u64))
        .max(1)
        .min(max_dst_frames as u64) as usize;
    let ratio = src_sr as f64 / dst_sr as f64;
    let mut out = Vec::with_capacity(dst_frames * 2);
    for i in 0..dst_frames {
        let src_pos = i as f64 * ratio;
        let idx0 = (src_pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        let l = src_stereo[idx0 * 2] * (1.0 - frac) + src_stereo[idx1 * 2] * frac;
        let r = src_stereo[idx0 * 2 + 1] * (1.0 - frac) + src_stereo[idx1 * 2 + 1] * frac;
        out.push(l.clamp(-1.0, 1.0));
        out.push(r.clamp(-1.0, 1.0));
    }
    out
}

fn apply_safe_tail_fade(stereo: &mut [f32]) {
    let frames = stereo.len() / 2;
    let fade = frames.min(240);
    if fade == 0 {
        return;
    }
    for i in 0..fade {
        let f_idx = frames - 1 - i;
        let g = i as f32 / fade as f32;
        stereo[f_idx * 2] *= g;
        stereo[f_idx * 2 + 1] *= g;
    }
}

// =========================================================================
// 12 Built-in Synthesized Notification Sounds (48 kHz Stereo f32, Zero-Click)
// =========================================================================

fn smooth_attack(dt: f64, attack_sec: f64) -> f64 {
    let a = (dt / attack_sec).clamp(0.0, 1.0);
    0.5 - 0.5 * (a * std::f64::consts::PI).cos()
}

/// 1. Velvet Double Tap — warm, subtle low-mid double tap (signature ReplayRS sound)
fn synth_velvet_double_tap() -> Vec<f32> {
    let n = (SR as f64 * 0.24) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let taps: &[(f64, f64, f64, f64, f64)] = &[
        (0.000, 310.0, 0.34, 34.0, -0.10),
        (0.062, 465.0, 0.34, 28.0, 0.10),
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0f64;
        let mut sr = 0.0f64;
        for &(start, f, amp, dec, pan) in taps {
            if t >= start {
                let dt = t - start;
                let env = smooth_attack(dt, 0.002) * (-dt * dec).exp();
                let pitch_drop = f + 120.0 * (-dt * 120.0).exp();
                let s = (2.0 * std::f64::consts::PI * pitch_drop * dt).sin();
                let v = s * env * amp;
                sl += v * (1.0 - pan);
                sr += v * (1.0 + pan);
            }
        }
        let tail = ((n - 1 - i) as f64 / 180.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }
    stereo
}

/// 2. Velvet Single — single soft warm tap
fn synth_velvet_single_start() -> Vec<f32> {
    let n = (SR as f64 * 0.15) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let env = smooth_attack(t, 0.002) * (-t * 32.0).exp();
        let pitch = 380.0 + 100.0 * (-t * 110.0).exp();
        let v = (2.0 * std::f64::consts::PI * pitch * t).sin() * env * 0.34;
        let tail = ((n - 1 - i) as f64 / 160.0).min(1.0);
        let s = (v * tail) as f32;
        stereo[i * 2] = s;
        stereo[i * 2 + 1] = s;
    }
    stereo
}

/// 3. Crystal Chime — bright ascending two-note bell (C6 -> G6) with gentle harmonics
fn synth_crystal_chime() -> Vec<f32> {
    let n = (SR as f64 * 0.42) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let notes: &[(f64, f64, f64, f64)] = &[
        (0.000, 1046.50, 0.24, -0.14), // C6
        (0.075, 1567.98, 0.24, 0.14),  // G6
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0;
        let mut sr = 0.0;
        for &(start, f, amp, pan) in notes {
            if t >= start {
                let dt = t - start;
                let env1 = smooth_attack(dt, 0.003) * (-dt * 11.0).exp();
                let env2 = smooth_attack(dt, 0.002) * (-dt * 26.0).exp();
                let s = (2.0 * std::f64::consts::PI * f * dt).sin() * env1
                    + 0.28 * (2.0 * std::f64::consts::PI * f * 2.0 * dt).sin() * env2
                    + 0.10 * (2.0 * std::f64::consts::PI * f * 3.01 * dt).sin() * env2;
                let v = s * amp;
                sl += v * (1.0 - pan);
                sr += v * (1.0 + pan);
            }
        }
        let tail = ((n - 1 - i) as f64 / 240.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }
    stereo
}

/// 4. Glass Ping — pure airy macOS-style resonant single ping
fn synth_glass_ping() -> Vec<f32> {
    let n = (SR as f64 * 0.34) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let f = 1318.51; // E6
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let env = smooth_attack(t, 0.0025) * (-t * 13.5).exp();
        let over = smooth_attack(t, 0.0015) * (-t * 36.0).exp();
        let s = (2.0 * std::f64::consts::PI * f * t).sin() * env * 0.26
            + (2.0 * std::f64::consts::PI * (f * 2.756) * t).sin() * over * 0.09;
        let tail = ((n - 1 - i) as f64 / 220.0).min(1.0);
        let v = (s * tail) as f32;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }
    stereo
}

/// 5. Soft Marimba — warm wooden triad (E5 -> G#5 -> B5)
fn synth_soft_marimba() -> Vec<f32> {
    let n = (SR as f64 * 0.38) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let notes: &[(f64, f64, f64)] = &[
        (0.000, 659.25, -0.18), // E5
        (0.058, 830.61, 0.0),   // G#5
        (0.116, 987.77, 0.18),  // B5
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0;
        let mut sr = 0.0;
        for &(start, f, pan) in notes {
            if t >= start {
                let dt = t - start;
                let env = smooth_attack(dt, 0.002) * (-dt * 19.0).exp();
                let knock = smooth_attack(dt, 0.001) * (-dt * 95.0).exp();
                let s = (2.0 * std::f64::consts::PI * f * dt).sin() * env * 0.27
                    + (2.0 * std::f64::consts::PI * (f * 4.0) * dt).sin() * knock * 0.08;
                sl += s * (1.0 - pan);
                sr += s * (1.0 + pan);
            }
        }
        let tail = ((n - 1 - i) as f64 / 200.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }
    stereo
}

/// 6. Camera Shutter — crisp tactile mechanical double-click
fn synth_camera_shutter() -> Vec<f32> {
    let n = (SR as f64 * 0.16) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let mut rng: u32 = 0x1234_5678;
    let mut lp = 0.0f64;
    let clicks: &[(f64, f64, f64)] = &[
        (0.000, 1400.0, 0.36),
        (0.036, 1850.0, 0.30),
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        // Deterministic xorshift32 noise
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        let white = ((rng as f64) / (u32::MAX as f64)) * 2.0 - 1.0;
        lp += 0.28 * (white - lp);
        let hp = white - lp;

        let mut sig = 0.0;
        for &(start, body_f, amp) in clicks {
            if t >= start {
                let dt = t - start;
                let env_click = smooth_attack(dt, 0.0008) * (-dt * 150.0).exp();
                let env_body = smooth_attack(dt, 0.001) * (-dt * 80.0).exp();
                let body = (2.0 * std::f64::consts::PI * body_f * dt).sin() * env_body * 0.35;
                let snap = hp * env_click * 0.65;
                sig += (body + snap) * amp;
            }
        }
        let tail = ((n - 1 - i) as f64 / 120.0).min(1.0);
        let v = (sig * tail).clamp(-0.95, 0.95) as f32;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }
    stereo
}

/// 7. Minimal Pop — ultra-short clean bubble pop (great for bookmarks)
fn synth_crisp_pop() -> Vec<f32> {
    let n = (SR as f64 * 0.11) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let mut phase = 0.0f64;
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let freq = 420.0 + 540.0 * (1.0 - (-t * 55.0).exp());
        phase += 2.0 * std::f64::consts::PI * freq / SR as f64;
        let env = smooth_attack(t, 0.002) * (-t * 48.0).exp();
        let tail = ((n - 1 - i) as f64 / 120.0).min(1.0);
        let v = (phase.sin() * env * 0.36 * tail) as f32;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }
    stereo
}

/// 8. Retro Arcade — crisp warm 8-bit coin chime (B5 -> E6)
fn synth_retro_coin() -> Vec<f32> {
    let n = (SR as f64 * 0.32) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let (f, dt, dec) = if t < 0.072 {
            (987.77, t, 14.0) // B5
        } else {
            (1318.51, t - 0.072, 11.5) // E6
        };
        let env = smooth_attack(dt, 0.002) * (-dt * dec).exp();
        // Band-limited warm square wave (1st + 3rd + 5th harmonics)
        let w = 2.0 * std::f64::consts::PI * f * dt;
        let sq = w.sin() + 0.30 * (3.0 * w).sin() + 0.12 * (5.0 * w).sin();
        let tail = ((n - 1 - i) as f64 / 200.0).min(1.0);
        let v = (sq * env * 0.21 * tail) as f32;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }
    stereo
}

/// 9. Cyber Pulse — sleek sci-fi upward synth shimmer + sub lock-in
fn synth_cyber_pulse() -> Vec<f32> {
    let n = (SR as f64 * 0.30) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let mut p_l = 0.0f64;
    let mut p_r = 0.0f64;
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let base_f = 340.0 + 420.0 * (1.0 - (-t * 22.0).exp());
        p_l += 2.0 * std::f64::consts::PI * (base_f * 0.996) / SR as f64;
        p_r += 2.0 * std::f64::consts::PI * (base_f * 1.004) / SR as f64;
        let env = smooth_attack(t, 0.008) * (-t * 14.0).exp();
        let sub = (2.0 * std::f64::consts::PI * 190.0 * t).sin()
            * smooth_attack(t, 0.004)
            * (-t * 20.0).exp()
            * 0.18;
        let tail = ((n - 1 - i) as f64 / 220.0).min(1.0);
        stereo[i * 2] = (((p_l.sin() * 0.22 + (p_l * 2.0).sin() * 0.06) * env + sub) * tail) as f32;
        stereo[i * 2 + 1] = (((p_r.sin() * 0.22 + (p_r * 2.0).sin() * 0.06) * env + sub) * tail) as f32;
    }
    stereo
}

/// 10. Warm Chord — lush soft electric-piano Cmaj7 swell
fn synth_warm_chord() -> Vec<f32> {
    let n = (SR as f64 * 0.46) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let voices: &[(f64, f64, f64)] = &[
        (523.25, 0.000, -0.22), // C5
        (659.25, 0.018, -0.07), // E5
        (783.99, 0.036, 0.07),  // G5
        (987.77, 0.054, 0.22),  // B5
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0;
        let mut sr = 0.0;
        for &(f, start, pan) in voices {
            if t >= start {
                let dt = t - start;
                let env = smooth_attack(dt, 0.010) * (-dt * 8.5).exp();
                let s = ((2.0 * std::f64::consts::PI * f * dt).sin()
                    + 0.18 * (2.0 * std::f64::consts::PI * f * 2.0 * dt).sin() * (-dt * 18.0).exp())
                    * env
                    * 0.13;
                sl += s * (1.0 - pan);
                sr += s * (1.0 + pan);
            }
        }
        let tail = ((n - 1 - i) as f64 / 300.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }
    stereo
}

/// 11. Soft Descend — gentle calming two-note downward tone (for pause / stop)
fn synth_soft_descend() -> Vec<f32> {
    let n = (SR as f64 * 0.28) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let notes: &[(f64, f64, f64)] = &[
        (0.000, 587.33, 0.12),  // D5
        (0.075, 440.00, -0.12), // A4
    ];
    for i in 0..n {
        let t = i as f64 / SR as f64;
        let mut sl = 0.0;
        let mut sr = 0.0;
        for &(start, f, pan) in notes {
            if t >= start {
                let dt = t - start;
                let env = smooth_attack(dt, 0.003) * (-dt * 18.0).exp();
                let v = (2.0 * std::f64::consts::PI * f * dt).sin() * env * 0.25;
                sl += v * (1.0 - pan);
                sr += v * (1.0 + pan);
            }
        }
        let tail = ((n - 1 - i) as f64 / 200.0).min(1.0);
        stereo[i * 2] = (sl * tail) as f32;
        stereo[i * 2 + 1] = (sr * tail) as f32;
    }
    stereo
}

/// 12. Error Alert — subtle downward alert tone
fn synth_error_tone() -> Vec<f32> {
    let n = (SR as f32 * 0.28) as usize;
    let mut stereo = vec![0.0f32; n * 2];
    let notes: &[(f32, f32, f32, f32)] = &[
        (0.000, 380.0, 0.24, 20.0),
        (0.085, 270.0, 0.26, 18.0),
    ];
    for i in 0..n {
        let t = i as f32 / SR as f32;
        let mut sig = 0.0f32;
        for &(start, freq, amp, decay) in notes {
            if t >= start {
                let dt = t - start;
                let attack = (dt / 0.004).clamp(0.0, 1.0);
                let env = attack * (-dt * decay).exp();
                sig += (2.0 * PI * freq * dt).sin() * env * amp;
            }
        }
        let tail = ((n - 1 - i) as f32 / 180.0).min(1.0);
        let v = sig * tail;
        stereo[i * 2] = v;
        stereo[i * 2 + 1] = v;
    }
    stereo
}

fn encode_scaled_wav(base_stereo: &[f32], volume: f32, wav: &mut Vec<u8>) {
    let channels: u16 = 2;
    let data_bytes = (base_stereo.len() * 2) as u32;
    let byte_rate = SR * (channels as u32) * 2;
    let block_align = channels * 2;

    wav.clear();
    wav.reserve(44 + data_bytes as usize);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&SR.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    for &sample in base_stereo {
        let scaled = (sample * volume).clamp(-0.96, 0.96);
        let s16 = (scaled * i16::MAX as f32) as i16;
        wav.extend_from_slice(&s16.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_wav(
        format_tag: u16,
        channels: u16,
        sample_rate: u32,
        bits: u16,
        payload: &[u8],
        inject_junk_chunk: bool,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes()); // patched below
        out.extend_from_slice(b"WAVE");
        if inject_junk_chunk {
            out.extend_from_slice(b"JUNK");
            out.extend_from_slice(&5u32.to_le_bytes()); // odd size tests word-alignment padding
            out.extend_from_slice(b"hello\0");
        }
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&format_tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * (channels as u32) * (bits as u32 / 8);
        let block_align = channels * (bits / 8);
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        let riff_len = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff_len.to_le_bytes());
        out
    }

    #[test]
    fn all_12_builtin_sounds_synthesize_clean_finite_stereo_pcm() {
        assert_eq!(BUILTIN_SOUNDS.len(), 12);
        for meta in BUILTIN_SOUNDS {
            let pcm = builtin_pcm(meta.id).expect("builtin preset must synthesize");
            assert!(pcm.len() >= 4800, "{} too short", meta.id);
            assert_eq!(pcm.len() % 2, 0, "{} must be stereo", meta.id);
            let mut max_abs = 0.0f32;
            for &s in pcm {
                assert!(s.is_finite(), "{} produced NaN/Inf", meta.id);
                assert!(s.abs() <= 1.0, "{} clipped beyond 1.0: {}", meta.id, s);
                max_abs = max_abs.max(s.abs());
            }
            assert!(max_abs > 0.05, "{} is silent (max={})", meta.id, max_abs);
            // Tail ends cleanly near zero to prevent speaker clicks
            assert!(
                pcm[pcm.len() - 1].abs() < 0.01 && pcm[pcm.len() - 2].abs() < 0.01,
                "{} tail did not fade cleanly",
                meta.id
            );
            // Localized display name exists in all 4 languages
            for lang in [
                ResolvedLang::Ja,
                ResolvedLang::En,
                ResolvedLang::ZhCn,
                ResolvedLang::Ko,
            ] {
                assert!(
                    builtin_display_name(meta.id, lang).is_some(),
                    "{} missing name for {:?}",
                    meta.id,
                    lang
                );
            }
        }
    }

    #[test]
    fn wav_decoder_handles_pcm16_pcm24_float32_mono_resample_and_odd_chunks() {
        // 1) Mono 24kHz 16-bit PCM with odd-sized JUNK chunk -> resampled to 48kHz stereo
        let mut p16 = Vec::new();
        for i in 0..2400 {
            let v = ((i as f32 * 0.05).sin() * 16000.0) as i16;
            p16.extend_from_slice(&v.to_le_bytes());
        }
        let wav16 = make_test_wav(1, 1, 24_000, 16, &p16, true);
        let decoded16 = decode_wav_bytes_to_stereo_48k(&wav16).expect("decode 16-bit mono wav");
        assert_eq!(decoded16.len(), 4800 * 2);
        assert!(decoded16.iter().all(|s| s.is_finite() && s.abs() <= 1.0));

        // 2) Stereo 48kHz 32-bit IEEE float
        let mut pf32 = Vec::new();
        for i in 0..1000 {
            let v = (i as f32 * 0.1).sin() * 0.5;
            pf32.extend_from_slice(&v.to_le_bytes());
            pf32.extend_from_slice(&(-v).to_le_bytes());
        }
        let wav32 = make_test_wav(3, 2, 48_000, 32, &pf32, false);
        let decoded32 = decode_wav_bytes_to_stereo_48k(&wav32).expect("decode f32 stereo wav");
        assert_eq!(decoded32.len(), 1000 * 2);

        // 3) Stereo 48kHz 24-bit PCM
        let mut p24 = Vec::new();
        for _ in 0..500 {
            p24.extend_from_slice(&[0x00, 0x00, 0x40]); // +0.5
            p24.extend_from_slice(&[0x00, 0x00, 0xC0]); // -0.5
        }
        let wav24 = make_test_wav(1, 2, 48_000, 24, &p24, false);
        let decoded24 = decode_wav_bytes_to_stereo_48k(&wav24).expect("decode 24-bit stereo wav");
        assert_eq!(decoded24.len(), 500 * 2);
        assert!((decoded24[0] - 0.5).abs() < 0.01);
        assert!((decoded24[1] + 0.5).abs() < 0.01);

        // 4) Reject corrupt/truncated input cleanly
        assert!(decode_wav_bytes_to_stereo_48k(b"not a wav").is_err());
        assert!(decode_wav_bytes_to_stereo_48k(b"RIFF\x10\x00\x00\x00WAVE").is_err());
    }

    #[test]
    fn custom_sound_id_and_display_name_resolution() {
        let mut custom = Vec::new();
        for i in 0..10 {
            let id = make_unique_custom_sound_id(&custom);
            assert!(!custom.iter().any(|c: &CustomSoundEntry| c.id == id));
            custom.push(CustomSoundEntry {
                id,
                name: format!("My SFX {}", i),
                path: format!("C:\\sfx_{}.mp3", i),
            });
        }
        let target_id = custom[5].id.clone();
        assert_eq!(
            resolve_sound_display_name(&target_id, &custom, ResolvedLang::En),
            "My SFX 5"
        );
        // Unknown/deleted ID falls back safely to default preset name
        let fb = resolve_sound_display_name("custom:deleted_999", &custom, ResolvedLang::En);
        assert!(!fb.is_empty());
    }

    #[test]
    fn wav_edge_cases_portable_paths_and_media_foundation_decode() {
        // 1) WAV with `data` chunk BEFORE `fmt ` chunk (valid RIFF/WAVE)
        let mut p16 = Vec::new();
        for i in 0..480 {
            let v = ((i as f32 * 0.1).sin() * 16000.0) as i16;
            p16.extend_from_slice(&v.to_le_bytes());
        }
        let mut wav_data_first = Vec::new();
        wav_data_first.extend_from_slice(b"RIFF");
        wav_data_first.extend_from_slice(&0u32.to_le_bytes());
        wav_data_first.extend_from_slice(b"WAVE");
        wav_data_first.extend_from_slice(b"data");
        wav_data_first.extend_from_slice(&(p16.len() as u32).to_le_bytes());
        wav_data_first.extend_from_slice(&p16);
        wav_data_first.extend_from_slice(b"fmt ");
        wav_data_first.extend_from_slice(&16u32.to_le_bytes());
        wav_data_first.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav_data_first.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav_data_first.extend_from_slice(&48_000u32.to_le_bytes());
        wav_data_first.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
        wav_data_first.extend_from_slice(&2u16.to_le_bytes());
        wav_data_first.extend_from_slice(&16u16.to_le_bytes());
        let rl = (wav_data_first.len() - 8) as u32;
        wav_data_first[4..8].copy_from_slice(&rl.to_le_bytes());

        let r1 = decode_wav_bytes_to_stereo_48k(&wav_data_first)
            .expect("data-before-fmt WAV must decode");
        assert_eq!(r1.len(), 480 * 2);
        assert!(r1.iter().any(|&s| s.abs() > 0.1));

        // 2) Unsupported (format_tag=3, bits=16) and (format_tag=1, bits=12) must return Err
        let wav_bad_f16 = make_test_wav(3, 1, 48_000, 16, &p16, false);
        assert!(decode_wav_bytes_to_stereo_48k(&wav_bad_f16).is_err());
        let wav_bad_p12 = make_test_wav(1, 1, 48_000, 12, &p16, false);
        assert!(decode_wav_bytes_to_stereo_48k(&wav_bad_p12).is_err());

        // 3) Portable relative custom sound path resolves against config_dir(); absolute stays intact
        let rel = resolve_custom_sound_path("sounds\\chime.wav");
        assert_eq!(rel, crate::config::config_dir().join("sounds\\chime.wav"));
        let abs = resolve_custom_sound_path("C:\\Custom\\chime.mp3");
        assert_eq!(abs, PathBuf::from("C:\\Custom\\chime.mp3"));

        // 4) Exercise real Windows Media Foundation decoder end-to-end on a temp audio file
        let tmp_path = std::env::temp_dir().join(format!(
            "replayrs_mf_decode_test_{}.wav",
            std::process::id()
        ));
        let wav_ok = make_test_wav(1, 1, 24_000, 16, &p16, false);
        fs::write(&tmp_path, &wav_ok).expect("write temp wav");
        let mf_res = decode_via_media_foundation_to_stereo_48k(&tmp_path);
        let _ = fs::remove_file(&tmp_path);
        let mf_pcm = mf_res.expect("Media Foundation source reader must decode temp audio");
        assert!(mf_pcm.len() >= 960, "MF decoded PCM too short: {}", mf_pcm.len());
        assert_eq!(mf_pcm.len() % 2, 0);
        assert!(mf_pcm.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(mf_pcm.iter().any(|&s| s.abs() > 0.05));
    }

    #[test]
    fn custom_sound_x86_overflow_guard_unicode_mf_portable_paths_and_fallback_name() {
        // 1) Corrupt WAV with chunk_size = u32::MAX must return Err cleanly (never overflow on x86)
        let mut corrupt_max = Vec::new();
        corrupt_max.extend_from_slice(b"RIFF");
        corrupt_max.extend_from_slice(&36u32.to_le_bytes());
        corrupt_max.extend_from_slice(b"WAVE");
        corrupt_max.extend_from_slice(b"JUNK");
        corrupt_max.extend_from_slice(&u32::MAX.to_le_bytes());
        corrupt_max.resize(64, 0);
        assert!(decode_wav_bytes_to_stereo_48k(&corrupt_max).is_err());

        // 2) Unicode + `#` + `%20` filename through Windows Media Foundation
        let mut p16 = Vec::new();
        for i in 0..480 {
            let v = ((i as f32 * 0.1).sin() * 16000.0) as i16;
            p16.extend_from_slice(&v.to_le_bytes());
        }
        let wav_ok = make_test_wav(1, 1, 24_000, 16, &p16, false);
        let unicode_path = std::env::temp_dir().join(format!(
            "replayrs_通知音_알림_提示音 #1%20_{}.wav",
            std::process::id()
        ));
        fs::write(&unicode_path, &wav_ok).expect("write unicode wav");
        let mf_res = decode_via_media_foundation_to_stereo_48k(&unicode_path);
        let _ = fs::remove_file(&unicode_path);
        let mf_pcm = mf_res.expect("MF must decode Unicode/#/%%20 path");
        assert!(mf_pcm.len() >= 960 && mf_pcm.iter().any(|&s| s.abs() > 0.05));

        // 3) Empty/whitespace custom sound name mid-edit falls back to filename stem
        let entries = vec![CustomSoundEntry {
            id: "custom:blank".to_string(),
            name: "   ".to_string(),
            path: "C:\\Sounds\\my_chime.mp3".to_string(),
        }];
        assert_eq!(
            resolve_sound_display_name("custom:blank", &entries, ResolvedLang::En),
            "my_chime"
        );

        // 4) Case-insensitive & verbatim-prefix Windows Portable Mode relative path normalization
        let rel = format_custom_sound_path_for_config(
            Path::new(r"\\?\c:\Portable\ReplayRS\sounds\alert.mp3"),
            Path::new(r"C:\portable\replayrs\"),
            true,
        );
        assert_eq!(rel, r"sounds\alert.mp3");
        let outside = format_custom_sound_path_for_config(
            Path::new(r"D:\Music\bell.flac"),
            Path::new(r"C:\Portable\ReplayRS"),
            true,
        );
        assert_eq!(outside, r"D:\Music\bell.flac");
        let std_mode = format_custom_sound_path_for_config(
            Path::new(r"C:\Portable\ReplayRS\sounds\alert.mp3"),
            Path::new(r"C:\Portable\ReplayRS"),
            false,
        );
        assert_eq!(std_mode, r"C:\Portable\ReplayRS\sounds\alert.mp3");

        // 5) SoundPlaybackSnapshot::will_play respects master_enabled, event_enabled, and volume
        let mut cfg = AppConfig::default();
        assert!(SoundPlaybackSnapshot::from_config(&cfg, SoundEvent::ClipSaved).will_play());
        assert!(!SoundPlaybackSnapshot::from_config(&cfg, SoundEvent::Pause).will_play());
        cfg.play_save_sound = false;
        assert!(!SoundPlaybackSnapshot::from_config(&cfg, SoundEvent::ClipSaved).will_play());
        cfg.play_save_sound = true;
        cfg.save_sound_volume = 0.0;
        assert!(!SoundPlaybackSnapshot::from_config(&cfg, SoundEvent::ClipSaved).will_play());
    }
}

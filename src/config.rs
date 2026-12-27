use crate::i18n::{Language, ResolvedLang};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureTargetMode {
    Monitor,
    Window,
    Region,
}

impl CaptureTargetMode {
    pub fn short_label_i18n(&self, lang: ResolvedLang) -> &'static str {
        let s = crate::i18n::strings(lang);
        match self {
            CaptureTargetMode::Monitor => s.cap_mode_monitor,
            CaptureTargetMode::Window => s.cap_mode_window,
            CaptureTargetMode::Region => s.cap_mode_region,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CaptureBackend {
    #[default]
    Auto,
    DxgiDuplication,
    Wgc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum EncoderPreference {
    #[default]
    Auto,
    HardwareOnly,
    Amd,
    Nvidia,
    Intel,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RateControlMode {
    #[default]
    Vbr,
    Cbr,
    Quality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum EncoderQualityPreset {
    #[default]
    Speed,
    Balanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ProcessPriority {
    #[default]
    AboveNormal,
    Normal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn short_name(&self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionPreset {
    Native,
    P1440,
    P1080,
    P720,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioTrackMode {
    MixedSingleTrack,
    SeparateTwoTracks,
    /// 3-track ISO MP4: Track 1 = Mixed All (default=1 for Discord/Chrome/Photos),
    /// Track 2 = System Audio, Track 3 = Microphone (for Premiere / DaVinci Resolve).
    MixedPlusSeparateThreeTracks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ProcessLoopbackMode {
    #[default]
    Disabled,
    /// Capture ONLY the target process tree's audio (handle-less PID-only WASAPI Process Loopback).
    IncludeProcess,
    /// Capture all system audio EXCEPT the target process tree (e.g. exclude Discord/Spotify).
    ExcludeProcess,
}

/// Optional per-application automatic capture/encoding profile override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppProfile {
    pub enabled: bool,
    pub name: String,
    /// Target executable stem (e.g. "VALORANT-Win64-Shipping" or "Cyberpunk2077", `.exe` optional).
    pub process_exe: String,
    pub resolution_preset: Option<ResolutionPreset>,
    pub fps: Option<u32>,
    pub video_bitrate_mbps: Option<u32>,
    pub replay_duration_sec: Option<u32>,
    pub codec: Option<VideoCodec>,
}

impl Default for AppProfile {
    fn default() -> Self {
        Self {
            enabled: true,
            name: String::new(),
            process_exe: String::new(),
            resolution_preset: None,
            fps: None,
            video_bitrate_mbps: None,
            replay_duration_sec: None,
            codec: None,
        }
    }
}

impl AppProfile {
    pub fn matches_exe(&self, fg_exe_stem: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let target = self
            .process_exe
            .trim()
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        let fg = fg_exe_stem
            .trim()
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        !target.is_empty() && !fg.is_empty() && target.eq_ignore_ascii_case(fg)
    }

    pub fn apply_to(&self, base: &AppConfig) -> AppConfig {
        let mut eff = base.clone();
        if let Some(res) = self.resolution_preset {
            eff.resolution_preset = res;
        }
        if let Some(fps) = self.fps {
            eff.fps = fps;
        }
        if let Some(mbps) = self.video_bitrate_mbps {
            eff.video_bitrate_mbps = mbps;
        }
        if let Some(dur) = self.replay_duration_sec {
            eff.replay_duration_sec = dur;
        }
        if let Some(codec) = self.codec {
            eff.codec = codec;
        }
        eff.sanitize();
        eff
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub vk_code: u32,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        // Default: Ctrl + Shift + F10 (easy & non-conflicting, customizable in Settings UI)
        Self {
            ctrl: true,
            alt: false,
            shift: true,
            vk_code: 0x79, // VK_F10
        }
    }
}

impl HotkeyConfig {
    pub fn display_string(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(vk_to_name(self.vk_code));
        parts.join(" + ")
    }

    pub fn modifiers_win32(&self) -> u32 {
        let mut m = 0x4000u32; // MOD_NOREPEAT
        if self.alt {
            m |= 0x0001;
        }
        if self.ctrl {
            m |= 0x0002;
        }
        if self.shift {
            m |= 0x0004;
        }
        m
    }
}

pub fn vk_to_name(vk: u32) -> String {
    match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 => format!("{}", (vk as u8) as char),
        0x41..=0x5A => format!("{}", (vk as u8) as char),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        0x6A => "Num *".to_string(),
        0x6B => "Num +".to_string(),
        0x6D => "Num -".to_string(),
        0x6E => "Num .".to_string(),
        0x6F => "Num /".to_string(),
        0xBF => "/".to_string(),
        0xDC => "\\".to_string(),
        0xE2 => "\\ (JIS)".to_string(),
        0xBA => ":".to_string(),
        0xBB => ";".to_string(),
        0xBC => ",".to_string(),
        0xBD => "-".to_string(),
        0xBE => ".".to_string(),
        0xC0 => "@".to_string(),
        0xDB => "[".to_string(),
        0xDD => "]".to_string(),
        0xDE => "^".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x24 => "Home".to_string(),
        0x21 => "PageUp".to_string(),
        0x22 => "PageDown".to_string(),
        0x23 => "End".to_string(),
        0x2C => "PrintScreen".to_string(),
        0x13 => "Pause".to_string(),
        0x91 => "ScrollLock".to_string(),
        0x20 => "Space".to_string(),
        0x1C => "Convert".to_string(),
        0x1D => "NonConvert".to_string(),
        0x08 => "Backspace".to_string(),
        _ => {
            unsafe {
                use windows::Win32::UI::Input::KeyboardAndMouse::{
                    GetKeyNameTextW, MapVirtualKeyW, MAPVK_VK_TO_VSC,
                };
                let sc = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
                if sc != 0 {
                    let mut buf = [0u16; 64];
                    let len = GetKeyNameTextW((sc << 16) as i32, &mut buf);
                    if len > 0 {
                        let s = String::from_utf16_lossy(&buf[..len as usize])
                            .trim()
                            .to_string();
                        if !s.is_empty() {
                            return s;
                        }
                    }
                }
            }
            format!("VK_0x{:02X}", vk)
        }
    }
}

/// User-registered custom notification sound file (unlimited entries allowed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CustomSoundEntry {
    /// Unique stable ID, e.g. `"custom:1"`.
    pub id: String,
    /// User-editable display name.
    pub name: String,
    /// Full path to audio file (`.wav`, `.mp3`, `.m4a`, `.aac`, `.flac`, `.wma`, `.ogg`).
    pub path: String,
}

/// All supported notification sound trigger timings across ReplayRS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoundEvent {
    ClipSaved,
    RecStart,
    RecStop,
    Bookmark,
    Pause,
    Resume,
    ExportDone,
    ProfileSwitch,
    Error,
}

impl SoundEvent {
    pub const ALL: &'static [SoundEvent] = &[
        SoundEvent::ClipSaved,
        SoundEvent::RecStart,
        SoundEvent::RecStop,
        SoundEvent::Bookmark,
        SoundEvent::Pause,
        SoundEvent::Resume,
        SoundEvent::ExportDone,
        SoundEvent::ProfileSwitch,
        SoundEvent::Error,
    ];

    pub fn default_sound_id(self) -> &'static str {
        match self {
            SoundEvent::ClipSaved => "builtin:velvet_double",
            SoundEvent::RecStart => "builtin:velvet_single",
            SoundEvent::RecStop => "builtin:velvet_double",
            SoundEvent::Bookmark => "builtin:crisp_pop",
            SoundEvent::Pause => "builtin:soft_descend",
            SoundEvent::Resume => "builtin:glass_ping",
            SoundEvent::ExportDone => "builtin:crystal_chime",
            SoundEvent::ProfileSwitch => "builtin:cyber_pulse",
            SoundEvent::Error => "builtin:error_tone",
        }
    }

    pub fn default_enabled(self) -> bool {
        match self {
            SoundEvent::ClipSaved
            | SoundEvent::RecStart
            | SoundEvent::RecStop
            | SoundEvent::Bookmark
            | SoundEvent::ExportDone
            | SoundEvent::Error => true,
            SoundEvent::Pause | SoundEvent::Resume | SoundEvent::ProfileSwitch => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundTriggerConfig {
    pub enabled: bool,
    pub sound_id: String,
}

impl Default for SoundTriggerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sound_id: "builtin:velvet_double".to_string(),
        }
    }
}

impl SoundTriggerConfig {
    pub fn for_event(ev: SoundEvent) -> Self {
        Self {
            enabled: ev.default_enabled(),
            sound_id: ev.default_sound_id().to_string(),
        }
    }
}

fn def_snd_save() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::ClipSaved)
}
fn def_snd_rec_start() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::RecStart)
}
fn def_snd_rec_stop() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::RecStop)
}
fn def_snd_bookmark() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::Bookmark)
}
fn def_snd_pause() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::Pause)
}
fn def_snd_resume() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::Resume)
}
fn def_snd_export_done() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::ExportDone)
}
fn def_snd_profile_switch() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::ProfileSwitch)
}
fn def_snd_error() -> SoundTriggerConfig {
    SoundTriggerConfig::for_event(SoundEvent::Error)
}

/// Per-event notification sound routing (each timing can be toggled and assigned any built-in or custom sound).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundEventsConfig {
    #[serde(default = "def_snd_save")]
    pub on_save: SoundTriggerConfig,
    #[serde(default = "def_snd_rec_start")]
    pub on_rec_start: SoundTriggerConfig,
    #[serde(default = "def_snd_rec_stop")]
    pub on_rec_stop: SoundTriggerConfig,
    #[serde(default = "def_snd_bookmark")]
    pub on_bookmark: SoundTriggerConfig,
    #[serde(default = "def_snd_pause")]
    pub on_pause: SoundTriggerConfig,
    #[serde(default = "def_snd_resume")]
    pub on_resume: SoundTriggerConfig,
    #[serde(default = "def_snd_export_done")]
    pub on_export_done: SoundTriggerConfig,
    #[serde(default = "def_snd_profile_switch")]
    pub on_profile_switch: SoundTriggerConfig,
    #[serde(default = "def_snd_error")]
    pub on_error: SoundTriggerConfig,
}

impl Default for SoundEventsConfig {
    fn default() -> Self {
        Self {
            on_save: def_snd_save(),
            on_rec_start: def_snd_rec_start(),
            on_rec_stop: def_snd_rec_stop(),
            on_bookmark: def_snd_bookmark(),
            on_pause: def_snd_pause(),
            on_resume: def_snd_resume(),
            on_export_done: def_snd_export_done(),
            on_profile_switch: def_snd_profile_switch(),
            on_error: def_snd_error(),
        }
    }
}

impl SoundEventsConfig {
    pub fn trigger(&self, ev: SoundEvent) -> &SoundTriggerConfig {
        match ev {
            SoundEvent::ClipSaved => &self.on_save,
            SoundEvent::RecStart => &self.on_rec_start,
            SoundEvent::RecStop => &self.on_rec_stop,
            SoundEvent::Bookmark => &self.on_bookmark,
            SoundEvent::Pause => &self.on_pause,
            SoundEvent::Resume => &self.on_resume,
            SoundEvent::ExportDone => &self.on_export_done,
            SoundEvent::ProfileSwitch => &self.on_profile_switch,
            SoundEvent::Error => &self.on_error,
        }
    }

    pub fn trigger_mut(&mut self, ev: SoundEvent) -> &mut SoundTriggerConfig {
        match ev {
            SoundEvent::ClipSaved => &mut self.on_save,
            SoundEvent::RecStart => &mut self.on_rec_start,
            SoundEvent::RecStop => &mut self.on_rec_stop,
            SoundEvent::Bookmark => &mut self.on_bookmark,
            SoundEvent::Pause => &mut self.on_pause,
            SoundEvent::Resume => &mut self.on_resume,
            SoundEvent::ExportDone => &mut self.on_export_done,
            SoundEvent::ProfileSwitch => &mut self.on_profile_switch,
            SoundEvent::Error => &mut self.on_error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayCorner {
    TopRight,
    TopLeft,
    BottomRight,
    BottomLeft,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    // Localization & General
    pub language: Language,
    pub always_on_startup: bool,
    pub auto_start_windows: bool,
    pub auto_check_updates: bool,
    pub process_priority: ProcessPriority,
    pub organize_by_app: bool,
    pub output_dir: String,
    pub filename_prefix: String,
    pub mp4_faststart: bool,
    pub idle_vfr_power_save: bool,
    pub auto_pause_on_battery: bool,
    pub privacy_auto_pause: bool,
    pub privacy_auto_pause_apps: String,
    pub play_save_sound: bool,
    pub save_sound_volume: f32, // 0.0..2.0
    /// Unlimited user-added custom notification sounds.
    pub custom_sounds: Vec<CustomSoundEntry>,
    /// Per-event notification sound triggers & assigned sound IDs.
    pub sound_events: SoundEventsConfig,
    pub show_save_overlay: bool,
    pub show_live_rec_pill: bool,
    pub exclude_from_capture: bool,
    pub overlay_corner: OverlayCorner,
    pub overlay_duration_ms: u32,
    pub save_hotkey: HotkeyConfig,
    pub enable_quick_save_hotkey: bool,
    pub quick_save_duration_sec: u32,
    pub quick_save_hotkey: HotkeyConfig,
    pub enable_record_hotkey: bool,
    pub record_hotkey: HotkeyConfig,
    pub enable_bookmark_hotkey: bool,
    pub bookmark_hotkey: HotkeyConfig,
    /// Zero-polling RawInput (`RIDEV_INPUTSINK`) background gamepad save hotkey.
    pub enable_gamepad_hotkey: bool,
    /// Primary HID gamepad button usage index (`1..=32`, default `7` = Xbox View/Back/Select).
    pub gamepad_save_btn1: u16,
    /// Optional secondary HID chord button (`0` = single button, default `9` = L3 stick click).
    pub gamepad_save_btn2: u16,
    /// Optional per-application automatic encoding/duration profile overrides.
    pub app_profiles: Vec<AppProfile>,

    // Video & Capture Target
    pub capture_target: CaptureTargetMode,
    pub capture_backend: CaptureBackend,
    pub hdr_tonemap: bool,
    pub capture_cursor: bool,
    pub monitor_index: usize,
    pub target_window_title: String,
    pub target_window_exe: String,
    pub target_window_hwnd: usize,
    pub region_x: i32,
    pub region_y: i32,
    pub region_width: u32,
    pub region_height: u32,
    pub resolution_preset: ResolutionPreset,
    pub custom_width: u32,
    pub custom_height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
    pub encoder_preference: EncoderPreference,
    pub auto_codec_fallback: bool,
    pub allow_software_fallback: bool,
    pub encoder_quality_preset: EncoderQualityPreset,
    pub low_vram_dpb: bool,
    pub gpu_priority_boost: bool,
    pub rate_control: RateControlMode,
    pub video_bitrate_mbps: u32,
    pub keyframe_interval_sec: u32,
    pub replay_duration_sec: u32,

    // Audio
    pub capture_system_audio: bool,
    pub system_audio_device_id: String, // empty = Windows Default
    pub system_audio_volume: f32,       // 0.0..2.0
    pub process_loopback_mode: ProcessLoopbackMode,
    pub process_loopback_target_exe: String,
    pub capture_mic_audio: bool,
    pub mic_audio_device_id: String, // empty = Windows Default
    pub mic_audio_volume: f32,       // 0.0..2.0
    pub mic_dsp_enabled: bool,
    pub mic_rnnoise_enabled: bool,
    pub mic_gate_threshold_db: f32, // -80.0..-6.0 dBFS
    pub audio_track_mode: AudioTrackMode,
    pub audio_bitrate_kbps: u32, // 96 / 128 / 160 / 192
}

pub const DEFAULT_PRIVACY_PAUSE_APPS: &str =
    "1password, bitwarden, keepass, keepassxc, lastpass, enpass, dashlane, nordpass, protonpass";

/// Check whether a foreground executable stem matches any entry in the user's comma/semicolon-
/// separated privacy auto-pause list (case-insensitive, tolerates optional `.exe` suffix).
pub fn matches_privacy_app(exe_stem: &str, csv_list: &str) -> bool {
    let clean_stem = exe_stem
        .trim()
        .trim_end_matches(".exe")
        .trim_end_matches(".EXE");
    if clean_stem.is_empty() {
        return false;
    }
    csv_list.split([',', ';', '\n']).any(|entry| {
        let e = entry
            .trim()
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        !e.is_empty() && clean_stem.eq_ignore_ascii_case(e)
    })
}

impl Default for AppConfig {
    fn default() -> Self {
        let default_out = default_videos_dir();
        Self {
            language: Language::Auto,
            always_on_startup: true,
            auto_start_windows: false,
            auto_check_updates: true,
            process_priority: ProcessPriority::AboveNormal,
            organize_by_app: true,
            output_dir: default_out,
            filename_prefix: "Replay".to_string(),
            mp4_faststart: true,
            idle_vfr_power_save: true,
            auto_pause_on_battery: false,
            privacy_auto_pause: false,
            privacy_auto_pause_apps: DEFAULT_PRIVACY_PAUSE_APPS.to_string(),
            play_save_sound: true,
            save_sound_volume: 1.0,
            custom_sounds: Vec::new(),
            sound_events: SoundEventsConfig::default(),
            show_save_overlay: true,
            show_live_rec_pill: true,
            exclude_from_capture: true,
            overlay_corner: OverlayCorner::TopRight,
            overlay_duration_ms: 2600,
            save_hotkey: HotkeyConfig::default(),
            enable_quick_save_hotkey: false,
            quick_save_duration_sec: 30,
            quick_save_hotkey: HotkeyConfig {
                ctrl: true,
                alt: true,
                shift: false,
                vk_code: 0x79, // VK_F10
            },
            enable_record_hotkey: true,
            record_hotkey: HotkeyConfig {
                ctrl: true,
                alt: true,
                shift: false,
                vk_code: 0x78, // VK_F9
            },
            enable_bookmark_hotkey: false,
            bookmark_hotkey: HotkeyConfig {
                ctrl: true,
                alt: true,
                shift: false,
                vk_code: 0x42, // 'B'
            },
            enable_gamepad_hotkey: false,
            gamepad_save_btn1: 7, // View / Back / Share
            gamepad_save_btn2: 9, // L3 / Left Stick Click
            app_profiles: Vec::new(),

            capture_target: CaptureTargetMode::Monitor,
            capture_backend: CaptureBackend::Auto,
            hdr_tonemap: true,
            capture_cursor: true,
            monitor_index: 0,
            target_window_title: String::new(),
            target_window_exe: String::new(),
            target_window_hwnd: 0,
            region_x: 0,
            region_y: 0,
            region_width: 1280,
            region_height: 720,
            resolution_preset: ResolutionPreset::Native,
            custom_width: 1920,
            custom_height: 1080,
            fps: 60,
            codec: VideoCodec::Hevc,
            encoder_preference: EncoderPreference::Auto,
            auto_codec_fallback: true,
            allow_software_fallback: true,
            encoder_quality_preset: EncoderQualityPreset::Speed,
            low_vram_dpb: false,
            gpu_priority_boost: false,
            rate_control: RateControlMode::Vbr,
            video_bitrate_mbps: 25,
            keyframe_interval_sec: 2,
            replay_duration_sec: 60,

            capture_system_audio: true,
            system_audio_device_id: String::new(),
            system_audio_volume: 1.0,
            process_loopback_mode: ProcessLoopbackMode::Disabled,
            process_loopback_target_exe: String::new(),
            capture_mic_audio: true,
            mic_audio_device_id: String::new(),
            mic_audio_volume: 1.0,
            mic_dsp_enabled: false,
            mic_rnnoise_enabled: false,
            mic_gate_threshold_db: -42.0,
            audio_track_mode: AudioTrackMode::MixedSingleTrack,
            audio_bitrate_kbps: 192,
        }
    }
}

impl AppConfig {
    pub fn resolved_lang(&self) -> ResolvedLang {
        self.language.resolve()
    }

    /// Returns true if switching from `self` to `other` requires restarting the capture/encode/audio engine.
    /// Changes to language, hotkeys, overlay, sound, output folder, FastStart, priority, or autostart
    /// are applied live without losing the active RAM replay buffer!
    pub fn requires_engine_restart(&self, other: &AppConfig) -> bool {
        self.capture_target != other.capture_target
            || self.capture_backend != other.capture_backend
            || self.hdr_tonemap != other.hdr_tonemap
            || self.capture_cursor != other.capture_cursor
            || self.monitor_index != other.monitor_index
            || self.target_window_title != other.target_window_title
            || self.target_window_exe != other.target_window_exe
            || self.target_window_hwnd != other.target_window_hwnd
            || self.region_x != other.region_x
            || self.region_y != other.region_y
            || self.region_width != other.region_width
            || self.region_height != other.region_height
            || self.resolution_preset != other.resolution_preset
            || self.custom_width != other.custom_width
            || self.custom_height != other.custom_height
            || self.fps != other.fps
            || self.codec != other.codec
            || self.encoder_preference != other.encoder_preference
            || self.auto_codec_fallback != other.auto_codec_fallback
            || self.allow_software_fallback != other.allow_software_fallback
            || self.encoder_quality_preset != other.encoder_quality_preset
            || self.low_vram_dpb != other.low_vram_dpb
            || self.gpu_priority_boost != other.gpu_priority_boost
            || self.idle_vfr_power_save != other.idle_vfr_power_save
            || self.rate_control != other.rate_control
            || self.video_bitrate_mbps != other.video_bitrate_mbps
            || self.keyframe_interval_sec != other.keyframe_interval_sec
            || self.replay_duration_sec != other.replay_duration_sec
            || self.capture_system_audio != other.capture_system_audio
            || self.system_audio_device_id != other.system_audio_device_id
            || (self.system_audio_volume - other.system_audio_volume).abs() > 0.001
            || self.process_loopback_mode != other.process_loopback_mode
            || (self.process_loopback_mode != ProcessLoopbackMode::Disabled
                && !self
                    .process_loopback_target_exe
                    .trim()
                    .eq_ignore_ascii_case(other.process_loopback_target_exe.trim()))
            || self.capture_mic_audio != other.capture_mic_audio
            || self.mic_audio_device_id != other.mic_audio_device_id
            || (self.mic_audio_volume - other.mic_audio_volume).abs() > 0.001
            || self.mic_dsp_enabled != other.mic_dsp_enabled
            || (self.mic_dsp_enabled && self.mic_rnnoise_enabled != other.mic_rnnoise_enabled)
            || (self.mic_dsp_enabled
                && (self.mic_gate_threshold_db - other.mic_gate_threshold_db).abs() > 0.1)
            || self.audio_track_mode != other.audio_track_mode
            || self.audio_bitrate_kbps != other.audio_bitrate_kbps
    }

    pub fn resolve_dimensions(&self, native_w: u32, native_h: u32) -> (u32, u32) {
        let (w, h) = match self.resolution_preset {
            ResolutionPreset::Native => (native_w.max(64), native_h.max(64)),
            ResolutionPreset::P1440 => (2560, 1440),
            ResolutionPreset::P1080 => (1920, 1080),
            ResolutionPreset::P720 => (1280, 720),
            ResolutionPreset::Custom => (self.custom_width.max(320), self.custom_height.max(240)),
        };
        // NV12 and hardware encoders require even dimensions (>= 64x64)
        (((w / 2) * 2).max(64), ((h / 2) * 2).max(64))
    }

    pub fn estimated_ram_mb(&self) -> f64 {
        let video_bytes_per_sec = (self.video_bitrate_mbps as f64) * 1_000_000.0 / 8.0;
        let audio_tracks = match (
            self.capture_system_audio,
            self.capture_mic_audio,
            self.audio_track_mode,
        ) {
            (false, false, _) => 0.0,
            (true, true, AudioTrackMode::SeparateTwoTracks) => 2.0,
            (true, true, AudioTrackMode::MixedPlusSeparateThreeTracks) => 3.0,
            _ => 1.0,
        };
        let audio_bytes_per_sec = audio_tracks * (self.audio_bitrate_kbps as f64) * 1_000.0 / 8.0;
        let total_sec = (self.replay_duration_sec + self.keyframe_interval_sec.max(1)) as f64;
        ((video_bytes_per_sec + audio_bytes_per_sec) * total_sec) / (1024.0 * 1024.0)
    }

    /// Match an enabled per-app profile against `fg_exe_stem` and return `(index, effective_cfg)`.
    pub fn match_app_profile(&self, fg_exe_stem: &str) -> Option<(usize, AppConfig)> {
        for (i, p) in self.app_profiles.iter().enumerate() {
            if p.matches_exe(fg_exe_stem) {
                return Some((i, p.apply_to(self)));
            }
        }
        None
    }

    pub fn reset_preserving_user_paths(&self) -> Self {
        let mut def = Self::default();
        def.language = self.language;
        def.output_dir = self.output_dir.clone();
        def.save_hotkey = self.save_hotkey.clone();
        def.quick_save_hotkey = self.quick_save_hotkey.clone();
        def.enable_quick_save_hotkey = self.enable_quick_save_hotkey;
        def.quick_save_duration_sec = self.quick_save_duration_sec;
        def.record_hotkey = self.record_hotkey.clone();
        def.enable_record_hotkey = self.enable_record_hotkey;
        def.bookmark_hotkey = self.bookmark_hotkey.clone();
        def.enable_bookmark_hotkey = self.enable_bookmark_hotkey;
        def.auto_start_windows = self.auto_start_windows;
        def.custom_sounds = self.custom_sounds.clone();
        def.sanitize();
        def
    }

    pub fn sanitize(&mut self) {
        self.fps = self.fps.clamp(15, 120);
        self.video_bitrate_mbps = self.video_bitrate_mbps.clamp(2, 150);
        self.keyframe_interval_sec = self.keyframe_interval_sec.clamp(1, 5);
        self.replay_duration_sec = self.replay_duration_sec.clamp(5, 600);
        self.quick_save_duration_sec = self.quick_save_duration_sec.clamp(5, self.replay_duration_sec);
        self.custom_width = ((self.custom_width.clamp(320, 7680)) / 2) * 2;
        self.custom_height = ((self.custom_height.clamp(240, 4320)) / 2) * 2;
        self.region_x = self.region_x.max(0);
        self.region_y = self.region_y.max(0);
        self.region_width = ((self.region_width.clamp(64, 7680)) / 2) * 2;
        self.region_height = ((self.region_height.clamp(64, 4320)) / 2) * 2;
        self.system_audio_volume = if self.system_audio_volume.is_finite() {
            self.system_audio_volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.mic_audio_volume = if self.mic_audio_volume.is_finite() {
            self.mic_audio_volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.mic_gate_threshold_db = if self.mic_gate_threshold_db.is_finite() {
            self.mic_gate_threshold_db.clamp(-80.0, -6.0)
        } else {
            -42.0
        };
        self.gamepad_save_btn1 = self.gamepad_save_btn1.clamp(1, 32);
        if self.gamepad_save_btn2 > 32 {
            self.gamepad_save_btn2 = 0;
        }
        if self.gamepad_save_btn2 == self.gamepad_save_btn1 {
            self.gamepad_save_btn2 = 0;
        }
        if self.app_profiles.len() > 32 {
            self.app_profiles.truncate(32);
        }
        for p in &mut self.app_profiles {
            if let Some(ref mut fps) = p.fps {
                *fps = (*fps).clamp(15, 120);
            }
            if let Some(ref mut mbps) = p.video_bitrate_mbps {
                *mbps = (*mbps).clamp(2, 150);
            }
            if let Some(ref mut dur) = p.replay_duration_sec {
                *dur = (*dur).clamp(5, 600);
            }
        }
        self.save_sound_volume = if self.save_sound_volume.is_finite() {
            self.save_sound_volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        // Sanitize custom sounds without imposing any artificial count limit
        let mut seen_ids = std::collections::HashSet::new();
        let mut auto_seq: u64 = 1;
        for entry in &mut self.custom_sounds {
            entry.path = entry.path.trim().to_string();
            entry.name = entry.name.trim().to_string();
            if entry.name.is_empty() {
                entry.name = Path::new(&entry.path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Custom Sound".to_string());
            }
            if entry.id.trim().is_empty() || !seen_ids.insert(entry.id.clone()) {
                loop {
                    let cand = format!("custom:{}", auto_seq);
                    auto_seq += 1;
                    if seen_ids.insert(cand.clone()) {
                        entry.id = cand;
                        break;
                    }
                }
            }
        }
        for &ev in SoundEvent::ALL {
            let trig = self.sound_events.trigger_mut(ev);
            if trig.sound_id.trim().is_empty() {
                trig.sound_id = ev.default_sound_id().to_string();
            }
        }
        self.overlay_duration_ms = self.overlay_duration_ms.clamp(1000, 6000);
        self.audio_bitrate_kbps = match self.audio_bitrate_kbps {
            0..=112 => 96,
            113..=144 => 128,
            145..=176 => 160,
            _ => 192,
        };
        if self.output_dir.trim().is_empty() {
            self.output_dir = default_videos_dir();
        }
        let cleaned_prefix: String = self
            .filename_prefix
            .trim()
            .chars()
            .filter(|c| {
                !c.is_control()
                    && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            })
            .collect();
        self.filename_prefix = if cleaned_prefix.is_empty() {
            "Replay".to_string()
        } else {
            cleaned_prefix
        };
    }
}

/// Detect portable mode (cached in OnceLock to avoid repeated stat() syscalls on every log line).
pub fn is_portable_mode() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return is_portable_dir(dir);
            }
        }
        false
    })
}

fn is_portable_dir(dir: &Path) -> bool {
    const MARKERS: &[&str] = &[
        "portable",
        "portable.flag",
        "portable.txt",
        "ReplayRS.portable",
        "config.toml",
    ];
    MARKERS.iter().any(|m| dir.join(m).is_file())
}

pub fn config_dir() -> PathBuf {
    if is_portable_mode() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return dir.to_path_buf();
            }
        }
    }
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("ReplayRS")
}

pub fn legacy_config_path() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("AmdReplayRS").join("config.toml")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn config_file_mtime() -> Option<std::time::SystemTime> {
    fs::metadata(config_path()).ok()?.modified().ok()
}

/// Resolve the application / project root directory cleanly (supports running from root or target/.../release).
pub fn project_root_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let mut cur = Some(exe_dir);
            for _ in 0..5 {
                if let Some(d) = cur {
                    if d.join("Cargo.toml").exists() {
                        return d.to_path_buf();
                    }
                    cur = d.parent();
                }
            }
            return exe_dir.to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn default_videos_dir() -> String {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile).join("Videos").join("ReplayRS");
        return p.to_string_lossy().to_string();
    }
    "C:\\Replays".to_string()
}

fn legacy_default_videos_dir() -> Option<String> {
    std::env::var("USERPROFILE").ok().map(|profile| {
        PathBuf::from(profile)
            .join("Videos")
            .join("AmdReplayRS")
            .to_string_lossy()
            .to_string()
    })
}

/// Load `config.toml`, transparently migrating legacy `%APPDATA%\AmdReplayRS\config.toml` on first launch.
pub fn load_config() -> AppConfig {
    let path = config_path();
    let legacy = if is_portable_mode() {
        None
    } else {
        Some(legacy_config_path())
    };
    load_config_from_paths(&path, legacy.as_deref())
}

fn load_config_from_paths(primary: &Path, legacy: Option<&Path>) -> AppConfig {
    match fs::read_to_string(primary) {
        Ok(text) => match toml::from_str::<AppConfig>(&text) {
            Ok(mut cfg) => {
                cfg.sanitize();
                return cfg;
            }
            Err(e) => {
                crate::diag::log_warn(
                    "config",
                    &format!("config.toml parse failed (keeping file intact): {}", e),
                );
                let mut cfg = AppConfig::default();
                cfg.sanitize();
                return cfg;
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Transparent first-run migration from legacy AmdReplayRS config.toml
            if let Some(leg) = legacy {
                if let Ok(legacy_text) = fs::read_to_string(leg) {
                    if let Ok(mut migrated) = toml::from_str::<AppConfig>(&legacy_text) {
                        if let Some(old_def) = legacy_default_videos_dir() {
                            if migrated.output_dir.eq_ignore_ascii_case(&old_def)
                                && !Path::new(&migrated.output_dir).exists()
                            {
                                migrated.output_dir = default_videos_dir();
                            }
                        }
                        migrated.sanitize();
                        if let Some(parent) = primary.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if let Ok(serialized) = toml::to_string_pretty(&migrated) {
                            let _ = write_file_atomic(primary, serialized.as_bytes());
                        }
                        #[cfg(not(test))]
                        crate::diag::log_info(
                            "config",
                            &format!(
                                "Migrated legacy config from {} to {}",
                                leg.display(),
                                primary.display()
                            ),
                        );
                        return migrated;
                    }
                }
            }
            let cfg = AppConfig::default();
            if let Some(parent) = primary.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(serialized) = toml::to_string_pretty(&cfg) {
                let _ = write_file_atomic(primary, serialized.as_bytes());
            }
            cfg
        }
        Err(e) => {
            crate::diag::log_warn(
                "config",
                &format!("config.toml read failed (keeping file intact): {}", e),
            );
            let mut cfg = AppConfig::default();
            cfg.sanitize();
            cfg
        }
    }
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create config dir: {}", e))?;
    let mut clean = cfg.clone();
    clean.sanitize();
    let text = toml::to_string_pretty(&clean).map_err(|e| format!("Serialize error: {}", e))?;
    write_file_atomic(&config_path(), text.as_bytes())
}

pub fn export_config_to(cfg: &AppConfig, dest: &Path) -> Result<(), String> {
    let mut clean = cfg.clone();
    clean.sanitize();
    let text = toml::to_string_pretty(&clean).map_err(|e| format!("Serialize error: {}", e))?;
    write_file_atomic(dest, text.as_bytes())
}

pub fn import_config_from(src: &Path) -> Result<AppConfig, String> {
    let text = fs::read_to_string(src).map_err(|e| format!("Read error: {}", e))?;
    let mut cfg: AppConfig = toml::from_str(&text).map_err(|e| format!("TOML parse error: {}", e))?;
    cfg.sanitize();
    Ok(cfg)
}

fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let pid = std::process::id();
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dest.with_extension(format!("toml.tmp.{}.{}", pid, seq));
    fs::write(&tmp, bytes).map_err(|e| format!("Temp write error: {}", e))?;
    if let Err(rename_err) = fs::rename(&tmp, dest) {
        let write_res = fs::write(dest, bytes);
        let _ = fs::remove_file(&tmp);
        write_res.map_err(|e| format!("Write error (rename: {} / fallback: {})", rename_err, e))?;
    }
    Ok(())
}

/// Register or remove current executable from HKCU\...\Run under "ReplayRS",
/// and always clean up the legacy "AmdReplayRS" startup entry to prevent duplicate launches.
/// In Portable Mode, never touches the host Windows Registry.
pub fn apply_windows_autostart(enable: bool) -> Result<(), String> {
    if is_portable_mode() {
        return Ok(());
    }
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_SZ,
    };

    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let exe_str = format!("\"{}\"", exe.to_string_lossy());
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "ReplayRS\0".encode_utf16().collect();
    let legacy_val_name: Vec<u16> = "AmdReplayRS\0".encode_utf16().collect();

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        );
        if status.is_err() {
            return Err(format!("RegOpenKeyExW failed: {:?}", status));
        }
        // Always clean legacy AmdReplayRS Run entry so upgrading never launches two daemons
        let _ = RegDeleteValueW(hkey, PCWSTR(legacy_val_name.as_ptr()));
        let res = if enable {
            let data: Vec<u16> = exe_str.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(bytes))
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr()));
            windows::Win32::Foundation::ERROR_SUCCESS
        };
        let _ = RegCloseKey(hkey);
        let _ = PWSTR::null();
        if res.is_err() {
            return Err(format!("RegSetValueExW failed: {:?}", res));
        }
    }
    Ok(())
}

/// On daemon startup, if Windows autostart is enabled (e.g. migrated from legacy AmdReplayRS)
/// and either the legacy `AmdReplayRS` Run entry still exists or `ReplayRS` is missing,
/// automatically migrate/sync the Run entry to the running `ReplayRS.exe`.
pub fn sync_autostart_migration_if_needed(auto_start_enabled: bool) {
    if !auto_start_enabled || is_portable_mode() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let lower = exe.to_string_lossy().to_ascii_lowercase();
        if lower.contains("\\target\\") || lower.contains("\\temp\\") {
            return;
        }
    }
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Run\0"
        .encode_utf16()
        .collect();
    let cur_name: Vec<u16> = "ReplayRS\0".encode_utf16().collect();
    let legacy_name: Vec<u16> = "AmdReplayRS\0".encode_utf16().collect();

    let needs_sync = unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
        .is_err()
        {
            return;
        }
        let has_legacy =
            RegQueryValueExW(hkey, PCWSTR(legacy_name.as_ptr()), None, None, None, None).is_ok();
        let has_cur =
            RegQueryValueExW(hkey, PCWSTR(cur_name.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        has_legacy || !has_cur
    };

    if needs_sync {
        if let Err(e) = apply_windows_autostart(true) {
            crate::diag::log_warn("config", &format!("Autostart migration sync failed: {}", e));
        } else {
            crate::diag::log_info(
                "config",
                "Synced Windows autostart entry to ReplayRS (legacy AmdReplayRS entry removed)",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_preserves_user_paths_hotkeys_and_language() {
        let mut cfg = AppConfig::default();
        cfg.language = Language::En;
        cfg.output_dir = "D:\\Captures\\ReplayRS".to_string();
        cfg.auto_start_windows = true;
        cfg.save_hotkey = HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: false,
            vk_code: 0xBF,
        };
        cfg.video_bitrate_mbps = 120;
        let reset = cfg.reset_preserving_user_paths();
        assert_eq!(reset.language, Language::En);
        assert_eq!(reset.output_dir, "D:\\Captures\\ReplayRS");
        assert!(reset.auto_start_windows);
        assert_eq!(reset.save_hotkey.vk_code, 0xBF);
        assert_eq!(reset.video_bitrate_mbps, AppConfig::default().video_bitrate_mbps);
        assert!(reset.exclude_from_capture);
        assert!(reset.show_live_rec_pill);
        assert!(reset.mp4_faststart);
    }

    #[test]
    fn legacy_amdreplayrs_config_migrates_cleanly() {
        let base = std::env::temp_dir().join("replayrs_legacy_migration_test");
        let _ = fs::remove_dir_all(&base);
        let legacy_dir = base.join("AmdReplayRS");
        let new_dir = base.join("ReplayRS");
        fs::create_dir_all(&legacy_dir).unwrap();
        let legacy_toml = r#"
always_on_startup = true
auto_start_windows = true
organize_by_app = true
output_dir = 'D:\Captures\ReplayRS'
play_save_sound = true
save_sound_volume = 0.2
overlay_duration_ms = 1500
enable_record_hotkey = false
capture_target = "Monitor"
fps = 60
codec = "Hevc"
video_bitrate_mbps = 30
keyframe_interval_sec = 1
replay_duration_sec = 360
capture_system_audio = true
capture_mic_audio = false

[save_hotkey]
ctrl = true
alt = true
shift = false
vk_code = 191
"#;
        let leg_path = legacy_dir.join("config.toml");
        let new_path = new_dir.join("config.toml");
        fs::write(&leg_path, legacy_toml).unwrap();

        let cfg = load_config_from_paths(&new_path, Some(&leg_path));
        assert_eq!(cfg.output_dir, "D:\\Captures\\ReplayRS");
        assert_eq!(cfg.replay_duration_sec, 360);
        assert_eq!(cfg.video_bitrate_mbps, 30);
        assert_eq!(cfg.keyframe_interval_sec, 1);
        assert_eq!(cfg.save_hotkey.vk_code, 191);
        assert!(cfg.auto_start_windows);
        assert!(!cfg.capture_mic_audio);
        assert_eq!(cfg.language, Language::Auto);
        assert_eq!(cfg.capture_backend, CaptureBackend::Auto);
        assert!(cfg.auto_codec_fallback);
        assert!(cfg.allow_software_fallback);
        assert!(cfg.mp4_faststart);
        assert!(new_path.exists(), "migrated config.toml must be written");
        assert!(leg_path.exists(), "legacy config.toml must remain untouched as backup");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn light_config_changes_do_not_require_engine_restart() {
        let a = AppConfig::default();
        let mut b = a.clone();
        b.language = Language::En;
        b.save_sound_volume = 0.4;
        b.overlay_corner = OverlayCorner::BottomLeft;
        b.output_dir = "D:\\Clips".to_string();
        b.mp4_faststart = false;
        b.save_hotkey.vk_code = 0x7A;
        assert!(!a.requires_engine_restart(&b));

        b.fps = 120;
        assert!(a.requires_engine_restart(&b));
    }

    #[test]
    fn portable_mode_marker_detected() {
        let dir = std::env::temp_dir().join("replayrs_portable_marker_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(!is_portable_dir(&dir));
        fs::write(dir.join("portable.txt"), b"").unwrap();
        assert!(is_portable_dir(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extended_vk_names() {
        assert_eq!(vk_to_name(0x13), "Pause");
        assert_eq!(vk_to_name(0x2C), "PrintScreen");
        assert_eq!(vk_to_name(0x65), "Num 5");
        assert_eq!(vk_to_name(0xBF), "/");
        assert_eq!(vk_to_name(0xE2), "\\ (JIS)");
    }

    #[test]
    fn atomic_write_replaces_cleanly_without_leftover_tmp() {
        let dir = std::env::temp_dir().join("replayrs_cfg_atomic_test");
        let _ = fs::create_dir_all(&dir);
        let target = dir.join("config.toml");
        write_file_atomic(&target, b"fps = 60\n").expect("first write");
        write_file_atomic(&target, b"fps = 120\n").expect("second atomic replace");
        assert_eq!(fs::read_to_string(&target).unwrap(), "fps = 120\n");
        let tmp = target.with_extension(format!("toml.tmp.{}", std::process::id()));
        assert!(!tmp.exists(), "temp file must not remain after rename");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_toml_defaults_new_v230_encoder_fields() {
        let minimal = r#"
fps = 60
codec = "Hevc"
video_bitrate_mbps = 25
"#;
        let cfg: AppConfig = toml::from_str(minimal).expect("deserialize legacy toml");
        assert_eq!(cfg.encoder_quality_preset, EncoderQualityPreset::Speed);
        assert!(!cfg.low_vram_dpb);
        assert!(!cfg.gpu_priority_boost);

        let mut changed = cfg.clone();
        changed.encoder_quality_preset = EncoderQualityPreset::Balanced;
        assert!(cfg.requires_engine_restart(&changed));
        changed = cfg.clone();
        changed.low_vram_dpb = true;
        assert!(cfg.requires_engine_restart(&changed));
        changed = cfg.clone();
        changed.gpu_priority_boost = true;
        assert!(cfg.requires_engine_restart(&changed));
    }

    #[test]
    fn privacy_app_matcher_and_new_v240_fields() {
        assert!(matches_privacy_app("1Password", DEFAULT_PRIVACY_PAUSE_APPS));
        assert!(matches_privacy_app("KeePassXC.exe", DEFAULT_PRIVACY_PAUSE_APPS));
        assert!(matches_privacy_app("bitwarden", "obs64.exe; Bitwarden , keepass"));
        assert!(!matches_privacy_app("TslGame", DEFAULT_PRIVACY_PAUSE_APPS));
        assert!(!matches_privacy_app("", DEFAULT_PRIVACY_PAUSE_APPS));

        let a = AppConfig::default();
        let mut b = a.clone();
        b.privacy_auto_pause = true;
        b.enable_bookmark_hotkey = true;
        assert!(!a.requires_engine_restart(&b));

        b.mic_dsp_enabled = true;
        assert!(a.requires_engine_restart(&b));

        // Per-App Auto Profiles, Process Loopback, RNNoise, 3-track MP4 & Gamepad sanitize
        let mut base = AppConfig::default();
        base.audio_track_mode = AudioTrackMode::MixedPlusSeparateThreeTracks;
        assert!(base.estimated_ram_mb() > a.estimated_ram_mb());

        base.app_profiles.push(AppProfile {
            enabled: true,
            name: "Valorant".to_string(),
            process_exe: "VALORANT-Win64-Shipping.exe".to_string(),
            resolution_preset: Some(ResolutionPreset::P1080),
            fps: Some(120),
            video_bitrate_mbps: Some(40),
            replay_duration_sec: Some(90),
            codec: Some(VideoCodec::H264),
        });
        let (idx, eff) = base
            .match_app_profile("valorant-win64-shipping")
            .expect("profile should match case-insensitively without .exe");
        assert_eq!(idx, 0);
        assert_eq!(eff.fps, 120);
        assert_eq!(eff.video_bitrate_mbps, 40);
        assert_eq!(eff.replay_duration_sec, 90);
        assert_eq!(eff.codec, VideoCodec::H264);
        assert_eq!(eff.resolution_preset, ResolutionPreset::P1080);
        assert!(base.match_app_profile("notepad").is_none());

        // Gamepad same-button deduplication & bounds clamping
        base.gamepad_save_btn1 = 99;
        base.gamepad_save_btn2 = 32;
        base.sanitize();
        assert_eq!(base.gamepad_save_btn1, 32);
        assert_eq!(base.gamepad_save_btn2, 0);

        // Process loopback & RNNoise restart checks
        let mut pl = AppConfig::default();
        pl.process_loopback_mode = ProcessLoopbackMode::ExcludeProcess;
        pl.process_loopback_target_exe = "Discord".to_string();
        assert!(a.requires_engine_restart(&pl));
        let mut rn = AppConfig::default();
        rn.mic_dsp_enabled = true;
        let mut rn2 = rn.clone();
        rn2.mic_rnnoise_enabled = true;
        assert!(rn.requires_engine_restart(&rn2));
    }

    #[test]
    fn unlimited_custom_sounds_and_event_triggers_roundtrip_without_restart() {
        let base = AppConfig::default();
        let mut cfg = base.clone();
        // Add 60 custom sounds to verify there is no artificial cap
        for i in 0..60 {
            cfg.custom_sounds.push(CustomSoundEntry {
                id: format!("custom:user_{}", i),
                name: format!("Sound {}", i),
                path: format!("C:\\Sounds\\sfx_{}.wav", i),
            });
        }
        cfg.sound_events.on_save.sound_id = "custom:user_59".to_string();
        cfg.sound_events.on_pause.enabled = true;
        cfg.sound_events.on_pause.sound_id = "builtin:soft_descend".to_string();
        cfg.sound_events.on_profile_switch.enabled = true;
        cfg.sound_events.on_profile_switch.sound_id = "builtin:cyber_pulse".to_string();

        // Changing sounds & event triggers must never require an engine restart
        assert!(!base.requires_engine_restart(&cfg));

        let serialized = toml::to_string_pretty(&cfg).expect("serialize custom sounds");
        let mut parsed: AppConfig = toml::from_str(&serialized).expect("deserialize custom sounds");
        parsed.sanitize();
        assert_eq!(parsed.custom_sounds.len(), 60);
        assert_eq!(parsed.sound_events.on_save.sound_id, "custom:user_59");
        assert!(parsed.sound_events.on_pause.enabled);
        assert!(parsed.sound_events.on_profile_switch.enabled);

        // Legacy TOML without sound_events/custom_sounds populates clean defaults
        let legacy: AppConfig = toml::from_str("play_save_sound = true\nsave_sound_volume = 0.75\n")
            .expect("parse legacy");
        assert!(legacy.custom_sounds.is_empty());
        assert!(legacy.sound_events.on_save.enabled);
        assert_eq!(
            legacy.sound_events.on_save.sound_id,
            SoundEvent::ClipSaved.default_sound_id()
        );
        assert!(!legacy.sound_events.on_pause.enabled);
        assert!(legacy.sound_events.on_export_done.enabled);
    }
}

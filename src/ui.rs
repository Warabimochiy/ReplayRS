use crate::audio;
use crate::brand_icon::{self, IconState};
use crate::compat::{self, CompatReport};
use crate::config::{
    self, vk_to_name, AppConfig, AppProfile, AudioTrackMode, CaptureBackend, CaptureTargetMode,
    CustomSoundEntry, EncoderPreference, EncoderQualityPreset, HotkeyConfig, OverlayCorner,
    ProcessLoopbackMode, ProcessPriority, RateControlMode, ResolutionPreset, SoundEvent,
    VideoCodec,
};
use crate::devices::{
    enumerate_audio_devices, enumerate_capturable_windows, enumerate_monitors,
    matches_target_window, AudioDeviceInfo, MonitorInfo, WindowInfo,
};
use crate::diag;
use crate::discord_compress::{self, DiscordCompressReport};
use crate::hybrid_mp4;
use crate::i18n::{self, Language, ResolvedLang};
use crate::mp4_trim;
use crate::overlay::{self, OverlayTone};
use crate::region_select::{self, SelectedRegion};
use crate::sound;
use crate::telemetry::{SharedTelemetry, TelemetrySnapshot};
use crate::tray;
use crate::updater::{self, ReleaseInfo, UpdateCheckOutcome, UpdateDownloadEvent};
use eframe::egui::{
    self, Color32, FontFamily, FontId, Margin, Pos2, Rect, Rounding, Sense, Stroke, TextStyle, Vec2,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_ALREADY_EXISTS, GENERIC_READ, HWND, LPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DWMWINDOWATTRIBUTE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileSizeEx, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
    OPEN_EXISTING,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

const SETTINGS_WINDOW_TITLE: &str = "ReplayRS";

// =========================================================================
// Design Tokens — Apple HIG Dark Neutral + Fluent Design 2 Dark + Linear
// =========================================================================
const BG_CANVAS: Color32 = Color32::from_rgb(19, 19, 22);        // #131316
const BG_SIDEBAR: Color32 = Color32::from_rgb(24, 24, 28);       // #18181C
const BG_CARD: Color32 = Color32::from_rgb(29, 29, 34);          // #1D1D22
const BG_CONTROL: Color32 = Color32::from_rgb(38, 38, 44);       // #26262C
const BG_CONTROL_HOVER: Color32 = Color32::from_rgb(48, 48, 56); // #303038
const BG_WELL: Color32 = Color32::from_rgb(16, 16, 19);          // #101013

const BORDER_HAIRLINE: Color32 = Color32::from_rgb(42, 42, 49);  // #2A2A31
const BORDER_STRONG: Color32 = Color32::from_rgb(62, 62, 72);    // #3E3E48
const GLASS_TOP_HIGHLIGHT: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 18);

const TEXT_PRIMARY: Color32 = Color32::from_rgb(245, 245, 247);  // #F5F5F7 Apple Label
const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 170);// #A1A1AA
const TEXT_MUTED: Color32 = Color32::from_rgb(113, 113, 122);    // #71717A

// macOS System Blue (Primary Accent)
const ACCENT_BLUE: Color32 = Color32::from_rgb(10, 132, 255);    // #0A84FF
const ACCENT_BLUE_SOFT: Color32 = Color32::from_rgb(21, 44, 70);
const ACCENT_BLUE_STROKE: Color32 = Color32::from_rgb(38, 126, 226);

// macOS System Red (Strictly for Recording Indicators & Errors)
const ACCENT_RED: Color32 = Color32::from_rgb(255, 69, 58);      // #FF453A
const ACCENT_RED_SOFT: Color32 = Color32::from_rgb(56, 24, 24);

// macOS System Green & Amber
const ACCENT_GREEN: Color32 = Color32::from_rgb(48, 209, 88);    // #30D158
const ACCENT_GREEN_SOFT: Color32 = Color32::from_rgb(21, 48, 32);
const ACCENT_AMBER: Color32 = Color32::from_rgb(255, 159, 10);   // #FF9F0A
const ACCENT_AMBER_SOFT: Color32 = Color32::from_rgb(54, 39, 17);

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum NavPage {
    Overview,
    // Basic
    BasicCapture,
    BasicAudio,
    BasicOverlaySave,
    // Advanced
    AdvEncode,
    AdvPrivacyBehavior,
    AdvDiagnostics,
}

impl NavPage {
    fn from_cli_arg(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "overview" => Some(Self::Overview),
            "capture" | "video" => Some(Self::BasicCapture),
            "audio" => Some(Self::BasicAudio),
            "overlay" | "save" => Some(Self::BasicOverlaySave),
            "encode" | "advanced" | "compat" => Some(Self::AdvEncode),
            "privacy" | "language" | "lang" => Some(Self::AdvPrivacyBehavior),
            "diagnostics" | "diag" | "system" => Some(Self::AdvDiagnostics),
            _ => None,
        }
    }

    fn breadcrumb(&self, lang: ResolvedLang) -> &'static str {
        let tr = i18n::strings(lang);
        match self {
            NavPage::Overview => tr.bc_overview,
            NavPage::BasicCapture => tr.bc_capture,
            NavPage::BasicAudio => tr.bc_audio,
            NavPage::BasicOverlaySave => tr.bc_overlay_save,
            NavPage::AdvEncode => tr.bc_encode,
            NavPage::AdvPrivacyBehavior => tr.bc_privacy,
            NavPage::AdvDiagnostics => tr.bc_diagnostics,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum HotkeyCaptureTarget {
    None,
    SaveReplay,
    QuickSave,
    RecordToggle,
    Bookmark,
}

enum DiscordCompressEvent {
    Progress(f32),
    Finished(Result<DiscordCompressReport, String>),
}

struct ActiveDiscordJob {
    file_name: String,
    target_mib: u32,
    progress: f32,
    cancel: Arc<AtomicBool>,
    rx: Receiver<DiscordCompressEvent>,
}

#[derive(Clone)]
struct RecentClip {
    path: PathBuf,
    app_name: String,
    file_name: String,
    size_mb: f64,
    modified_label: String,
    modified_time: SystemTime,
    has_chapters: bool,
}

struct SearchEntry {
    page: NavPage,
    card_key: &'static str,
    title: &'static str,
    desc: &'static str,
    keywords: &'static str,
}

fn build_search_index(lang: ResolvedLang) -> Vec<SearchEntry> {
    let tr = i18n::strings(lang);
    vec![
        SearchEntry {
            page: NavPage::Overview,
            card_key: "overview_clips",
            title: tr.ov_card_clips,
            desc: tr.ov_subtitle,
            keywords: "clip recent mp4 play discord compress trim edl chapter copy delete クリップ 再生 動画 履歴 圧縮 トリミング チャプター コピー 削除 片段 播放 压缩 剪辑 클립 재생 압축 자르기",
        },
        SearchEntry {
            page: NavPage::Overview,
            card_key: "overview_meter",
            title: tr.ov_card_meter,
            desc: tr.ov_meter_hint,
            keywords: "meter audio peak level 音量 メーター 波形 电平 오디오 레벨",
        },
        SearchEntry {
            page: NavPage::BasicCapture,
            card_key: "capture_target",
            title: tr.cap_card_target,
            desc: tr.cap_mode_monitor_desc,
            keywords: "target monitor window region capture モニター ウィンドウ 範囲 ドラッグ 显示器 窗口 区域 모니터 창 영역",
        },
        SearchEntry {
            page: NavPage::BasicCapture,
            card_key: "capture_res_fps",
            title: tr.cap_card_res_fps,
            desc: tr.cap_fps_hint,
            keywords: "resolution fps 1080p 1440p 720p 60fps 120fps 解像度 フレームレート 分辨率 帧率 해상도 프레임",
        },
        SearchEntry {
            page: NavPage::BasicCapture,
            card_key: "capture_compat",
            title: tr.cap_card_compat,
            desc: tr.cap_backend_hint,
            keywords: "wgc dxgi hdr tonemap cursor backend compat キャプチャ 互換性 カーソル 采集 后端 光标 호환성 커서",
        },
        SearchEntry {
            page: NavPage::BasicCapture,
            card_key: "capture_buffer",
            title: tr.cap_card_buffer,
            desc: tr.cap_duration_hint,
            keywords: "replay buffer duration ram memory リプレイ 保持 時間 メモリ 秒 回放 缓冲 内存 버퍼 시간 메모리",
        },
        SearchEntry {
            page: NavPage::BasicAudio,
            card_key: "audio_sys",
            title: tr.aud_card_sys,
            desc: tr.aud_toggle_sys_hint,
            keywords: "system audio loopback game speaker headset process exclude include discord spotify アプリ別 分離 除外 システム 音量 音频 隔离 排除 앱별 분리 제외",
        },
        SearchEntry {
            page: NavPage::BasicAudio,
            card_key: "audio_mic",
            title: tr.aud_card_mic,
            desc: tr.aud_toggle_mic_hint,
            keywords: "mic microphone voice dsp rnnoise noise gate compressor limiter hpf マイク ノイズ抑制 ゲート 麦克风 降噪 마이크 노이즈 억제",
        },
        SearchEntry {
            page: NavPage::BasicOverlaySave,
            card_key: "overlay_hud",
            title: tr.ovs_card_hud,
            desc: tr.ovs_toggle_toast_hint,
            keywords: "overlay hud acrylic toast glass rec pill オーバーレイ 通知 透過 ピル 浮层 提示 오버레이 알림",
        },
        SearchEntry {
            page: NavPage::BasicOverlaySave,
            card_key: "save_folder",
            title: tr.ovs_card_save,
            desc: tr.ovs_out_dir_hint,
            keywords: "folder output dir save organize app project root 保存先 フォルダ 分類 文件夹 归类 저장 폴더",
        },
        SearchEntry {
            page: NavPage::BasicOverlaySave,
            card_key: "save_hotkeys",
            title: tr.ovs_card_hotkeys,
            desc: tr.ovs_hk_supported_hint,
            keywords: "hotkey shortcut keybind conflict quick save bookmark chapter gamepad controller rawinput xbox dualsense ホットキー ブックマーク チャプター ゲームパッド コントローラー 快捷键 书签 手柄 단축키 북마크 게임패드",
        },
        SearchEntry {
            page: NavPage::BasicOverlaySave,
            card_key: "save_sound",
            title: tr.ovs_card_sound,
            desc: tr.ovs_toggle_sound_hint,
            keywords: "sound chime velvet audio volume custom wav mp3 flac ogg trigger timing notification bookmark pause resume export error 通知音 確認音 効果音 カスタム タイミング 音量 提示音 音效 自定义 알림음 확인음 효과음 사용자 지정 볼륨",
        },
        SearchEntry {
            page: NavPage::AdvPrivacyBehavior,
            card_key: "adv_profiles",
            title: tr.prv_card_profiles,
            desc: tr.prv_profiles_hint,
            keywords: "profile per app game auto switch fps bitrate プロファイル アプリ別 自動切替 配置文件 自动切换 앱별 프로필 자동 전환",
        },
        SearchEntry {
            page: NavPage::AdvEncode,
            card_key: "adv_codec",
            title: tr.enc_card_codec,
            desc: tr.enc_subtitle,
            keywords: "codec hevc h265 av1 h264 avc gpu encoder コーデック エンコード 编码器 显卡 코덱 인코더",
        },
        SearchEntry {
            page: NavPage::AdvEncode,
            card_key: "adv_compat",
            title: tr.enc_card_compat,
            desc: tr.enc_toggle_faststart_hint,
            keywords: "amd nvidia intel nvenc qsv cpu software fallback faststart moov discord web sns vfr gpu idle power vram dpb ref reference priority boost 互換性 フォールバック 省電力 静止 負荷 低vram 優先度 兼容 回退 节能 显存 优先级 호환성 폴백 절전 저vram 우선순위",
        },
        SearchEntry {
            page: NavPage::AdvEncode,
            card_key: "adv_bitrate",
            title: tr.enc_card_bitrate,
            desc: tr.enc_rate_ctrl_hint,
            keywords: "bitrate mbps gop keyframe vbr cbr quality preset speed balanced ビットレート 画質 キーフレーム プリセット 速度 バランス 码率 关键帧 预设 速度 均衡 비트레이트 키프레임 프리셋 속도 균형",
        },
        SearchEntry {
            page: NavPage::BasicAudio,
            card_key: "adv_audio_tracks",
            title: tr.enc_card_audio,
            desc: tr.enc_track_sep_desc,
            keywords: "track separate mixed three 3track aac kbps トラック 分離 合成 ビットレート 音轨 分离 트랙 분리",
        },
        SearchEntry {
            page: NavPage::AdvPrivacyBehavior,
            card_key: "adv_lang",
            title: tr.prv_card_lang,
            desc: tr.prv_lang_hint,
            keywords: "language locale i18n english japanese chinese korean 言語 日本語 英語 語言 语言 中文 한국어 언어",
        },
        SearchEntry {
            page: NavPage::AdvPrivacyBehavior,
            card_key: "adv_wda",
            title: tr.prv_card_wda,
            desc: tr.prv_toggle_wda_hint,
            keywords: "wda exclude capture privacy hide overlay 映さない 除外 プライバシー 隐私 隐藏 개인정보 제외",
        },
        SearchEntry {
            page: NavPage::AdvPrivacyBehavior,
            card_key: "adv_startup",
            title: tr.prv_card_startup,
            desc: tr.prv_priority_hint,
            keywords: "startup autostart boot windows priority 起動 スタートアップ 常時 優先度 开机 自启 优先级 시작 우선순위",
        },
        SearchEntry {
            page: NavPage::AdvDiagnostics,
            card_key: "adv_updates",
            title: tr.upd_card_title,
            desc: tr.upd_toggle_auto_hint,
            keywords: "update version release github download latest sha256 バージョン アップデート 更新 最新版 版本 更新检查 버전 업데이트 최신",
        },
        SearchEntry {
            page: NavPage::AdvDiagnostics,
            card_key: "adv_compat_check",
            title: tr.dgn_card_compat,
            desc: tr.dgn_subtitle,
            keywords: "compat preflight os gpu portable export import report 互換性 ポータブル エクスポート インポート 便携 导出 导入 호환성 포터블",
        },
        SearchEntry {
            page: NavPage::AdvDiagnostics,
            card_key: "adv_recovery",
            title: tr.dgn_card_recovery,
            desc: tr.dgn_btn_redetect,
            keywords: "recovery redetect monitor audio device tray 復旧 再検出 デバイス トレイ 恢复 重检 복구 재감지",
        },
        SearchEntry {
            page: NavPage::AdvDiagnostics,
            card_key: "adv_logs",
            title: tr.dgn_card_logs,
            desc: tr.dgn_logs_hint,
            keywords: "log diagnostic debug error crash ログ 診断 エラー 日志 诊断 로그 진단",
        },
    ]
}

struct MeterSmoothed {
    level: f32,
    peak_hold: f32,
    peak_hold_timer: f32,
}

impl Default for MeterSmoothed {
    fn default() -> Self {
        Self {
            level: 0.0,
            peak_hold: 0.0,
            peak_hold_timer: 0.0,
        }
    }
}

impl MeterSmoothed {
    fn update(&mut self, target: f32, dt: f32) {
        let clamped = target.clamp(0.0, 1.0);
        if clamped >= self.level {
            self.level = clamped;
        } else {
            self.level = (self.level - dt * 1.45).max(clamped);
        }
        if clamped >= self.peak_hold {
            self.peak_hold = clamped;
            self.peak_hold_timer = 0.75;
        } else if self.peak_hold_timer > 0.0 {
            self.peak_hold_timer -= dt;
        } else {
            self.peak_hold = (self.peak_hold - dt * 0.65).max(self.level);
        }
    }
}

struct HotkeyConflictCache {
    lang: ResolvedLang,
    save_hk: HotkeyConfig,
    quick_save_hk: HotkeyConfig,
    quick_save_enabled: bool,
    rec_hk: HotkeyConfig,
    rec_enabled: bool,
    bookmark_hk: HotkeyConfig,
    bookmark_enabled: bool,
    saved_save_hk: HotkeyConfig,
    saved_quick_save_hk: HotkeyConfig,
    saved_quick_save_enabled: bool,
    saved_rec_hk: HotkeyConfig,
    saved_rec_enabled: bool,
    saved_bookmark_hk: HotkeyConfig,
    saved_bookmark_enabled: bool,
    live_save_ok: bool,
    live_quick_save_ok: bool,
    live_rec_ok: bool,
    live_bookmark_ok: bool,
    daemon_running: bool,
    save_warning: Option<String>,
    quick_save_warning: Option<String>,
    rec_warning: Option<String>,
    bookmark_warning: Option<String>,
}

struct SettingsApp {
    cfg: AppConfig,
    saved_cfg: AppConfig,
    loaded_font_lang: ResolvedLang,
    config_mtime: Option<SystemTime>,
    page: NavPage,
    search_query: String,
    focus_search_next: bool,
    highlight_card: Option<(&'static str, Instant)>,
    scroll_to_highlight: bool,

    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    render_devices: Vec<AudioDeviceInfo>,
    capture_devices: Vec<AudioDeviceInfo>,
    is_portable: bool,
    compat: Option<CompatReport>,
    brand_icon: egui::TextureHandle,
    total_system_ram_mb: f64,

    telemetry: Option<SharedTelemetry>,
    live: TelemetrySnapshot,
    daemon_running: bool,
    last_poll: Instant,
    last_frame_time: Instant,
    meter_sys_l: MeterSmoothed,
    meter_sys_r: MeterSmoothed,
    meter_mic_l: MeterSmoothed,
    meter_mic_r: MeterSmoothed,

    recent_clips: Vec<RecentClip>,
    clips_rx: Option<Receiver<Vec<RecentClip>>>,
    pending_delete_clip: Option<PathBuf>,
    last_seen_saved: String,

    diag_logs: Vec<String>,
    last_log_refresh: Instant,

    toast_msg: Option<(String, bool, Instant)>,
    confirm_reset: bool,
    capture_target: HotkeyCaptureTarget,
    capture_armed_at: Instant,
    capture_latches_flushed: bool,
    hk_conflict: HotkeyConflictCache,
    region_rx: Option<Receiver<Option<SelectedRegion>>>,
    discord_job: Option<ActiveDiscordJob>,

    // In-app version & auto-updater state
    update_check_rx: Option<Receiver<UpdateCheckOutcome>>,
    update_dl_rx: Option<Receiver<UpdateDownloadEvent>>,
    update_checking: bool,
    update_info: Option<ReleaseInfo>,
    update_error: Option<String>,
    update_dl_progress: Option<(u64, u64)>,
    update_dl_verifying: bool,
    update_dl_done_msg: Option<String>,

    native_hwnd: Option<HWND>,
    applied_exclude_affinity: Option<bool>,
    cli_allow_capture: bool,
    custom_sound_exists_cache: std::collections::HashMap<String, (bool, Instant)>,
    ime_composing: bool,
    ime_active_this_frame: bool,
    text_edit_focused: bool,
}

impl SettingsApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        initial_page: NavPage,
        initial_search: String,
        cli_allow_capture: bool,
        cli_lang_override: Option<Language>,
    ) -> Self {
        let mut cfg = config::load_config();
        if let Some(ov) = cli_lang_override {
            cfg.language = ov;
        }
        let resolved_lang = cfg.resolved_lang();
        install_fonts_for_lang(&cc.egui_ctx, resolved_lang);
        configure_apple_theme(&cc.egui_ctx);

        let config_mtime = config::config_file_mtime();
        let monitors = enumerate_monitors();
        let windows = enumerate_capturable_windows();
        let render_devices = enumerate_audio_devices(false);
        let capture_devices = enumerate_audio_devices(true);
        let is_portable = config::is_portable_mode();

        let icon_rgba = brand_icon::render_rgba(IconState::Active, 128);
        let brand_img = egui::ColorImage::from_rgba_unmultiplied([128, 128], &icon_rgba);
        let brand_icon = cc.egui_ctx.load_texture(
            "brand_logo_v3",
            brand_img,
            egui::TextureOptions::LINEAR,
        );

        let total_system_ram_mb = query_total_system_ram_mb();
        let daemon_running = tray::is_daemon_running();
        if daemon_running {
            let _ = tray::notify_daemon_refresh_telemetry();
        }
        let telemetry = SharedTelemetry::open_existing();
        let live = telemetry
            .as_ref()
            .map(|t| {
                t.touch_ui_heartbeat();
                t.read_snapshot()
            })
            .unwrap_or_default();

        let hk_conflict =
            compute_hotkey_conflicts(&cfg, &cfg, &live, daemon_running, resolved_lang);
        let diag_logs = diag::read_recent_logs(250);

        let mut app = Self {
            saved_cfg: cfg.clone(),
            loaded_font_lang: resolved_lang,
            last_seen_saved: live.last_saved.clone(),
            cfg,
            config_mtime,
            page: initial_page,
            search_query: initial_search,
            focus_search_next: false,
            highlight_card: None,
            scroll_to_highlight: false,
            monitors,
            windows,
            render_devices,
            capture_devices,
            is_portable,
            compat: None,
            brand_icon,
            total_system_ram_mb,
            telemetry,
            live,
            daemon_running,
            last_poll: Instant::now(),
            last_frame_time: Instant::now(),
            meter_sys_l: MeterSmoothed::default(),
            meter_sys_r: MeterSmoothed::default(),
            meter_mic_l: MeterSmoothed::default(),
            meter_mic_r: MeterSmoothed::default(),
            recent_clips: Vec::new(),
            clips_rx: None,
            pending_delete_clip: None,
            diag_logs,
            last_log_refresh: Instant::now(),
            toast_msg: None,
            confirm_reset: false,
            capture_target: HotkeyCaptureTarget::None,
            capture_armed_at: Instant::now(),
            capture_latches_flushed: false,
            hk_conflict,
            region_rx: None,
            discord_job: None,
            update_check_rx: None,
            update_dl_rx: None,
            update_checking: false,
            update_info: None,
            update_error: None,
            update_dl_progress: None,
            update_dl_verifying: false,
            update_dl_done_msg: None,
            native_hwnd: None,
            applied_exclude_affinity: None,
            cli_allow_capture,
            custom_sound_exists_cache: std::collections::HashMap::new(),
            ime_composing: false,
            ime_active_this_frame: false,
            text_edit_focused: false,
        };
        app.trigger_recent_clips_scan();
        if app.cfg.auto_check_updates {
            app.trigger_update_check();
        }
        app
    }

    fn lang(&self) -> ResolvedLang {
        self.cfg.resolved_lang()
    }

    fn on_language_changed(&mut self, ctx: &egui::Context, new_lang: Language) {
        if self.cfg.language == new_lang {
            return;
        }
        let only_lang_dirty = self.cfg == self.saved_cfg;
        self.cfg.language = new_lang;
        let resolved = self.cfg.resolved_lang();
        if resolved != self.loaded_font_lang {
            install_fonts_for_lang(ctx, resolved);
            self.loaded_font_lang = resolved;
        }
        // If no other settings are unsaved, immediately persist and hot-update daemon language
        // without restarting the capture engine or clearing the replay buffer!
        if only_lang_dirty {
            if config::save_config(&self.cfg).is_ok() {
                self.saved_cfg = self.cfg.clone();
                self.config_mtime = config::config_file_mtime();
                let _ = tray::notify_daemon_reload();
                self.set_toast(i18n::strings(resolved).toast_lang_updated, false);
            }
        }
    }

    fn ensure_native_chrome(&mut self) {
        if self.native_hwnd.is_none() {
            self.native_hwnd = find_own_settings_hwnd();
            if let Some(hwnd) = self.native_hwnd {
                apply_win11_dark_chrome(hwnd);
            }
        }
        if let Some(hwnd) = self.native_hwnd {
            let want_excl = self.cfg.exclude_from_capture && !self.cli_allow_capture;
            if self.applied_exclude_affinity != Some(want_excl) {
                unsafe {
                    let aff = if want_excl {
                        WDA_EXCLUDEFROMCAPTURE
                    } else {
                        WDA_NONE
                    };
                    let _ = SetWindowDisplayAffinity(hwnd, aff);
                }
                self.applied_exclude_affinity = Some(want_excl);
            }
        }
    }

    fn trigger_recent_clips_scan(&mut self) {
        if self.clips_rx.is_some() {
            return;
        }
        let dir = self.cfg.output_dir.clone();
        let root_lbl = i18n::strings(self.lang()).root_folder_label.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        self.clips_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("recent_clips_scan".to_string())
            .spawn(move || {
                let clips = scan_recent_clips(&dir, &root_lbl, 7);
                let _ = tx.send(clips);
            });
    }

    fn start_region_picker(&mut self, ctx: &egui::Context) {
        if self.region_rx.is_some() {
            return;
        }
        let exclude = self.cfg.exclude_from_capture;
        let lang = self.lang();
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        let (tx, rx) = std::sync::mpsc::channel();
        self.region_rx = Some(rx);
        let ctx_clone = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("ui_region_picker".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                let res = region_select::select_region_interactive(exclude, lang);
                let _ = tx.send(res);
                ctx_clone.request_repaint();
            });
    }

    fn ensure_compat_loaded(&mut self) -> &CompatReport {
        if self.compat.is_none() {
            self.compat = Some(compat::probe_system_compat(&self.cfg.output_dir));
        }
        self.compat.as_ref().unwrap()
    }

    fn refresh_all_devices(&mut self) {
        self.monitors = enumerate_monitors();
        self.windows = enumerate_capturable_windows();
        self.render_devices = enumerate_audio_devices(false);
        self.capture_devices = enumerate_audio_devices(true);
        if self.compat.is_some() {
            self.compat = Some(compat::probe_system_compat(&self.cfg.output_dir));
        }
        let tr = i18n::strings(self.lang());
        if tray::notify_daemon_redetect() {
            self.set_toast(tr.toast_redetected_daemon, false);
        } else {
            self.set_toast(tr.toast_redetected_local, false);
        }
    }

    fn trigger_update_check(&mut self) {
        if self.update_checking {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        if std::thread::Builder::new()
            .name("update_check".to_string())
            .spawn(move || {
                let outcome = updater::check_latest_release();
                let _ = tx.send(outcome);
            })
            .is_ok()
        {
            self.update_checking = true;
            self.update_error = None;
            self.update_check_rx = Some(rx);
        }
    }

    fn trigger_update_download(&mut self) {
        if self.update_dl_rx.is_some() {
            return;
        }
        let Some(info) = self.update_info.clone() else {
            return;
        };
        let is_portable = self.is_portable;
        let (tx, rx) = std::sync::mpsc::channel();
        if std::thread::Builder::new()
            .name("update_download".to_string())
            .spawn(move || {
                updater::download_and_launch_update(&info, is_portable, |ev| {
                    let _ = tx.send(ev);
                });
            })
            .is_ok()
        {
            self.update_error = None;
            self.update_dl_done_msg = None;
            self.update_dl_verifying = false;
            self.update_dl_progress = Some((0, 1));
            self.update_dl_rx = Some(rx);
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.toast_msg = Some((msg.into(), is_error, Instant::now()));
    }

    fn has_unsaved_changes(&self) -> bool {
        self.cfg != self.saved_cfg
    }

    fn apply_and_save(&mut self) {
        let tr = i18n::strings(self.lang());
        self.cfg.sanitize();
        let needs_restart = self.saved_cfg.requires_engine_restart(&self.cfg);
        if let Err(e) = config::save_config(&self.cfg) {
            self.set_toast(format!("{}: {}", tr.err_save_config, e), true);
            return;
        }
        let autostart_err = if !self.is_portable
            && (self.cfg.auto_start_windows != self.saved_cfg.auto_start_windows
                || self.cfg.auto_start_windows)
        {
            config::apply_windows_autostart(self.cfg.auto_start_windows).err()
        } else {
            None
        };
        if let Some(ref e) = autostart_err {
            diag::log_warn("autostart", &format!("Failed to update Run key: {}", e));
        }
        let dir_changed = self.saved_cfg.output_dir != self.cfg.output_dir;
        self.saved_cfg = self.cfg.clone();
        self.config_mtime = config::config_file_mtime();
        if dir_changed {
            if let Some(ref mut rep) = self.compat {
                rep.output_free_gb = compat::query_free_disk_gb(&self.cfg.output_dir);
            }
            self.trigger_recent_clips_scan();
        }

        if tray::notify_daemon_reload() {
            if let Some(e) = autostart_err {
                self.set_toast(format!("{} (autostart: {})", tr.toast_applied_live, e), true);
            } else if needs_restart {
                self.set_toast(tr.toast_applied_restart, false);
            } else {
                self.set_toast(tr.toast_applied_live, false);
            }
        } else if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe).spawn();
            if let Some(e) = autostart_err {
                self.set_toast(format!("{} (autostart: {})", tr.toast_daemon_started, e), true);
            } else {
                self.set_toast(tr.toast_daemon_started, false);
            }
        }
    }

    fn preview_overlay(&self) {
        let lang = self.lang();
        let tr = i18n::strings(lang);
        if tray::is_daemon_running() && !self.has_unsaved_changes() {
            let _ = tray::notify_daemon_test_overlay();
        } else {
            overlay::show_overlay_notification(
                self.cfg.monitor_index,
                self.cfg.overlay_corner,
                self.cfg.overlay_duration_ms,
                self.cfg.exclude_from_capture,
                lang,
                OverlayTone::Success,
                tr.ov_title_replay_saved.to_string(),
                format!(
                    "{}{}  •  {}  •  {}",
                    self.cfg.replay_duration_sec,
                    tr.unit_sec,
                    tr.ov_preview_label,
                    self.cfg.codec.short_name()
                ),
            );
        }
    }

    fn card_highlight(&mut self, key: &str) -> (bool, bool) {
        if let Some((k, since)) = self.highlight_card {
            if k == key && since.elapsed() < Duration::from_millis(2600) {
                let do_scroll = self.scroll_to_highlight;
                if do_scroll {
                    self.scroll_to_highlight = false;
                }
                return (true, do_scroll);
            }
        }
        (false, false)
    }

    fn arm_hotkey_capture(&mut self, target: HotkeyCaptureTarget) {
        self.capture_target = target;
        self.capture_armed_at = Instant::now();
        self.capture_latches_flushed = false;
    }

    fn poll_win32_hotkey_capture(&mut self) {
        if self.capture_target == HotkeyCaptureTarget::None {
            return;
        }
        if let Some(own) = self.native_hwnd {
            if unsafe { GetForegroundWindow() } != own {
                return;
            }
        }
        if self.capture_armed_at.elapsed() < Duration::from_millis(140) {
            return;
        }
        unsafe {
            if !self.capture_latches_flushed {
                for vk in 0x08u32..=0xFEu32 {
                    let _ = GetAsyncKeyState(vk as i32);
                }
                self.capture_latches_flushed = true;
                return;
            }
            if (GetAsyncKeyState(0x1B) as u16 & 0x8001) != 0 {
                self.capture_target = HotkeyCaptureTarget::None;
                return;
            }
            let ctrl = (GetAsyncKeyState(0x11) as u16 & 0x8000) != 0;
            let alt = (GetAsyncKeyState(0x12) as u16 & 0x8000) != 0;
            let shift = (GetAsyncKeyState(0x10) as u16 & 0x8000) != 0;

            for vk in 0x08u32..=0xFEu32 {
                if matches!(
                    vk,
                    0x09
                        | 0x0D
                        | 0x10..=0x12
                        | 0x14
                        | 0x15..=0x1A
                        | 0x1B
                        | 0x5B..=0x5D
                        | 0x90
                        | 0xA0..=0xA5
                        | 0xE5
                        | 0xE7
                        | 0xF3..=0xF5
                ) {
                    continue;
                }
                if (GetAsyncKeyState(vk as i32) as u16 & 0x8001) != 0 {
                    let target_hk = match self.capture_target {
                        HotkeyCaptureTarget::SaveReplay => &mut self.cfg.save_hotkey,
                        HotkeyCaptureTarget::QuickSave => &mut self.cfg.quick_save_hotkey,
                        HotkeyCaptureTarget::RecordToggle => &mut self.cfg.record_hotkey,
                        HotkeyCaptureTarget::Bookmark => &mut self.cfg.bookmark_hotkey,
                        HotkeyCaptureTarget::None => unreachable!(),
                    };
                    target_hk.ctrl = ctrl;
                    target_hk.alt = alt;
                    target_hk.shift = shift;
                    target_hk.vk_code = vk;
                    self.capture_target = HotkeyCaptureTarget::None;
                    break;
                }
            }
        }
    }
}

impl Drop for SettingsApp {
    fn drop(&mut self) {
        if let Some(ref shm) = self.telemetry {
            shm.clear_ui_heartbeat();
        }
    }
}

impl eframe::App for SettingsApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.ime_active_this_frame = filter_ime_raw_events(
            &mut raw_input.events,
            &mut self.ime_composing,
            self.text_edit_focused,
            self.capture_target != HotkeyCaptureTarget::None,
        );
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.text_edit_focused = false;
        self.ensure_native_chrome();

        // Reload dynamic CJK fonts if language changed externally (e.g., config import)
        let active_lang = self.lang();
        if active_lang != self.loaded_font_lang {
            install_fonts_for_lang(ctx, active_lang);
            self.loaded_font_lang = active_lang;
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_time)
            .as_secs_f32()
            .clamp(0.004, 0.25);
        self.last_frame_time = now;

        if self.capture_target == HotkeyCaptureTarget::None {
            let allow_escape_clear = !self.ime_active_this_frame
                && !self.ime_composing
                && !ctx.memory(|m| m.any_popup_open());
            ctx.input(|i| {
                if i.modifiers.ctrl && (i.key_pressed(egui::Key::K) || i.key_pressed(egui::Key::F))
                {
                    self.focus_search_next = true;
                }
                if allow_escape_clear
                    && i.key_pressed(egui::Key::Escape)
                    && !self.search_query.is_empty()
                {
                    self.search_query.clear();
                }
            });
        }

        if let Some(ref rx) = self.region_rx {
            match rx.try_recv() {
                Ok(picked) => {
                    self.region_rx = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    if let Some(reg) = picked {
                        self.cfg.capture_target = CaptureTargetMode::Region;
                        self.cfg.monitor_index = reg.monitor_index;
                        self.cfg.region_x = reg.x;
                        self.cfg.region_y = reg.y;
                        self.cfg.region_width = reg.width;
                        self.cfg.region_height = reg.height;
                        self.set_toast(format!("{}×{} px", reg.width, reg.height), false);
                    } else {
                        self.set_toast(i18n::strings(self.lang()).toast_region_cancelled, false);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.region_rx = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(ref rx) = self.clips_rx {
            match rx.try_recv() {
                Ok(clips) => {
                    self.clips_rx = None;
                    self.recent_clips = clips;
                    if let Some(ref p) = self.pending_delete_clip {
                        if !self.recent_clips.iter().any(|c| &c.path == p) {
                            self.pending_delete_clip = None;
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.clips_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(ref rx) = self.update_check_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.update_check_rx = None;
                    self.update_checking = false;
                    match outcome {
                        UpdateCheckOutcome::UpToDate(info)
                        | UpdateCheckOutcome::UpdateAvailable(info) => {
                            self.update_info = Some(info);
                            self.update_error = None;
                        }
                        UpdateCheckOutcome::Failed(err) => {
                            self.update_error = Some(err);
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.update_check_rx = None;
                    self.update_checking = false;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = self.update_dl_rx.take() {
            let mut keep_rx = true;
            let tr = i18n::strings(self.lang());
            loop {
                match rx.try_recv() {
                    Ok(ev) => match ev {
                        UpdateDownloadEvent::Progress { downloaded, total } => {
                            self.update_dl_progress = Some((downloaded, total));
                            self.update_dl_verifying = false;
                        }
                        UpdateDownloadEvent::Verifying => {
                            self.update_dl_verifying = true;
                        }
                        UpdateDownloadEvent::Launched { is_portable } => {
                            self.update_dl_progress = None;
                            self.update_dl_verifying = false;
                            let msg = if is_portable {
                                tr.upd_status_launched_portable
                            } else {
                                tr.upd_status_launched_installer
                            };
                            self.update_dl_done_msg = Some(msg.to_string());
                            self.set_toast(msg, false);
                            keep_rx = false;
                        }
                        UpdateDownloadEvent::Failed(err) => {
                            self.update_dl_progress = None;
                            self.update_dl_verifying = false;
                            self.update_error = Some(err.clone());
                            self.set_toast(err, true);
                            keep_rx = false;
                        }
                    },
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.update_dl_progress = None;
                        self.update_dl_verifying = false;
                        keep_rx = false;
                        break;
                    }
                }
            }
            if keep_rx {
                self.update_dl_rx = Some(rx);
            }
        }

        let is_minimized = self
            .native_hwnd
            .map(|h| unsafe { IsIconic(h).as_bool() })
            .unwrap_or(false);

        // Skip polling completely while minimized so minimized UI uses ~0.00% CPU
        if !is_minimized && self.last_poll.elapsed() >= Duration::from_millis(850) {
            self.daemon_running = tray::is_daemon_running();
            if self.telemetry.is_none() && self.daemon_running {
                self.telemetry = SharedTelemetry::open_existing();
                if self.telemetry.is_some() {
                    let _ = tray::notify_daemon_refresh_telemetry();
                }
            }
            if self.daemon_running {
                if let Some(ref shm) = self.telemetry {
                    self.live = shm.read_snapshot();
                    if !self.live.last_saved.is_empty()
                        && self.live.last_saved != self.last_seen_saved
                    {
                        self.last_seen_saved = self.live.last_saved.clone();
                        self.trigger_recent_clips_scan();
                    }
                } else {
                    self.live = TelemetrySnapshot::default();
                }
            } else {
                self.live = TelemetrySnapshot::default();
            }

            if !self.has_unsaved_changes() {
                let mtime = config::config_file_mtime();
                if mtime.is_some() && mtime != self.config_mtime {
                    let prev_dir = self.saved_cfg.output_dir.clone();
                    let fresh = config::load_config();
                    let dir_changed = fresh.output_dir != prev_dir;
                    self.cfg = fresh.clone();
                    self.saved_cfg = fresh;
                    self.config_mtime = mtime;
                    if dir_changed {
                        self.trigger_recent_clips_scan();
                    }
                }
            }

            self.last_poll = Instant::now();
        }

        let wants_live_meter = !is_minimized
            && matches!(self.page, NavPage::Overview | NavPage::BasicAudio)
            && self.search_query.trim().is_empty();
        let mut meter_animating = false;
        if let Some(ref shm) = self.telemetry {
            if wants_live_meter {
                shm.touch_ui_heartbeat();
                let lv = shm.read_audio_peaks();
                self.meter_sys_l.update(lv.sys_l, dt);
                self.meter_sys_r.update(lv.sys_r, dt);
                self.meter_mic_l.update(lv.mic_l, dt);
                self.meter_mic_r.update(lv.mic_r, dt);
                meter_animating = lv.sys_l > 0.0005
                    || lv.sys_r > 0.0005
                    || lv.mic_l > 0.0005
                    || lv.mic_r > 0.0005
                    || self.meter_sys_l.level > 0.0005
                    || self.meter_sys_r.level > 0.0005
                    || self.meter_mic_l.level > 0.0005
                    || self.meter_mic_r.level > 0.0005
                    || self.meter_sys_l.peak_hold > 0.0005
                    || self.meter_sys_r.peak_hold > 0.0005
                    || self.meter_mic_l.peak_hold > 0.0005
                    || self.meter_mic_r.peak_hold > 0.0005;
            } else {
                shm.clear_ui_heartbeat();
            }
        }

        if !is_minimized
            && self.page == NavPage::AdvDiagnostics
            && self.last_log_refresh.elapsed() >= Duration::from_millis(2500)
        {
            self.diag_logs = diag::read_recent_logs(250);
            self.last_log_refresh = Instant::now();
        }

        // Poll active background Discord compression task (if any)
        let mut finished_discord: Option<Result<DiscordCompressReport, String>> = None;
        if let Some(ref mut job) = self.discord_job {
            loop {
                match job.rx.try_recv() {
                    Ok(DiscordCompressEvent::Progress(p)) => {
                        job.progress = p.clamp(0.0, 1.0);
                    }
                    Ok(DiscordCompressEvent::Finished(res)) => {
                        finished_discord = Some(res);
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        finished_discord = Some(Err("Compression worker exited unexpectedly".to_string()));
                        break;
                    }
                }
            }
        }
        if let Some(res) = finished_discord {
            self.discord_job = None;
            let tr = i18n::strings(self.lang());
            match res {
                Ok(rep) => {
                    let _ = mp4_trim::copy_file_to_clipboard(&rep.output_path);
                    sound::play_event(&self.cfg, SoundEvent::ExportDone);
                    self.set_toast(
                        format!(
                            "{} ({:.2} MB, {}x{} @ {}fps)",
                            tr.toast_discord_done,
                            rep.output_bytes as f64 / (1024.0 * 1024.0),
                            rep.out_width,
                            rep.out_height,
                            rep.out_fps
                        ),
                        false,
                    );
                    self.trigger_recent_clips_scan();
                }
                Err(e) if e == "Cancelled" => {}
                Err(e) => {
                    sound::play_event(&self.cfg, SoundEvent::Error);
                    self.set_toast(format!("{}: {}", tr.toast_discord_failed, e), true);
                }
            }
        }

        let cur_lang = self.lang();
        if self.hk_conflict.lang != cur_lang
            || self.hk_conflict.save_hk != self.cfg.save_hotkey
            || self.hk_conflict.quick_save_hk != self.cfg.quick_save_hotkey
            || self.hk_conflict.quick_save_enabled != self.cfg.enable_quick_save_hotkey
            || self.hk_conflict.rec_hk != self.cfg.record_hotkey
            || self.hk_conflict.rec_enabled != self.cfg.enable_record_hotkey
            || self.hk_conflict.bookmark_hk != self.cfg.bookmark_hotkey
            || self.hk_conflict.bookmark_enabled != self.cfg.enable_bookmark_hotkey
            || self.hk_conflict.saved_save_hk != self.saved_cfg.save_hotkey
            || self.hk_conflict.saved_quick_save_hk != self.saved_cfg.quick_save_hotkey
            || self.hk_conflict.saved_quick_save_enabled != self.saved_cfg.enable_quick_save_hotkey
            || self.hk_conflict.saved_rec_hk != self.saved_cfg.record_hotkey
            || self.hk_conflict.saved_rec_enabled != self.saved_cfg.enable_record_hotkey
            || self.hk_conflict.saved_bookmark_hk != self.saved_cfg.bookmark_hotkey
            || self.hk_conflict.saved_bookmark_enabled != self.saved_cfg.enable_bookmark_hotkey
            || self.hk_conflict.live_save_ok != self.live.save_hotkey_ok
            || self.hk_conflict.live_quick_save_ok != self.live.quick_save_hotkey_ok
            || self.hk_conflict.live_rec_ok != self.live.record_hotkey_ok
            || self.hk_conflict.live_bookmark_ok != self.live.bookmark_hotkey_ok
            || self.hk_conflict.daemon_running != self.daemon_running
        {
            self.hk_conflict = compute_hotkey_conflicts(
                &self.cfg,
                &self.saved_cfg,
                &self.live,
                self.daemon_running,
                cur_lang,
            );
        }

        // Ultra-low-CPU adaptive repaint scheduling:
        // 50Hz hotkey capture, 0Hz minimized (OS wakes on restore), 30Hz active audio meter,
        // 2.5Hz silent meter watch, 1Hz other pages
        if self.capture_target != HotkeyCaptureTarget::None {
            self.poll_win32_hotkey_capture();
            ctx.request_repaint_after(Duration::from_millis(20));
        } else if is_minimized {
            // Do not schedule periodic repaints while minimized; Windows WM_SIZE/WM_ACTIVATE
            // wakes winit immediately on restore, achieving literal 0.000% minimized CPU.
        } else if self.update_checking || self.update_dl_rx.is_some() || self.discord_job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        } else if wants_live_meter && self.live.running && !self.live.paused {
            if meter_animating {
                ctx.request_repaint_after(Duration::from_millis(33));
            } else {
                ctx.request_repaint_after(Duration::from_millis(400));
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(1000));
        }

        // Left Sidebar
        egui::SidePanel::left("apple_sidebar")
            .exact_width(240.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .inner_margin(Margin::symmetric(14.0, 14.0)),
            )
            .show(ctx, |ui| {
                self.draw_sidebar(ui);
            });

        // Bottom Footer Bar
        egui::TopBottomPanel::bottom("apple_footer")
            .exact_height(56.0)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .inner_margin(Margin::symmetric(22.0, 10.0)),
            )
            .show(ctx, |ui| {
                self.draw_footer(ui);
            });

        // Main Content Canvas
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(26.0, 20.0)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if !self.search_query.trim().is_empty() {
                            self.draw_search_results(ui);
                        } else {
                            match self.page {
                                NavPage::Overview => self.draw_overview_bento(ui),
                                NavPage::BasicCapture => self.draw_basic_capture(ui),
                                NavPage::BasicAudio => self.draw_basic_audio(ui),
                                NavPage::BasicOverlaySave => self.draw_basic_overlay_save(ui),
                                NavPage::AdvEncode => self.draw_adv_encode(ui),
                                NavPage::AdvPrivacyBehavior => self.draw_adv_privacy_behavior(ui),
                                NavPage::AdvDiagnostics => self.draw_adv_diagnostics(ui),
                            }
                        }
                    });
            });
    }
}

impl SettingsApp {
    fn draw_sidebar(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let tr = i18n::strings(lang);

        // Brand Identity Header
        ui.horizontal(|ui| {
            ui.add(egui::Image::new(&self.brand_icon).fit_to_exact_size(Vec2::splat(32.0)));
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.horizontal(|ui| {
                    ui.label(semibold_text("ReplayRS", 14.5, TEXT_PRIMARY));
                    ui.label(mono_text(
                        &format!("v{}", updater::CURRENT_VERSION),
                        10.5,
                        TEXT_MUTED,
                    ));
                    if self.is_portable {
                        status_pill(ui, "Portable", BG_CONTROL, TEXT_SECONDARY, None);
                    }
                });
                let daemon_up = self.daemon_running;
                let (dot_col, lbl) = if !daemon_up {
                    (TEXT_MUTED, tr.status_stopped)
                } else if self.live.live_rec {
                    (ACCENT_RED, tr.status_live_rec)
                } else if self.live.paused {
                    (ACCENT_AMBER, tr.status_paused)
                } else {
                    (ACCENT_GREEN, tr.status_running)
                };
                ui.horizontal(|ui| {
                    draw_dot(ui, dot_col, 3.2);
                    ui.label(egui::RichText::new(lbl).size(11.0).color(TEXT_SECONDARY));
                    if let Some(ref info) = self.update_info {
                        if info.is_newer {
                            let badge = egui::Button::new(
                                semibold_text(&format!("↑ {}", info.tag_name), 10.0, ACCENT_BLUE),
                            )
                            .fill(ACCENT_BLUE_SOFT)
                            .stroke(Stroke::new(1.0_f32, ACCENT_BLUE_STROKE))
                            .rounding(Rounding::same(5.0))
                            .min_size(Vec2::new(0.0, 17.0));
                            if ui.add(badge).clicked() {
                                self.search_query.clear();
                                self.page = NavPage::AdvDiagnostics;
                                self.highlight_card = Some(("adv_updates", Instant::now()));
                                self.scroll_to_highlight = true;
                            }
                        }
                    }
                });
            });
        });

        ui.add_space(12.0);

        // Spotlight Search Bar
        let search_id = ui.make_persistent_id("sidebar_search_input");
        egui::Frame::none()
            .fill(BG_WELL)
            .stroke(Stroke::new(
                1.0_f32,
                if ui.memory(|m| m.has_focus(search_id)) {
                    ACCENT_BLUE
                } else {
                    BORDER_HAIRLINE
                },
            ))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 5.5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (ic_rect, _) = ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                    let c = Pos2::new(ic_rect.left() + 5.5, ic_rect.top() + 5.5);
                    ui.painter()
                        .circle_stroke(c, 4.2, Stroke::new(1.3_f32, TEXT_MUTED));
                    ui.painter().line_segment(
                        [
                            Pos2::new(c.x + 3.0, c.y + 3.0),
                            Pos2::new(ic_rect.right() - 1.0, ic_rect.bottom() - 1.0),
                        ],
                        Stroke::new(1.4_f32, TEXT_MUTED),
                    );

                    let te_w = (ui.available_width() - 38.0).max(80.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .id(search_id)
                            .frame(false)
                            .lock_focus(true)
                            .return_key(None)
                            .desired_width(te_w)
                            .hint_text(
                                egui::RichText::new(tr.search_placeholder)
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                            ),
                    );
                    if self.focus_search_next {
                        resp.request_focus();
                        self.text_edit_focused = true;
                        self.focus_search_next = false;
                    } else if resp.has_focus() {
                        self.text_edit_focused = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.search_query.is_empty() {
                            let clr = ui.add(
                                egui::Button::new(
                                    egui::RichText::new("×").size(12.0).color(TEXT_SECONDARY),
                                )
                                .frame(false),
                            );
                            if clr.clicked() {
                                self.search_query.clear();
                            }
                        } else {
                            egui::Frame::none()
                                .fill(BG_CONTROL)
                                .rounding(Rounding::same(4.0))
                                .inner_margin(Margin::symmetric(4.5, 1.0))
                                .show(ui, |ui| {
                                    ui.label(mono_text("Ctrl+K", 9.5, TEXT_MUTED));
                                });
                        }
                    });
                });
            });

        ui.add_space(14.0);

        let searching = !self.search_query.trim().is_empty();

        if sidebar_nav_row(
            ui,
            tr.nav_overview,
            NavGlyph::Overview,
            !searching && self.page == NavPage::Overview,
        ) {
            self.search_query.clear();
            self.page = NavPage::Overview;
        }

        ui.add_space(12.0);
        sidebar_section_label(ui, tr.nav_sec_basic);
        ui.add_space(4.0);

        if sidebar_nav_row(
            ui,
            tr.nav_capture,
            NavGlyph::Capture,
            !searching && self.page == NavPage::BasicCapture,
        ) {
            self.search_query.clear();
            self.page = NavPage::BasicCapture;
        }
        ui.add_space(2.0);
        if sidebar_nav_row(
            ui,
            tr.nav_audio,
            NavGlyph::Audio,
            !searching && self.page == NavPage::BasicAudio,
        ) {
            self.search_query.clear();
            self.page = NavPage::BasicAudio;
        }
        ui.add_space(2.0);
        if sidebar_nav_row(
            ui,
            tr.nav_overlay_save,
            NavGlyph::Overlay,
            !searching && self.page == NavPage::BasicOverlaySave,
        ) {
            self.search_query.clear();
            self.page = NavPage::BasicOverlaySave;
        }

        ui.add_space(12.0);
        sidebar_section_label(ui, tr.nav_sec_advanced);
        ui.add_space(4.0);

        if sidebar_nav_row(
            ui,
            tr.nav_encode,
            NavGlyph::Encode,
            !searching && self.page == NavPage::AdvEncode,
        ) {
            self.search_query.clear();
            self.page = NavPage::AdvEncode;
        }
        ui.add_space(2.0);
        if sidebar_nav_row(
            ui,
            tr.nav_privacy,
            NavGlyph::Privacy,
            !searching && self.page == NavPage::AdvPrivacyBehavior,
        ) {
            self.search_query.clear();
            self.page = NavPage::AdvPrivacyBehavior;
        }
        ui.add_space(2.0);
        if sidebar_nav_row(
            ui,
            tr.nav_diagnostics,
            NavGlyph::Diagnostics,
            !searching && self.page == NavPage::AdvDiagnostics,
        ) {
            self.search_query.clear();
            self.page = NavPage::AdvDiagnostics;
            self.diag_logs = diag::read_recent_logs(250);
        }

        // Bottom-anchored Folder action + Instant Language Switcher
        let mut chosen_lang = self.cfg.language;
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            let folder_btn = egui::Button::new(
                egui::RichText::new(tr.btn_open_folder)
                    .size(12.0)
                    .color(TEXT_SECONDARY),
            )
            .fill(BG_CARD)
            .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
            .rounding(Rounding::same(8.0))
            .min_size(Vec2::new(ui.available_width(), 32.0));
            if ui.add(folder_btn).clicked() {
                tray::open_folder(&self.cfg.output_dir);
            }

            ui.add_space(6.0);

            // Subtle compact globe language selector
            let cur_lbl = self.cfg.language.dropdown_label(lang);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(tr.language_label).size(11.0).color(TEXT_MUTED));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("sidebar_lang_combo")
                        .selected_text(cur_lbl)
                        .width(136.0)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for &opt in Language::ALL {
                                ui.selectable_value(
                                    &mut chosen_lang,
                                    opt,
                                    opt.dropdown_label(lang),
                                );
                            }
                        });
                });
            });
        });

        if chosen_lang != self.cfg.language {
            self.on_language_changed(ui.ctx(), chosen_lang);
        }
    }

    fn draw_footer(&mut self, ui: &mut egui::Ui) {
        let tr = i18n::strings(self.lang());
        ui.horizontal_centered(|ui| {
            if self.confirm_reset {
                let prompt_max_w = (ui.available_width() - 210.0).max(160.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(prompt_max_w, 33.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.shrink_clip_rect(ui.max_rect());
                        draw_dot(ui, ACCENT_AMBER, 3.8);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(tr.reset_confirm_prompt)
                                    .size(12.0)
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        )
                        .on_hover_text(tr.reset_confirm_prompt);
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let yes_btn =
                        egui::Button::new(semibold_text(tr.btn_reset_confirm, 12.0, Color32::WHITE))
                            .fill(ACCENT_BLUE)
                            .rounding(Rounding::same(7.0))
                            .min_size(Vec2::new(104.0, 32.0));
                    if ui.add(yes_btn).clicked() {
                        self.cfg = self.cfg.reset_preserving_user_paths();
                        self.confirm_reset = false;
                        self.set_toast(tr.toast_reset_done, false);
                    }
                    ui.add_space(6.0);
                    let no_btn = egui::Button::new(
                        egui::RichText::new(tr.btn_cancel)
                            .size(12.0)
                            .color(TEXT_SECONDARY),
                    )
                    .fill(BG_CONTROL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(7.0))
                    .min_size(Vec2::new(84.0, 32.0));
                    if ui.add(no_btn).clicked() {
                        self.confirm_reset = false;
                    }
                });
                return;
            }

            if let Some((_, _, when)) = self.toast_msg {
                if when.elapsed() >= Duration::from_secs(5) {
                    self.toast_msg = None;
                }
            }

            let left_max_w = (ui.available_width() - 270.0).max(160.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_max_w, 33.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.shrink_clip_rect(ui.max_rect());
                    if let Some((ref msg, is_err, _)) = self.toast_msg {
                        let col = if is_err { ACCENT_RED } else { ACCENT_GREEN };
                        draw_dot(ui, col, 3.8);
                        ui.add(
                            egui::Label::new(egui::RichText::new(msg).size(12.0).color(col))
                                .truncate(),
                        )
                        .on_hover_text(msg);
                    } else if self.has_unsaved_changes() {
                        draw_dot(ui, ACCENT_AMBER, 3.8);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(tr.footer_unsaved)
                                    .size(12.0)
                                    .color(ACCENT_AMBER),
                            )
                            .truncate(),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(tr.footer_save_hotkey)
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                        keycap_badge(ui, &self.saved_cfg.save_hotkey.display_string());
                    }
                },
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let dirty = self.has_unsaved_changes();
                let apply_btn = egui::Button::new(semibold_text(
                    if dirty {
                        tr.btn_apply_dirty
                    } else {
                        tr.btn_apply_clean
                    },
                    12.5,
                    Color32::WHITE,
                ))
                .fill(if dirty {
                    ACCENT_BLUE
                } else {
                    Color32::from_rgb(38, 92, 160)
                })
                .rounding(Rounding::same(8.0))
                .min_size(Vec2::new(152.0, 33.0));
                if ui.add(apply_btn).clicked() {
                    self.apply_and_save();
                }

                ui.add_space(6.0);
                let reset_btn = egui::Button::new(
                    egui::RichText::new(tr.btn_reset)
                        .size(12.0)
                        .color(TEXT_SECONDARY),
                )
                .fill(BG_CONTROL)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .rounding(Rounding::same(8.0))
                .min_size(Vec2::new(98.0, 33.0));
                if ui.add(reset_btn).clicked() {
                    self.confirm_reset = true;
                }
            });
        });
    }

    // =====================================================================
    // Cross-Setting Unified Search Results View
    // =====================================================================
    fn draw_search_results(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let tr = i18n::strings(lang);
        let q = self.search_query.trim().to_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();

        let index = build_search_index(lang);
        let matches: Vec<SearchEntry> = index
            .into_iter()
            .filter(|entry| {
                let hay = format!(
                    "{} {} {} {}",
                    entry.title,
                    entry.desc,
                    entry.keywords,
                    entry.page.breadcrumb(lang)
                )
                .to_lowercase();
                terms.iter().all(|t| hay.contains(t))
            })
            .collect();

        page_header(
            ui,
            &format!("\"{}\"", self.search_query.trim()),
            &i18n::fmt_search_matches(lang, matches.len()),
        );

        if matches.is_empty() {
            bento_card(ui, None, (false, false), |ui| {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| {
                    ui.label(semibold_text(
                        tr.search_results_empty_title,
                        14.0,
                        TEXT_PRIMARY,
                    ));
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(tr.search_results_empty_hint)
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                });
                ui.add_space(16.0);
            });
            return;
        }

        for entry in matches {
            let mut jump = false;
            bento_card(ui, None, (false, false), |ui| {
                let row_w = ui.available_width();
                let left_w = (row_w - 96.0).max(160.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 0.0),
                        egui::Layout::top_down(egui::Align::LEFT),
                        |ui| {
                            let is_adv = matches!(
                                entry.page,
                                NavPage::AdvEncode
                                    | NavPage::AdvPrivacyBehavior
                                    | NavPage::AdvDiagnostics
                            );
                            let (pill_bg, pill_fg) = if is_adv {
                                (BG_CONTROL, TEXT_SECONDARY)
                            } else {
                                (ACCENT_BLUE_SOFT, ACCENT_BLUE)
                            };
                            status_pill(ui, entry.page.breadcrumb(lang), pill_bg, pill_fg, None);
                            ui.add_space(5.0);
                            ui.add(
                                egui::Label::new(semibold_text(entry.title, 13.5, TEXT_PRIMARY))
                                    .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(entry.desc)
                                        .size(11.5)
                                        .color(TEXT_SECONDARY),
                                )
                                .wrap(),
                            );
                        },
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(semibold_text(
                            tr.btn_open_arrow,
                            12.0,
                            Color32::WHITE,
                        ))
                        .fill(ACCENT_BLUE)
                        .rounding(Rounding::same(7.0))
                        .min_size(Vec2::new(78.0, 30.0));
                        if ui.add(btn).clicked() {
                            jump = true;
                        }
                    });
                });
            });
            if jump {
                self.page = entry.page;
                self.highlight_card = Some((entry.card_key, Instant::now()));
                self.scroll_to_highlight = true;
                self.search_query.clear();
                if entry.page == NavPage::AdvDiagnostics {
                    self.diag_logs = diag::read_recent_logs(250);
                }
                break;
            }
            ui.add_space(8.0);
        }
    }

    // =====================================================================
    // Page 0: Overview — Apple / Linear Bento Grid Dashboard
    // =====================================================================
    fn draw_overview_bento(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let tr = i18n::strings(lang);
        page_header(ui, tr.nav_overview, tr.ov_subtitle);

        // Sleek Apple-style Update Banner when a newer GitHub Release is available
        if let Some(info) = self.update_info.clone() {
            if info.is_newer {
                egui::Frame::none()
                    .fill(ACCENT_BLUE_SOFT)
                    .stroke(Stroke::new(1.0_f32, ACCENT_BLUE_STROKE))
                    .rounding(Rounding::same(11.0))
                    .inner_margin(Margin::symmetric(14.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(semibold_text(
                                &format!(
                                    "{}  (v{} → {})",
                                    tr.upd_banner_title,
                                    updater::CURRENT_VERSION,
                                    info.tag_name
                                ),
                                12.5,
                                TEXT_PRIMARY,
                            ))
                            .wrap(),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let busy = self.update_dl_rx.is_some();
                            let btn = egui::Button::new(semibold_text(
                                if busy {
                                    tr.upd_status_downloading
                                } else {
                                    tr.upd_btn_download
                                },
                                11.5,
                                Color32::WHITE,
                            ))
                            .fill(if busy { BG_CONTROL } else { ACCENT_BLUE })
                            .rounding(Rounding::same(7.0))
                            .min_size(Vec2::new(0.0, 26.0));
                            if ui.add_enabled(!busy, btn).clicked() {
                                self.trigger_update_download();
                            }
                            if subtle_chip_button(ui, tr.upd_btn_releases).clicked() {
                                updater::open_url_in_browser(&info.html_url);
                            }
                        });
                        if let Some((dl, tot)) = self.update_dl_progress {
                            ui.add_space(6.0);
                            let msg = if self.update_dl_verifying {
                                tr.upd_status_verifying.to_string()
                            } else {
                                format!(
                                    "{}  {:.1} / {:.1} MB",
                                    tr.upd_status_downloading,
                                    dl as f64 / (1024.0 * 1024.0),
                                    tot.max(1) as f64 / (1024.0 * 1024.0)
                                )
                            };
                            ui.label(mono_text(&msg, 11.0, ACCENT_BLUE));
                            let frac = (dl as f32 / tot.max(1) as f32).clamp(0.0, 1.0);
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_height(5.0)
                                    .fill(ACCENT_BLUE),
                            );
                        } else if let Some(ref done) = self.update_dl_done_msg {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(done)
                                    .size(11.0)
                                    .color(ACCENT_GREEN),
                            );
                        }
                    });
                ui.add_space(12.0);
            }
        }

        let total_w = ui.available_width();
        let gap = 12.0f32;
        let daemon_up = self.daemon_running;

        // Row 1: Hero Telemetry Bento (57% / 43%)
        let w_left = ((total_w - gap) * 0.57).floor();
        let w_right = (total_w - gap - w_left).max(200.0);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;

            // Tile 1: Replay Buffer & Live Engine State
            ui.allocate_ui_with_layout(
                Vec2::new(w_left, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    bento_card(ui, None, (false, false), |ui| {
                        ui.set_min_height(152.0);
                        ui.horizontal(|ui| {
                            let rec_lbl = format!(
                                "{}  {:02}:{:02}",
                                tr.status_live_rec,
                                self.live.live_rec_sec / 60,
                                self.live.live_rec_sec % 60
                            );
                            let (bg, fg, dot, lbl) = if !daemon_up {
                                (BG_CONTROL, TEXT_MUTED, TEXT_MUTED, tr.ov_pill_stopped)
                            } else if self.live.live_rec {
                                (ACCENT_RED_SOFT, ACCENT_RED, ACCENT_RED, rec_lbl.as_str())
                            } else if self.live.paused {
                                (ACCENT_AMBER_SOFT, ACCENT_AMBER, ACCENT_AMBER, tr.ov_pill_paused)
                            } else {
                                (ACCENT_GREEN_SOFT, ACCENT_GREEN, ACCENT_GREEN, tr.ov_pill_running)
                            };
                            status_pill(ui, lbl, bg, fg, Some(dot));

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if daemon_up && !self.live.live_rec {
                                        let p_lbl = if self.live.paused {
                                            tr.ov_btn_resume
                                        } else {
                                            tr.ov_btn_pause
                                        };
                                        if subtle_chip_button(ui, p_lbl).clicked() {
                                            let _ = tray::notify_daemon_toggle_pause();
                                        }
                                    } else if daemon_up && self.live.live_rec {
                                        let btn = egui::Button::new(semibold_text(
                                            tr.ov_btn_stop_rec,
                                            11.5,
                                            Color32::WHITE,
                                        ))
                                        .fill(ACCENT_RED)
                                        .rounding(Rounding::same(6.0))
                                        .min_size(Vec2::new(82.0, 24.0));
                                        if ui.add(btn).clicked() {
                                            let _ = tray::notify_daemon_toggle_record();
                                        }
                                    }
                                },
                            );
                        });

                        ui.add_space(12.0);

                        let shown_buf_sec = self
                            .live
                            .buffered_sec
                            .min(self.saved_cfg.replay_duration_sec as f64);
                        ui.columns(3, |cols| {
                            kpi_metric(
                                &mut cols[0],
                                tr.ov_kpi_buffered,
                                &format!("{:.1}s", shown_buf_sec),
                                &format!("/ {}s", self.saved_cfg.replay_duration_sec),
                                TEXT_PRIMARY,
                            );
                            kpi_metric(
                                &mut cols[1],
                                tr.ov_kpi_ram,
                                &format!("{:.0} MB", self.live.ram_mb),
                                &format!("~{:.0} MB", self.saved_cfg.estimated_ram_mb()),
                                TEXT_PRIMARY,
                            );
                            let drop_col = if self.live.dropped == 0 {
                                ACCENT_GREEN
                            } else {
                                ACCENT_AMBER
                            };
                            kpi_metric(
                                &mut cols[2],
                                tr.ov_kpi_dropped,
                                &format!("{}", self.live.dropped),
                                &format!("/ {} f", self.live.frames),
                                drop_col,
                            );
                        });

                        ui.add_space(12.0);
                        let fill_ratio = (self.live.buffered_sec
                            / (self.saved_cfg.replay_duration_sec.max(1) as f64))
                            .clamp(0.0, 1.0) as f32;
                        let bar_col = if self.live.live_rec {
                            ACCENT_RED
                        } else if self.live.paused {
                            ACCENT_AMBER
                        } else {
                            ACCENT_BLUE
                        };
                        draw_slim_progress_bar(ui, fill_ratio, bar_col);

                        if !self.live.error.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(&self.live.error)
                                    .size(11.0)
                                    .color(ACCENT_RED),
                            );
                        }
                    });
                },
            );

            // Tile 2: Capture Profile & Active Pipeline Summary
            ui.allocate_ui_with_layout(
                Vec2::new(w_right, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    bento_card(ui, Some(tr.ov_card_profile), (false, false), |ui| {
                        ui.set_min_height(124.0);
                        let target_txt = if daemon_up && self.live.running {
                            tray::target_short_summary(&self.saved_cfg, lang)
                        } else {
                            self.saved_cfg.capture_target.short_label_i18n(lang).to_string()
                        };
                        let codec_lbl = if !self.live.active_codec.is_empty() {
                            self.live.active_codec.as_str()
                        } else {
                            self.saved_cfg.codec.short_name()
                        };
                        summary_kv_row(ui, tr.ov_kv_target, &target_txt);
                        summary_kv_row(
                            ui,
                            tr.ov_kv_video,
                            &format!(
                                "{}  •  {} fps  •  {} Mbps",
                                codec_lbl, self.saved_cfg.fps, self.saved_cfg.video_bitrate_mbps
                            ),
                        );
                        if !self.live.active_encoder.is_empty() {
                            summary_kv_row(
                                ui,
                                tr.ov_kv_encoder,
                                &truncate_chars(&self.live.active_encoder, 26),
                            );
                        }
                        ui.add_space(3.0);
                        let hk_row_w = ui.available_width();
                        let hk_lbl_w = (hk_row_w * 0.34).clamp(48.0, 96.0);
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(hk_lbl_w, 20.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.shrink_clip_rect(ui.max_rect());
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(tr.ov_kv_save_key)
                                                .size(11.5)
                                                .color(TEXT_MUTED),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    keycap_badge(ui, &self.saved_cfg.save_hotkey.display_string());
                                    if (daemon_up && !self.live.save_hotkey_ok)
                                        || self.hk_conflict.save_warning.is_some()
                                    {
                                        ui.label(
                                            egui::RichText::new(tr.ov_conflict)
                                                .size(11.0)
                                                .color(ACCENT_RED),
                                        );
                                    }
                                },
                            );
                        });
                        if self.saved_cfg.enable_record_hotkey {
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new(hk_lbl_w, 20.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.shrink_clip_rect(ui.max_rect());
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(tr.ov_kv_rec_key)
                                                    .size(11.5)
                                                    .color(TEXT_MUTED),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        keycap_badge(
                                            ui,
                                            &self.saved_cfg.record_hotkey.display_string(),
                                        );
                                        if (daemon_up && !self.live.record_hotkey_ok)
                                            || self.hk_conflict.rec_warning.is_some()
                                        {
                                            ui.label(
                                                egui::RichText::new(tr.ov_conflict)
                                                    .size(11.0)
                                                    .color(ACCENT_RED),
                                            );
                                        }
                                    },
                                );
                            });
                        }
                    });
                },
            );
        });

        ui.add_space(12.0);

        // Row 2: Real-Time Audio Level Meter (55%) + Stability & Compatibility (45%)
        let w_m_left = ((total_w - gap) * 0.55).floor();
        let w_m_right = (total_w - gap - w_m_left).max(200.0);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;

            ui.allocate_ui_with_layout(
                Vec2::new(w_m_left, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    let hl_meter = self.card_highlight("overview_meter");
                    bento_card(ui, Some(tr.ov_card_meter), hl_meter, |ui| {
                        ui.set_min_height(148.0);
                        let sys_dev = if !self.saved_cfg.capture_system_audio {
                            String::new()
                        } else if !self.live.sys_audio_dev.is_empty() {
                            truncate_chars(&self.live.sys_audio_dev, 28)
                        } else {
                            tr.ov_default_playback.to_string()
                        };
                        draw_stereo_meter_block(
                            ui,
                            tr.ov_sys_audio,
                            &sys_dev,
                            self.saved_cfg.capture_system_audio,
                            tr.ov_off,
                            &self.meter_sys_l,
                            &self.meter_sys_r,
                        );

                        ui.add_space(10.0);

                        let mic_dev = if !self.saved_cfg.capture_mic_audio {
                            String::new()
                        } else if !self.live.mic_audio_dev.is_empty() {
                            truncate_chars(&self.live.mic_audio_dev, 28)
                        } else {
                            tr.ov_default_mic.to_string()
                        };
                        draw_stereo_meter_block(
                            ui,
                            tr.ov_mic_audio,
                            &mic_dev,
                            self.saved_cfg.capture_mic_audio,
                            tr.ov_off,
                            &self.meter_mic_l,
                            &self.meter_mic_r,
                        );

                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new(tr.ov_meter_hint)
                                .size(10.5)
                                .color(TEXT_MUTED),
                        );
                    });
                },
            );

            ui.allocate_ui_with_layout(
                Vec2::new(w_m_right, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    bento_card(ui, Some(tr.ov_card_health), (false, false), |ui| {
                        ui.set_min_height(148.0);
                        let rec_status = if self.live.recovery_count == 0 {
                            tr.ov_recovery_ok.to_string()
                        } else {
                            i18n::fmt_count_times(lang, self.live.recovery_count)
                        };
                        summary_kv_row(ui, tr.ov_kv_recovery, &rec_status);
                        summary_kv_row(
                            ui,
                            tr.ov_kv_audio_follow,
                            &i18n::fmt_count_times(lang, self.live.audio_switch_count),
                        );
                        summary_kv_row(
                            ui,
                            tr.ov_kv_privacy,
                            if self.saved_cfg.exclude_from_capture {
                                tr.ov_privacy_on
                            } else {
                                tr.ov_privacy_off
                            },
                        );

                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            if subtle_chip_button(ui, tr.ov_btn_redetect).clicked() {
                                self.refresh_all_devices();
                            }
                            if subtle_chip_button(ui, tr.ov_btn_open_logs).clicked() {
                                self.page = NavPage::AdvDiagnostics;
                                self.diag_logs = diag::read_recent_logs(250);
                            }
                        });
                    });
                },
            );
        });

        ui.add_space(12.0);

        // Row 3: Recent Saved Clips
        let mut want_refresh_clips = false;
        let mut clip_to_delete: Option<PathBuf> = None;
        let mut clip_to_copy: Option<PathBuf> = None;
        let mut clip_to_trim: Option<PathBuf> = None;
        let mut clip_to_chapters: Option<PathBuf> = None;
        let mut clip_to_edl: Option<PathBuf> = None;
        let mut clip_to_discord: Option<(PathBuf, String, u32)> = None;
        let mut cancel_discord = false;
        let mut next_pending_delete: Option<Option<PathBuf>> = None;
        let discord_busy = self.discord_job.is_some();
        let hl_clips = self.card_highlight("overview_clips");
        bento_card(ui, None, hl_clips, |ui| {
            let hdr_w = ui.available_width();
            ui.horizontal(|ui| {
                let left_hdr_w = (hdr_w - 110.0).max(180.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(left_hdr_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.shrink_clip_rect(ui.max_rect());
                        ui.label(semibold_text(tr.ov_card_clips, 13.5, TEXT_PRIMARY));
                        let dir_txt = format!("({})", self.cfg.output_dir);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&dir_txt).size(11.0).color(TEXT_MUTED),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&self.cfg.output_dir);
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let scanning = self.clips_rx.is_some();
                    if subtle_chip_button(
                        ui,
                        if scanning {
                            tr.ov_btn_scanning
                        } else {
                            tr.ov_btn_refresh
                        },
                    )
                    .clicked()
                        && !scanning
                    {
                        want_refresh_clips = true;
                    }
                });
            });

            if let Some(ref job) = self.discord_job {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(ACCENT_BLUE_SOFT)
                    .stroke(Stroke::new(1.0_f32, ACCENT_BLUE_STROKE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let banner_w = ui.available_width();
                        let status_txt = format!(
                            "{} ({} MB) — {} ({:.0}%)",
                            tr.ov_discord_compressing,
                            job.target_mib,
                            truncate_chars(&job.file_name, 26),
                            job.progress * 100.0
                        );
                        ui.horizontal(|ui| {
                            let left_w = (banner_w - 86.0).max(140.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, 22.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.shrink_clip_rect(ui.max_rect());
                                    ui.add(
                                        egui::Label::new(semibold_text(
                                            &status_txt,
                                            11.5,
                                            ACCENT_BLUE,
                                        ))
                                        .truncate(),
                                    )
                                    .on_hover_text(&status_txt);
                                },
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if subtle_chip_button(ui, tr.btn_cancel).clicked() {
                                    cancel_discord = true;
                                }
                            });
                        });
                        ui.add_space(4.0);
                        draw_slim_progress_bar(ui, job.progress, ACCENT_BLUE);
                    });
            }

            ui.add_space(8.0);

            if self.recent_clips.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(tr.ov_clips_empty)
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(8.0);
            } else {
                for (idx, clip) in self.recent_clips.iter().enumerate() {
                    if idx > 0 {
                        hairline_divider(ui, 6.0);
                    }
                    let is_confirming = self.pending_delete_clip.as_ref() == Some(&clip.path);
                    let row_w = ui.available_width();
                    // Row 1: App badge + truncated filename (bounded left) | Date + Size (right)
                    ui.horizontal(|ui| {
                        let meta_reserve = 148.0f32;
                        let left_w = (row_w - meta_reserve).max(160.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.shrink_clip_rect(ui.max_rect());
                                status_pill(
                                    ui,
                                    &truncate_chars(&clip.app_name, 16),
                                    BG_CONTROL,
                                    TEXT_PRIMARY,
                                    None,
                                );
                                ui.add_space(4.0);
                                let display_name =
                                    format_clip_display_name(&clip.app_name, &clip.file_name);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&display_name)
                                            .size(12.2)
                                            .color(TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(clip.path.to_string_lossy().to_string());
                            },
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let size_str = if clip.size_mb >= 10.0 {
                                format!("{:.0} MB", clip.size_mb)
                            } else {
                                format!("{:.1} MB", clip.size_mb)
                            };
                            ui.label(mono_text(&size_str, 11.0, TEXT_SECONDARY));
                            ui.label(egui::RichText::new("·").size(11.0).color(TEXT_MUTED));
                            ui.label(
                                egui::RichText::new(&clip.modified_label)
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });

                    ui.add_space(5.0);

                    // Row 2: Clean wrapped action toolbar — zero overlap at any window width
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                        if is_confirming {
                            let confirm_btn = egui::Button::new(semibold_text(
                                tr.ov_btn_delete_confirm,
                                11.5,
                                Color32::WHITE,
                            ))
                            .fill(ACCENT_RED)
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(62.0, 24.0));
                            if ui.add(confirm_btn).clicked() {
                                clip_to_delete = Some(clip.path.clone());
                            }
                            if subtle_chip_button(ui, tr.btn_cancel).clicked() {
                                next_pending_delete = Some(None);
                            }
                        } else {
                            let play_btn = egui::Button::new(semibold_text(
                                tr.ov_btn_play,
                                11.5,
                                ACCENT_BLUE,
                            ))
                            .fill(ACCENT_BLUE_SOFT)
                            .stroke(Stroke::new(1.0_f32, ACCENT_BLUE_STROKE))
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(50.0, 25.0));
                            if ui.add(play_btn).clicked() {
                                tray::open_path(&clip.path.to_string_lossy());
                            }

                            let menu_id = ui.make_persistent_id(("clip_tools_menu", &clip.path));
                            let menu_open = ui.memory(|m| m.is_popup_open(menu_id));
                            let tools_resp =
                                dropdown_chip_button(ui, tr.ov_btn_clip_tools, menu_open);
                            if tools_resp.clicked() {
                                ui.memory_mut(|m| m.toggle_popup(menu_id));
                            }
                            let est_h = if clip.has_chapters { 210.0 } else { 145.0 };
                            let placement =
                                if tools_resp.rect.bottom() + est_h > ui.ctx().screen_rect().bottom()
                                {
                                    egui::AboveOrBelow::Above
                                } else {
                                    egui::AboveOrBelow::Below
                                };
                            egui::popup::popup_above_or_below_widget(
                                ui,
                                menu_id,
                                &tools_resp,
                                placement,
                                egui::popup::PopupCloseBehavior::CloseOnClick,
                                |ui| {
                                    ui.set_min_width(214.0);
                                    ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
                                    if clip_menu_item(ui, tr.ov_menu_trim_30s, true).clicked() {
                                        clip_to_trim = Some(clip.path.clone());
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    if clip_menu_item(ui, tr.ov_menu_discord_10mb, !discord_busy)
                                        .clicked()
                                    {
                                        clip_to_discord =
                                            Some((clip.path.clone(), clip.file_name.clone(), 10));
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    if clip_menu_item(ui, tr.ov_menu_discord_20mb, !discord_busy)
                                        .clicked()
                                    {
                                        clip_to_discord =
                                            Some((clip.path.clone(), clip.file_name.clone(), 20));
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    hairline_divider(ui, 3.0);
                                    if clip_menu_item(ui, tr.ov_menu_copy, true).clicked() {
                                        clip_to_copy = Some(clip.path.clone());
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    if clip.has_chapters {
                                        hairline_divider(ui, 3.0);
                                        if clip_menu_item(ui, tr.ov_menu_chapters, true).clicked() {
                                            clip_to_chapters = Some(clip.path.clone());
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                        if clip_menu_item(ui, tr.ov_menu_edl, true).clicked() {
                                            clip_to_edl = Some(clip.path.clone());
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                    }
                                },
                            );

                            if subtle_chip_button(ui, tr.ov_btn_reveal).clicked() {
                                tray::reveal_in_explorer(&clip.path.to_string_lossy());
                            }
                            let del_btn = egui::Button::new(
                                egui::RichText::new(tr.ov_btn_delete)
                                    .size(11.5)
                                    .color(ACCENT_RED),
                            )
                            .fill(ACCENT_RED_SOFT)
                            .stroke(Stroke::new(1.0_f32, ACCENT_RED.gamma_multiply(0.45)))
                            .rounding(Rounding::same(6.0))
                            .min_size(Vec2::new(46.0, 25.0));
                            if ui.add(del_btn).clicked() {
                                next_pending_delete = Some(Some(clip.path.clone()));
                            }
                        }
                    });
                }
            }
        });

        if cancel_discord {
            if let Some(ref job) = self.discord_job {
                job.cancel.store(true, Ordering::Relaxed);
            }
        }
        if let Some((src_path, file_name, target_mib)) = clip_to_discord {
            if self.discord_job.is_none() {
                let dst_path = discord_compress::make_discord_output_path(&src_path, target_mib);
                let cancel = Arc::new(AtomicBool::new(false));
                let cancel_bg = cancel.clone();
                let (tx, rx) = std::sync::mpsc::channel::<DiscordCompressEvent>();
                let spawned = std::thread::Builder::new()
                    .name("discord_compress".to_string())
                    .spawn(move || {
                        let res = discord_compress::compress_mp4_for_discord(
                            &src_path,
                            &dst_path,
                            target_mib,
                            Some(cancel_bg),
                            |p| {
                                let _ = tx.send(DiscordCompressEvent::Progress(p));
                            },
                        );
                        let _ = tx.send(DiscordCompressEvent::Finished(res));
                    });
                match spawned {
                    Ok(_) => {
                        self.discord_job = Some(ActiveDiscordJob {
                            file_name,
                            target_mib,
                            progress: 0.0,
                            cancel,
                            rx,
                        });
                    }
                    Err(e) => {
                        self.set_toast(format!("{}: {}", tr.toast_discord_failed, e), true);
                    }
                }
            }
        }
        if let Some(copy_path) = clip_to_copy {
            match mp4_trim::copy_file_to_clipboard(&copy_path) {
                Ok(()) => self.set_toast(tr.toast_clip_copied, false),
                Err(e) => self.set_toast(e, true),
            }
        }
        if let Some(chap_path) = clip_to_chapters {
            match mp4_trim::extract_mp4_chapters(&chap_path) {
                Ok(chs) if !chs.is_empty() => {
                    let yt = mp4_trim::format_chapters_youtube(&chs);
                    match mp4_trim::copy_text_to_clipboard(&yt) {
                        Ok(()) => self.set_toast(tr.toast_chapters_copied, false),
                        Err(e) => self.set_toast(e, true),
                    }
                }
                Ok(_) => self.set_toast("No chapters found in MP4", true),
                Err(e) => self.set_toast(e, true),
            }
        }
        if let Some(edl_path) = clip_to_edl {
            match mp4_trim::extract_mp4_chapters(&edl_path) {
                Ok(chs) if !chs.is_empty() => {
                    let stem = edl_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Replay");
                    let edl_body = mp4_trim::format_chapters_edl(stem, &chs, self.cfg.fps);
                    let out_edl = edl_path.with_extension("edl");
                    match fs::write(&out_edl, edl_body) {
                        Ok(()) => self.set_toast(
                            format!(
                                "{}: {}",
                                tr.toast_edl_exported,
                                out_edl
                                    .file_name()
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_default()
                            ),
                            false,
                        ),
                        Err(e) => self.set_toast(format!("EDL write failed: {}", e), true),
                    }
                }
                Ok(_) => self.set_toast("No chapters found in MP4", true),
                Err(e) => self.set_toast(e, true),
            }
        }
        if let Some(trim_src) = clip_to_trim {
            match mp4_trim::inspect_mp4_summary(&trim_src) {
                Ok(sum) => {
                    let (start, end) = compute_quick_trim_window(sum.duration_sec);
                    let stem = trim_src
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("clip");
                    let parent = trim_src.parent().unwrap_or_else(|| Path::new(&self.cfg.output_dir));
                    let mut dst = parent.join(format!("{}_trim30s.mp4", stem));
                    if dst.exists() {
                        for n in 1..=99u32 {
                            let cand = parent.join(format!("{}_trim30s_{:02}.mp4", stem, n));
                            if !cand.exists() {
                                dst = cand;
                                break;
                            }
                        }
                    }
                    match mp4_trim::trim_mp4_lossless(&trim_src, &dst, start, end) {
                        Ok(rep) => {
                            let _ = mp4_trim::copy_file_to_clipboard(&dst);
                            sound::play_event(&self.cfg, SoundEvent::ExportDone);
                            self.set_toast(
                                format!(
                                    "{} ({:.1}s, {:.1} MB)",
                                    tr.toast_clip_trimmed,
                                    rep.duration_sec,
                                    rep.output_bytes as f64 / (1024.0 * 1024.0)
                                ),
                                false,
                            );
                            want_refresh_clips = true;
                        }
                        Err(e) => {
                            sound::play_event(&self.cfg, SoundEvent::Error);
                            self.set_toast(format!("Trim failed: {}", e), true);
                        }
                    }
                }
                Err(e) => {
                    sound::play_event(&self.cfg, SoundEvent::Error);
                    self.set_toast(format!("MP4 inspect failed: {}", e), true);
                }
            }
        }
        if let Some(val) = next_pending_delete {
            self.pending_delete_clip = val;
        }
        if let Some(del_path) = clip_to_delete {
            self.pending_delete_clip = None;
            match tray::move_clip_to_recycle_bin(&del_path) {
                Ok(()) => {
                    self.recent_clips.retain(|c| c.path != del_path);
                    self.set_toast(tr.toast_clip_deleted, false);
                    want_refresh_clips = true;
                }
                Err(err) => {
                    diag::log_warn(
                        "ui",
                        &format!("Failed to delete clip '{}': {}", del_path.display(), err),
                    );
                    self.set_toast(tr.toast_clip_delete_failed, true);
                    if !del_path.exists() {
                        self.recent_clips.retain(|c| c.path != del_path);
                        want_refresh_clips = true;
                    }
                }
            }
        }
        if want_refresh_clips {
            self.pending_delete_clip = None;
            self.trigger_recent_clips_scan();
        }
    }

    // =====================================================================
    // Page 1 (Basic): Capture & Video
    // =====================================================================
    fn draw_basic_capture(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let tr = i18n::strings(lang);
        page_header(ui, tr.nav_capture, tr.cap_subtitle);

        let mut want_region_picker = false;

        // Card 1: Capture Target
        let hl_target = self.card_highlight("capture_target");
        bento_card(ui, Some(tr.cap_card_target), hl_target, |ui| {
            let picked = selectable_tile_row(
                ui,
                &[
                    (
                        tr.cap_mode_monitor,
                        tr.cap_mode_monitor_desc,
                        self.cfg.capture_target == CaptureTargetMode::Monitor,
                    ),
                    (
                        tr.cap_mode_window,
                        tr.cap_mode_window_desc,
                        self.cfg.capture_target == CaptureTargetMode::Window,
                    ),
                    (
                        tr.cap_mode_region,
                        tr.cap_mode_region_desc,
                        self.cfg.capture_target == CaptureTargetMode::Region,
                    ),
                ],
            );
            match picked {
                Some(0) => self.cfg.capture_target = CaptureTargetMode::Monitor,
                Some(1) => {
                    self.cfg.capture_target = CaptureTargetMode::Window;
                    self.windows = enumerate_capturable_windows();
                    if self.cfg.target_window_exe.is_empty()
                        && self.cfg.target_window_title.is_empty()
                    {
                        if let Some(first) = self.windows.first() {
                            self.cfg.target_window_hwnd = first.hwnd;
                            self.cfg.target_window_exe = first.exe_stem.clone();
                            self.cfg.target_window_title = first.title.clone();
                        }
                    }
                }
                Some(2) => self.cfg.capture_target = CaptureTargetMode::Region,
                _ => {}
            }

            hairline_divider(ui, 10.0);

            match self.cfg.capture_target {
                CaptureTargetMode::Monitor => {
                    setting_row(ui, tr.cap_target_mon, tr.cap_target_mon_hint, |ui| {
                        let cur_mon_label = self
                            .monitors
                            .get(self.cfg.monitor_index)
                            .map(|m| m.display_label())
                            .unwrap_or_else(|| tr.cap_primary_mon.to_string());
                        let cb_w = ui.available_width().clamp(160.0, 340.0);
                        egui::ComboBox::from_id_salt("mon_combo_v3")
                            .selected_text(cur_mon_label)
                            .width(cb_w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for m in &self.monitors {
                                    ui.selectable_value(
                                        &mut self.cfg.monitor_index,
                                        m.index,
                                        m.display_label(),
                                    );
                                }
                            });
                    });
                }
                CaptureTargetMode::Window => {
                    setting_row(ui, tr.cap_target_win, tr.cap_target_win_hint, |ui| {
                        ui.vertical(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if subtle_chip_button(ui, tr.cap_btn_update).clicked() {
                                        self.windows = enumerate_capturable_windows();
                                    }
                                    let matched = self
                                        .windows
                                        .iter()
                                        .find(|w| matches_target_window(&self.cfg, w));
                                    let cur_win_label = if let Some(w) = matched {
                                        w.display_label()
                                    } else if !self.cfg.target_window_title.is_empty() {
                                        self.cfg.target_window_title.clone()
                                    } else {
                                        tr.cap_select_win.to_string()
                                    };
                                    let cb_w = ui.available_width().clamp(110.0, 276.0);
                                    egui::ComboBox::from_id_salt("win_combo_v3")
                                        .selected_text(cur_win_label)
                                        .width(cb_w)
                                        .truncate()
                                        .show_ui(ui, |ui| {
                                            if self.windows.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(tr.cap_no_win)
                                                        .color(TEXT_MUTED),
                                                );
                                            }
                                            for w in &self.windows {
                                                let selected = matches_target_window(&self.cfg, w);
                                                if ui
                                                    .selectable_label(selected, w.display_label())
                                                    .clicked()
                                                {
                                                    self.cfg.target_window_hwnd = w.hwnd;
                                                    self.cfg.target_window_exe = w.exe_stem.clone();
                                                    self.cfg.target_window_title = w.title.clone();
                                                }
                                            }
                                        });
                                },
                            );

                            ui.add_space(4.0);
                            if !self.cfg.target_window_exe.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}.exe",
                                        self.cfg.target_window_exe
                                    ))
                                    .size(11.0)
                                    .color(TEXT_MUTED),
                                );
                            } else if !self.cfg.target_window_title.is_empty() {
                                ui.label(
                                    egui::RichText::new(&self.cfg.target_window_title)
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new(tr.cap_select_win_warn)
                                        .size(11.0)
                                        .color(ACCENT_AMBER),
                                );
                            }
                        });
                    });
                }
                CaptureTargetMode::Region => {
                    let (mon_w, mon_h) = self
                        .monitors
                        .get(self.cfg.monitor_index)
                        .map(|m| (m.width, m.height))
                        .unwrap_or((1920, 1080));

                    setting_row(ui, tr.cap_drag_region, tr.cap_drag_region_hint, |ui| {
                        ui.vertical(|ui| {
                            let picking = self.region_rx.is_some();
                            let pick_btn = egui::Button::new(semibold_text(
                                if picking {
                                    tr.cap_btn_picking
                                } else {
                                    tr.cap_btn_pick_region
                                },
                                12.5,
                                Color32::WHITE,
                            ))
                            .fill(if picking { BG_CONTROL } else { ACCENT_BLUE })
                            .rounding(Rounding::same(7.0))
                            .min_size(Vec2::new(204.0, 30.0));
                            if ui.add_enabled(!picking, pick_btn).clicked() {
                                want_region_picker = true;
                            }

                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                if pill_button(ui, tr.cap_preset_center_1080, false) {
                                    let w = 1920u32.min(mon_w);
                                    let h = 1080u32.min(mon_h);
                                    self.cfg.region_width = (w / 2) * 2;
                                    self.cfg.region_height = (h / 2) * 2;
                                    self.cfg.region_x = ((mon_w - self.cfg.region_width) / 2) as i32;
                                    self.cfg.region_y =
                                        ((mon_h - self.cfg.region_height) / 2) as i32;
                                }
                                if pill_button(ui, tr.cap_preset_center_720, false) {
                                    let w = 1280u32.min(mon_w);
                                    let h = 720u32.min(mon_h);
                                    self.cfg.region_width = (w / 2) * 2;
                                    self.cfg.region_height = (h / 2) * 2;
                                    self.cfg.region_x = ((mon_w - self.cfg.region_width) / 2) as i32;
                                    self.cfg.region_y =
                                        ((mon_h - self.cfg.region_height) / 2) as i32;
                                }
                                if pill_button(ui, tr.cap_preset_full_mon, false) {
                                    self.cfg.region_x = 0;
                                    self.cfg.region_y = 0;
                                    self.cfg.region_width = (mon_w / 2) * 2;
                                    self.cfg.region_height = (mon_h / 2) * 2;
                                }
                            });
                        });
                    });

                    hairline_divider(ui, 8.0);
                    setting_row(ui, tr.cap_base_mon, tr.cap_base_mon_hint, |ui| {
                        let cur_mon_label = self
                            .monitors
                            .get(self.cfg.monitor_index)
                            .map(|m| m.display_label())
                            .unwrap_or_else(|| tr.cap_primary_mon.to_string());
                        let cb_w = ui.available_width().clamp(160.0, 340.0);
                        egui::ComboBox::from_id_salt("reg_mon_combo_v3")
                            .selected_text(cur_mon_label)
                            .width(cb_w)
                            .truncate()
                            .show_ui(ui, |ui| {
                                for m in &self.monitors {
                                    ui.selectable_value(
                                        &mut self.cfg.monitor_index,
                                        m.index,
                                        m.display_label(),
                                    );
                                }
                            });
                    });

                    hairline_divider(ui, 8.0);
                    setting_row(ui, tr.cap_coords, tr.cap_coords_hint, |ui| {
                        let max_x = mon_w.saturating_sub(64) as i32;
                        let max_y = mon_h.saturating_sub(64) as i32;
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("X").color(TEXT_SECONDARY));
                            ui.add(
                                egui::DragValue::new(&mut self.cfg.region_x)
                                    .range(0..=max_x)
                                    .speed(2),
                            );
                            ui.label(egui::RichText::new("Y").color(TEXT_SECONDARY));
                            ui.add(
                                egui::DragValue::new(&mut self.cfg.region_y)
                                    .range(0..=max_y)
                                    .speed(2),
                            );
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new(tr.cap_width).color(TEXT_SECONDARY));
                            ui.add(
                                egui::DragValue::new(&mut self.cfg.region_width)
                                    .range(64..=mon_w.max(64))
                                    .speed(2),
                            );
                            ui.label(egui::RichText::new(tr.cap_height).color(TEXT_SECONDARY));
                            ui.add(
                                egui::DragValue::new(&mut self.cfg.region_height)
                                    .range(64..=mon_h.max(64))
                                    .speed(2),
                            );
                            ui.label(egui::RichText::new("px").color(TEXT_MUTED));
                        });
                    });
                }
            }
        });

        if want_region_picker {
            self.start_region_picker(ui.ctx());
        }

        ui.add_space(12.0);

        // Card 2: Resolution & FPS
        let (eff_src_w, eff_src_h) = match self.cfg.capture_target {
            CaptureTargetMode::Monitor => self
                .monitors
                .get(self.cfg.monitor_index)
                .map(|m| (m.width, m.height))
                .unwrap_or((1920, 1080)),
            CaptureTargetMode::Region => (self.cfg.region_width, self.cfg.region_height),
            CaptureTargetMode::Window => self
                .windows
                .iter()
                .find(|w| matches_target_window(&self.cfg, w))
                .or_else(|| {
                    self.windows.iter().find(|w| {
                        !self.cfg.target_window_exe.is_empty()
                            && w.exe_stem.eq_ignore_ascii_case(&self.cfg.target_window_exe)
                    })
                })
                .map(|w| (w.width, w.height))
                .unwrap_or((1920, 1080)),
        };
        let (out_w, out_h) = self.cfg.resolve_dimensions(eff_src_w, eff_src_h);
        let native_lbl = match self.cfg.capture_target {
            CaptureTargetMode::Monitor => tr.cap_preset_native_mon,
            CaptureTargetMode::Window | CaptureTargetMode::Region => tr.cap_preset_native_other,
        };

        // Card 2: Consolidated Video Quality, FPS & RAM Replay Buffer
        let hl_res = self.card_highlight("capture_res_fps");
        let hl_buf = self.card_highlight("capture_buffer");
        let hl_qb = (hl_res.0 || hl_buf.0, hl_res.1 || hl_buf.1);
        bento_card(ui, Some(tr.cap_card_quality_buf), hl_qb, |ui| {
            setting_row(
                ui,
                tr.cap_out_res,
                &format!("{} × {} px (GPU)", out_w, out_h),
                |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            for (preset, short) in [
                                (ResolutionPreset::Native, native_lbl),
                                (ResolutionPreset::P1440, "1440p"),
                                (ResolutionPreset::P1080, "1080p"),
                                (ResolutionPreset::P720, "720p"),
                                (ResolutionPreset::Custom, tr.cap_preset_custom),
                            ] {
                                if pill_button(ui, short, self.cfg.resolution_preset == preset) {
                                    self.cfg.resolution_preset = preset;
                                }
                            }
                        });
                        if self.cfg.resolution_preset == ResolutionPreset::Custom {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(egui::RichText::new(tr.cap_width).color(TEXT_SECONDARY));
                                ui.add(
                                    egui::DragValue::new(&mut self.cfg.custom_width)
                                        .range(320..=7680)
                                        .speed(2),
                                );
                                ui.label(egui::RichText::new(tr.cap_height).color(TEXT_SECONDARY));
                                ui.add(
                                    egui::DragValue::new(&mut self.cfg.custom_height)
                                        .range(240..=4320)
                                        .speed(2),
                                );
                                ui.label(egui::RichText::new("px").color(TEXT_MUTED));
                            });
                        }
                    });
                },
            );

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.cap_fps, tr.cap_fps_hint, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        for preset in [30u32, 60, 120] {
                            if pill_button(
                                ui,
                                &format!("{} fps", preset),
                                self.cfg.fps == preset,
                            ) {
                                self.cfg.fps = preset;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(egui::Slider::new(&mut self.cfg.fps, 15..=120).suffix(" fps"));
                });
            });

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.cap_duration, tr.cap_duration_hint, |ui| {
                ui.vertical(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        for sec in [30u32, 60, 120, 180, 360] {
                            if pill_button(
                                ui,
                                &format!("{}{}", sec, tr.unit_sec),
                                self.cfg.replay_duration_sec == sec,
                            ) {
                                self.cfg.replay_duration_sec = sec;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::Slider::new(&mut self.cfg.replay_duration_sec, 5..=600)
                            .suffix(format!(" {}", tr.unit_sec)),
                    );
                });
            });

            ui.add_space(10.0);
            let est_mb = self.cfg.estimated_ram_mb();
            let ram_gb = (self.total_system_ram_mb / 1024.0).round();
            let pct = ((est_mb / self.total_system_ram_mb.max(4096.0)) * 4.0).clamp(0.03, 1.0)
                as f32;
            egui::Frame::none()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(12.0, 9.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(tr.cap_est_ram)
                                .size(11.5)
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(semibold_text(
                                &format!("~{:.0} MB / {:.0} GB RAM", est_mb, ram_gb),
                                12.5,
                                ACCENT_GREEN,
                            ));
                        });
                    });
                    ui.add_space(5.0);
                    draw_slim_progress_bar(ui, pct, ACCENT_GREEN);
                });
        });

        ui.add_space(12.0);

        // Card 3: Capture Compatibility Options (Backend / HDR Tone Mapping / Cursor)
        let hl_compat = self.card_highlight("capture_compat");
        bento_card(ui, Some(tr.cap_card_compat), hl_compat, |ui| {
            setting_row(ui, tr.cap_backend, tr.cap_backend_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (bk, lbl) in [
                        (CaptureBackend::Auto, tr.cap_backend_auto),
                        (CaptureBackend::DxgiDuplication, tr.cap_backend_dxgi),
                        (CaptureBackend::Wgc, tr.cap_backend_wgc),
                    ] {
                        if pill_button(ui, lbl, self.cfg.capture_backend == bk) {
                            self.cfg.capture_backend = bk;
                        }
                    }
                });
            });

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.cap_hdr_tonemap,
                tr.cap_hdr_tonemap_hint,
                &mut self.cfg.hdr_tonemap,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.cap_cursor,
                tr.cap_cursor_hint,
                &mut self.cfg.capture_cursor,
            );
        });
    }

    // =====================================================================
    // Page 2 (Basic): Audio & Mixer
    // =====================================================================
    fn draw_basic_audio(&mut self, ui: &mut egui::Ui) {
        let tr = i18n::strings(self.lang());
        page_header(ui, tr.nav_audio, tr.aud_subtitle);

        // Card 1: System Audio
        let hl_sys = self.card_highlight("audio_sys");
        bento_card(ui, Some(tr.aud_card_sys), hl_sys, |ui| {
            toggle_setting_row(
                ui,
                tr.aud_toggle_sys,
                tr.aud_toggle_sys_hint,
                &mut self.cfg.capture_system_audio,
            );

            if self.cfg.capture_system_audio {
                hairline_divider(ui, 6.0);
                setting_row(ui, tr.aud_playback_dev, tr.aud_playback_dev_hint, |ui| {
                    let cur_name = if self.cfg.system_audio_device_id.is_empty() {
                        tr.aud_default_playback_auto.to_string()
                    } else {
                        self.render_devices
                            .iter()
                            .find(|d| d.id == self.cfg.system_audio_device_id)
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| tr.aud_default_playback_auto.to_string())
                    };
                    let cb_w = ui.available_width().clamp(160.0, 340.0);
                    egui::ComboBox::from_id_salt("sys_audio_combo_v3")
                        .selected_text(cur_name)
                        .width(cb_w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.system_audio_device_id,
                                String::new(),
                                tr.aud_default_playback_auto,
                            );
                            for d in &self.render_devices {
                                ui.selectable_value(
                                    &mut self.cfg.system_audio_device_id,
                                    d.id.clone(),
                                    &d.name,
                                );
                            }
                        });
                });

                hairline_divider(ui, 6.0);
                setting_row(ui, tr.aud_gain, tr.aud_gain_hint, |ui| {
                    let mut pct = (self.cfg.system_audio_volume * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut pct, 0..=200).suffix(" %"))
                        .changed()
                    {
                        self.cfg.system_audio_volume = pct as f32 / 100.0;
                    }
                });

                hairline_divider(ui, 6.0);
                setting_row(ui, tr.aud_pl_label, tr.aud_pl_hint, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if pill_button(
                            ui,
                            tr.aud_pl_off,
                            self.cfg.process_loopback_mode == ProcessLoopbackMode::Disabled,
                        ) {
                            self.cfg.process_loopback_mode = ProcessLoopbackMode::Disabled;
                        }
                        if pill_button(
                            ui,
                            tr.aud_pl_include,
                            self.cfg.process_loopback_mode == ProcessLoopbackMode::IncludeProcess,
                        ) {
                            self.cfg.process_loopback_mode = ProcessLoopbackMode::IncludeProcess;
                        }
                        if pill_button(
                            ui,
                            tr.aud_pl_exclude,
                            self.cfg.process_loopback_mode == ProcessLoopbackMode::ExcludeProcess,
                        ) {
                            self.cfg.process_loopback_mode = ProcessLoopbackMode::ExcludeProcess;
                        }
                    });
                });
                if self.cfg.process_loopback_mode != ProcessLoopbackMode::Disabled {
                    ui.add_space(4.0);
                    setting_row(ui, tr.aud_pl_target_label, "Discord / Spotify / Game.exe", |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let te_w = ui.available_width().clamp(130.0, 180.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.cfg.process_loopback_target_exe)
                                    .lock_focus(true)
                                    .desired_width(te_w),
                            );
                            if resp.has_focus() {
                                self.text_edit_focused = true;
                            }
                            if subtle_chip_button(ui, "Discord").clicked() {
                                self.cfg.process_loopback_target_exe = "Discord".to_string();
                            }
                            if subtle_chip_button(ui, "Spotify").clicked() {
                                self.cfg.process_loopback_target_exe = "Spotify".to_string();
                            }
                        });
                    });
                    let (pl_sup, pl_24h2) = audio::process_loopback_supported_build();
                    if !pl_sup || !pl_24h2 {
                        ui.add_space(4.0);
                        warning_banner(ui, tr.aud_pl_warn_pre24h2);
                    }
                }

                hairline_divider(ui, 6.0);
                let active_lbl = if !self.live.sys_audio_dev.is_empty() {
                    truncate_chars(&self.live.sys_audio_dev, 36)
                } else {
                    tr.aud_live_monitor.to_string()
                };
                draw_stereo_meter_block(
                    ui,
                    tr.aud_live_level,
                    &active_lbl,
                    true,
                    tr.ov_off,
                    &self.meter_sys_l,
                    &self.meter_sys_r,
                );
            }
        });

        ui.add_space(10.0);

        // Card 2: Microphone
        let hl_mic = self.card_highlight("audio_mic");
        bento_card(ui, Some(tr.aud_card_mic), hl_mic, |ui| {
            toggle_setting_row(
                ui,
                tr.aud_toggle_mic,
                tr.aud_toggle_mic_hint,
                &mut self.cfg.capture_mic_audio,
            );

            if self.cfg.capture_mic_audio {
                hairline_divider(ui, 6.0);
                setting_row(ui, tr.aud_input_dev, tr.aud_input_dev_hint, |ui| {
                    let cur_name = if self.cfg.mic_audio_device_id.is_empty() {
                        tr.aud_default_mic_auto.to_string()
                    } else {
                        self.capture_devices
                            .iter()
                            .find(|d| d.id == self.cfg.mic_audio_device_id)
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| tr.aud_default_mic_auto.to_string())
                    };
                    let cb_w = ui.available_width().clamp(160.0, 340.0);
                    egui::ComboBox::from_id_salt("mic_audio_combo_v3")
                        .selected_text(cur_name)
                        .width(cb_w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.cfg.mic_audio_device_id,
                                String::new(),
                                tr.aud_default_mic_auto,
                            );
                            for d in &self.capture_devices {
                                ui.selectable_value(
                                    &mut self.cfg.mic_audio_device_id,
                                    d.id.clone(),
                                    &d.name,
                                );
                            }
                        });
                });

                hairline_divider(ui, 6.0);
                setting_row(ui, tr.aud_mic_gain, tr.aud_mic_gain_hint, |ui| {
                    let mut pct = (self.cfg.mic_audio_volume * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut pct, 0..=200).suffix(" %"))
                        .changed()
                    {
                        self.cfg.mic_audio_volume = pct as f32 / 100.0;
                    }
                });

                hairline_divider(ui, 6.0);
                toggle_setting_row(
                    ui,
                    tr.aud_mic_dsp_toggle,
                    tr.aud_mic_dsp_hint,
                    &mut self.cfg.mic_dsp_enabled,
                );
                if self.cfg.mic_dsp_enabled {
                    ui.add_space(4.0);
                    toggle_setting_row(
                        ui,
                        tr.aud_mic_rnnoise_toggle,
                        tr.aud_mic_rnnoise_hint,
                        &mut self.cfg.mic_rnnoise_enabled,
                    );
                    ui.add_space(4.0);
                    setting_row(ui, tr.aud_mic_gate_label, "-80 (Off) .. -18 dBFS", |ui| {
                        let mut db = self.cfg.mic_gate_threshold_db.round() as i32;
                        let suffix = if db <= -80 { " dB (Off)" } else { " dB" };
                        if ui
                            .add(egui::Slider::new(&mut db, -80..=-18).suffix(suffix))
                            .changed()
                        {
                            self.cfg.mic_gate_threshold_db = db as f32;
                        }
                    });
                }

                hairline_divider(ui, 6.0);
                let active_lbl = if !self.live.mic_audio_dev.is_empty() {
                    truncate_chars(&self.live.mic_audio_dev, 36)
                } else {
                    tr.aud_live_monitor.to_string()
                };
                draw_stereo_meter_block(
                    ui,
                    tr.aud_live_level,
                    &active_lbl,
                    true,
                    tr.ov_off,
                    &self.meter_mic_l,
                    &self.meter_mic_r,
                );
            }
        });

        ui.add_space(12.0);

        // Card 3: Consolidated Audio Track Architecture & AAC Bitrate (all audio settings in one place!)
        let hl_tr = self.card_highlight("adv_audio_tracks");
        bento_card(ui, Some(tr.enc_card_audio), hl_tr, |ui| {
            let picked = selectable_tile_row(
                ui,
                &[
                    (
                        tr.enc_track_mixed,
                        tr.enc_track_mixed_desc,
                        self.cfg.audio_track_mode == AudioTrackMode::MixedSingleTrack,
                    ),
                    (
                        tr.enc_track_sep,
                        tr.enc_track_sep_desc,
                        self.cfg.audio_track_mode == AudioTrackMode::SeparateTwoTracks,
                    ),
                    (
                        tr.enc_track_three,
                        tr.enc_track_three_desc,
                        self.cfg.audio_track_mode == AudioTrackMode::MixedPlusSeparateThreeTracks,
                    ),
                ],
            );
            match picked {
                Some(0) => self.cfg.audio_track_mode = AudioTrackMode::MixedSingleTrack,
                Some(1) => self.cfg.audio_track_mode = AudioTrackMode::SeparateTwoTracks,
                Some(2) => {
                    self.cfg.audio_track_mode = AudioTrackMode::MixedPlusSeparateThreeTracks
                }
                _ => {}
            }

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.enc_aac_br, tr.enc_aac_br_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for br in [96u32, 128, 160, 192] {
                        if pill_button(
                            ui,
                            &format!("{} kbps", br),
                            self.cfg.audio_bitrate_kbps == br,
                        ) {
                            self.cfg.audio_bitrate_kbps = br;
                        }
                    }
                });
            });
        });
    }

    // =====================================================================
    // Page 3 (Basic): Overlay, Save & Hotkeys
    // =====================================================================
    fn draw_basic_overlay_save(&mut self, ui: &mut egui::Ui) {
        let tr = i18n::strings(self.lang());
        page_header(ui, tr.ovs_title, tr.ovs_subtitle);

        // Card 1: Acrylic In-Game Overlay & Live REC Pill
        let hl_hud = self.card_highlight("overlay_hud");
        bento_card(ui, Some(tr.ovs_card_hud), hl_hud, |ui| {
            toggle_setting_row(
                ui,
                tr.ovs_toggle_toast,
                tr.ovs_toggle_toast_hint,
                &mut self.cfg.show_save_overlay,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.ovs_toggle_pill,
                tr.ovs_toggle_pill_hint,
                &mut self.cfg.show_live_rec_pill,
            );

            if self.cfg.show_save_overlay || self.cfg.show_live_rec_pill {
                hairline_divider(ui, 8.0);
                setting_row(ui, tr.ovs_corner, tr.ovs_corner_hint, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (c, lbl) in [
                            (OverlayCorner::TopLeft, tr.corner_tl),
                            (OverlayCorner::TopRight, tr.corner_tr),
                            (OverlayCorner::BottomLeft, tr.corner_bl),
                            (OverlayCorner::BottomRight, tr.corner_br),
                        ] {
                            if pill_button(ui, lbl, self.cfg.overlay_corner == c) {
                                self.cfg.overlay_corner = c;
                            }
                        }
                    });
                });
            }

            if self.cfg.show_save_overlay {
                hairline_divider(ui, 8.0);
                setting_row(ui, tr.ovs_dur_preview, tr.ovs_dur_preview_hint, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let mut sec = self.cfg.overlay_duration_ms as f32 / 1000.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut sec, 1.0..=6.0)
                                    .fixed_decimals(1)
                                    .suffix(format!(" {}", tr.unit_sec)),
                            )
                            .changed()
                        {
                            self.cfg.overlay_duration_ms = (sec * 1000.0).round() as u32;
                        }
                        ui.add_space(4.0);
                        let test_btn =
                            egui::Button::new(semibold_text(tr.ovs_btn_preview, 11.5, ACCENT_BLUE))
                                .fill(ACCENT_BLUE_SOFT)
                                .stroke(Stroke::new(1.0_f32, ACCENT_BLUE_STROKE))
                                .rounding(Rounding::same(7.0))
                                .min_size(Vec2::new(92.0, 26.0));
                        if ui.add(test_btn).clicked() {
                            self.preview_overlay();
                        }
                    });
                });
            }
        });

        ui.add_space(12.0);

        // Card 2: Save Path & App Organization (compact header action for App Root Folder)
        let hl_folder = self.card_highlight("save_folder");
        bento_card(ui, None, hl_folder, |ui| {
            ui.horizontal(|ui| {
                ui.label(semibold_text(tr.ovs_card_save, 13.0, TEXT_PRIMARY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if subtle_chip_button(ui, tr.ovs_btn_proj_root)
                        .on_hover_text(tr.ovs_proj_root_hint)
                        .clicked()
                    {
                        let root = config::project_root_dir();
                        tray::open_folder(&root.to_string_lossy());
                    }
                });
            });
            ui.add_space(10.0);

            setting_row(ui, tr.ovs_out_dir, tr.ovs_out_dir_hint, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if subtle_chip_button(ui, tr.ovs_btn_browse).clicked() {
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.cfg.output_dir = folder.to_string_lossy().to_string();
                        }
                    }
                    let te_w = ui.available_width().clamp(110.0, 290.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.output_dir)
                            .lock_focus(true)
                            .desired_width(te_w)
                            .margin(Margin::symmetric(8.0, 5.0)),
                    );
                    if resp.has_focus() {
                        self.text_edit_focused = true;
                    }
                });
            });

            hairline_divider(ui, 8.0);

            let sort_hint = if self.cfg.organize_by_app {
                tr.ovs_org_hint_on
            } else {
                tr.ovs_org_hint_off
            };
            toggle_setting_row(
                ui,
                tr.ovs_toggle_org,
                sort_hint,
                &mut self.cfg.organize_by_app,
            );
        });

        ui.add_space(12.0);

        // Card 3: Notification Sounds, Event Timings & Unlimited Custom Sound Library
        let lang = self.lang();
        let hl_snd = self.card_highlight("save_sound");
        let mut sound_toast: Option<(String, bool)> = None;
        bento_card(ui, Some(tr.ovs_card_sound), hl_snd, |ui| {
            toggle_setting_row(
                ui,
                tr.ovs_toggle_sound,
                tr.ovs_toggle_sound_hint,
                &mut self.cfg.play_save_sound,
            );

            if self.cfg.play_save_sound {
                hairline_divider(ui, 8.0);
                setting_row(ui, tr.ovs_sound_vol, tr.ovs_sound_vol_hint, |ui| {
                    let mut pct = (self.cfg.save_sound_volume * 100.0).round() as u32;
                    if ui
                        .add(egui::Slider::new(&mut pct, 0..=200).suffix(" %"))
                        .changed()
                    {
                        self.cfg.save_sound_volume = pct as f32 / 100.0;
                    }
                });

                hairline_divider(ui, 10.0);

                // Section A: Per-Event Notification Timings
                ui.label(semibold_text(tr.snd_sec_triggers, 12.2, TEXT_SECONDARY));
                ui.add_space(6.0);

                let custom_snapshot = self.cfg.custom_sounds.clone();
                let vol = self.cfg.save_sound_volume;
                let event_rows: &[(SoundEvent, &str)] = &[
                    (SoundEvent::ClipSaved, tr.snd_ev_save),
                    (SoundEvent::RecStart, tr.snd_ev_rec_start),
                    (SoundEvent::RecStop, tr.snd_ev_rec_stop),
                    (SoundEvent::Bookmark, tr.snd_ev_bookmark),
                    (SoundEvent::Pause, tr.snd_ev_pause),
                    (SoundEvent::Resume, tr.snd_ev_resume),
                    (SoundEvent::ExportDone, tr.snd_ev_export_done),
                    (SoundEvent::ProfileSwitch, tr.snd_ev_profile_switch),
                    (SoundEvent::Error, tr.snd_ev_error),
                ];

                egui::Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(9.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for (idx, &(ev, ev_label)) in event_rows.iter().enumerate() {
                            if idx > 0 {
                                hairline_divider(ui, 4.0);
                            }
                            let trig = self.cfg.sound_events.trigger_mut(ev);
                            let row_w = ui.available_width();
                            ui.push_id(idx, |ui| {
                                ui.horizontal(|ui| {
                                    let right_reserve = (row_w * 0.52).clamp(210.0, 290.0);
                                    let left_w = (row_w - right_reserve).max(140.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(left_w, 24.0),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.shrink_clip_rect(ui.max_rect());
                                            apple_toggle(ui, &mut trig.enabled);
                                            ui.add_space(4.0);
                                            ui.add(
                                                egui::Label::new(semibold_text(
                                                    ev_label,
                                                    12.0,
                                                    if trig.enabled {
                                                        TEXT_PRIMARY
                                                    } else {
                                                        TEXT_MUTED
                                                    },
                                                ))
                                                .truncate(),
                                            );
                                        },
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            let play_btn = egui::Button::new(semibold_text(
                                                "▶",
                                                11.0,
                                                if trig.enabled {
                                                    ACCENT_BLUE
                                                } else {
                                                    TEXT_MUTED
                                                },
                                            ))
                                            .fill(if trig.enabled {
                                                ACCENT_BLUE_SOFT
                                            } else {
                                                BG_CONTROL
                                            })
                                            .stroke(Stroke::new(
                                                1.0_f32,
                                                if trig.enabled {
                                                    ACCENT_BLUE_STROKE
                                                } else {
                                                    BORDER_HAIRLINE
                                                },
                                            ))
                                            .rounding(Rounding::same(6.0))
                                            .min_size(Vec2::new(28.0, 24.0));
                                            if ui
                                                .add(play_btn)
                                                .on_hover_text(tr.ovs_btn_test_sound)
                                                .clicked()
                                            {
                                                if let Err(e) = sound::preview_sound(
                                                    &trig.sound_id,
                                                    &custom_snapshot,
                                                    vol,
                                                ) {
                                                    sound_toast = Some((
                                                        format!("{}: {}", tr.snd_toast_play_err, e),
                                                        true,
                                                    ));
                                                }
                                            }
                                            ui.add_space(4.0);
                                            let cur_name = sound::resolve_sound_display_name(
                                                &trig.sound_id,
                                                &custom_snapshot,
                                                lang,
                                            );
                                            let combo_w = (right_reserve - 44.0).clamp(155.0, 236.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(combo_w, 24.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.add_enabled_ui(trig.enabled, |ui| {
                                                        egui::ComboBox::from_id_salt((
                                                            "snd_ev_cb",
                                                            idx,
                                                        ))
                                                        .selected_text(&cur_name)
                                                        .width(combo_w)
                                                        .truncate()
                                                        .show_ui(ui, |ui| {
                                                            ui.label(semibold_text(
                                                                tr.snd_group_builtin,
                                                                10.5,
                                                                TEXT_MUTED,
                                                            ));
                                                            for meta in sound::BUILTIN_SOUNDS {
                                                                let lbl =
                                                                    sound::builtin_display_name(
                                                                        meta.id, lang,
                                                                    )
                                                                    .unwrap_or(meta.id);
                                                                if ui
                                                                    .selectable_value(
                                                                        &mut trig.sound_id,
                                                                        meta.id.to_string(),
                                                                        lbl,
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    let _ = sound::preview_sound(
                                                                        meta.id,
                                                                        &custom_snapshot,
                                                                        vol,
                                                                    );
                                                                }
                                                            }
                                                            if !custom_snapshot.is_empty() {
                                                                ui.separator();
                                                                ui.label(semibold_text(
                                                                    tr.snd_group_custom,
                                                                    10.5,
                                                                    ACCENT_BLUE,
                                                                ));
                                                                for cs in &custom_snapshot {
                                                                    if ui
                                                                        .selectable_value(
                                                                            &mut trig.sound_id,
                                                                            cs.id.clone(),
                                                                            &cs.name,
                                                                        )
                                                                        .clicked()
                                                                    {
                                                                        if let Err(e) =
                                                                            sound::preview_sound(
                                                                                &cs.id,
                                                                                &custom_snapshot,
                                                                                vol,
                                                                            )
                                                                        {
                                                                            sound_toast = Some((
                                                                                format!(
                                                                                    "{}: {}",
                                                                                    tr.snd_toast_play_err,
                                                                                    e
                                                                                ),
                                                                                true,
                                                                            ));
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        });
                                                    });
                                                },
                                            );
                                        },
                                    );
                                });
                            });
                        }
                    });

                hairline_divider(ui, 10.0);

                // Section B: Unlimited Custom Notification Sound Library
                ui.horizontal(|ui| {
                    ui.label(semibold_text(tr.snd_sec_custom, 12.2, TEXT_SECONDARY));
                    status_pill(
                        ui,
                        &format!("{}", self.cfg.custom_sounds.len()),
                        BG_CONTROL,
                        TEXT_SECONDARY,
                        None,
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let add_btn = egui::Button::new(semibold_text(
                            tr.snd_btn_add_custom,
                            11.5,
                            Color32::WHITE,
                        ))
                        .fill(ACCENT_BLUE)
                        .rounding(Rounding::same(7.0))
                        .min_size(Vec2::new(0.0, 25.0));
                        if ui.add(add_btn).clicked() {
                            if let Some(files) = rfd::FileDialog::new()
                                .add_filter(
                                    "Audio",
                                    &["wav", "mp3", "m4a", "aac", "flac", "wma", "ogg"],
                                )
                                .pick_files()
                            {
                                let mut added_count = 0usize;
                                let cfg_dir = config::config_dir();
                                for p in files {
                                    let path_str = sound::format_custom_sound_path_for_config(
                                        &p,
                                        &cfg_dir,
                                        self.is_portable,
                                    );
                                    let stem = p
                                        .file_stem()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or_else(|| "Custom Sound".to_string());
                                    let id = sound::make_unique_custom_sound_id(
                                        &self.cfg.custom_sounds,
                                    );
                                    self.custom_sound_exists_cache
                                        .insert(path_str.clone(), (p.is_file(), Instant::now()));
                                    self.cfg.custom_sounds.push(CustomSoundEntry {
                                        id,
                                        name: stem,
                                        path: path_str,
                                    });
                                    added_count += 1;
                                }
                                if added_count > 0 {
                                    sound_toast = Some((
                                        format!("{} (+{})", tr.snd_toast_added, added_count),
                                        false,
                                    ));
                                }
                            }
                        }
                    });
                });
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(tr.snd_custom_hint)
                        .size(10.8)
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);

                let mut remove_custom_idx: Option<usize> = None;
                if self.cfg.custom_sounds.is_empty() {
                    egui::Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(12.0, 10.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new(tr.snd_custom_empty)
                                    .size(11.2)
                                    .color(TEXT_MUTED),
                            );
                        });
                } else {
                    let use_scroll = self.cfg.custom_sounds.len() > 4;
                    egui::Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .rounding(Rounding::same(9.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let exists_cache = &mut self.custom_sound_exists_cache;
                            let mut draw_list = |ui: &mut egui::Ui| {
                                for (idx, entry) in self.cfg.custom_sounds.iter_mut().enumerate() {
                                    if idx > 0 {
                                        hairline_divider(ui, 4.0);
                                    }
                                    let exists = match exists_cache.get(&entry.path) {
                                        Some(&(ok, ts)) if ts.elapsed() < Duration::from_secs(3) => ok,
                                        _ => {
                                            let resolved = sound::resolve_custom_sound_path(&entry.path);
                                            let ok = resolved.is_file();
                                            exists_cache.insert(entry.path.clone(), (ok, Instant::now()));
                                            ok
                                        }
                                    };
                                    let fname = Path::new(&entry.path)
                                        .file_name()
                                        .map(|f| f.to_string_lossy().to_string())
                                        .unwrap_or_else(|| entry.path.clone());
                                    let row_w = ui.available_width();
                                    ui.push_id(("custom_snd_row", &entry.id), |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let name_w = (row_w * 0.34).clamp(108.0, 176.0);
                                            let resp = ui.add(
                                                egui::TextEdit::singleline(&mut entry.name)
                                                    .lock_focus(true)
                                                    .desired_width(name_w),
                                            );
                                            if resp.has_focus() {
                                                self.text_edit_focused = true;
                                            }
                                            let mid_w = (row_w - name_w - 92.0).max(56.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(mid_w, 22.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.shrink_clip_rect(ui.max_rect());
                                                    if !exists {
                                                        status_pill(
                                                            ui,
                                                            tr.snd_missing_file,
                                                            ACCENT_RED_SOFT,
                                                            ACCENT_RED,
                                                            None,
                                                        );
                                                    }
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(&fname)
                                                                .size(11.0)
                                                                .color(TEXT_MUTED),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(&entry.path);
                                                },
                                            );
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    let del_btn = egui::Button::new(
                                                        egui::RichText::new("×")
                                                            .size(12.5)
                                                            .color(ACCENT_RED),
                                                    )
                                                    .fill(ACCENT_RED_SOFT)
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        ACCENT_RED.gamma_multiply(0.45),
                                                    ))
                                                    .rounding(Rounding::same(6.0))
                                                    .min_size(Vec2::new(26.0, 24.0));
                                                    if ui.add(del_btn).clicked() {
                                                        remove_custom_idx = Some(idx);
                                                    }
                                                    ui.add_space(4.0);
                                                    let play_btn = egui::Button::new(
                                                        semibold_text("▶", 11.0, ACCENT_BLUE),
                                                    )
                                                    .fill(ACCENT_BLUE_SOFT)
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        ACCENT_BLUE_STROKE,
                                                    ))
                                                    .rounding(Rounding::same(6.0))
                                                    .min_size(Vec2::new(28.0, 24.0));
                                                    if ui
                                                        .add(play_btn)
                                                        .on_hover_text(tr.ovs_btn_test_sound)
                                                        .clicked()
                                                    {
                                                        if let Err(e) = sound::preview_custom_file(
                                                            Path::new(&entry.path),
                                                            vol,
                                                        ) {
                                                            sound_toast = Some((
                                                                format!(
                                                                    "{}: {}",
                                                                    tr.snd_toast_play_err, e
                                                                ),
                                                                true,
                                                            ));
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                    });
                                }
                            };
                            if use_scroll {
                                egui::ScrollArea::vertical()
                                    .id_salt("custom_sounds_scroll")
                                    .max_height(190.0)
                                    .show(ui, |ui| draw_list(ui));
                            } else {
                                draw_list(ui);
                            }
                        });
                }

                if let Some(rm_idx) = remove_custom_idx {
                    let removed = self.cfg.custom_sounds.remove(rm_idx);
                    for &ev in SoundEvent::ALL {
                        let trig = self.cfg.sound_events.trigger_mut(ev);
                        if trig.sound_id == removed.id {
                            trig.sound_id = ev.default_sound_id().to_string();
                        }
                    }
                }
            }
        });
        if let Some((msg, is_err)) = sound_toast {
            self.set_toast(msg, is_err);
        }

        ui.add_space(12.0);

        // Card 4: Hotkeys & Gamepad (compacted clean rows + real-time conflict warning)
        let hl_hk = self.card_highlight("save_hotkeys");
        bento_card(ui, Some(tr.ovs_card_hotkeys), hl_hk, |ui| {
            // 1. Primary Save Replay Hotkey
            setting_row(
                ui,
                tr.ovs_save_key,
                &self.cfg.save_hotkey.display_string(),
                |ui| {
                    ui.vertical(|ui| {
                        let capturing = self.capture_target == HotkeyCaptureTarget::SaveReplay;
                        ui.horizontal_wrapped(|ui| {
                            draw_hotkey_editor(ui, "save_vk_v3", &mut self.cfg.save_hotkey);
                            if hotkey_capture_button(ui, capturing, tr).clicked() {
                                if capturing {
                                    self.capture_target = HotkeyCaptureTarget::None;
                                } else {
                                    self.arm_hotkey_capture(HotkeyCaptureTarget::SaveReplay);
                                }
                            }
                        });
                        if capturing {
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(tr.ovs_hk_supported_hint)
                                    .size(10.5)
                                    .color(TEXT_MUTED),
                            );
                        }
                        if let Some(ref warn) = self.hk_conflict.save_warning {
                            ui.add_space(4.0);
                            warning_banner(ui, warn);
                        }
                    });
                },
            );

            hairline_divider(ui, 8.0);

            // 2. Quick Save Short Clip Hotkey
            if self.cfg.quick_save_duration_sec > self.cfg.replay_duration_sec {
                self.cfg.quick_save_duration_sec = self.cfg.replay_duration_sec.max(5);
            }
            let qs_hint = if self.cfg.enable_quick_save_hotkey {
                format!(
                    "{}  ({}{})",
                    self.cfg.quick_save_hotkey.display_string(),
                    self.cfg.quick_save_duration_sec,
                    tr.unit_sec
                )
            } else {
                tr.ovs_quick_save_off_hint.to_string()
            };
            toggle_setting_row(
                ui,
                tr.ovs_quick_save_toggle,
                &qs_hint,
                &mut self.cfg.enable_quick_save_hotkey,
            );
            if self.cfg.enable_quick_save_hotkey {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(tr.ovs_quick_save_dur)
                                    .size(11.2)
                                    .color(TEXT_SECONDARY),
                            );
                            let mut any_shown = false;
                            for sec in [15u32, 30, 45, 60] {
                                if sec <= self.cfg.replay_duration_sec {
                                    any_shown = true;
                                    if pill_button(
                                        ui,
                                        &format!("{}{}", sec, tr.unit_sec),
                                        self.cfg.quick_save_duration_sec == sec,
                                    ) {
                                        self.cfg.quick_save_duration_sec = sec;
                                    }
                                }
                            }
                            if !any_shown {
                                let max_s = self.cfg.replay_duration_sec.max(5);
                                if pill_button(
                                    ui,
                                    &format!("{}{}", max_s, tr.unit_sec),
                                    self.cfg.quick_save_duration_sec == max_s,
                                ) {
                                    self.cfg.quick_save_duration_sec = max_s;
                                }
                            }
                        });
                        ui.add_space(5.0);
                        let capturing = self.capture_target == HotkeyCaptureTarget::QuickSave;
                        ui.horizontal_wrapped(|ui| {
                            draw_hotkey_editor(
                                ui,
                                "quick_save_vk_v1",
                                &mut self.cfg.quick_save_hotkey,
                            );
                            if hotkey_capture_button(ui, capturing, tr).clicked() {
                                if capturing {
                                    self.capture_target = HotkeyCaptureTarget::None;
                                } else {
                                    self.arm_hotkey_capture(HotkeyCaptureTarget::QuickSave);
                                }
                            }
                        });
                        if capturing {
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(tr.ovs_hk_supported_hint)
                                    .size(10.5)
                                    .color(TEXT_MUTED),
                            );
                        }
                        if let Some(ref warn) = self.hk_conflict.quick_save_warning {
                            ui.add_space(4.0);
                            warning_banner(ui, warn);
                        }
                    });
            }

            hairline_divider(ui, 8.0);

            // 3. Manual Recording Hotkey
            let rec_hint = if self.cfg.enable_record_hotkey {
                self.cfg.record_hotkey.display_string()
            } else {
                tr.ovs_rec_hk_off_hint.to_string()
            };
            toggle_setting_row(
                ui,
                tr.ovs_rec_hk_toggle,
                &rec_hint,
                &mut self.cfg.enable_record_hotkey,
            );
            if self.cfg.enable_record_hotkey {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let capturing = self.capture_target == HotkeyCaptureTarget::RecordToggle;
                        ui.horizontal_wrapped(|ui| {
                            draw_hotkey_editor(ui, "rec_vk_v3", &mut self.cfg.record_hotkey);
                            if hotkey_capture_button(ui, capturing, tr).clicked() {
                                if capturing {
                                    self.capture_target = HotkeyCaptureTarget::None;
                                } else {
                                    self.arm_hotkey_capture(HotkeyCaptureTarget::RecordToggle);
                                }
                            }
                        });
                        if capturing {
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(tr.ovs_hk_supported_hint)
                                    .size(10.5)
                                    .color(TEXT_MUTED),
                            );
                        }
                        if let Some(ref warn) = self.hk_conflict.rec_warning {
                            ui.add_space(4.0);
                            warning_banner(ui, warn);
                        }
                    });
            }

            hairline_divider(ui, 8.0);

            // 4. Bookmark Hotkey
            let bm_hint = if self.cfg.enable_bookmark_hotkey {
                self.cfg.bookmark_hotkey.display_string()
            } else {
                tr.ovs_bookmark_off_hint.to_string()
            };
            toggle_setting_row(
                ui,
                tr.ovs_bookmark_toggle,
                &bm_hint,
                &mut self.cfg.enable_bookmark_hotkey,
            );
            if self.cfg.enable_bookmark_hotkey {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let capturing = self.capture_target == HotkeyCaptureTarget::Bookmark;
                        ui.horizontal_wrapped(|ui| {
                            draw_hotkey_editor(
                                ui,
                                "bookmark_vk_v1",
                                &mut self.cfg.bookmark_hotkey,
                            );
                            if hotkey_capture_button(ui, capturing, tr).clicked() {
                                if capturing {
                                    self.capture_target = HotkeyCaptureTarget::None;
                                } else {
                                    self.arm_hotkey_capture(HotkeyCaptureTarget::Bookmark);
                                }
                            }
                        });
                        if capturing {
                            ui.add_space(3.0);
                            ui.label(
                                egui::RichText::new(tr.ovs_hk_supported_hint)
                                    .size(10.5)
                                    .color(TEXT_MUTED),
                            );
                        }
                        if let Some(ref warn) = self.hk_conflict.bookmark_warning {
                            ui.add_space(4.0);
                            warning_banner(ui, warn);
                        }
                    });
            }

            hairline_divider(ui, 8.0);

            // 5. Gamepad Chord Hotkey
            toggle_setting_row(
                ui,
                tr.ovs_gamepad_toggle,
                tr.ovs_gamepad_hint,
                &mut self.cfg.enable_gamepad_hotkey,
            );
            if self.cfg.enable_gamepad_hotkey {
                ui.add_space(6.0);
                egui::Frame::none()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(tr.ovs_gamepad_buttons)
                                    .size(11.2)
                                    .color(TEXT_SECONDARY),
                            );
                            let mut b1 = self.cfg.gamepad_save_btn1;
                            let mut b2 = self.cfg.gamepad_save_btn2;
                            ui.label(egui::RichText::new("Btn1:").size(11.5).color(TEXT_SECONDARY));
                            if ui.add(egui::DragValue::new(&mut b1).range(1..=32)).changed() {
                                self.cfg.gamepad_save_btn1 = b1;
                            }
                            ui.label(egui::RichText::new("+ Btn2:").size(11.5).color(TEXT_SECONDARY));
                            if ui.add(egui::DragValue::new(&mut b2).range(0..=32)).changed() {
                                self.cfg.gamepad_save_btn2 = if b2 == b1 { 0 } else { b2 };
                            }
                            if subtle_chip_button(ui, "View+L3 (7+9)").clicked() {
                                self.cfg.gamepad_save_btn1 = 7;
                                self.cfg.gamepad_save_btn2 = 9;
                            }
                            if subtle_chip_button(ui, "View+Menu (7+8)").clicked() {
                                self.cfg.gamepad_save_btn1 = 7;
                                self.cfg.gamepad_save_btn2 = 8;
                            }
                            if subtle_chip_button(ui, "LB+RB (5+6)").clicked() {
                                self.cfg.gamepad_save_btn1 = 5;
                                self.cfg.gamepad_save_btn2 = 6;
                            }
                        });
                    });
            }
        });
    }

    // =====================================================================
    // Page 4 (Advanced): Encode & Compatibility
    // =====================================================================
    fn draw_adv_encode(&mut self, ui: &mut egui::Ui) {
        let codecs = self.ensure_compat_loaded().codecs.clone();
        let tr = i18n::strings(self.lang());
        page_header(ui, tr.nav_encode, tr.enc_subtitle);

        // Card 1: Video Codec
        let hl_codec = self.card_highlight("adv_codec");
        bento_card(ui, Some(tr.enc_card_codec), hl_codec, |ui| {
            let picked = codec_tile_row(
                ui,
                tr,
                &[
                    (
                        "HEVC (H.265)",
                        tr.enc_hevc_desc,
                        codecs.hevc_hw,
                        codecs.hevc_sw,
                        self.cfg.codec == VideoCodec::Hevc,
                    ),
                    (
                        "AV1",
                        tr.enc_av1_desc,
                        codecs.av1_hw,
                        codecs.av1_sw,
                        self.cfg.codec == VideoCodec::Av1,
                    ),
                    (
                        "H.264 (AVC)",
                        tr.enc_h264_desc,
                        codecs.h264_hw,
                        codecs.h264_sw,
                        self.cfg.codec == VideoCodec::H264,
                    ),
                ],
            );
            match picked {
                Some(0) => self.cfg.codec = VideoCodec::Hevc,
                Some(1) => self.cfg.codec = VideoCodec::Av1,
                Some(2) => self.cfg.codec = VideoCodec::H264,
                _ => {}
            }
        });

        ui.add_space(12.0);

        // Card 2: Multi-GPU & Distribution Compatibility
        let hl_compat = self.card_highlight("adv_compat");
        bento_card(ui, Some(tr.enc_card_compat), hl_compat, |ui| {
            setting_row(ui, tr.enc_vendor_pref, tr.enc_vendor_pref_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (pref, lbl) in [
                        (EncoderPreference::Auto, tr.enc_pref_auto),
                        (EncoderPreference::HardwareOnly, tr.enc_pref_hw_only),
                        (EncoderPreference::Amd, "AMD"),
                        (EncoderPreference::Nvidia, "NVIDIA"),
                        (EncoderPreference::Intel, "Intel"),
                        (EncoderPreference::Software, tr.enc_pref_software),
                    ] {
                        if pill_button(ui, lbl, self.cfg.encoder_preference == pref) {
                            self.cfg.encoder_preference = pref;
                        }
                    }
                });
            });

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_codec_fb,
                tr.enc_toggle_codec_fb_hint,
                &mut self.cfg.auto_codec_fallback,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_sw_fb,
                tr.enc_toggle_sw_fb_hint,
                &mut self.cfg.allow_software_fallback,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_faststart,
                tr.enc_toggle_faststart_hint,
                &mut self.cfg.mp4_faststart,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_idle_vfr,
                tr.enc_toggle_idle_vfr_hint,
                &mut self.cfg.idle_vfr_power_save,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_low_vram_dpb,
                tr.enc_toggle_low_vram_dpb_hint,
                &mut self.cfg.low_vram_dpb,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.enc_toggle_gpu_prio,
                tr.enc_toggle_gpu_prio_hint,
                &mut self.cfg.gpu_priority_boost,
            );
        });

        ui.add_space(12.0);

        // Card 3: Bitrate, Rate Control & GOP
        let hl_br = self.card_highlight("adv_bitrate");
        bento_card(ui, Some(tr.enc_card_bitrate), hl_br, |ui| {
            setting_row(ui, tr.enc_quality_preset, tr.enc_quality_preset_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (preset, lbl) in [
                        (EncoderQualityPreset::Speed, tr.enc_preset_speed),
                        (EncoderQualityPreset::Balanced, tr.enc_preset_balanced),
                    ] {
                        if pill_button(ui, lbl, self.cfg.encoder_quality_preset == preset) {
                            self.cfg.encoder_quality_preset = preset;
                        }
                    }
                });
            });

            hairline_divider(ui, 8.0);

            let quality_hint = match self.cfg.video_bitrate_mbps {
                0..=12 => tr.enc_q_light,
                13..=35 => tr.enc_q_standard,
                36..=70 => tr.enc_q_ultra,
                _ => tr.enc_q_master,
            };
            setting_row(ui, tr.enc_bitrate, quality_hint, |ui| {
                ui.add(
                    egui::Slider::new(&mut self.cfg.video_bitrate_mbps, 2..=150).suffix(" Mbps"),
                );
            });

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.enc_rate_ctrl, tr.enc_rate_ctrl_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (rc, lbl) in [
                        (RateControlMode::Vbr, tr.enc_rc_vbr),
                        (RateControlMode::Cbr, tr.enc_rc_cbr),
                        (RateControlMode::Quality, tr.enc_rc_quality),
                    ] {
                        if pill_button(ui, lbl, self.cfg.rate_control == rc) {
                            self.cfg.rate_control = rc;
                        }
                    }
                });
            });

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.enc_gop, tr.enc_gop_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for sec in 1u32..=5 {
                        if pill_button(
                            ui,
                            &format!("{}{}", sec, tr.unit_sec),
                            self.cfg.keyframe_interval_sec == sec,
                        ) {
                            self.cfg.keyframe_interval_sec = sec;
                        }
                    }
                });
            });
        });
    }

    // =====================================================================
    // Page 5 (Advanced): Language, Privacy & Startup Behavior
    // =====================================================================
    fn draw_adv_privacy_behavior(&mut self, ui: &mut egui::Ui) {
        let lang = self.lang();
        let tr = i18n::strings(lang);
        page_header(ui, tr.nav_privacy, tr.prv_subtitle);

        // Card 1: Capture Privacy Shield + Safe Privacy Auto-Pause
        let hl_wda = self.card_highlight("adv_wda");
        bento_card(ui, Some(tr.prv_card_wda), hl_wda, |ui| {
            toggle_setting_row(
                ui,
                tr.prv_toggle_wda,
                tr.prv_toggle_wda_hint,
                &mut self.cfg.exclude_from_capture,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.prv_toggle_privacy_pause,
                tr.prv_toggle_privacy_pause_hint,
                &mut self.cfg.privacy_auto_pause,
            );

            if self.cfg.privacy_auto_pause {
                ui.add_space(6.0);
                setting_row(ui, tr.prv_privacy_apps_label, "", |ui| {
                    let te_w = ui.available_width().clamp(160.0, 340.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.cfg.privacy_auto_pause_apps)
                            .lock_focus(true)
                            .desired_width(te_w),
                    );
                    if resp.has_focus() {
                        self.text_edit_focused = true;
                    }
                });
            }
        });

        ui.add_space(12.0);

        // Card 2: Per-App Auto Profiles (clean 2-line localized sub-cards)
        let hl_prof = self.card_highlight("adv_profiles");
        bento_card(ui, None, hl_prof, |ui| {
            ui.horizontal(|ui| {
                ui.label(semibold_text(tr.prv_card_profiles, 13.0, TEXT_PRIMARY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.cfg.app_profiles.len() < 32
                        && subtle_chip_button(ui, tr.prv_profiles_add).clicked()
                    {
                        self.cfg.app_profiles.push(AppProfile {
                            enabled: true,
                            name: String::new(),
                            process_exe: String::new(),
                            resolution_preset: None,
                            fps: Some(self.cfg.fps),
                            video_bitrate_mbps: Some(self.cfg.video_bitrate_mbps),
                            replay_duration_sec: Some(self.cfg.replay_duration_sec),
                            codec: None,
                        });
                    }
                });
            });
            ui.add_space(3.0);
            ui.label(
                egui::RichText::new(tr.prv_profiles_hint)
                    .size(11.0)
                    .color(TEXT_MUTED),
            );
            if !self.cfg.app_profiles.is_empty() {
                ui.add_space(8.0);
            }
            let mut remove_idx: Option<usize> = None;
            for (idx, prof) in self.cfg.app_profiles.iter_mut().enumerate() {
                if idx > 0 {
                    ui.add_space(6.0);
                }
                ui.push_id(idx, |ui| {
                    egui::Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            // Line 1: Enabled + Process exe + Delete
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut prof.enabled, "");
                                ui.label(
                                    egui::RichText::new(tr.prv_prof_exe)
                                        .size(11.2)
                                        .color(TEXT_SECONDARY),
                                );
                                let exe_w = (ui.available_width() - 56.0).clamp(130.0, 260.0);
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut prof.process_exe)
                                        .lock_focus(true)
                                        .hint_text("Game.exe")
                                        .desired_width(exe_w),
                                );
                                if resp.has_focus() {
                                    self.text_edit_focused = true;
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let del_btn = egui::Button::new(
                                            egui::RichText::new("×").size(12.0).color(ACCENT_RED),
                                        )
                                        .fill(ACCENT_RED_SOFT)
                                        .stroke(Stroke::new(
                                            1.0_f32,
                                            ACCENT_RED.gamma_multiply(0.45),
                                        ))
                                        .rounding(Rounding::same(6.0))
                                        .min_size(Vec2::new(26.0, 22.0));
                                        if ui.add(del_btn).clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    },
                                );
                            });
                            ui.add_space(5.0);
                            // Line 2: Encoding overrides (FPS / Mbps / Sec / Codec / Resolution)
                            ui.horizontal_wrapped(|ui| {
                                let mut fps_val = prof.fps.unwrap_or(self.cfg.fps);
                                ui.label(egui::RichText::new("FPS:").size(11.0).color(TEXT_MUTED));
                                if ui.add(egui::DragValue::new(&mut fps_val).range(15..=120)).changed() {
                                    prof.fps = Some(fps_val);
                                }
                                let mut mbps_val =
                                    prof.video_bitrate_mbps.unwrap_or(self.cfg.video_bitrate_mbps);
                                ui.label(egui::RichText::new("Mbps:").size(11.0).color(TEXT_MUTED));
                                if ui.add(egui::DragValue::new(&mut mbps_val).range(2..=150)).changed() {
                                    prof.video_bitrate_mbps = Some(mbps_val);
                                }
                                let mut dur_val = prof
                                    .replay_duration_sec
                                    .unwrap_or(self.cfg.replay_duration_sec);
                                ui.label(
                                    egui::RichText::new(format!("{}:", tr.unit_sec))
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                                if ui.add(egui::DragValue::new(&mut dur_val).range(5..=600)).changed() {
                                    prof.replay_duration_sec = Some(dur_val);
                                }
                                ui.label(
                                    egui::RichText::new(format!("{}:", tr.prv_prof_codec))
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                                let cur_codec_lbl = match prof.codec {
                                    None => tr.prv_prof_auto,
                                    Some(VideoCodec::H264) => "H.264",
                                    Some(VideoCodec::Hevc) => "HEVC",
                                    Some(VideoCodec::Av1) => "AV1",
                                };
                                egui::ComboBox::from_id_salt("prof_codec")
                                    .width(68.0)
                                    .truncate()
                                    .selected_text(cur_codec_lbl)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut prof.codec, None, tr.prv_prof_auto);
                                        ui.selectable_value(
                                            &mut prof.codec,
                                            Some(VideoCodec::H264),
                                            "H.264",
                                        );
                                        ui.selectable_value(
                                            &mut prof.codec,
                                            Some(VideoCodec::Hevc),
                                            "HEVC",
                                        );
                                        ui.selectable_value(
                                            &mut prof.codec,
                                            Some(VideoCodec::Av1),
                                            "AV1",
                                        );
                                    });
                                ui.label(
                                    egui::RichText::new(format!("{}:", tr.prv_prof_res))
                                        .size(11.0)
                                        .color(TEXT_MUTED),
                                );
                                let cur_res_lbl = match prof.resolution_preset {
                                    None => tr.prv_prof_auto,
                                    Some(ResolutionPreset::Native) => "Native",
                                    Some(ResolutionPreset::P1440) => "1440p",
                                    Some(ResolutionPreset::P1080) => "1080p",
                                    Some(ResolutionPreset::P720) => "720p",
                                    Some(ResolutionPreset::Custom) => tr.cap_preset_custom,
                                };
                                egui::ComboBox::from_id_salt("prof_res")
                                    .width(74.0)
                                    .truncate()
                                    .selected_text(cur_res_lbl)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut prof.resolution_preset,
                                            None,
                                            tr.prv_prof_auto,
                                        );
                                        ui.selectable_value(
                                            &mut prof.resolution_preset,
                                            Some(ResolutionPreset::Native),
                                            "Native",
                                        );
                                        ui.selectable_value(
                                            &mut prof.resolution_preset,
                                            Some(ResolutionPreset::P1440),
                                            "1440p",
                                        );
                                        ui.selectable_value(
                                            &mut prof.resolution_preset,
                                            Some(ResolutionPreset::P1080),
                                            "1080p",
                                        );
                                        ui.selectable_value(
                                            &mut prof.resolution_preset,
                                            Some(ResolutionPreset::P720),
                                            "720p",
                                        );
                                    });
                            });
                        });
                });
            }
            if let Some(i) = remove_idx {
                self.cfg.app_profiles.remove(i);
            }
        });

        ui.add_space(12.0);

        // Card 3: Consolidated Language, Startup, Power & Process Priority
        let mut chosen_lang = self.cfg.language;
        let hl_lang = self.card_highlight("adv_lang");
        let hl_start = self.card_highlight("adv_startup");
        let hl_gen = (hl_lang.0 || hl_start.0, hl_lang.1 || hl_start.1);
        bento_card(ui, Some(tr.prv_card_general), hl_gen, |ui| {
            setting_row(ui, tr.prv_lang_row, tr.prv_lang_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for &opt in Language::ALL {
                        if pill_button(ui, &opt.dropdown_label(lang), chosen_lang == opt) {
                            chosen_lang = opt;
                        }
                    }
                });
            });

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.prv_toggle_always_on,
                tr.prv_toggle_always_on_hint,
                &mut self.cfg.always_on_startup,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.prv_toggle_autostart,
                tr.prv_toggle_autostart_hint,
                &mut self.cfg.auto_start_windows,
            );

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.prv_toggle_battery_pause,
                tr.prv_toggle_battery_pause_hint,
                &mut self.cfg.auto_pause_on_battery,
            );

            hairline_divider(ui, 8.0);

            setting_row(ui, tr.prv_priority, tr.prv_priority_hint, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if pill_button(
                        ui,
                        tr.prv_prio_above,
                        self.cfg.process_priority == ProcessPriority::AboveNormal,
                    ) {
                        self.cfg.process_priority = ProcessPriority::AboveNormal;
                    }
                    if pill_button(
                        ui,
                        tr.prv_prio_normal,
                        self.cfg.process_priority == ProcessPriority::Normal,
                    ) {
                        self.cfg.process_priority = ProcessPriority::Normal;
                    }
                });
            });
        });
        if chosen_lang != self.cfg.language {
            self.on_language_changed(ui.ctx(), chosen_lang);
        }
    }

    // =====================================================================
    // Page 6 (Advanced): System & Diagnostics
    // =====================================================================
    fn draw_adv_diagnostics(&mut self, ui: &mut egui::Ui) {
        let compat_snap = self.ensure_compat_loaded().clone();
        let lang = self.lang();
        let tr = i18n::strings(lang);
        page_header(ui, tr.nav_diagnostics, tr.dgn_subtitle);

        // Card 0: Version & Auto-Updates (WinHTTP + SHA-256 verification; hidden in MSIX Store builds)
        if !updater::MSIX_STORE_BUILD {
            let hl_upd = self.card_highlight("adv_updates");
            bento_card(ui, Some(tr.upd_card_title), hl_upd, |ui| {
            let mode_str = if self.is_portable {
                "Portable"
            } else {
                "Standard"
            };
            let ver_detail = format!(
                "v{}  •  {}  •  {}",
                updater::CURRENT_VERSION,
                updater::current_arch_label(),
                mode_str
            );
            summary_kv_row(ui, tr.upd_current_ver, &ver_detail);

            let upd_row_w = ui.available_width();
            ui.horizontal(|ui| {
                let lbl_w = (upd_row_w * 0.34).clamp(90.0, 160.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(lbl_w, 22.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.shrink_clip_rect(ui.max_rect());
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(tr.upd_status_label)
                                    .size(12.0)
                                    .color(TEXT_SECONDARY),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.update_dl_verifying {
                        status_pill(
                            ui,
                            tr.upd_status_verifying,
                            ACCENT_BLUE_SOFT,
                            ACCENT_BLUE,
                            Some(ACCENT_BLUE),
                        );
                    } else if let Some((dl, tot)) = self.update_dl_progress {
                        let lbl = format!(
                            "{}  {:.1} / {:.1} MB",
                            tr.upd_status_downloading,
                            dl as f64 / (1024.0 * 1024.0),
                            tot.max(1) as f64 / (1024.0 * 1024.0)
                        );
                        status_pill(
                            &mut *ui,
                            &lbl,
                            ACCENT_BLUE_SOFT,
                            ACCENT_BLUE,
                            Some(ACCENT_BLUE),
                        );
                    } else if let Some(ref done) = self.update_dl_done_msg {
                        status_pill(
                            ui,
                            &truncate_chars(done, 34),
                            ACCENT_GREEN_SOFT,
                            ACCENT_GREEN,
                            Some(ACCENT_GREEN),
                        );
                    } else if self.update_checking {
                        status_pill(
                            ui,
                            tr.upd_status_checking,
                            ACCENT_AMBER_SOFT,
                            ACCENT_AMBER,
                            Some(ACCENT_AMBER),
                        );
                    } else if let Some(ref err) = self.update_error {
                        status_pill(
                            ui,
                            &truncate_chars(err, 34),
                            ACCENT_RED_SOFT,
                            ACCENT_RED,
                            Some(ACCENT_RED),
                        );
                    } else if let Some(ref info) = self.update_info {
                        if info.is_newer {
                            let lbl = format!("{} ({})", tr.upd_status_available, info.tag_name);
                            status_pill(
                                ui,
                                &lbl,
                                ACCENT_BLUE_SOFT,
                                ACCENT_BLUE,
                                Some(ACCENT_BLUE),
                            );
                        } else {
                            let lbl = format!("{} ({})", tr.upd_status_uptodate, info.tag_name);
                            status_pill(
                                ui,
                                &lbl,
                                ACCENT_GREEN_SOFT,
                                ACCENT_GREEN,
                                Some(ACCENT_GREEN),
                            );
                        }
                    } else {
                        status_pill(ui, tr.upd_status_idle, BG_CONTROL, TEXT_MUTED, None);
                    }
                });
            });

            if let Some(ref info) = self.update_info {
                if info.is_newer && !info.notes_preview.is_empty() {
                    ui.add_space(6.0);
                    egui::Frame::none()
                        .fill(BG_WELL)
                        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(&info.notes_preview)
                                    .size(11.0)
                                    .color(TEXT_SECONDARY),
                            );
                        });
                }
            }

            if let Some((dl, tot)) = self.update_dl_progress {
                ui.add_space(6.0);
                let frac = (dl as f32 / tot.max(1) as f32).clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_height(6.0)
                        .fill(ACCENT_BLUE),
                );
            }

            hairline_divider(ui, 8.0);

            toggle_setting_row(
                ui,
                tr.upd_toggle_auto,
                tr.upd_toggle_auto_hint,
                &mut self.cfg.auto_check_updates,
            );

            hairline_divider(ui, 8.0);

            ui.horizontal_wrapped(|ui| {
                let can_check = !self.update_checking && self.update_dl_rx.is_none();
                let check_btn = egui::Button::new(
                    egui::RichText::new(tr.upd_btn_check)
                        .size(11.8)
                        .color(TEXT_PRIMARY),
                )
                .fill(BG_CONTROL)
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                .rounding(Rounding::same(7.0))
                .min_size(Vec2::new(0.0, 28.0));
                if ui.add_enabled(can_check, check_btn).clicked() {
                    self.trigger_update_check();
                }

                if let Some(ref info) = self.update_info {
                    if info.is_newer {
                        let can_dl = self.update_dl_rx.is_none();
                        let dl_btn = egui::Button::new(semibold_text(
                            &format!("{} ({})", tr.upd_btn_download, info.tag_name),
                            11.8,
                            Color32::WHITE,
                        ))
                        .fill(if can_dl { ACCENT_BLUE } else { BG_CONTROL })
                        .rounding(Rounding::same(7.0))
                        .min_size(Vec2::new(0.0, 28.0));
                        if ui.add_enabled(can_dl, dl_btn).clicked() {
                            self.trigger_update_download();
                        }
                    }
                }

                let rel_url = self
                    .update_info
                    .as_ref()
                    .map(|i| i.html_url.as_str())
                    .unwrap_or(updater::RELEASES_PAGE_URL)
                    .to_string();
                let rel_btn = egui::Button::new(
                    egui::RichText::new(tr.upd_btn_releases)
                        .size(11.8)
                        .color(TEXT_SECONDARY),
                )
                .fill(BG_CARD)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .rounding(Rounding::same(7.0))
                .min_size(Vec2::new(0.0, 28.0));
                if ui.add(rel_btn).clicked() {
                    updater::open_url_in_browser(&rel_url);
                }
            });
            });

            ui.add_space(12.0);
        }

        // Card 1: System Compatibility Preflight + Config Export / Import
        let hl_compat = self.card_highlight("adv_compat_check");
        bento_card(ui, Some(tr.dgn_card_compat), hl_compat, |ui| {
            let os_caps = format!(
                "{}  •  WGC: {}  •  WDA: {}",
                compat_snap.os.display_label(),
                if compat_snap.os.supports_wgc { "OK" } else { "N/A" },
                if compat_snap.os.supports_wda_exclude {
                    "OK"
                } else {
                    "N/A"
                }
            );
            summary_kv_row(ui, tr.dgn_os_label, &os_caps);

            let gpu_summary = if compat_snap.gpus.is_empty() {
                "N/A".to_string()
            } else {
                compat_snap
                    .gpus
                    .iter()
                    .take(2)
                    .map(|g| {
                        let hdr = if g.has_hdr_output { " [HDR]" } else { "" };
                        if g.vram_mb > 0 {
                            format!("{} ({:.1} GB){}", g.name, g.vram_mb as f64 / 1024.0, hdr)
                        } else {
                            format!("{}{}", g.name, hdr)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" / ")
            };
            summary_kv_row(ui, tr.dgn_gpu_label, &truncate_chars(&gpu_summary, 64));

            let active_pipe = if !self.live.active_backend.is_empty()
                || !self.live.active_encoder.is_empty()
            {
                format!(
                    "{}  →  {} ({})",
                    self.live.active_backend, self.live.active_encoder, self.live.active_codec
                )
            } else {
                tr.status_stopped.to_string()
            };
            summary_kv_row(ui, tr.dgn_active_pipe_label, &truncate_chars(&active_pipe, 64));

            summary_kv_row(
                ui,
                tr.dgn_storage_label,
                if compat_snap.is_portable {
                    tr.dgn_storage_portable
                } else {
                    tr.dgn_storage_standard
                },
            );

            let disk_str = match compat_snap.output_free_gb {
                Some(gb) => format!("{:.1} GB  ({})", gb, self.cfg.output_dir),
                None => format!("N/A  ({})", self.cfg.output_dir),
            };
            summary_kv_row(ui, tr.dgn_disk_label, &truncate_chars(&disk_str, 58));

            hairline_divider(ui, 8.0);

            ui.horizontal_wrapped(|ui| {
                let copy_btn = egui::Button::new(semibold_text(
                    tr.dgn_btn_copy_report,
                    11.8,
                    Color32::WHITE,
                ))
                .fill(ACCENT_BLUE)
                .rounding(Rounding::same(7.0))
                .min_size(Vec2::new(150.0, 28.0));
                if ui.add(copy_btn).clicked() {
                    let report_txt = compat_snap.format_text_report(
                        lang,
                        &self.live.active_backend,
                        &self.live.active_encoder,
                        &self.cfg.output_dir,
                    );
                    ui.output_mut(|o| o.copied_text = report_txt);
                    self.set_toast(tr.toast_compat_copied, false);
                }

                if subtle_chip_button(ui, tr.dgn_btn_export_cfg).clicked() {
                    if let Some(dest) = rfd::FileDialog::new()
                        .set_file_name("ReplayRS_config.toml")
                        .add_filter("TOML", &["toml"])
                        .save_file()
                    {
                        match config::export_config_to(&self.cfg, &dest) {
                            Ok(()) => self.set_toast(tr.toast_cfg_exported, false),
                            Err(e) => self.set_toast(e, true),
                        }
                    }
                }

                if subtle_chip_button(ui, tr.dgn_btn_import_cfg).clicked() {
                    if let Some(src) = rfd::FileDialog::new()
                        .add_filter("TOML", &["toml"])
                        .pick_file()
                    {
                        match config::import_config_from(&src) {
                            Ok(imported) => {
                                self.cfg = imported;
                                let new_tr = i18n::strings(self.cfg.resolved_lang());
                                self.set_toast(new_tr.toast_cfg_imported, false);
                            }
                            Err(e) => self.set_toast(e, true),
                        }
                    }
                }
            });
        });

        ui.add_space(12.0);

        // Card 2: Auto-Recovery Status & Redetect Controls
        let hl_rec = self.card_highlight("adv_recovery");
        bento_card(ui, Some(tr.dgn_card_recovery), hl_rec, |ui| {
            ui.columns(3, |cols| {
                kpi_metric(
                    &mut cols[0],
                    tr.dgn_kpi_rec,
                    &i18n::fmt_count_times(lang, self.live.recovery_count),
                    if self.live.last_recovery.is_empty() {
                        tr.dgn_kpi_rec_none
                    } else {
                        &self.live.last_recovery
                    },
                    if self.live.recovery_count == 0 {
                        ACCENT_GREEN
                    } else {
                        ACCENT_AMBER
                    },
                );
                let sys_dev_short = if self.live.sys_audio_dev.is_empty() {
                    tr.dgn_not_connected.to_string()
                } else {
                    truncate_chars(&self.live.sys_audio_dev, 20)
                };
                kpi_metric(
                    &mut cols[1],
                    tr.dgn_kpi_audio,
                    &i18n::fmt_count_times(lang, self.live.audio_switch_count),
                    &sys_dev_short,
                    ACCENT_BLUE,
                );
                kpi_metric(
                    &mut cols[2],
                    tr.dgn_kpi_devices,
                    &format!("{} {}", self.monitors.len(), tr.unit_screens),
                    &i18n::fmt_audio_io_counts(
                        lang,
                        self.render_devices.len(),
                        self.capture_devices.len(),
                    ),
                    TEXT_PRIMARY,
                );
            });

            hairline_divider(ui, 10.0);

            ui.horizontal_wrapped(|ui| {
                let redetect_btn = egui::Button::new(semibold_text(
                    tr.dgn_btn_redetect,
                    12.0,
                    Color32::WHITE,
                ))
                .fill(ACCENT_BLUE)
                .rounding(Rounding::same(7.0))
                .min_size(Vec2::new(196.0, 30.0));
                if ui.add(redetect_btn).clicked() {
                    self.refresh_all_devices();
                }

                if subtle_chip_button(ui, tr.dgn_btn_restore_tray).clicked() {
                    if tray::notify_daemon_ensure_tray() {
                        self.set_toast(tr.toast_tray_verify_sent, false);
                    } else {
                        self.set_toast(tr.toast_daemon_not_running, true);
                    }
                }

                if subtle_chip_button(ui, tr.dgn_btn_repair_mp4).clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_directory(&self.cfg.output_dir)
                        .add_filter("MP4 Video", &["mp4"])
                        .pick_file()
                    {
                        match hybrid_mp4::repair_hybrid_mp4(&path) {
                            Ok(rep) => {
                                self.set_toast(
                                    format!(
                                        "{} ({} frags / {} frames / {:.1}s)",
                                        tr.toast_mp4_repaired,
                                        rep.fragments_recovered,
                                        rep.video_frames,
                                        rep.duration_sec
                                    ),
                                    false,
                                );
                                self.trigger_recent_clips_scan();
                            }
                            Err(e) => {
                                self.set_toast(format!("{}: {}", tr.toast_mp4_repair_failed, e), true);
                            }
                        }
                    }
                }
            });
        });

        ui.add_space(12.0);

        // Card 3: Diagnostic Log Viewer
        let hl_logs = self.card_highlight("adv_logs");
        bento_card(ui, None, hl_logs, |ui| {
            ui.label(semibold_text(tr.dgn_card_logs, 13.5, TEXT_PRIMARY));
            ui.label(
                egui::RichText::new(tr.dgn_logs_hint)
                    .size(10.8)
                    .color(TEXT_MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if subtle_chip_button(ui, tr.cap_btn_update).clicked() {
                    self.diag_logs = diag::read_recent_logs(250);
                }
                if subtle_chip_button(ui, tr.dgn_btn_log_folder).clicked() {
                    let dir = config::config_dir();
                    tray::open_folder(&dir.to_string_lossy());
                }
                if subtle_chip_button(ui, tr.dgn_btn_copy).clicked() {
                    ui.output_mut(|o| o.copied_text = self.diag_logs.join("\n"));
                    self.set_toast(tr.toast_logs_copied, false);
                }
                if subtle_chip_button(ui, tr.dgn_btn_clear).clicked() {
                    if let Err(e) = diag::clear_logs() {
                        self.set_toast(format!("{}: {}", tr.err_clear_logs, e), true);
                    } else {
                        self.diag_logs.clear();
                        self.set_toast(tr.toast_logs_cleared, false);
                    }
                }
            });

            ui.add_space(8.0);

            egui::Frame::none()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::same(10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_salt("diag_log_scroll")
                        .max_height(240.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if self.diag_logs.is_empty() {
                                ui.label(mono_text(tr.dgn_logs_empty, 11.0, TEXT_MUTED));
                            } else {
                                for line in &self.diag_logs {
                                    let col =
                                        if line.contains("[ERROR]") || line.contains("[PANIC]") {
                                            ACCENT_RED
                                        } else if line.contains("[WARN]") {
                                            ACCENT_AMBER
                                        } else {
                                            TEXT_SECONDARY
                                        };
                                    ui.label(mono_text(line, 11.0, col));
                                }
                            }
                        });
                });
        });
    }
}

// =========================================================================
// Reusable Apple HIG / Linear / Bento UI Primitives
// =========================================================================

fn semibold_text(text: &str, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text)
        .font(FontId::new(size, FontFamily::Name("SemiBold".into())))
        .color(color)
}

fn mono_text(text: &str, size: f32, color: Color32) -> egui::RichText {
    egui::RichText::new(text)
        .font(FontId::new(size, FontFamily::Monospace))
        .color(color)
}

fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(semibold_text(title, 21.0, TEXT_PRIMARY));
    ui.add_space(3.0);
    ui.label(
        egui::RichText::new(subtitle)
            .size(12.0)
            .color(TEXT_SECONDARY),
    );
    ui.add_space(16.0);
}

fn sidebar_section_label(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(semibold_text(text, 10.5, TEXT_MUTED));
    });
}

fn bento_card(
    ui: &mut egui::Ui,
    title: Option<&str>,
    highlight: (bool, bool),
    body: impl FnOnce(&mut egui::Ui),
) {
    let (highlighted, scroll_into_view) = highlight;
    let stroke = if highlighted {
        Stroke::new(1.5_f32, ACCENT_BLUE)
    } else {
        Stroke::new(1.0_f32, BORDER_HAIRLINE)
    };
    let resp = egui::Frame::none()
        .fill(BG_CARD)
        .stroke(stroke)
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::same(16.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(t) = title {
                ui.label(semibold_text(t, 13.0, TEXT_PRIMARY));
                ui.add_space(10.0);
            }
            body(ui);
        })
        .response;

    if scroll_into_view {
        resp.scroll_to_me(Some(egui::Align::Center));
    }

    let r = resp.rect;
    ui.painter().line_segment(
        [
            Pos2::new(r.left() + 12.0, r.top() + 0.8),
            Pos2::new(r.right() - 12.0, r.top() + 0.8),
        ],
        Stroke::new(1.0_f32, GLASS_TOP_HIGHLIGHT),
    );
}

fn setting_row(ui: &mut egui::Ui, label: &str, hint: &str, control: impl FnOnce(&mut egui::Ui)) {
    let total_w = ui.available_width();
    let label_w = (total_w * 0.36).clamp(150.0, 224.0);
    let gap = 12.0f32;
    let ctrl_w = (total_w - label_w - gap).max(160.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.allocate_ui_with_layout(
            Vec2::new(label_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.add(egui::Label::new(semibold_text(label, 12.8, TEXT_PRIMARY)).wrap());
                if !hint.is_empty() {
                    ui.add_space(1.5);
                    ui.add(
                        egui::Label::new(egui::RichText::new(hint).size(11.0).color(TEXT_MUTED))
                            .wrap(),
                    );
                }
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(ctrl_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                control(ui);
            },
        );
    });
}

fn toggle_setting_row(ui: &mut egui::Ui, label: &str, hint: &str, on: &mut bool) -> bool {
    let mut changed = false;
    let total_w = ui.available_width();
    let text_w = (total_w - 64.0).max(200.0);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(text_w, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.add(egui::Label::new(semibold_text(label, 12.8, TEXT_PRIMARY)).wrap());
                if !hint.is_empty() {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(egui::RichText::new(hint).size(11.2).color(TEXT_MUTED))
                            .wrap(),
                    );
                }
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            changed = apple_toggle(ui, on);
        });
    });
    changed
}

fn hairline_divider(ui: &mut egui::Ui, pad: f32) {
    ui.add_space(pad);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, Rounding::ZERO, BORDER_HAIRLINE);
    ui.add_space(pad);
}

fn status_pill(ui: &mut egui::Ui, label: &str, bg: Color32, fg: Color32, dot: Option<Color32>) {
    egui::Frame::none()
        .fill(bg)
        .rounding(Rounding::same(10.0))
        .inner_margin(Margin::symmetric(8.5, 3.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if let Some(d) = dot {
                    draw_dot(ui, d, 3.3);
                }
                ui.label(semibold_text(label, 11.2, fg));
            });
        });
}

fn keycap_badge(ui: &mut egui::Ui, text: &str) {
    egui::Frame::none()
        .fill(BG_CONTROL)
        .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
        .rounding(Rounding::same(5.5))
        .inner_margin(Margin::symmetric(7.0, 2.0))
        .show(ui, |ui| {
            ui.label(mono_text(text, 11.0, TEXT_PRIMARY));
        });
}

fn subtle_chip_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let btn = egui::Button::new(egui::RichText::new(label).size(11.5).color(TEXT_PRIMARY))
        .fill(BG_CONTROL)
        .stroke(Stroke::new(1.0_f32, BORDER_HAIRLINE))
        .rounding(Rounding::same(7.0))
        .min_size(Vec2::new(0.0, 25.0));
    ui.add(btn)
}

fn dropdown_chip_button(ui: &mut egui::Ui, label: &str, is_open: bool) -> egui::Response {
    let font_id = FontId::new(11.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font_id, TEXT_PRIMARY);
    let desired = Vec2::new((galley.size().x + 34.0).max(76.0), 25.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let (fill, stroke, text_col) = if is_open {
        (ACCENT_BLUE_SOFT, ACCENT_BLUE_STROKE, ACCENT_BLUE)
    } else if resp.hovered() {
        (BG_CONTROL_HOVER, BORDER_STRONG, TEXT_PRIMARY)
    } else {
        (BG_CONTROL, BORDER_HAIRLINE, TEXT_PRIMARY)
    };
    ui.painter()
        .rect(rect, Rounding::same(7.0), fill, Stroke::new(1.0_f32, stroke));
    let text_pos = Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_col);
    let cx = rect.right() - 12.0;
    let cy = rect.center().y;
    let chev_pts = if is_open {
        [
            Pos2::new(cx - 3.6, cy + 1.6),
            Pos2::new(cx, cy - 2.0),
            Pos2::new(cx + 3.6, cy + 1.6),
        ]
    } else {
        [
            Pos2::new(cx - 3.6, cy - 1.6),
            Pos2::new(cx, cy + 2.0),
            Pos2::new(cx + 3.6, cy - 1.6),
        ]
    };
    let chev_stroke = Stroke::new(1.3_f32, text_col);
    ui.painter().line_segment([chev_pts[0], chev_pts[1]], chev_stroke);
    ui.painter().line_segment([chev_pts[1], chev_pts[2]], chev_stroke);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn clip_menu_item(ui: &mut egui::Ui, label: &str, enabled: bool) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let desired = Vec2::new(ui.available_width().max(210.0), 26.0);
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    if enabled && resp.hovered() {
        ui.painter()
            .rect_filled(rect, Rounding::same(5.0), BG_CONTROL_HOVER);
    }
    let text_col = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
    let font_id = FontId::new(11.8, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(label.to_string(), font_id, text_col);
    let text_pos = Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5);
    ui.painter().galley(text_pos, galley, text_col);
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn filter_ime_raw_events(
    events: &mut Vec<egui::Event>,
    ime_composing: &mut bool,
    text_edit_focused: bool,
    capturing_hotkey: bool,
) -> bool {
    if capturing_hotkey {
        *ime_composing = false;
        return false;
    }

    let mut saw_ime_event = false;
    let mut next_composing = *ime_composing;
    let mut saw_plain_text = false;
    let mut window_lost_focus = false;

    for ev in events.iter() {
        match ev {
            egui::Event::Ime(egui::ImeEvent::Enabled) => {
                saw_ime_event = true;
                next_composing = true;
            }
            egui::Event::Ime(egui::ImeEvent::Preedit(s)) => {
                saw_ime_event = true;
                next_composing = !s.is_empty();
            }
            egui::Event::Ime(egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled) => {
                saw_ime_event = true;
                next_composing = false;
            }
            egui::Event::Text(s) if !s.is_empty() => {
                saw_plain_text = true;
            }
            egui::Event::WindowFocused(false) => {
                window_lost_focus = true;
                next_composing = false;
            }
            _ => {}
        }
    }

    if !text_edit_focused || window_lost_focus || (saw_plain_text && !saw_ime_event) {
        *ime_composing = false;
    }

    let was_composing = *ime_composing;
    let ime_active_this_frame = was_composing || saw_ime_event;

    *ime_composing = if !text_edit_focused || window_lost_focus {
        false
    } else if saw_ime_event {
        next_composing
    } else {
        was_composing
    };

    if !text_edit_focused && !ime_active_this_frame {
        return false;
    }

    events.retain(|ev| match ev {
        egui::Event::Key { key, modifiers, .. } => {
            if modifiers.ctrl || modifiers.alt || modifiers.command || modifiers.mac_cmd {
                true
            } else if text_edit_focused && *key == egui::Key::Tab {
                false
            } else if ime_active_this_frame {
                false
            } else {
                true
            }
        }
        _ => true,
    });

    ime_active_this_frame
}

fn format_clip_display_name(app_name: &str, file_name: &str) -> String {
    let trimmed = app_name.trim();
    if trimmed.is_empty() {
        return file_name.to_string();
    }

    let compact: String = trimmed.chars().filter(|c| *c != ' ').collect();
    let candidates: [&str; 2] = [trimmed, compact.as_str()];

    for prefix in candidates {
        if prefix.is_empty() {
            continue;
        }
        let mut p_chars = prefix.chars();
        let mut f_chars = file_name.chars();
        let mut matched_bytes = 0usize;
        let mut matched_all = true;
        loop {
            match (p_chars.next(), f_chars.next()) {
                (Some(pc), Some(fc)) => {
                    if pc.eq_ignore_ascii_case(&fc) {
                        matched_bytes += fc.len_utf8();
                    } else {
                        matched_all = false;
                        break;
                    }
                }
                (None, _) => break,
                (Some(_), None) => {
                    matched_all = false;
                    break;
                }
            }
        }
        if !matched_all {
            continue;
        }
        let rest = &file_name[matched_bytes..];
        let Some(first_sep) = rest.chars().next() else {
            continue;
        };
        if !matches!(first_sep, '_' | '-' | ' ' | '.') {
            continue;
        }
        let stripped = rest.trim_start_matches(['_', '-', ' ']);
        let stem = match stripped.rfind('.') {
            Some(dot) => &stripped[..dot],
            None => stripped,
        };
        if !stem.is_empty() {
            return stripped.to_string();
        }
    }

    file_name.to_string()
}

fn pill_button(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    let (fill, stroke, text_col) = if selected {
        (ACCENT_BLUE_SOFT, ACCENT_BLUE_STROKE, Color32::WHITE)
    } else {
        (BG_CONTROL, BORDER_HAIRLINE, TEXT_SECONDARY)
    };
    let btn = egui::Button::new(egui::RichText::new(label).size(12.0).color(text_col))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, stroke))
        .rounding(Rounding::same(7.0))
        .min_size(Vec2::new(0.0, 26.0));
    ui.add(btn).clicked()
}

fn apple_toggle(ui: &mut egui::Ui, on: &mut bool) -> bool {
    let desired = Vec2::new(40.0, 22.0);
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool(resp.id, *on);
    let bg = if *on {
        ACCENT_GREEN
    } else {
        Color32::from_rgb(56, 56, 64)
    };
    let r = rect.height() * 0.5;
    ui.painter().rect_filled(rect, Rounding::same(r), bg);
    let knob_x = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    ui.painter()
        .circle_filled(Pos2::new(knob_x, rect.center().y), r - 2.6, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .changed()
}

fn measure_wrapped_text_height(
    ui: &egui::Ui,
    text: &str,
    font: FontId,
    max_width: f32,
) -> f32 {
    ui.fonts(|f| {
        f.layout(text.to_string(), font, Color32::WHITE, max_width.max(40.0))
            .size()
            .y
    })
}

/// Renders a horizontal row of uniform-height selectable tiles with proper text wrapping and clipping
/// so titles and descriptions NEVER overflow card borders at any window width or locale.
fn selectable_tile_row(ui: &mut egui::Ui, items: &[(&str, &str, bool)]) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let gap = 10.0f32;
    let n = items.len() as f32;
    let card_w = ((ui.available_width() - gap * (n - 1.0)) / n)
        .floor()
        .max(110.0);
    let inner_w = (card_w - 22.0).max(76.0);
    let title_font = FontId::new(12.4, FontFamily::Name("SemiBold".into()));
    let desc_font = FontId::new(10.8, FontFamily::Proportional);

    let mut max_h = 74.0f32;
    for &(title, desc, _) in items {
        let th = measure_wrapped_text_height(ui, title, title_font.clone(), (inner_w - 15.0).max(60.0));
        let dh = measure_wrapped_text_height(ui, desc, desc_font.clone(), inner_w);
        // 20px vertical padding + max(th, 15px dot) + item_spacing.y(6) + add_space(4) + dh + 4px slack
        max_h = max_h.max(34.0 + th.max(15.0) + dh);
    }

    let mut clicked_idx = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (idx, &(title, desc, selected)) in items.iter().enumerate() {
            if draw_selectable_tile(ui, card_w, max_h, title, desc, selected) {
                clicked_idx = Some(idx);
            }
        }
    });
    clicked_idx
}

fn draw_selectable_tile(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    title: &str,
    desc: &str,
    selected: bool,
) -> bool {
    let inner_w = (width - 22.0).max(76.0);
    let desired = Vec2::new(width, height);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = resp.hovered();
    let (fill, stroke) = if selected {
        (ACCENT_BLUE_SOFT, Stroke::new(1.5_f32, ACCENT_BLUE))
    } else if hovered {
        (BG_CONTROL_HOVER, Stroke::new(1.0_f32, BORDER_STRONG))
    } else {
        (BG_CONTROL, Stroke::new(1.0_f32, BORDER_HAIRLINE))
    };
    ui.painter().rect(rect, Rounding::same(10.0), fill, stroke);
    let content_rect = rect.shrink2(Vec2::new(11.0, 10.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(
                content_rect.min,
                Vec2::new(inner_w, content_rect.height()),
            ))
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    child.shrink_clip_rect(content_rect);
    child.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    child.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot_rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 15.0), Sense::hover());
        ui.painter().circle_filled(
            Pos2::new(dot_rect.center().x, dot_rect.top() + 7.5),
            3.5,
            if selected { ACCENT_BLUE } else { BORDER_STRONG },
        );
        ui.allocate_ui_with_layout(
            Vec2::new((inner_w - 15.0).max(60.0), 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| {
                ui.add(egui::Label::new(semibold_text(title, 12.4, TEXT_PRIMARY)).wrap());
            },
        );
    });
    child.add_space(4.0);
    child.add(
        egui::Label::new(egui::RichText::new(desc).size(10.8).color(TEXT_SECONDARY)).wrap(),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Renders a horizontal row of uniform-height codec tiles with proper wrapping and clipping.
fn codec_tile_row(
    ui: &mut egui::Ui,
    tr: &i18n::Strings,
    items: &[(&str, &str, bool, bool, bool)],
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let gap = 10.0f32;
    let n = items.len() as f32;
    let card_w = ((ui.available_width() - gap * (n - 1.0)) / n)
        .floor()
        .max(110.0);
    let inner_w = (card_w - 22.0).max(76.0);
    let desc_font = FontId::new(10.8, FontFamily::Proportional);

    let mut max_h = 76.0f32;
    for &(_, desc, _, _, _) in items {
        let dh = measure_wrapped_text_height(ui, desc, desc_font.clone(), inner_w);
        // 20px vertical padding + 18px header + item_spacing.y(6) + add_space(4) + dh + 4px slack
        max_h = max_h.max(52.0 + dh);
    }

    let mut clicked_idx = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (idx, &(name, desc, hw_ok, sw_ok, selected)) in items.iter().enumerate() {
            if draw_codec_tile(ui, card_w, max_h, name, desc, hw_ok, sw_ok, tr, selected) {
                clicked_idx = Some(idx);
            }
        }
    });
    clicked_idx
}

#[allow(clippy::too_many_arguments)]
fn draw_codec_tile(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    name: &str,
    desc: &str,
    hw_ok: bool,
    sw_ok: bool,
    tr: &i18n::Strings,
    selected: bool,
) -> bool {
    let inner_w = (width - 22.0).max(76.0);
    let desired = Vec2::new(width, height);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hovered = resp.hovered();
    let (fill, stroke) = if selected {
        (ACCENT_BLUE_SOFT, Stroke::new(1.5_f32, ACCENT_BLUE))
    } else if hovered {
        (BG_CONTROL_HOVER, Stroke::new(1.0_f32, BORDER_STRONG))
    } else {
        (BG_CONTROL, Stroke::new(1.0_f32, BORDER_HAIRLINE))
    };
    ui.painter().rect(rect, Rounding::same(10.0), fill, stroke);
    let content_rect = rect.shrink2(Vec2::new(11.0, 10.0));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(
                content_rect.min,
                Vec2::new(inner_w, content_rect.height()),
            ))
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    child.shrink_clip_rect(content_rect);
    child.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    child.horizontal(|ui| {
        let name_w = (inner_w - 58.0).max(54.0);
        ui.allocate_ui_with_layout(
            Vec2::new(name_w, 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.shrink_clip_rect(ui.max_rect());
                ui.add(egui::Label::new(semibold_text(name, 12.4, TEXT_PRIMARY)).truncate());
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (col, txt) = if hw_ok {
                (ACCENT_GREEN, tr.enc_hw_ok)
            } else if sw_ok {
                (ACCENT_AMBER, tr.enc_sw_only)
            } else {
                (TEXT_MUTED, tr.enc_not_found)
            };
            ui.label(semibold_text(txt, 10.0, col));
        });
    });
    child.add_space(4.0);
    child.add(
        egui::Label::new(egui::RichText::new(desc).size(10.8).color(TEXT_SECONDARY)).wrap(),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn kpi_metric(ui: &mut egui::Ui, label: &str, big_val: &str, sub: &str, val_col: Color32) {
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(label).size(11.0).color(TEXT_MUTED));
        ui.add_space(2.0);
        ui.label(semibold_text(big_val, 18.0, val_col));
        ui.label(mono_text(sub, 10.5, TEXT_MUTED));
    });
}

fn summary_kv_row(ui: &mut egui::Ui, k: &str, v: &str) {
    let row_w = ui.available_width();
    let key_w = (row_w * 0.36).clamp(64.0, 148.0);
    let val_w = (row_w - key_w - 8.0).max(80.0);
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(key_w, 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.shrink_clip_rect(ui.max_rect());
                ui.add(
                    egui::Label::new(egui::RichText::new(k).size(11.5).color(TEXT_MUTED))
                        .truncate(),
                );
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(val_w, 18.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.shrink_clip_rect(ui.max_rect());
                ui.add(
                    egui::Label::new(egui::RichText::new(v).size(11.6).color(TEXT_PRIMARY))
                        .truncate(),
                )
                .on_hover_text(v);
            },
        );
    });
    ui.add_space(3.0);
}

fn draw_slim_progress_bar(ui: &mut egui::Ui, ratio: f32, color: Color32) {
    let h = 5.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(2.5), BG_WELL);
    let fw = (rect.width() * ratio.clamp(0.0, 1.0)).max(if ratio > 0.001 { 4.0 } else { 0.0 });
    if fw > 0.0 {
        p.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(fw, h)),
            Rounding::same(2.5),
            color,
        );
    }
}

fn draw_stereo_meter_block(
    ui: &mut egui::Ui,
    title: &str,
    device_lbl: &str,
    enabled: bool,
    off_label: &str,
    left: &MeterSmoothed,
    right: &MeterSmoothed,
) {
    let row_w = ui.available_width();
    let db_val = if !enabled {
        off_label.to_string()
    } else {
        let peak = left.level.max(right.level);
        if peak <= 0.0005 {
            "-∞ dB".to_string()
        } else {
            format!("{:+.1} dB", 20.0 * peak.log10())
        }
    };
    ui.horizontal(|ui| {
        let left_w = (row_w - 64.0).max(120.0);
        ui.allocate_ui_with_layout(
            Vec2::new(left_w, 18.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.shrink_clip_rect(ui.max_rect());
                ui.label(semibold_text(
                    title,
                    11.8,
                    if enabled { TEXT_PRIMARY } else { TEXT_MUTED },
                ));
                if !device_lbl.is_empty() {
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(device_lbl).size(10.5).color(TEXT_MUTED),
                        )
                        .truncate(),
                    )
                    .on_hover_text(device_lbl);
                }
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(mono_text(
                &db_val,
                10.5,
                if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
            ));
        });
    });
    ui.add_space(4.0);
    draw_single_vu_bar(
        ui,
        if enabled { left.level } else { 0.0 },
        if enabled { left.peak_hold } else { 0.0 },
    );
    ui.add_space(2.5);
    draw_single_vu_bar(
        ui,
        if enabled { right.level } else { 0.0 },
        if enabled { right.peak_hold } else { 0.0 },
    );
}

fn draw_single_vu_bar(ui: &mut egui::Ui, level: f32, peak_hold: f32) {
    let h = 5.5;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), h), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(2.75), BG_WELL);

    let mapped = level.clamp(0.0, 1.0).powf(0.52);
    let mapped_hold = peak_hold.clamp(0.0, 1.0).powf(0.52);

    if mapped > 0.004 {
        let w_total = rect.width();
        let fill_w = (w_total * mapped).clamp(2.0, w_total);
        let g_w = fill_w.min(w_total * 0.72);
        p.rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(g_w, h)),
            Rounding::same(2.75),
            ACCENT_GREEN,
        );
        if fill_w > w_total * 0.72 {
            let a_start = rect.left() + w_total * 0.72;
            let a_w = (fill_w - w_total * 0.72).min(w_total * 0.18);
            p.rect_filled(
                Rect::from_min_size(Pos2::new(a_start, rect.top()), Vec2::new(a_w, h)),
                Rounding::ZERO,
                ACCENT_AMBER,
            );
        }
        if fill_w > w_total * 0.90 {
            let r_start = rect.left() + w_total * 0.90;
            let r_w = fill_w - w_total * 0.90;
            p.rect_filled(
                Rect::from_min_size(Pos2::new(r_start, rect.top()), Vec2::new(r_w, h)),
                Rounding::same(2.0),
                ACCENT_RED,
            );
        }
    }

    if mapped_hold > 0.02 {
        let hx = (rect.left() + rect.width() * mapped_hold)
            .clamp(rect.left() + 2.0, rect.right() - 2.0);
        let h_col = if mapped_hold > 0.90 {
            ACCENT_RED
        } else if mapped_hold > 0.72 {
            ACCENT_AMBER
        } else {
            TEXT_PRIMARY
        };
        p.rect_filled(
            Rect::from_min_size(Pos2::new(hx - 1.0, rect.top()), Vec2::new(2.0, h)),
            Rounding::same(1.0),
            h_col,
        );
    }
}

fn draw_hotkey_editor(ui: &mut egui::Ui, combo_id: &str, hk: &mut HotkeyConfig) {
    ui.horizontal(|ui| {
        if pill_button(ui, "Ctrl", hk.ctrl) {
            hk.ctrl = !hk.ctrl;
        }
        if pill_button(ui, "Alt", hk.alt) {
            hk.alt = !hk.alt;
        }
        if pill_button(ui, "Shift", hk.shift) {
            hk.shift = !hk.shift;
        }
        ui.label(egui::RichText::new("+").color(TEXT_MUTED));
        let key_choices: &[(u32, &str)] = &[
            (0x70, "F1"),
            (0x71, "F2"),
            (0x72, "F3"),
            (0x73, "F4"),
            (0x74, "F5"),
            (0x75, "F6"),
            (0x76, "F7"),
            (0x77, "F8"),
            (0x78, "F9"),
            (0x79, "F10"),
            (0x7A, "F11"),
            (0x7B, "F12"),
            (0xBF, "/"),
            (0x53, "S"),
            (0x52, "R"),
            (0x2D, "Insert"),
            (0x24, "Home"),
            (0x2C, "PrintScreen"),
            (0x13, "Pause"),
        ];
        egui::ComboBox::from_id_salt(combo_id)
            .selected_text(vk_to_name(hk.vk_code))
            .width(96.0)
            .show_ui(ui, |ui| {
                for &(vk, lbl) in key_choices {
                    ui.selectable_value(&mut hk.vk_code, vk, lbl);
                }
            });
    });
}

fn hotkey_capture_button(
    ui: &mut egui::Ui,
    capturing: bool,
    tr: &i18n::Strings,
) -> egui::Response {
    let (lbl, bg, stroke) = if capturing {
        (tr.ovs_hk_press_prompt, ACCENT_BLUE_SOFT, ACCENT_BLUE)
    } else {
        (tr.ovs_hk_btn_bind, BG_CONTROL, BORDER_STRONG)
    };
    let btn = egui::Button::new(egui::RichText::new(lbl).size(11.5).color(TEXT_PRIMARY))
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, stroke))
        .rounding(Rounding::same(7.0))
        .min_size(Vec2::new(0.0, 26.0));
    ui.add(btn)
}

fn warning_banner(ui: &mut egui::Ui, msg: &str) {
    egui::Frame::none()
        .fill(ACCENT_AMBER_SOFT)
        .stroke(Stroke::new(1.0_f32, ACCENT_AMBER))
        .rounding(Rounding::same(7.0))
        .inner_margin(Margin::symmetric(9.0, 5.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                draw_dot(ui, ACCENT_AMBER, 3.2);
                ui.label(egui::RichText::new(msg).size(11.2).color(ACCENT_AMBER));
            });
        });
}

#[derive(Clone, Copy)]
enum NavGlyph {
    Overview,
    Capture,
    Audio,
    Overlay,
    Encode,
    Privacy,
    Diagnostics,
}

fn sidebar_nav_row(ui: &mut egui::Ui, label: &str, glyph: NavGlyph, active: bool) -> bool {
    let desired = Vec2::new(ui.available_width(), 34.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let bg = if active {
        ACCENT_BLUE_SOFT
    } else if resp.hovered() {
        BG_CONTROL
    } else {
        Color32::TRANSPARENT
    };
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(8.0), bg);
    if active {
        let pill = Rect::from_min_size(
            Pos2::new(rect.left() + 2.0, rect.top() + 8.0),
            Vec2::new(3.0, rect.height() - 16.0),
        );
        p.rect_filled(pill, Rounding::same(1.5), ACCENT_BLUE);
    }

    let c = Pos2::new(rect.left() + 20.0, rect.center().y);
    let ic = if active { ACCENT_BLUE } else { TEXT_SECONDARY };
    match glyph {
        NavGlyph::Overview => {
            for (dx, dy) in [(-4.2, -4.2), (1.2, -4.2), (-4.2, 1.2), (1.2, 1.2)] {
                p.rect_stroke(
                    Rect::from_min_size(Pos2::new(c.x + dx, c.y + dy), Vec2::splat(3.8)),
                    Rounding::same(1.0),
                    Stroke::new(1.2_f32, ic),
                );
            }
        }
        NavGlyph::Capture => {
            let r = Rect::from_center_size(c, Vec2::new(13.0, 9.5));
            p.rect_stroke(r, Rounding::same(2.0), Stroke::new(1.35_f32, ic));
            p.line_segment(
                [
                    Pos2::new(c.x - 3.5, r.bottom() + 2.5),
                    Pos2::new(c.x + 3.5, r.bottom() + 2.5),
                ],
                Stroke::new(1.35_f32, ic),
            );
        }
        NavGlyph::Audio => {
            for (dx, h) in [(-4.5, 5.0), (-1.5, 11.0), (1.5, 8.0), (4.5, 4.5)] {
                p.line_segment(
                    [
                        Pos2::new(c.x + dx, c.y - h * 0.5),
                        Pos2::new(c.x + dx, c.y + h * 0.5),
                    ],
                    Stroke::new(1.6_f32, ic),
                );
            }
        }
        NavGlyph::Overlay => {
            let r = Rect::from_center_size(c, Vec2::new(13.0, 9.5));
            p.rect_stroke(r, Rounding::same(2.0), Stroke::new(1.35_f32, ic));
            p.rect_filled(
                Rect::from_min_size(
                    Pos2::new(r.right() - 5.5, r.top() + 2.0),
                    Vec2::new(3.5, 2.5),
                ),
                Rounding::same(1.0),
                if active { ACCENT_BLUE } else { ACCENT_GREEN },
            );
        }
        NavGlyph::Encode => {
            let r = Rect::from_center_size(c, Vec2::splat(9.5));
            p.rect_stroke(r, Rounding::same(2.0), Stroke::new(1.35_f32, ic));
            p.circle_filled(c, 2.0, ic);
        }
        NavGlyph::Privacy => {
            let pts = vec![
                Pos2::new(c.x, c.y - 6.0),
                Pos2::new(c.x + 5.2, c.y - 3.5),
                Pos2::new(c.x + 4.5, c.y + 2.0),
                Pos2::new(c.x, c.y + 6.0),
                Pos2::new(c.x - 4.5, c.y + 2.0),
                Pos2::new(c.x - 5.2, c.y - 3.5),
            ];
            p.add(egui::Shape::closed_line(pts, Stroke::new(1.35_f32, ic)));
        }
        NavGlyph::Diagnostics => {
            let pts = vec![
                Pos2::new(c.x - 6.5, c.y),
                Pos2::new(c.x - 3.2, c.y),
                Pos2::new(c.x - 1.2, c.y - 5.0),
                Pos2::new(c.x + 1.4, c.y + 4.8),
                Pos2::new(c.x + 3.4, c.y),
                Pos2::new(c.x + 6.5, c.y),
            ];
            p.add(egui::Shape::line(pts, Stroke::new(1.4_f32, ic)));
        }
    }

    let font = if active {
        FontId::new(12.8, FontFamily::Name("SemiBold".into()))
    } else {
        FontId::new(12.5, FontFamily::Proportional)
    };
    p.text(
        Pos2::new(rect.left() + 35.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        font,
        if active { TEXT_PRIMARY } else { TEXT_SECONDARY },
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn draw_dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0 + 2.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        format!("{}…", s.chars().take(max_chars).collect::<String>())
    } else {
        s.to_string()
    }
}

// =========================================================================
// Real-Time Hotkey Conflict Probing
// =========================================================================

fn compute_hotkey_conflicts(
    cfg: &AppConfig,
    saved: &AppConfig,
    live: &TelemetrySnapshot,
    daemon_running: bool,
    lang: ResolvedLang,
) -> HotkeyConflictCache {
    compute_hotkey_conflicts_with_probe(cfg, saved, live, daemon_running, lang, probe_hotkey_occupied)
}

/// Compute the `[start_sec, end_sec]` window for the inline "Last 30s" lossless trim button.
/// Clips longer than 31 s trim cleanly to the last 30.0 s; shorter clips trim to their second half
/// (at least 3.0 s) so the action still produces a useful shorter clip.
fn compute_quick_trim_window(duration_sec: f64) -> (f64, f64) {
    let dur = duration_sec.max(0.0);
    let target_len = if dur > 31.0 {
        30.0
    } else {
        (dur * 0.5).max(3.0).min(dur)
    };
    ((dur - target_len).max(0.0), dur)
}

fn compute_hotkey_conflicts_with_probe(
    cfg: &AppConfig,
    saved: &AppConfig,
    live: &TelemetrySnapshot,
    daemon_running: bool,
    lang: ResolvedLang,
    probe_occupied: impl Fn(&HotkeyConfig) -> bool,
) -> HotkeyConflictCache {
    let tr = i18n::strings(lang);
    let mut save_warn = None;
    let mut qs_warn = None;
    let mut rec_warn = None;
    let mut bm_warn = None;

    if !cfg.save_hotkey.ctrl && !cfg.save_hotkey.alt && !cfg.save_hotkey.shift {
        save_warn = Some(tr.hk_warn_no_mod_save.to_string());
    }
    if cfg.enable_quick_save_hotkey
        && !cfg.quick_save_hotkey.ctrl
        && !cfg.quick_save_hotkey.alt
        && !cfg.quick_save_hotkey.shift
    {
        qs_warn = Some(tr.hk_warn_no_mod_save.to_string());
    }
    if cfg.enable_record_hotkey
        && !cfg.record_hotkey.ctrl
        && !cfg.record_hotkey.alt
        && !cfg.record_hotkey.shift
    {
        rec_warn = Some(tr.hk_warn_no_mod_rec.to_string());
    }
    if cfg.enable_bookmark_hotkey
        && !cfg.bookmark_hotkey.ctrl
        && !cfg.bookmark_hotkey.alt
        && !cfg.bookmark_hotkey.shift
    {
        bm_warn = Some(tr.hk_warn_no_mod_rec.to_string());
    }

    if cfg.enable_record_hotkey && cfg.save_hotkey == cfg.record_hotkey {
        let msg = tr.hk_warn_duplicate.to_string();
        save_warn = Some(msg.clone());
        rec_warn = Some(msg);
    }
    if cfg.enable_quick_save_hotkey && cfg.save_hotkey == cfg.quick_save_hotkey {
        let msg = tr.hk_warn_duplicate.to_string();
        save_warn = Some(msg.clone());
        qs_warn = Some(msg);
    }
    if cfg.enable_quick_save_hotkey
        && cfg.enable_record_hotkey
        && cfg.quick_save_hotkey == cfg.record_hotkey
    {
        let msg = tr.hk_warn_duplicate.to_string();
        qs_warn = Some(msg.clone());
        rec_warn = Some(msg);
    }
    if cfg.enable_bookmark_hotkey && cfg.save_hotkey == cfg.bookmark_hotkey {
        let msg = tr.hk_warn_duplicate.to_string();
        save_warn = Some(msg.clone());
        bm_warn = Some(msg);
    }
    if cfg.enable_bookmark_hotkey
        && cfg.enable_quick_save_hotkey
        && cfg.quick_save_hotkey == cfg.bookmark_hotkey
    {
        let msg = tr.hk_warn_duplicate.to_string();
        qs_warn = Some(msg.clone());
        bm_warn = Some(msg);
    }
    if cfg.enable_bookmark_hotkey
        && cfg.enable_record_hotkey
        && cfg.record_hotkey == cfg.bookmark_hotkey
    {
        let msg = tr.hk_warn_duplicate.to_string();
        rec_warn = Some(msg.clone());
        bm_warn = Some(msg);
    }

    // Check whether a candidate hotkey matches one already registered by our own running daemon
    let check_live_or_probe = |hk: &HotkeyConfig| -> Option<String> {
        if daemon_running && *hk == saved.save_hotkey {
            if !live.save_hotkey_ok {
                return Some(tr.hk_warn_reg_failed.to_string());
            }
            return None;
        }
        if daemon_running && saved.enable_quick_save_hotkey && *hk == saved.quick_save_hotkey {
            if !live.quick_save_hotkey_ok {
                return Some(tr.hk_warn_reg_failed.to_string());
            }
            return None;
        }
        if daemon_running && saved.enable_record_hotkey && *hk == saved.record_hotkey {
            if !live.record_hotkey_ok {
                return Some(tr.hk_warn_reg_failed.to_string());
            }
            return None;
        }
        if daemon_running && saved.enable_bookmark_hotkey && *hk == saved.bookmark_hotkey {
            if !live.bookmark_hotkey_ok {
                return Some(tr.hk_warn_reg_failed.to_string());
            }
            return None;
        }
        if probe_occupied(hk) {
            return Some(tr.hk_warn_in_use.to_string());
        }
        None
    };

    if save_warn.is_none() {
        save_warn = check_live_or_probe(&cfg.save_hotkey);
    }
    if cfg.enable_quick_save_hotkey && qs_warn.is_none() {
        qs_warn = check_live_or_probe(&cfg.quick_save_hotkey);
    }
    if cfg.enable_record_hotkey && rec_warn.is_none() {
        rec_warn = check_live_or_probe(&cfg.record_hotkey);
    }
    if cfg.enable_bookmark_hotkey && bm_warn.is_none() {
        bm_warn = check_live_or_probe(&cfg.bookmark_hotkey);
    }

    HotkeyConflictCache {
        lang,
        save_hk: cfg.save_hotkey.clone(),
        quick_save_hk: cfg.quick_save_hotkey.clone(),
        quick_save_enabled: cfg.enable_quick_save_hotkey,
        rec_hk: cfg.record_hotkey.clone(),
        rec_enabled: cfg.enable_record_hotkey,
        bookmark_hk: cfg.bookmark_hotkey.clone(),
        bookmark_enabled: cfg.enable_bookmark_hotkey,
        saved_save_hk: saved.save_hotkey.clone(),
        saved_quick_save_hk: saved.quick_save_hotkey.clone(),
        saved_quick_save_enabled: saved.enable_quick_save_hotkey,
        saved_rec_hk: saved.record_hotkey.clone(),
        saved_rec_enabled: saved.enable_record_hotkey,
        saved_bookmark_hk: saved.bookmark_hotkey.clone(),
        saved_bookmark_enabled: saved.enable_bookmark_hotkey,
        live_save_ok: live.save_hotkey_ok,
        live_quick_save_ok: live.quick_save_hotkey_ok,
        live_rec_ok: live.record_hotkey_ok,
        live_bookmark_ok: live.bookmark_hotkey_ok,
        daemon_running,
        save_warning: save_warn,
        quick_save_warning: qs_warn,
        rec_warning: rec_warn,
        bookmark_warning: bm_warn,
    }
}

fn probe_hotkey_occupied(hk: &HotkeyConfig) -> bool {
    const PROBE_ID: i32 = 0x5A7E;
    unsafe {
        let mods = HOT_KEY_MODIFIERS(hk.modifiers_win32());
        if RegisterHotKey(None, PROBE_ID, mods, hk.vk_code).is_ok() {
            let _ = UnregisterHotKey(None, PROBE_ID);
            false
        } else {
            true
        }
    }
}

// =========================================================================
// Background Recent Saved Clips Scanner (2-level scan, 0 UI block)
// =========================================================================

fn scan_recent_clips(root_dir: &str, root_label: &str, max_items: usize) -> Vec<RecentClip> {
    let root = Path::new(root_dir);
    let mut found: Vec<RecentClip> = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return found;
    };

    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(c) = build_clip_entry(&p, root_label) {
                found.push(c);
            }
        } else if p.is_dir() {
            let folder_name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "App".to_string());
            if let Ok(sub_entries) = fs::read_dir(&p) {
                for sub in sub_entries.flatten() {
                    let sp = sub.path();
                    if sp.is_file() {
                        if let Some(c) = build_clip_entry(&sp, &folder_name) {
                            found.push(c);
                        }
                    }
                }
            }
        }
    }

    found.sort_by(|a, b| b.modified_time.cmp(&a.modified_time));
    found.truncate(max_items);
    for clip in &mut found {
        clip.has_chapters = mp4_trim::inspect_mp4_summary(&clip.path)
            .map(|s| s.chapter_count > 0)
            .unwrap_or(false);
    }
    found
}

fn build_clip_entry(path: &Path, app_name: &str) -> Option<RecentClip> {
    let ext = path.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("mp4") {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let dt: chrono::DateTime<chrono::Local> = modified.into();
    Some(RecentClip {
        path: path.to_path_buf(),
        app_name: app_name.to_string(),
        file_name: path.file_name()?.to_string_lossy().to_string(),
        size_mb: meta.len() as f64 / (1024.0 * 1024.0),
        modified_label: dt.format("%m/%d %H:%M").to_string(),
        modified_time: modified,
        has_chapters: false,
    })
}

// =========================================================================
// Win10/11 Dark Unified Titlebar Chrome + Multilingual Dynamic Typography
// =========================================================================

fn find_own_settings_hwnd() -> Option<HWND> {
    struct Ctx {
        pid: u32,
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut wpid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut wpid));
        if wpid != ctx.pid {
            return BOOL(1);
        }
        let mut buf = [0u16; 64];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == SETTINGS_WINDOW_TITLE {
                ctx.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        pid: unsafe { GetCurrentProcessId() },
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

fn apply_win11_dark_chrome(hwnd: HWND) {
    unsafe {
        let dark: i32 = 1;
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        )
        .is_err()
        {
            // Windows 10 1809-1909 fallback attribute 19
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                &dark as *const i32 as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        }
        let caption_bgr: u32 = 0x001C_1818;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            &caption_bgr as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let border_bgr: u32 = 0x0031_2A2A;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border_bgr as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
    }
}

fn query_total_system_ram_mb() -> f64 {
    unsafe {
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut status).is_ok() && status.ullTotalPhys > 0 {
            return status.ullTotalPhys as f64 / (1024.0 * 1024.0);
        }
    }
    16384.0
}

fn windows_fonts_dir() -> PathBuf {
    let root = std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .unwrap_or_else(|_| "C:\\Windows".to_string());
    PathBuf::from(root).join("Fonts")
}

struct MappedFontCache {
    slices: HashMap<PathBuf, &'static [u8]>,
    _mapping_handles: Vec<usize>,
}

static FONT_MMAP_CACHE: OnceLock<Mutex<MappedFontCache>> = OnceLock::new();

/// Map a system font file read-only into process address space and return `&'static [u8]`.
/// Because it is a read-only file-backed shared mapping + `Cow::Borrowed`, it consumes
/// ZERO Private Bytes, avoids `epaint`/`ab_glyph`'s 3x `Vec<u8>` heap cloning (~30-110 MB saved!),
/// and demand-pages only the glyphs actually rendered!
fn map_system_font_static(path: &Path) -> Option<&'static [u8]> {
    let cache_lock = FONT_MMAP_CACHE.get_or_init(|| {
        Mutex::new(MappedFontCache {
            slices: HashMap::new(),
            _mapping_handles: Vec::new(),
        })
    });
    if let Ok(guard) = cache_lock.lock() {
        if let Some(&existing) = guard.slices.get(path) {
            return Some(existing);
        }
    }

    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mapped: Option<(&'static [u8], Option<usize>)> = unsafe {
        if let Ok(hfile) = CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        ) {
            let mut size_i64 = 0i64;
            let sz_ok = GetFileSizeEx(hfile, &mut size_i64).is_ok();
            let res = if sz_ok && size_i64 > 0 && size_i64 <= 64 * 1024 * 1024 {
                if let Ok(hmap) = CreateFileMappingW(
                    hfile,
                    None,
                    PAGE_READONLY,
                    0,
                    0,
                    PCWSTR::null(),
                ) {
                    let view = MapViewOfFile(hmap, FILE_MAP_READ, 0, 0, size_i64 as usize);
                    if !view.Value.is_null() {
                        let slice = std::slice::from_raw_parts(
                            view.Value as *const u8,
                            size_i64 as usize,
                        );
                        Some((slice, Some(hmap.0 as usize)))
                    } else {
                        let _ = CloseHandle(hmap);
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let _ = CloseHandle(hfile);
            res
        } else {
            None
        }
    };

    let (slice, hmap_opt) = match mapped {
        Some(pair) => pair,
        None => {
            // Safe fallback if file mapping is disallowed on an unusual FS
            let bytes = fs::read(path).ok()?;
            let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            (leaked, None)
        }
    };

    if let Ok(mut guard) = cache_lock.lock() {
        guard.slices.insert(path.to_path_buf(), slice);
        if let Some(h) = hmap_opt {
            guard._mapping_handles.push(h);
        }
    }
    Some(slice)
}

/// Dynamic Multilingual 3-Family Typography (resolves `%SystemRoot%\Fonts`, Win10 Consolas fallback,
/// and memory-maps only the CJK font pack needed for `(active_lang, os_lang)` with ZERO Private Bytes!).
fn install_fonts_for_lang(ctx: &egui::Context, active_lang: ResolvedLang) {
    let mut fonts = egui::FontDefinitions::default();
    let fonts_dir = windows_fonts_dir();

    let mut load = |key: &str, filename: &str| -> bool {
        let path = fonts_dir.join(filename);
        if let Some(bytes) = map_system_font_static(&path) {
            fonts
                .font_data
                .insert(key.to_owned(), egui::FontData::from_static(bytes));
            true
        } else {
            false
        }
    };

    let has_segoe = load("segoe_reg", "segoeui.ttf");
    let has_segoe_sb = load("segoe_sb", "seguisb.ttf");
    let has_mono = load("mono_primary", "CascadiaMono.ttf") || load("mono_primary", "consola.ttf");

    let os_lang = i18n::detect_os_language();
    let need_ja = active_lang == ResolvedLang::Ja || os_lang == ResolvedLang::Ja;
    let need_zh = active_lang == ResolvedLang::ZhCn || os_lang == ResolvedLang::ZhCn;
    let need_ko = active_lang == ResolvedLang::Ko || os_lang == ResolvedLang::Ko;

    let mut cjk_reg_keys: Vec<String> = Vec::new();
    let mut cjk_bold_keys: Vec<String> = Vec::new();

    // Load the active language's CJK font FIRST so glyph priority matches the chosen script
    let mut load_script = |script: ResolvedLang, load_bold: bool| match script {
        ResolvedLang::Ja => {
            if let Some(k) = [
                ("ja_r", "BIZ-UDGothicR.ttc"),
                ("ja_r", "YuGothM.ttc"),
                ("ja_r", "meiryo.ttc"),
                ("ja_r", "msgothic.ttc"),
            ]
            .into_iter()
            .find(|(k, f)| load(k, f))
            .map(|(k, _)| k.to_owned())
            {
                cjk_reg_keys.push(k);
            }
            if load_bold {
                if let Some(k) = [
                    ("ja_b", "BIZ-UDGothicB.ttc"),
                    ("ja_b", "YuGothB.ttc"),
                    ("ja_b", "meiryob.ttc"),
                ]
                .into_iter()
                .find(|(k, f)| load(k, f))
                .map(|(k, _)| k.to_owned())
                {
                    cjk_bold_keys.push(k);
                }
            }
        }
        ResolvedLang::ZhCn => {
            if let Some(k) = [
                ("zh_r", "msyh.ttc"),
                ("zh_r", "simsun.ttc"),
                ("zh_r", "simhei.ttf"),
            ]
                .into_iter()
                .find(|(k, f)| load(k, f))
                .map(|(k, _)| k.to_owned())
            {
                cjk_reg_keys.push(k);
            }
            if load_bold && load("zh_b", "msyhbd.ttc") {
                cjk_bold_keys.push("zh_b".to_owned());
            }
        }
        ResolvedLang::Ko => {
            if load("ko_r", "malgun.ttf") {
                cjk_reg_keys.push("ko_r".to_owned());
            }
            if load_bold && load("ko_b", "malgunbd.ttf") {
                cjk_bold_keys.push("ko_b".to_owned());
            }
        }
        ResolvedLang::En => {}
    };

    // Priority 1: Active UI script (both regular + bold)
    load_script(active_lang, true);
    // Priority 2: OS locale fallback (regular only, so device/file names never show tofu boxes!)
    if os_lang != active_lang {
        if (os_lang == ResolvedLang::Ja && need_ja)
            || (os_lang == ResolvedLang::ZhCn && need_zh)
            || (os_lang == ResolvedLang::Ko && need_ko)
        {
            load_script(os_lang, false);
        }
    }

    // 1. Proportional
    let mut prop = Vec::new();
    if has_segoe {
        prop.push("segoe_reg".to_owned());
    }
    for k in &cjk_reg_keys {
        prop.push(k.clone());
    }
    if !prop.is_empty() {
        let fam = fonts.families.entry(FontFamily::Proportional).or_default();
        for (i, k) in prop.iter().enumerate() {
            fam.insert(i, k.clone());
        }
    }

    // 2. SemiBold
    let mut sb = Vec::new();
    if has_segoe_sb {
        sb.push("segoe_sb".to_owned());
    } else if has_segoe {
        sb.push("segoe_reg".to_owned());
    }
    for k in &cjk_bold_keys {
        sb.push(k.clone());
    }
    for k in &cjk_reg_keys {
        if !sb.contains(k) {
            sb.push(k.clone());
        }
    }
    if let Some(existing) = fonts.families.get(&FontFamily::Proportional).cloned() {
        for f in existing {
            if !sb.contains(&f) {
                sb.push(f);
            }
        }
    }
    fonts.families.insert(FontFamily::Name("SemiBold".into()), sb);

    // 3. Monospace
    let mut mono = Vec::new();
    if has_mono {
        mono.push("mono_primary".to_owned());
    }
    for k in &cjk_reg_keys {
        mono.push(k.clone());
    }
    if !mono.is_empty() {
        let fam = fonts.families.entry(FontFamily::Monospace).or_default();
        for (i, k) in mono.iter().enumerate() {
            fam.insert(i, k.clone());
        }
    }

    ctx.set_fonts(fonts);
}

fn configure_apple_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(20.0, FontFamily::Name("SemiBold".into())),
        ),
        (TextStyle::Body, FontId::new(12.8, FontFamily::Proportional)),
        (
            TextStyle::Monospace,
            FontId::new(11.8, FontFamily::Monospace),
        ),
        (
            TextStyle::Button,
            FontId::new(12.2, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(11.0, FontFamily::Proportional),
        ),
    ]
    .into();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.slider_width = 195.0;
    style.spacing.combo_width = 230.0;
    style.interaction.selectable_labels = false;

    let mut v = egui::Visuals::dark();
    v.panel_fill = BG_CANVAS;
    v.window_fill = BG_CARD;
    v.extreme_bg_color = BG_WELL;
    v.faint_bg_color = BG_CONTROL;
    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.bg_fill = BG_CONTROL;
    v.widgets.inactive.weak_bg_fill = BG_CONTROL;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_HAIRLINE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.rounding = Rounding::same(7.0);
    v.widgets.hovered.bg_fill = BG_CONTROL_HOVER;
    v.widgets.hovered.weak_bg_fill = BG_CONTROL_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.widgets.hovered.rounding = Rounding::same(7.0);
    v.widgets.active.bg_fill = ACCENT_BLUE_SOFT;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    v.widgets.active.rounding = Rounding::same(7.0);
    v.selection.bg_fill = ACCENT_BLUE_SOFT;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    style.visuals = v;
    ctx.set_style(style);
}

pub fn run_settings_ui() {
    diag::install_panic_hook();

    let args: Vec<String> = std::env::args().collect();
    let initial_page = args
        .iter()
        .position(|a| a == "--tab")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| NavPage::from_cli_arg(s))
        .unwrap_or(NavPage::Overview);
    let initial_search = args
        .iter()
        .position(|a| a == "--search")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_default();
    let cli_lang_override = args
        .iter()
        .position(|a| a == "--lang")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| Language::from_cli_str(s));
    let cli_allow_capture = args.iter().any(|a| a == "--allow-capture");

    let _mutex_guard = unsafe {
        let name: Vec<u16> = tray::SETTINGS_UI_MUTEX_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let h = CreateMutexW(None, true, PCWSTR(name.as_ptr()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(handle) = h {
                let _ = CloseHandle(handle);
            }
            let _ = tray::focus_existing_settings_window();
            return;
        }
        h
    };

    let icon_rgba = brand_icon::render_rgba(IconState::Active, 64);
    let icon = egui::IconData {
        rgba: icon_rgba,
        width: 64,
        height: 64,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([990.0, 690.0])
            .with_min_inner_size([860.0, 580.0])
            .with_title(SETTINGS_WINDOW_TITLE)
            .with_icon(std::sync::Arc::new(icon)),
        ..Default::default()
    };

    let _ = eframe::run_native(
        SETTINGS_WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            Ok(Box::new(SettingsApp::new(
                cc,
                initial_page,
                initial_search,
                cli_allow_capture,
                cli_lang_override,
            )))
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swapping_save_and_record_hotkeys_has_no_false_positive() {
        let mut saved = AppConfig::default();
        saved.enable_record_hotkey = true;
        let mut edited = saved.clone();
        std::mem::swap(&mut edited.save_hotkey, &mut edited.record_hotkey);

        let mut live = TelemetrySnapshot::default();
        live.save_hotkey_ok = true;
        live.record_hotkey_ok = true;

        let res = compute_hotkey_conflicts_with_probe(
            &edited,
            &saved,
            &live,
            true,
            ResolvedLang::En,
            |hk| *hk == saved.save_hotkey || *hk == saved.record_hotkey,
        );
        assert!(res.save_warning.is_none(), "unexpected save warn: {:?}", res.save_warning);
        assert!(res.rec_warning.is_none(), "unexpected rec warn: {:?}", res.rec_warning);

        edited.record_hotkey = edited.save_hotkey.clone();
        let dup = compute_hotkey_conflicts_with_probe(
            &edited,
            &saved,
            &live,
            true,
            ResolvedLang::En,
            |_| false,
        );
        assert!(dup.save_warning.is_some());
        assert!(dup.rec_warning.is_some());
    }

    #[test]
    fn search_index_finds_language_and_compat_across_all_locales() {
        for lang in [
            ResolvedLang::Ja,
            ResolvedLang::En,
            ResolvedLang::ZhCn,
            ResolvedLang::Ko,
        ] {
            let idx = build_search_index(lang);
            assert!(idx.iter().any(|e| e.card_key == "adv_lang" && e.keywords.contains("language")));
            assert!(idx.iter().any(|e| e.card_key == "adv_compat" && e.keywords.contains("faststart")));
            assert!(idx.iter().any(|e| e.card_key == "capture_compat" && e.keywords.contains("wgc")));
        }
    }

    #[test]
    fn matches_target_window_handles_hwnd_exe_and_empty_exe_anticheat_windows() {
        let pubg_protected = WindowInfo {
            hwnd: 0x1234,
            pid: 4242,
            title: "PUBG: BATTLEGROUNDS".to_string(),
            exe_stem: String::new(),
            app_name: "PUBG BATTLEGROUNDS".to_string(),
            width: 2560,
            height: 1440,
            is_minimized: true,
        };
        let other = WindowInfo {
            hwnd: 0x5678,
            pid: 9999,
            title: "Notepad".to_string(),
            exe_stem: "notepad".to_string(),
            app_name: "Notepad".to_string(),
            width: 800,
            height: 600,
            is_minimized: false,
        };

        // Empty exe_stem + title match (e.g. anti-cheat / elevated game reopened with new HWND)
        let mut cfg = AppConfig::default();
        cfg.target_window_hwnd = 0x9999; // stale HWND from previous launch
        cfg.target_window_exe = String::new();
        cfg.target_window_title = "PUBG: BATTLEGROUNDS".to_string();
        assert!(matches_target_window(&cfg, &pubg_protected));
        assert!(!matches_target_window(&cfg, &other));

        // Exact HWND match wins even if title changed dynamically
        cfg.target_window_hwnd = 0x1234;
        cfg.target_window_title = "Old Lobby Title".to_string();
        assert!(matches_target_window(&cfg, &pubg_protected));

        // Recycled HWND belonging to a different known executable must NOT match
        let mut cfg_recycled = AppConfig::default();
        cfg_recycled.target_window_hwnd = 0x5678;
        cfg_recycled.target_window_exe = "TslGame".to_string();
        cfg_recycled.target_window_title = "PUBG: BATTLEGROUNDS".to_string();
        assert!(
            !matches_target_window(&cfg_recycled, &other),
            "Recycled HWND reused by unrelated exe must not false-match"
        );

        // Empty config must never match any window (including hwnd == 0 guard)
        let empty = AppConfig::default();
        assert!(!matches_target_window(&empty, &pubg_protected));
        assert!(!matches_target_window(&empty, &other));
    }

    #[test]
    fn theme_disables_label_text_selection() {
        let ctx = egui::Context::default();
        configure_apple_theme(&ctx);
        assert!(!ctx.style().interaction.selectable_labels);
    }

    #[test]
    fn quick_trim_window_uses_exact_30s_for_longer_clips_and_half_for_short_clips() {
        assert_eq!(compute_quick_trim_window(45.0), (15.0, 45.0));
        assert_eq!(compute_quick_trim_window(120.0), (90.0, 120.0));
        assert_eq!(compute_quick_trim_window(32.0), (2.0, 32.0));
        assert_eq!(compute_quick_trim_window(20.0), (10.0, 20.0));
        assert_eq!(compute_quick_trim_window(4.0), (1.0, 4.0));
        assert_eq!(compute_quick_trim_window(2.0), (0.0, 2.0));
    }

    #[test]
    fn quick_save_hotkey_conflicts_and_swaps_are_detected_accurately() {
        let mut saved = AppConfig::default();
        saved.enable_quick_save_hotkey = true;
        saved.enable_record_hotkey = true;
        let mut live = TelemetrySnapshot::default();
        live.save_hotkey_ok = true;
        live.quick_save_hotkey_ok = true;
        live.record_hotkey_ok = true;

        // Swapping Save <-> Quick Save must produce zero false positives
        let mut swapped = saved.clone();
        std::mem::swap(&mut swapped.save_hotkey, &mut swapped.quick_save_hotkey);
        let res = compute_hotkey_conflicts_with_probe(
            &swapped,
            &saved,
            &live,
            true,
            ResolvedLang::En,
            |hk| {
                *hk == saved.save_hotkey
                    || *hk == saved.quick_save_hotkey
                    || *hk == saved.record_hotkey
            },
        );
        assert!(res.save_warning.is_none());
        assert!(res.quick_save_warning.is_none());
        assert!(res.rec_warning.is_none());

        // Duplicate Quick Save == Record must warn on both
        let mut dup = saved.clone();
        dup.quick_save_hotkey = dup.record_hotkey.clone();
        let res_dup = compute_hotkey_conflicts_with_probe(
            &dup,
            &saved,
            &live,
            true,
            ResolvedLang::En,
            |_| false,
        );
        assert!(res_dup.quick_save_warning.is_some());
        assert!(res_dup.rec_warning.is_some());
        assert!(res_dup.save_warning.is_none());

        // Duplicate Bookmark == Save must warn on both
        let mut bm_dup = saved.clone();
        bm_dup.enable_bookmark_hotkey = true;
        bm_dup.bookmark_hotkey = bm_dup.save_hotkey.clone();
        let res_bm = compute_hotkey_conflicts_with_probe(
            &bm_dup,
            &saved,
            &live,
            true,
            ResolvedLang::En,
            |_| false,
        );
        assert!(res_bm.bookmark_warning.is_some());
        assert!(res_bm.save_warning.is_some());
    }

    #[test]
    fn tile_rows_never_overflow_min_window_width_across_all_locales() {
        let ctx = egui::Context::default();
        configure_apple_theme(&ctx);
        // Minimum window is 860px -> sidebar 240px + margins 68px + card padding 32px => 520px inner
        const MIN_CARD_INNER_W: f32 = 520.0;

        for lang in [
            ResolvedLang::Ja,
            ResolvedLang::En,
            ResolvedLang::ZhCn,
            ResolvedLang::Ko,
        ] {
            install_fonts_for_lang(&ctx, lang);
            let tr = i18n::strings(lang);
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(MIN_CARD_INNER_W, 800.0)));
            let mut audio_row_rect = Rect::NOTHING;
            let mut cap_row_rect = Rect::NOTHING;
            let mut codec_row_rect = Rect::NOTHING;

            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::none())
                    .show(ctx, |ui| {
                        ui.set_width(MIN_CARD_INNER_W);
                        audio_row_rect = ui
                            .scope(|ui| {
                                let _ = selectable_tile_row(
                                    ui,
                                    &[
                                        (tr.enc_track_mixed, tr.enc_track_mixed_desc, true),
                                        (tr.enc_track_sep, tr.enc_track_sep_desc, false),
                                        (tr.enc_track_three, tr.enc_track_three_desc, false),
                                    ],
                                );
                            })
                            .response
                            .rect;
                        cap_row_rect = ui
                            .scope(|ui| {
                                let _ = selectable_tile_row(
                                    ui,
                                    &[
                                        (tr.cap_mode_monitor, tr.cap_mode_monitor_desc, true),
                                        (tr.cap_mode_window, tr.cap_mode_window_desc, false),
                                        (tr.cap_mode_region, tr.cap_mode_region_desc, false),
                                    ],
                                );
                            })
                            .response
                            .rect;
                        codec_row_rect = ui
                            .scope(|ui| {
                                let _ = codec_tile_row(
                                    ui,
                                    tr,
                                    &[
                                        ("HEVC (H.265)", tr.enc_hevc_desc, true, true, true),
                                        ("AV1", tr.enc_av1_desc, true, false, false),
                                        ("H.264 (AVC)", tr.enc_h264_desc, true, true, false),
                                    ],
                                );
                            })
                            .response
                            .rect;
                    });
            });

            assert!(
                audio_row_rect.right() <= MIN_CARD_INNER_W + 1.0,
                "Audio 3-track tiles overflowed in {:?}: right={} > {}",
                lang,
                audio_row_rect.right(),
                MIN_CARD_INNER_W
            );
            assert!(
                cap_row_rect.right() <= MIN_CARD_INNER_W + 1.0,
                "Capture target tiles overflowed in {:?}: right={} > {}",
                lang,
                cap_row_rect.right(),
                MIN_CARD_INNER_W
            );
            assert!(
                codec_row_rect.right() <= MIN_CARD_INNER_W + 1.0,
                "Codec tiles overflowed in {:?}: right={} > {}",
                lang,
                codec_row_rect.right(),
                MIN_CARD_INNER_W
            );

            // Verify audio tracks search entry moved cleanly to BasicAudio
            let idx = build_search_index(lang);
            let aud_entry = idx
                .iter()
                .find(|e| e.card_key == "adv_audio_tracks")
                .expect("adv_audio_tracks search entry");
            assert_eq!(aud_entry.page, NavPage::BasicAudio);
        }
    }

    #[test]
    fn all_pages_modes_and_footer_fit_min_860px_across_all_locales() {
        let ctx = egui::Context::default();
        configure_apple_theme(&ctx);
        let brand_img = egui::ColorImage::new([8, 8], Color32::WHITE);
        let brand_icon = ctx.load_texture("test_brand", brand_img, egui::TextureOptions::LINEAR);

        let mut cfg = AppConfig::default();
        cfg.capture_target = CaptureTargetMode::Window;
        cfg.resolution_preset = ResolutionPreset::Custom;
        cfg.target_window_title = "VALORANT - Competitive Match (2560x1440 Borderless Fullscreen Window)".to_string();
        cfg.target_window_exe = "VALORANT-Win64-Shipping".to_string();
        cfg.audio_track_mode = AudioTrackMode::MixedPlusSeparateThreeTracks;
        cfg.process_loopback_mode = ProcessLoopbackMode::ExcludeProcess;
        cfg.process_loopback_target_exe = "Discord".to_string();
        cfg.mic_dsp_enabled = true;
        cfg.mic_rnnoise_enabled = true;
        cfg.play_save_sound = true;
        cfg.enable_quick_save_hotkey = true;
        cfg.enable_record_hotkey = true;
        cfg.enable_bookmark_hotkey = true;
        cfg.enable_gamepad_hotkey = true;
        cfg.privacy_auto_pause = true;
        cfg.app_profiles = vec![
            AppProfile {
                enabled: true,
                name: "Valorant".to_string(),
                process_exe: "VALORANT-Win64-Shipping.exe".to_string(),
                resolution_preset: Some(ResolutionPreset::P1080),
                fps: Some(120),
                video_bitrate_mbps: Some(40),
                replay_duration_sec: Some(90),
                codec: Some(VideoCodec::H264),
            },
            AppProfile {
                enabled: true,
                name: "Cyberpunk".to_string(),
                process_exe: "Cyberpunk2077.exe".to_string(),
                resolution_preset: Some(ResolutionPreset::P1440),
                fps: Some(60),
                video_bitrate_mbps: Some(50),
                replay_duration_sec: Some(120),
                codec: Some(VideoCodec::Av1),
            },
        ];
        for i in 0..6 {
            cfg.custom_sounds.push(CustomSoundEntry {
                id: format!("custom:test_{}", i),
                name: format!("My Very Long Custom Notification SFX Name Number {}", i),
                path: format!("C:\\Users\\Test\\Sounds\\custom_notification_sound_file_{}.mp3", i),
            });
        }
        cfg.sound_events.on_save.sound_id = "custom:test_0".to_string();
        cfg.sound_events.on_pause.enabled = true;
        cfg.sound_events.on_resume.enabled = true;
        cfg.sound_events.on_profile_switch.enabled = true;

        let mut saved_cfg = cfg.clone();
        saved_cfg.fps = 30; // Force unsaved changes state for footer test

        let mut app = SettingsApp {
            cfg: cfg.clone(),
            saved_cfg,
            loaded_font_lang: ResolvedLang::Ja,
            config_mtime: None,
            page: NavPage::Overview,
            search_query: String::new(),
            focus_search_next: false,
            highlight_card: None,
            scroll_to_highlight: false,
            monitors: vec![MonitorInfo {
                index: 0,
                adapter_index: 0,
                output_index: 0,
                gdi_name: "\\\\.\\DISPLAY1".to_string(),
                adapter_name: "AMD Radeon RX 9070 XT (ROG Swift OLED PG27AQDM 2560x1440 240Hz HDR)".to_string(),
                left: 0,
                top: 0,
                right: 2560,
                bottom: 1440,
                width: 2560,
                height: 1440,
            }],
            windows: vec![WindowInfo {
                hwnd: 0x1000,
                pid: 1234,
                title: "VALORANT - Competitive Match (2560x1440 Borderless Fullscreen Window)".to_string(),
                exe_stem: "VALORANT-Win64-Shipping".to_string(),
                app_name: "VALORANT".to_string(),
                width: 2560,
                height: 1440,
                is_minimized: false,
            }],
            render_devices: vec![AudioDeviceInfo {
                id: "dev1".to_string(),
                name: "Headphones (2- SteelSeries Arctis Nova Pro Wireless Game DAC)".to_string(),
            }],
            capture_devices: vec![AudioDeviceInfo {
                id: "mic1".to_string(),
                name: "Microphone (Shure MV7X USB Audio Interface Professional)".to_string(),
            }],
            is_portable: false,
            compat: Some(compat::probe_system_compat(&cfg.output_dir)),
            brand_icon,
            total_system_ram_mb: 32768.0,
            telemetry: None,
            live: TelemetrySnapshot::default(),
            daemon_running: true,
            last_poll: Instant::now(),
            last_frame_time: Instant::now(),
            meter_sys_l: MeterSmoothed::default(),
            meter_sys_r: MeterSmoothed::default(),
            meter_mic_l: MeterSmoothed::default(),
            meter_mic_r: MeterSmoothed::default(),
            recent_clips: vec![RecentClip {
                path: PathBuf::from("F:\\Video\\Street Fighter 6\\StreetFighter6_2026-12-27_04-22-18_replay.mp4"),
                app_name: "Street Fighter 6".to_string(),
                file_name: "StreetFighter6_2026-12-27_04-22-18_replay.mp4".to_string(),
                size_mb: 245.3,
                modified_label: "12/27 04:22".to_string(),
                modified_time: SystemTime::now(),
                has_chapters: true,
            }],
            clips_rx: None,
            pending_delete_clip: None,
            last_seen_saved: String::new(),
            diag_logs: vec!["2026-12-27 [INFO] daemon: ready".to_string()],
            last_log_refresh: Instant::now(),
            toast_msg: Some(("Custom sound added (+6) with a very long status message".to_string(), false, Instant::now())),
            confirm_reset: false,
            capture_target: HotkeyCaptureTarget::None,
            capture_armed_at: Instant::now(),
            capture_latches_flushed: false,
            hk_conflict: compute_hotkey_conflicts_with_probe(
                &cfg,
                &cfg,
                &TelemetrySnapshot::default(),
                true,
                ResolvedLang::Ja,
                |_| false,
            ),
            region_rx: None,
            discord_job: None,
            update_check_rx: None,
            update_dl_rx: None,
            update_checking: false,
            update_info: None,
            update_error: None,
            update_dl_progress: None,
            update_dl_verifying: false,
            update_dl_done_msg: None,
            native_hwnd: None,
            applied_exclude_affinity: None,
            cli_allow_capture: true,
            custom_sound_exists_cache: std::collections::HashMap::new(),
            ime_composing: false,
            ime_active_this_frame: false,
            text_edit_focused: false,
        };
        app.cfg.system_audio_device_id = "dev1".to_string();
        app.cfg.mic_audio_device_id = "mic1".to_string();

        const WIN_W: f32 = 860.0;
        const WIN_H: f32 = 580.0;
        let pages = [
            NavPage::Overview,
            NavPage::BasicCapture,
            NavPage::BasicAudio,
            NavPage::BasicOverlaySave,
            NavPage::AdvEncode,
            NavPage::AdvPrivacyBehavior,
            NavPage::AdvDiagnostics,
        ];

        let mut failures: Vec<String> = Vec::new();
        for (lang_enum, resolved) in [
            (Language::Ja, ResolvedLang::Ja),
            (Language::En, ResolvedLang::En),
            (Language::ZhCn, ResolvedLang::ZhCn),
            (Language::Ko, ResolvedLang::Ko),
        ] {
            app.cfg.language = lang_enum;
            app.loaded_font_lang = resolved;
            install_fonts_for_lang(&ctx, resolved);

            for &page in &pages {
                let capture_modes: &[CaptureTargetMode] = if page == NavPage::BasicCapture {
                    &[
                        CaptureTargetMode::Monitor,
                        CaptureTargetMode::Window,
                        CaptureTargetMode::Region,
                    ]
                } else {
                    &[CaptureTargetMode::Window]
                };
                for &cap_mode in capture_modes {
                    app.cfg.capture_target = cap_mode;
                    app.confirm_reset = page == NavPage::AdvDiagnostics;
                    app.page = page;
                    let mut raw = egui::RawInput::default();
                    raw.screen_rect =
                        Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(WIN_W, WIN_H)));
                    let mut content_max_x = 0.0f32;
                    let mut footer_max_x = 0.0f32;

                    let _ = ctx.run(raw, |ctx| {
                        egui::SidePanel::left("test_sidebar")
                            .exact_width(240.0)
                            .resizable(false)
                            .frame(
                                egui::Frame::none()
                                    .fill(BG_SIDEBAR)
                                    .inner_margin(Margin::symmetric(14.0, 14.0)),
                            )
                            .show(ctx, |ui| {
                                app.draw_sidebar(ui);
                            });

                        egui::TopBottomPanel::bottom("test_footer")
                            .exact_height(56.0)
                            .frame(
                                egui::Frame::none()
                                    .fill(BG_SIDEBAR)
                                    .inner_margin(Margin::symmetric(22.0, 10.0)),
                            )
                            .show(ctx, |ui| {
                                app.draw_footer(ui);
                                footer_max_x = ui.min_rect().right();
                            });

                        egui::CentralPanel::default()
                            .frame(
                                egui::Frame::none()
                                    .fill(BG_CANVAS)
                                    .inner_margin(Margin::symmetric(26.0, 20.0)),
                            )
                            .show(ctx, |ui| {
                                let scroll_out = egui::ScrollArea::vertical()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let r = ui
                                            .scope(|ui| match app.page {
                                                NavPage::Overview => app.draw_overview_bento(ui),
                                                NavPage::BasicCapture => {
                                                    app.draw_basic_capture(ui)
                                                }
                                                NavPage::BasicAudio => app.draw_basic_audio(ui),
                                                NavPage::BasicOverlaySave => {
                                                    app.draw_basic_overlay_save(ui)
                                                }
                                                NavPage::AdvEncode => app.draw_adv_encode(ui),
                                                NavPage::AdvPrivacyBehavior => {
                                                    app.draw_adv_privacy_behavior(ui)
                                                }
                                                NavPage::AdvDiagnostics => {
                                                    app.draw_adv_diagnostics(ui)
                                                }
                                            })
                                            .response
                                            .rect;
                                        content_max_x = r.right();
                                    });
                                let _ = scroll_out;
                            });
                    });

                    // Central panel right edge is WIN_W - 26.0 (margin) = 834.0
                    if content_max_x > WIN_W - 20.0 {
                        failures.push(format!(
                            "{:?} / {:?} ({:?}): content overflowed right={:.1} (max allowed {:.1})",
                            resolved,
                            page,
                            cap_mode,
                            content_max_x,
                            WIN_W - 20.0
                        ));
                    }
                    if footer_max_x > WIN_W - 18.0 {
                        failures.push(format!(
                            "{:?} / {:?} footer: overflowed right={:.1} (max allowed {:.1})",
                            resolved,
                            page,
                            footer_max_x,
                            WIN_W - 18.0
                        ));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "860px layout overflows detected:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn banners_search_results_and_tile_vertical_bounds_fit_860px_across_all_locales() {
        let ctx = egui::Context::default();
        configure_apple_theme(&ctx);
        let brand_img = egui::ColorImage::new([8, 8], Color32::WHITE);
        let brand_icon = ctx.load_texture("test_brand2", brand_img, egui::TextureOptions::LINEAR);

        let mut cfg = AppConfig::default();
        cfg.capture_target = CaptureTargetMode::Window;
        cfg.audio_track_mode = AudioTrackMode::MixedPlusSeparateThreeTracks;
        cfg.play_save_sound = true;
        cfg.enable_quick_save_hotkey = true;
        cfg.enable_record_hotkey = true;
        cfg.enable_bookmark_hotkey = true;
        cfg.enable_gamepad_hotkey = true;
        cfg.privacy_auto_pause = true;

        let (tx, rx) = std::sync::mpsc::channel::<DiscordCompressEvent>();
        let _ = tx;

        let mut app = SettingsApp {
            cfg: cfg.clone(),
            saved_cfg: cfg.clone(),
            loaded_font_lang: ResolvedLang::Ja,
            config_mtime: None,
            page: NavPage::Overview,
            search_query: String::new(),
            focus_search_next: false,
            highlight_card: None,
            scroll_to_highlight: false,
            monitors: vec![],
            windows: vec![],
            render_devices: vec![],
            capture_devices: vec![],
            is_portable: false,
            compat: Some(compat::probe_system_compat(&cfg.output_dir)),
            brand_icon,
            total_system_ram_mb: 32768.0,
            telemetry: None,
            live: TelemetrySnapshot {
                running: true,
                live_rec: true,
                live_rec_sec: 125,
                save_hotkey_ok: false,
                record_hotkey_ok: false,
                ..TelemetrySnapshot::default()
            },
            daemon_running: true,
            last_poll: Instant::now(),
            last_frame_time: Instant::now(),
            meter_sys_l: MeterSmoothed::default(),
            meter_sys_r: MeterSmoothed::default(),
            meter_mic_l: MeterSmoothed::default(),
            meter_mic_r: MeterSmoothed::default(),
            recent_clips: vec![RecentClip {
                path: PathBuf::from("F:\\Video\\Street Fighter 6\\StreetFighter6_2026-12-27_04-22-18_replay.mp4"),
                app_name: "Street Fighter 6".to_string(),
                file_name: "StreetFighter6_2026-12-27_04-22-18_replay.mp4".to_string(),
                size_mb: 1245.3,
                modified_label: "12/27 04:22".to_string(),
                modified_time: SystemTime::now(),
                has_chapters: true,
            }],
            clips_rx: None,
            pending_delete_clip: None,
            last_seen_saved: String::new(),
            diag_logs: vec![],
            last_log_refresh: Instant::now(),
            toast_msg: None,
            confirm_reset: false,
            capture_target: HotkeyCaptureTarget::None,
            capture_armed_at: Instant::now(),
            capture_latches_flushed: false,
            hk_conflict: {
                let mut c = compute_hotkey_conflicts_with_probe(
                    &cfg,
                    &cfg,
                    &TelemetrySnapshot::default(),
                    true,
                    ResolvedLang::Ja,
                    |_| false,
                );
                c.save_warning = Some("Conflict!".to_string());
                c.quick_save_warning = Some("Conflict!".to_string());
                c.rec_warning = Some("Conflict!".to_string());
                c.bookmark_warning = Some("Conflict!".to_string());
                c
            },
            region_rx: None,
            discord_job: Some(ActiveDiscordJob {
                file_name: "StreetFighter6_2026-12-27_04-22-18_replay.mp4".to_string(),
                target_mib: 10,
                progress: 0.55,
                cancel: Arc::new(AtomicBool::new(false)),
                rx,
            }),
            update_check_rx: None,
            update_dl_rx: None,
            update_checking: false,
            update_info: Some(updater::ReleaseInfo {
                tag_name: "v2.5.0".to_string(),
                version: "2.5.0".to_string(),
                is_newer: true,
                html_url: "https://example.com".to_string(),
                notes_preview: "New release notes".to_string(),
                installer_asset: None,
                portable_asset: None,
                sha256sums_url: None,
            }),
            update_error: None,
            update_dl_progress: None,
            update_dl_verifying: false,
            update_dl_done_msg: None,
            native_hwnd: None,
            applied_exclude_affinity: None,
            cli_allow_capture: true,
            custom_sound_exists_cache: std::collections::HashMap::new(),
            ime_composing: false,
            ime_active_this_frame: false,
            text_edit_focused: false,
        };

        const WIN_W: f32 = 860.0;
        const WIN_H: f32 = 580.0;
        let mut failures: Vec<String> = Vec::new();

        for (lang_enum, resolved) in [
            (Language::Ja, ResolvedLang::Ja),
            (Language::En, ResolvedLang::En),
            (Language::ZhCn, ResolvedLang::ZhCn),
            (Language::Ko, ResolvedLang::Ko),
        ] {
            app.cfg.language = lang_enum;
            app.loaded_font_lang = resolved;
            install_fonts_for_lang(&ctx, resolved);

            // Check 1: Overview with Update Banner + Discord Compress Banner + Hotkey Conflict
            // Check 2: Search results view
            // Check 3: AdvEncode (RateControl & QualityPreset rows)
            // Check 4: BasicOverlaySave (Browse button & Sound Events)
            // Check 5: AdvDiagnostics (with update_info)
            for mode in ["overview", "search", "encode", "overlay_save", "diagnostics"] {
                let mut raw = egui::RawInput::default();
                raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(WIN_W, WIN_H)));
                let mut content_max_x = 0.0f32;
                let mut scroll_inner_max_x = 0.0f32;
                app.search_query = if mode == "search" {
                    // Single space matches ALL search index entries across every locale
                    " ".to_string()
                } else {
                    String::new()
                };

                let _ = ctx.run(raw, |ctx| {
                    egui::SidePanel::left("test_sb2")
                        .exact_width(240.0)
                        .resizable(false)
                        .frame(egui::Frame::none().inner_margin(Margin::symmetric(14.0, 14.0)))
                        .show(ctx, |ui| app.draw_sidebar(ui));
                    egui::TopBottomPanel::bottom("test_ft2")
                        .exact_height(56.0)
                        .frame(egui::Frame::none().inner_margin(Margin::symmetric(22.0, 10.0)))
                        .show(ctx, |ui| app.draw_footer(ui));
                    egui::CentralPanel::default()
                        .frame(egui::Frame::none().inner_margin(Margin::symmetric(26.0, 20.0)))
                        .show(ctx, |ui| {
                            let out = egui::ScrollArea::vertical()
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    let r = ui
                                        .scope(|ui| match mode {
                                            "overview" => app.draw_overview_bento(ui),
                                            "search" => app.draw_search_results(ui),
                                            "encode" => app.draw_adv_encode(ui),
                                            "overlay_save" => app.draw_basic_overlay_save(ui),
                                            _ => app.draw_adv_diagnostics(ui),
                                        })
                                        .response
                                        .rect;
                                    content_max_x = r.right();
                                });
                            scroll_inner_max_x = out.inner_rect.right();
                        });
                });

                // Exact right edge of CentralPanel inner area is WIN_W - 26.0 = 834.0
                if content_max_x > WIN_W - 25.0 {
                    failures.push(format!(
                        "{:?} / {}: content_max_x={:.1} > {:.1} (scroll_inner_right={:.1})",
                        resolved,
                        mode,
                        content_max_x,
                        WIN_W - 25.0,
                        scroll_inner_max_x
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "Adversarial 860px overflows:\n{}",
            failures.join("\n")
        );

        // Verify clip tools dropdown popup opens cleanly within 860px across all 4 locales
        let menu_id = egui::Id::new(("clip_tools_menu", &app.recent_clips[0].path));
        for (lang_enum, resolved) in [
            (Language::Ja, ResolvedLang::Ja),
            (Language::En, ResolvedLang::En),
            (Language::ZhCn, ResolvedLang::ZhCn),
            (Language::Ko, ResolvedLang::Ko),
        ] {
            app.cfg.language = lang_enum;
            app.loaded_font_lang = resolved;
            app.search_query.clear();
            install_fonts_for_lang(&ctx, resolved);
            ctx.memory_mut(|m| m.open_popup(menu_id));
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(WIN_W, WIN_H)));
            let mut content_max_x = 0.0f32;
            let _ = ctx.run(raw, |ctx| {
                egui::SidePanel::left("test_sb_pop")
                    .exact_width(240.0)
                    .resizable(false)
                    .frame(egui::Frame::none().inner_margin(Margin::symmetric(14.0, 14.0)))
                    .show(ctx, |ui| app.draw_sidebar(ui));
                egui::TopBottomPanel::bottom("test_ft_pop")
                    .exact_height(56.0)
                    .frame(egui::Frame::none().inner_margin(Margin::symmetric(22.0, 10.0)))
                    .show(ctx, |ui| app.draw_footer(ui));
                egui::CentralPanel::default()
                    .frame(egui::Frame::none().inner_margin(Margin::symmetric(26.0, 20.0)))
                    .show(ctx, |ui| {
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                content_max_x = ui.scope(|ui| app.draw_overview_bento(ui)).response.rect.right();
                            });
                    });
            });
            assert!(
                content_max_x <= WIN_W - 25.0,
                "{:?} / overview+popup overflowed: {:.1}",
                resolved,
                content_max_x
            );
            ctx.memory_mut(|m| m.close_popup());
        }
    }

    #[test]
    fn clip_display_name_strips_redundant_folder_prefix_safely() {
        assert_eq!(
            format_clip_display_name("VALORANT", "VALORANT_2026-12-26_22-28-14.mp4"),
            "2026-12-26_22-28-14.mp4"
        );
        assert_eq!(
            format_clip_display_name("valorant", "VALORANT-2026-12-26.mp4"),
            "2026-12-26.mp4"
        );
        assert_eq!(
            format_clip_display_name("unknown", "unknown_replay_2026.12.27-21.45.mp4"),
            "replay_2026.12.27-21.45.mp4"
        );
        assert_eq!(
            format_clip_display_name("Street Fighter 6", "StreetFighter6_2026-12-27_04-22-18.mp4"),
            "2026-12-27_04-22-18.mp4"
        );
        assert_eq!(
            format_clip_display_name("VALORANT", "Replay_2026-12-28_06-45-00.mp4"),
            "Replay_2026-12-28_06-45-00.mp4"
        );
        assert_eq!(
            format_clip_display_name("VALORANT", "VALORANT.mp4"),
            "VALORANT.mp4"
        );
        assert_eq!(
            format_clip_display_name("VALORANT", "VALORANT_.mp4"),
            "VALORANT_.mp4"
        );
        assert_eq!(
            format_clip_display_name("ストリートファイター6", "ストリートファイター6_2026-12-28_01-02-03.mp4"),
            "2026-12-28_01-02-03.mp4"
        );
        assert_eq!(
            format_clip_display_name("원신", "원신-클립.mp4"),
            "클립.mp4"
        );
        assert_eq!(
            format_clip_display_name("原神", "原神 精彩时刻.mp4"),
            "精彩时刻.mp4"
        );
        assert_eq!(
            format_clip_display_name("", "Replay_2026-12-28.mp4"),
            "Replay_2026-12-28.mp4"
        );
    }

    #[test]
    fn ime_raw_event_filter_and_search_bar_tab_conversion_preserve_focus() {
        let key_ev = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };

        // 1. Hotkey capture bypasses IME filtering completely
        let mut composing = true;
        let mut evs = vec![key_ev(egui::Key::Tab, egui::Modifiers::NONE)];
        assert!(!filter_ime_raw_events(&mut evs, &mut composing, true, true));
        assert!(!composing);
        assert_eq!(evs.len(), 1);

        // 2. Tab passes through when no TextEdit is focused
        let mut evs = vec![key_ev(egui::Key::Tab, egui::Modifiers::NONE)];
        assert!(!filter_ime_raw_events(&mut evs, &mut composing, false, false));
        assert_eq!(evs.len(), 1);

        // 3. Post-commit / Frame-1 Tab while TextEdit is focused is stripped; Ctrl+K passes
        let mut evs = vec![
            key_ev(egui::Key::Tab, egui::Modifiers::NONE),
            key_ev(egui::Key::K, egui::Modifiers::CTRL),
        ];
        assert!(!filter_ime_raw_events(&mut evs, &mut composing, true, false));
        assert_eq!(evs.len(), 1);
        assert!(matches!(
            evs[0],
            egui::Event::Key {
                key: egui::Key::K,
                ..
            }
        ));

        // 4. Safety valve resets stuck ime_composing on plain Event::Text or WindowFocused(false)
        composing = true;
        let mut evs = vec![egui::Event::Text("a".to_string())];
        assert!(!filter_ime_raw_events(&mut evs, &mut composing, true, false));
        assert!(!composing);

        composing = true;
        let mut evs = vec![egui::Event::WindowFocused(false)];
        assert!(!filter_ime_raw_events(&mut evs, &mut composing, true, false));
        assert!(!composing);

        // 5. Full headless egui multi-frame IME simulation on Search Bar
        let ctx = egui::Context::default();
        configure_apple_theme(&ctx);
        install_fonts_for_lang(&ctx, ResolvedLang::Ja);
        let brand_icon = ctx.load_texture(
            "test_ime_brand",
            egui::ColorImage::new([8, 8], Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        let cfg = AppConfig::default();
        let mut app = SettingsApp {
            cfg: cfg.clone(),
            saved_cfg: cfg.clone(),
            loaded_font_lang: ResolvedLang::Ja,
            config_mtime: None,
            page: NavPage::Overview,
            search_query: String::new(),
            focus_search_next: true,
            highlight_card: None,
            scroll_to_highlight: false,
            monitors: vec![],
            windows: vec![],
            render_devices: vec![],
            capture_devices: vec![],
            is_portable: false,
            compat: None,
            brand_icon,
            total_system_ram_mb: 32768.0,
            telemetry: None,
            live: TelemetrySnapshot::default(),
            daemon_running: true,
            last_poll: Instant::now(),
            last_frame_time: Instant::now(),
            meter_sys_l: MeterSmoothed::default(),
            meter_sys_r: MeterSmoothed::default(),
            meter_mic_l: MeterSmoothed::default(),
            meter_mic_r: MeterSmoothed::default(),
            recent_clips: vec![],
            clips_rx: None,
            pending_delete_clip: None,
            last_seen_saved: String::new(),
            diag_logs: vec![],
            last_log_refresh: Instant::now(),
            toast_msg: None,
            confirm_reset: false,
            capture_target: HotkeyCaptureTarget::None,
            capture_armed_at: Instant::now(),
            capture_latches_flushed: false,
            hk_conflict: compute_hotkey_conflicts_with_probe(
                &cfg,
                &cfg,
                &TelemetrySnapshot::default(),
                true,
                ResolvedLang::Ja,
                |_| false,
            ),
            region_rx: None,
            discord_job: None,
            update_check_rx: None,
            update_dl_rx: None,
            update_checking: false,
            update_info: None,
            update_error: None,
            update_dl_progress: None,
            update_dl_verifying: false,
            update_dl_done_msg: None,
            native_hwnd: None,
            applied_exclude_affinity: None,
            cli_allow_capture: true,
            custom_sound_exists_cache: std::collections::HashMap::new(),
            ime_composing: false,
            ime_active_this_frame: false,
            text_edit_focused: false,
        };

        let mut search_id = egui::Id::NULL;
        let run_step = |app: &mut SettingsApp, mut events: Vec<egui::Event>, search_id: &mut egui::Id| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(990.0, 690.0)));
            raw.events = std::mem::take(&mut events);
            app.ime_active_this_frame = filter_ime_raw_events(
                &mut raw.events,
                &mut app.ime_composing,
                app.text_edit_focused,
                false,
            );
            let _ = ctx.run(raw, |ctx| {
                app.text_edit_focused = false;
                let allow_esc = !app.ime_active_this_frame
                    && !app.ime_composing
                    && !ctx.memory(|m| m.any_popup_open());
                ctx.input(|i| {
                    if allow_esc && i.key_pressed(egui::Key::Escape) && !app.search_query.is_empty()
                    {
                        app.search_query.clear();
                    }
                });
                egui::SidePanel::left("test_ime_sb")
                    .exact_width(240.0)
                    .resizable(false)
                    .frame(egui::Frame::none().inner_margin(Margin::symmetric(14.0, 14.0)))
                    .show(ctx, |ui| {
                        *search_id = ui.make_persistent_id("sidebar_search_input");
                        app.draw_sidebar(ui);
                    });
            });
        };

        // Frame 1: request focus
        run_step(&mut app, vec![], &mut search_id);
        assert!(ctx.memory(|m| m.has_focus(search_id)));
        assert!(app.text_edit_focused);

        // Frame 2: IME start + preedit "おん"
        run_step(
            &mut app,
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("おん".to_string())),
            ],
            &mut search_id,
        );
        assert_eq!(app.search_query, "おん");
        assert!(app.ime_composing);

        // Frame 3: Tab candidate conversion -> "音声" (Tab MUST NOT steal focus!)
        run_step(
            &mut app,
            vec![
                key_ev(egui::Key::Tab, egui::Modifiers::NONE),
                egui::Event::Ime(egui::ImeEvent::Preedit("音声".to_string())),
            ],
            &mut search_id,
        );
        assert_eq!(app.search_query, "音声");
        assert!(ctx.memory(|m| m.has_focus(search_id)));
        assert!(app.ime_composing);

        // Frame 4: Escape during IME composition MUST NOT clear search or lose focus
        run_step(
            &mut app,
            vec![key_ev(egui::Key::Escape, egui::Modifiers::NONE)],
            &mut search_id,
        );
        assert_eq!(app.search_query, "音声");
        assert!(ctx.memory(|m| m.has_focus(search_id)));

        // Frame 5: Enter commit -> MUST preserve focus and committed text
        run_step(
            &mut app,
            vec![
                key_ev(egui::Key::Enter, egui::Modifiers::NONE),
                egui::Event::Ime(egui::ImeEvent::Commit("音声".to_string())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
            ],
            &mut search_id,
        );
        assert_eq!(app.search_query, "音声");
        assert!(ctx.memory(|m| m.has_focus(search_id)));
        assert!(!app.ime_composing);

        // Frame 6: Escape after IME commit clears search query normally
        run_step(
            &mut app,
            vec![key_ev(egui::Key::Escape, egui::Modifiers::NONE)],
            &mut search_id,
        );
        assert!(app.search_query.is_empty());
    }
}

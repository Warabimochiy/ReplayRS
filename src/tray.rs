use crate::app_detect;
use crate::brand_icon::{self, IconState};
use crate::config::{self, AppConfig, CaptureTargetMode, HotkeyConfig, ProcessPriority, SoundEvent};
use crate::devices::{
    enumerate_capturable_windows, enumerate_monitors, matches_target_window, MonitorInfo,
    WindowInfo,
};
use crate::diag;
use crate::engine::{
    compute_snapshot_duration_sec, ActivePipelineInfo, LiveRecordingHandle, ReplayEngine,
};
use crate::i18n::{self, ResolvedLang};
use crate::muxer::save_snapshot_to_mp4;
use crate::overlay::{self, LiveRecPillHandle, OverlayTone};
use crate::region_select::{self, SelectedRegion};
use crate::ring_buffer::ReplayRingBuffer;
use crate::sound::{self, SoundPlaybackSnapshot};
use crate::telemetry::{SharedTelemetry, TelemetrySnapshot};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidP_GetUsages, HidP_Input, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{
    BOOL, CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenMutexW, SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
};
use windows::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, HRAWINPUT, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RIDI_PREPARSEDDATA, RID_INPUT,
    RIM_TYPEHID,
};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconGetRect, Shell_NotifyIconW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION,
    FOF_NOERRORUI, FOF_SILENT, FO_DELETE, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, SHFILEOPSTRUCTW, SHFileOperationW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowW,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindowTextW, IsIconic,
    IsWindow, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SendMessageW, SetForegroundWindow, SetTimer, ShowWindow, TrackPopupMenu, TranslateMessage,
    HICON, HWND_MESSAGE, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG,
    MSGFLT_ALLOW, PBT_APMPOWERSTATUSCHANGE, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_APMSUSPEND, SM_CXSMICON, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_APP, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_ENDSESSION, WM_HOTKEY, WM_INPUT, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW,
    WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};

pub const DAEMON_CLASS_NAME: &str = "ReplayRS_DaemonWindowClass";
const HOTKEY_CLASS_NAME: &str = "ReplayRS_HotkeyWindowClass";
const WM_HOTKEY_RECONFIG: u32 = WM_APP + 1;
const WM_HOTKEY_STOP: u32 = WM_APP + 2;
pub const SETTINGS_UI_MUTEX_NAME: &str = "Local\\ReplayRS_SettingsUI_SingleInstance";

pub const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
pub const WM_RELOAD_CONFIG: u32 = WM_APP + 10;
pub const WM_SAVE_REPLAY_IPC: u32 = WM_APP + 11;
pub const WM_TEST_OVERLAY_IPC: u32 = WM_APP + 12;
const WM_SAVE_FINISHED: u32 = WM_APP + 13;
pub const WM_TOGGLE_RECORD_IPC: u32 = WM_APP + 14;
const WM_REGION_SELECTED: u32 = WM_APP + 15;
pub const WM_ENSURE_TRAY_ICON: u32 = WM_APP + 16;
const WM_ENGINE_READY: u32 = WM_APP + 17;
pub const WM_REDETECT_DEVICES_IPC: u32 = WM_APP + 18;
pub const WM_TOGGLE_PAUSE_IPC: u32 = WM_APP + 19;
pub const WM_REFRESH_TELEMETRY: u32 = WM_APP + 20;
pub const WM_ADD_BOOKMARK_IPC: u32 = WM_APP + 21;

const HOTKEY_ID_SAVE: i32 = 1;
const HOTKEY_ID_RECORD: i32 = 2;
const HOTKEY_ID_QUICK_SAVE: i32 = 3;
const HOTKEY_ID_BOOKMARK: i32 = 4;
const TIMER_ID_STATUS: usize = 100;
const TIMER_ID_TRAY_RETRY: usize = 101;

const CMD_SAVE_REPLAY: u32 = 1001;
const CMD_TOGGLE_RECORD: u32 = 1002;
const CMD_TOGGLE_PAUSE: u32 = 1003;
const CMD_OPEN_LAST_SAVED: u32 = 1004;
const CMD_OPEN_FOLDER: u32 = 1005;
const CMD_OPEN_SETTINGS: u32 = 1006;
const CMD_EXIT: u32 = 1007;
const CMD_ADD_BOOKMARK: u32 = 1008;
const CMD_TARGET_SELECT_REGION: u32 = 1020;
const CMD_TARGET_MON_BASE: u32 = 2000;
const CMD_TARGET_WIN_BASE: u32 = 3000;

enum SaveOutcome {
    Ok {
        path: PathBuf,
        app_name: String,
        dur_sec: f64,
        size_mb: f64,
        elapsed_ms: u64,
        codec_name: String,
        is_manual: bool,
    },
    Err {
        msg: String,
        is_manual: bool,
    },
}

struct EngineReloadOutcome {
    result: Result<ReplayEngine, String>,
    notify_toast: Option<String>,
    is_profile_switch: bool,
    finalized_live_rec: Option<(PathBuf, f64)>,
}

#[derive(Clone)]
struct HotSaveTarget {
    ring: Arc<Mutex<ReplayRingBuffer>>,
    replay_duration_sec: u32,
    quick_save_duration_sec: u32,
    output_dir: String,
    filename_prefix: String,
    organize_by_app: bool,
    mp4_faststart: bool,
    lang: ResolvedLang,
    capture_target: CaptureTargetMode,
    fixed_window_app_slot: Arc<Mutex<Option<String>>>,
    pipeline_info: Arc<Mutex<ActivePipelineInfo>>,
    codec_fallback_name: String,
}

#[derive(Clone)]
struct HotkeyConfigBundle {
    save_hk: HotkeyConfig,
    enable_quick_save: bool,
    quick_save_hk: HotkeyConfig,
    enable_rec: bool,
    rec_hk: HotkeyConfig,
    enable_bookmark: bool,
    bookmark_hk: HotkeyConfig,
    enable_gamepad: bool,
    gamepad_btn1: u16,
    gamepad_btn2: u16,
}

/// Edge-triggered HID gamepad button / 2-button chord detector with per-device hold state and
/// cooldown debounce (so a second idle HID gamepad/joystick/analog-keyboard never resets hold state).
struct GamepadChordTracker {
    enabled: bool,
    btn1: u16,
    btn2: u16,
    chord_held_by_dev: HashMap<usize, bool>,
    last_trigger: Option<Instant>,
    raw_registered: bool,
    /// Cached HID preparsed descriptors per RawInput device HANDLE (avoids per-report syscalls).
    preparsed_cache: HashMap<usize, Vec<u8>>,
    raw_buf: Vec<u8>,
    report_scratch: Vec<u8>,
}

impl Default for GamepadChordTracker {
    fn default() -> Self {
        Self {
            enabled: false,
            btn1: 7,
            btn2: 9,
            chord_held_by_dev: HashMap::new(),
            last_trigger: None,
            raw_registered: false,
            preparsed_cache: HashMap::new(),
            raw_buf: Vec::new(),
            report_scratch: Vec::new(),
        }
    }
}

impl GamepadChordTracker {
    fn configure(&mut self, enabled: bool, btn1: u16, btn2: u16) {
        self.enabled = enabled;
        self.btn1 = btn1.clamp(1, 32);
        self.btn2 = if btn2 == self.btn1 || btn2 > 32 { 0 } else { btn2 };
        self.chord_held_by_dev.clear();
    }

    /// Feed currently pressed HID button usages (1-based Usage Page 0x09 indices) for `dev_key`.
    /// Returns `true` once on the rising edge when the configured button/chord activates.
    fn on_pressed_buttons(&mut self, dev_key: usize, pressed: &[u16], now: Instant) -> bool {
        if !self.enabled || self.btn1 == 0 {
            self.chord_held_by_dev.clear();
            return false;
        }
        if self.chord_held_by_dev.len() >= 32 && !self.chord_held_by_dev.contains_key(&dev_key) {
            self.chord_held_by_dev.clear();
        }
        let has1 = pressed.contains(&self.btn1);
        let has2 = self.btn2 == 0 || pressed.contains(&self.btn2);
        let active = has1 && has2;
        let held = self.chord_held_by_dev.entry(dev_key).or_insert(false);
        if active && !*held {
            *held = true;
            if let Some(prev) = self.last_trigger {
                if now.duration_since(prev) < Duration::from_millis(1500) {
                    return false;
                }
            }
            self.last_trigger = Some(now);
            return true;
        }
        if !active {
            *held = false;
        }
        false
    }
}

thread_local! {
    static HK_SHARED: RefCell<Option<Arc<HotkeyShared>>> = const { RefCell::new(None) };
    static HK_GAMEPAD: RefCell<GamepadChordTracker> = RefCell::new(GamepadChordTracker::default());
}

unsafe fn set_raw_gamepad_registration(hwnd: HWND, enable: bool) {
    HK_GAMEPAD.with(|cell| {
        if let Ok(mut gp) = cell.try_borrow_mut() {
            if enable == gp.raw_registered {
                return;
            }
            let devs = [
                RAWINPUTDEVICE {
                    usUsagePage: 0x01, // Generic Desktop Controls
                    usUsage: 0x05,     // Game Pad
                    dwFlags: if enable { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
                    hwndTarget: if enable { hwnd } else { HWND::default() },
                },
                RAWINPUTDEVICE {
                    usUsagePage: 0x01, // Generic Desktop Controls
                    usUsage: 0x04,     // Joystick
                    dwFlags: if enable { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
                    hwndTarget: if enable { hwnd } else { HWND::default() },
                },
            ];
            let res = RegisterRawInputDevices(&devs, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
            if res.is_ok() {
                gp.raw_registered = enable;
                if !enable {
                    gp.preparsed_cache.clear();
                    gp.chord_held_by_dev.clear();
                }
                diag::log_info(
                    "hotkey",
                    if enable {
                        "RawInput background gamepad listener registered (RIDEV_INPUTSINK, zero-polling)"
                    } else {
                        "RawInput background gamepad listener unregistered"
                    },
                );
            } else if enable {
                diag::log_warn("hotkey", "RegisterRawInputDevices(Gamepad/Joystick) failed");
            }
        }
    });
}

unsafe fn handle_raw_gamepad_input(lparam: LPARAM, shared: &Arc<HotkeyShared>) {
    let hraw = HRAWINPUT(lparam.0 as *mut _);
    let mut size = 0u32;
    let hdr_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    if GetRawInputData(hraw, RID_INPUT, None, &mut size, hdr_sz) != 0
        || size < hdr_sz
        || size > 65536
    {
        return;
    }

    let fired = HK_GAMEPAD.with(|cell| {
        let Ok(mut gp_ref) = cell.try_borrow_mut() else {
            return false;
        };
        let gp = &mut *gp_ref;
        if !gp.enabled {
            return false;
        }
        if gp.raw_buf.len() < size as usize {
            gp.raw_buf.resize(size as usize, 0);
        }
        let mut copy_sz = size;
        let written = GetRawInputData(
            hraw,
            RID_INPUT,
            Some(gp.raw_buf.as_mut_ptr() as *mut _),
            &mut copy_sz,
            hdr_sz,
        );
        if written == u32::MAX || written < hdr_sz {
            return false;
        }
        let raw_ptr = gp.raw_buf.as_ptr() as *const RAWINPUT;
        let hdr = std::ptr::addr_of!((*raw_ptr).header).read_unaligned();
        if hdr.dwType != RIM_TYPEHID.0 {
            return false;
        }

        // Retrieve or cache HID preparsed data for this device handle
        let dev_key = hdr.hDevice.0 as usize;
        if !gp.preparsed_cache.contains_key(&dev_key) {
            if gp.preparsed_cache.len() >= 32 {
                gp.preparsed_cache.clear();
            }
            let mut pp_sz = 0u32;
            if GetRawInputDeviceInfoW(hdr.hDevice, RIDI_PREPARSEDDATA, None, &mut pp_sz) == 0
                && pp_sz > 0
                && pp_sz <= 65536
            {
                let mut pp = vec![0u8; pp_sz as usize];
                let mut pp_sz2 = pp_sz;
                let r = GetRawInputDeviceInfoW(
                    hdr.hDevice,
                    RIDI_PREPARSEDDATA,
                    Some(pp.as_mut_ptr() as *mut _),
                    &mut pp_sz2,
                );
                if r != u32::MAX && r > 0 {
                    gp.preparsed_cache.insert(dev_key, pp);
                }
            }
        }
        let Some(preparsed) = gp.preparsed_cache.get(&dev_key) else {
            return false;
        };
        let pp_handle = PHIDP_PREPARSED_DATA(preparsed.as_ptr() as isize);

        // Extract RAWHID packet slice safely with strict bounds checks
        let hid_hdr_off = hdr_sz as usize;
        if (written as usize) < hid_hdr_off + 8 {
            return false;
        }
        let dw_size_hid = u32::from_ne_bytes(
            gp.raw_buf[hid_hdr_off..hid_hdr_off + 4].try_into().unwrap(),
        ) as usize;
        let dw_count = u32::from_ne_bytes(
            gp.raw_buf[hid_hdr_off + 4..hid_hdr_off + 8]
                .try_into()
                .unwrap(),
        ) as usize;
        let data_start = hid_hdr_off + 8;
        if dw_size_hid == 0 || dw_count == 0 || dw_count > 64 {
            return false;
        }
        let total_hid = match dw_size_hid.checked_mul(dw_count) {
            Some(v) if data_start + v <= written as usize => v,
            _ => return false,
        };
        let _ = total_hid;

        let mut triggered = false;
        let mut usages = [0u16; 64];
        let now = Instant::now();
        if dw_size_hid > 4096 {
            return false;
        }
        if gp.report_scratch.len() < dw_size_hid {
            gp.report_scratch.resize(dw_size_hid, 0);
        }
        for pkt_i in 0..dw_count {
            let p0 = data_start + pkt_i * dw_size_hid;
            let p1 = p0 + dw_size_hid;
            let mut usage_len = usages.len() as u32;
            // Copy into reusable report_scratch (zero per-report alloc, handles reports up to 4 KiB)
            gp.report_scratch[..dw_size_hid].copy_from_slice(&gp.raw_buf[p0..p1]);
            // Usage Page 0x09 = HID Button Page
            let st = HidP_GetUsages(
                HidP_Input,
                0x09,
                0,
                usages.as_mut_ptr(),
                &mut usage_len,
                pp_handle,
                &mut gp.report_scratch[..dw_size_hid],
            );
            if st.0 >= 0 {
                let cnt = (usage_len as usize).min(usages.len());
                if gp.on_pressed_buttons(dev_key, &usages[..cnt], now) {
                    triggered = true;
                }
            }
        }
        triggered
    });

    if fired {
        diag::log_info("hotkey", "RawInput gamepad save chord triggered");
        trigger_fast_snapshot_save(shared, None);
    }
}

struct HotkeyShared {
    daemon_hwnd: usize,
    save_hotkey_ok: AtomicBool,
    quick_save_hotkey_ok: AtomicBool,
    record_hotkey_ok: AtomicBool,
    bookmark_hotkey_ok: AtomicBool,
    is_saving: Arc<AtomicBool>,
    is_reloading: Arc<AtomicBool>,
    hotkey_cfg: Mutex<HotkeyConfigBundle>,
    save_target: Mutex<Option<HotSaveTarget>>,
    save_mailbox: Arc<Mutex<Option<SaveOutcome>>>,
    save_worker: Mutex<Option<JoinHandle<()>>>,
}

struct HotkeyThread {
    hwnd_raw: usize,
    handle: Option<JoinHandle<()>>,
}

impl HotkeyThread {
    fn start(shared: Arc<HotkeyShared>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<usize>(1);
        let shared_c = shared.clone();
        let handle = thread::Builder::new()
            .name("hotkey_listener".to_string())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let cls = to_wide(HOTKEY_CLASS_NAME);
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(hotkey_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(cls.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let hwnd = match CreateWindowExW(
                    Default::default(),
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(to_wide("ReplayRS_Hotkeys").as_ptr()),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    None,
                    hinstance,
                    None,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        diag::log_error("hotkey", &format!("CreateWindowExW(HWND_MESSAGE) failed: {}", e));
                        let _ = tx.send(0);
                        return;
                    }
                };

                HK_SHARED.with(|cell| *cell.borrow_mut() = Some(shared_c.clone()));
                apply_hotkeys_on_listener(hwnd, &shared_c);
                let _ = tx.send(hwnd.0 as usize);

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_QUICK_SAVE);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_RECORD);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_BOOKMARK);
                set_raw_gamepad_registration(hwnd, false);
                if IsWindow(hwnd).as_bool() {
                    let _ = DestroyWindow(hwnd);
                }
                HK_SHARED.with(|cell| {
                    let _ = cell.borrow_mut().take();
                });
            })
            .ok()?;

        let hwnd_raw = rx.recv().unwrap_or(0);
        if hwnd_raw == 0 {
            let _ = handle.join();
            return None;
        }
        Some(Self {
            hwnd_raw,
            handle: Some(handle),
        })
    }

    fn reconfigure(&self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = SendMessageW(
                    HWND(self.hwnd_raw as *mut _),
                    WM_HOTKEY_RECONFIG,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    fn clear_hotkeys(&self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = SendMessageW(
                    HWND(self.hwnd_raw as *mut _),
                    WM_HOTKEY_RECONFIG,
                    WPARAM(1),
                    LPARAM(0),
                );
            }
        }
    }

    fn stop(mut self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd_raw as *mut _),
                    WM_HOTKEY_STOP,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

unsafe fn apply_hotkeys_on_listener(hwnd: HWND, shared: &HotkeyShared) {
    let _ = UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
    let _ = UnregisterHotKey(hwnd, HOTKEY_ID_QUICK_SAVE);
    let _ = UnregisterHotKey(hwnd, HOTKEY_ID_RECORD);
    let _ = UnregisterHotKey(hwnd, HOTKEY_ID_BOOKMARK);
    let cfg_opt = shared.hotkey_cfg.lock().ok().map(|g| g.clone());
    let Some(bundle) = cfg_opt else {
        return;
    };

    let save_ok = RegisterHotKey(
        hwnd,
        HOTKEY_ID_SAVE,
        HOT_KEY_MODIFIERS(bundle.save_hk.modifiers_win32()),
        bundle.save_hk.vk_code,
    )
    .is_ok();
    shared.save_hotkey_ok.store(save_ok, Ordering::Release);
    if !save_ok {
        diag::log_warn(
            "hotkey",
            &format!(
                "Save hotkey conflict: {} could not be registered",
                bundle.save_hk.display_string()
            ),
        );
    }

    if bundle.enable_quick_save {
        let qs_ok = RegisterHotKey(
            hwnd,
            HOTKEY_ID_QUICK_SAVE,
            HOT_KEY_MODIFIERS(bundle.quick_save_hk.modifiers_win32()),
            bundle.quick_save_hk.vk_code,
        )
        .is_ok();
        shared.quick_save_hotkey_ok.store(qs_ok, Ordering::Release);
        if !qs_ok {
            diag::log_warn(
                "hotkey",
                &format!(
                    "Quick Save hotkey conflict: {} could not be registered",
                    bundle.quick_save_hk.display_string()
                ),
            );
        }
    } else {
        shared.quick_save_hotkey_ok.store(true, Ordering::Release);
    }

    if bundle.enable_rec {
        let rec_ok = RegisterHotKey(
            hwnd,
            HOTKEY_ID_RECORD,
            HOT_KEY_MODIFIERS(bundle.rec_hk.modifiers_win32()),
            bundle.rec_hk.vk_code,
        )
        .is_ok();
        shared.record_hotkey_ok.store(rec_ok, Ordering::Release);
        if !rec_ok {
            diag::log_warn(
                "hotkey",
                &format!(
                    "Record hotkey conflict: {} could not be registered",
                    bundle.rec_hk.display_string()
                ),
            );
        }
    } else {
        shared.record_hotkey_ok.store(true, Ordering::Release);
    }

    if bundle.enable_bookmark {
        let bm_ok = RegisterHotKey(
            hwnd,
            HOTKEY_ID_BOOKMARK,
            HOT_KEY_MODIFIERS(bundle.bookmark_hk.modifiers_win32()),
            bundle.bookmark_hk.vk_code,
        )
        .is_ok();
        shared.bookmark_hotkey_ok.store(bm_ok, Ordering::Release);
        if !bm_ok {
            diag::log_warn(
                "hotkey",
                &format!(
                    "Bookmark hotkey conflict: {} could not be registered",
                    bundle.bookmark_hk.display_string()
                ),
            );
        }
    } else {
        shared.bookmark_hotkey_ok.store(true, Ordering::Release);
    }

    HK_GAMEPAD.with(|cell| {
        if let Ok(mut gp) = cell.try_borrow_mut() {
            gp.configure(bundle.enable_gamepad, bundle.gamepad_btn1, bundle.gamepad_btn2);
        }
    });
    set_raw_gamepad_registration(hwnd, bundle.enable_gamepad);
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_HOTKEY_RECONFIG => {
            if wparam.0 == 1 {
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_QUICK_SAVE);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_RECORD);
                let _ = UnregisterHotKey(hwnd, HOTKEY_ID_BOOKMARK);
                set_raw_gamepad_registration(hwnd, false);
            } else {
                HK_SHARED.with(|cell| {
                    if let Ok(g) = cell.try_borrow() {
                        if let Some(ref shared) = *g {
                            apply_hotkeys_on_listener(hwnd, shared);
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_HOTKEY_STOP => {
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID_SAVE);
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID_QUICK_SAVE);
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID_RECORD);
            let _ = UnregisterHotKey(hwnd, HOTKEY_ID_BOOKMARK);
            set_raw_gamepad_registration(hwnd, false);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_INPUT => {
            let shared_opt = HK_SHARED.with(|cell| cell.try_borrow().ok().and_then(|g| g.clone()));
            if let Some(shared) = shared_opt {
                handle_raw_gamepad_input(lparam, &shared);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            let shared_opt = HK_SHARED.with(|cell| cell.try_borrow().ok().and_then(|g| g.clone()));
            if let Some(shared) = shared_opt {
                if id == HOTKEY_ID_SAVE {
                    trigger_fast_snapshot_save(&shared, None);
                } else if id == HOTKEY_ID_QUICK_SAVE {
                    let qs_sec = shared
                        .save_target
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|t| t.quick_save_duration_sec));
                    trigger_fast_snapshot_save(&shared, qs_sec);
                } else if id == HOTKEY_ID_RECORD && shared.daemon_hwnd != 0 {
                    let _ = PostMessageW(
                        HWND(shared.daemon_hwnd as *mut _),
                        WM_TOGGLE_RECORD_IPC,
                        WPARAM(0),
                        LPARAM(0),
                    );
                } else if id == HOTKEY_ID_BOOKMARK && shared.daemon_hwnd != 0 {
                    let _ = PostMessageW(
                        HWND(shared.daemon_hwnd as *mut _),
                        WM_ADD_BOOKMARK_IPC,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }))
    .unwrap_or(LRESULT(0))
}

/// RAII guard guaranteeing `WM_SAVE_FINISHED` is always posted to the daemon window even if a
/// saver thread unwinds unexpectedly, preventing `is_saving` from remaining permanently stuck.
struct SaveFinishNotifyGuard {
    daemon_hwnd: usize,
    notified: bool,
}

impl SaveFinishNotifyGuard {
    fn new(daemon_hwnd: usize) -> Self {
        Self {
            daemon_hwnd,
            notified: false,
        }
    }

    fn notify_now(&mut self) {
        if !self.notified {
            self.notified = true;
            if self.daemon_hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(
                        HWND(self.daemon_hwnd as *mut _),
                        WM_SAVE_FINISHED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

impl Drop for SaveFinishNotifyGuard {
    fn drop(&mut self) {
        self.notify_now();
    }
}

/// Instant snapshot trigger safe to invoke directly from the dedicated hotkey thread
/// (never blocked by Explorer shell IPC or tray context menus on the daemon UI thread).
/// `override_duration_sec` supports secondary Quick Save hotkeys (e.g. last 30s) with zero extra RAM.
fn trigger_fast_snapshot_save(shared: &Arc<HotkeyShared>, override_duration_sec: Option<u32>) {
    let save_started = Instant::now();
    let fg_hwnd = app_detect::capture_foreground_hwnd();

    if shared.is_reloading.load(Ordering::Acquire) {
        return;
    }
    if shared
        .is_saving
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let target_opt = shared.save_target.lock().ok().and_then(|g| g.clone());
    let Some(target) = target_opt else {
        shared.is_saving.store(false, Ordering::Release);
        return;
    };

    let target_dur_sec = override_duration_sec
        .map(|s| s.clamp(5, target.replay_duration_sec))
        .unwrap_or(target.replay_duration_sec);

    let snap_res = match target.ring.lock() {
        Ok(rb) => rb
            .snapshot(target_dur_sec)
            .ok_or_else(|| i18n::strings(target.lang).err_no_keyframe.to_string()),
        Err(_) => Err("Ring buffer lock poisoned".to_string()),
    };

    let snap = match snap_res {
        Ok(s) => s,
        Err(msg) => {
            if let Ok(mut mb) = shared.save_mailbox.lock() {
                *mb = Some(SaveOutcome::Err {
                    msg,
                    is_manual: false,
                });
            }
            unsafe {
                let _ = PostMessageW(
                    HWND(shared.daemon_hwnd as *mut _),
                    WM_SAVE_FINISHED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            return;
        }
    };

    let snap_ms = save_started.elapsed().as_secs_f64() * 1000.0;
    let frame_cnt = snap.video.len();
    let dur_sec = compute_snapshot_duration_sec(&snap);
    let fixed_window_app = if target.capture_target == CaptureTargetMode::Window {
        target
            .fixed_window_app_slot
            .lock()
            .ok()
            .and_then(|g| g.clone())
    } else {
        None
    };
    let active_codec = target
        .pipeline_info
        .lock()
        .ok()
        .map(|p| p.codec_label.clone())
        .filter(|c| !c.is_empty())
        .unwrap_or(target.codec_fallback_name);

    let mailbox = shared.save_mailbox.clone();
    let daemon_hwnd = shared.daemon_hwnd;
    let out_dir = target.output_dir;
    let prefix = target.filename_prefix;
    let organize_by_app = target.organize_by_app;
    let faststart = target.mp4_faststart;
    let lang = target.lang;

    // Drain any prior completed worker handle before locking save_worker across spawn so
    // `handle_save_finished()` always observes the active JoinHandle once WM_SAVE_FINISHED arrives.
    if let Some(prev) = shared
        .save_worker
        .lock()
        .ok()
        .and_then(|mut sw| sw.take())
    {
        let _ = prev.join();
    }

    let mut sw_guard = shared.save_worker.lock().ok();
    let worker = thread::Builder::new()
        .name("mp4_saver".to_string())
        .spawn(move || {
            let mut finish_guard = SaveFinishNotifyGuard::new(daemon_hwnd);
            diag::log_info(
                "save",
                &format!(
                    "Hotkey snapshot captured in {:.2}ms ({} video frames)",
                    snap_ms, frame_cnt
                ),
            );
            let app_name = fixed_window_app
                .unwrap_or_else(|| app_detect::detect_app_name_for_raw_hwnd(fg_hwnd));
            let sub = if organize_by_app {
                Some(app_name.as_str())
            } else {
                None
            };
            let outcome = match save_snapshot_to_mp4(
                &snap,
                &out_dir,
                &prefix,
                sub,
                faststart,
                lang,
            ) {
                Ok(path) => {
                    let size_mb = fs::metadata(&path)
                        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
                        .unwrap_or(0.0);
                    SaveOutcome::Ok {
                        path,
                        app_name,
                        dur_sec,
                        size_mb,
                        elapsed_ms: save_started.elapsed().as_millis() as u64,
                        codec_name: active_codec,
                        is_manual: false,
                    }
                }
                Err(msg) => SaveOutcome::Err {
                    msg,
                    is_manual: false,
                },
            };
            if let Ok(mut mb) = mailbox.lock() {
                *mb = Some(outcome);
            }
            finish_guard.notify_now();
        })
        .ok();

    if let Some(h) = worker {
        if let Some(ref mut sw) = sw_guard {
            **sw = Some(h);
        }
    } else {
        drop(sw_guard);
        shared.is_saving.store(false, Ordering::Release);
    }
}

struct DaemonState {
    hwnd: HWND,
    wm_taskbar_created: u32,
    /// Saved user base config (`config.toml`), never overwritten by temporary per-app profiles.
    base_cfg: AppConfig,
    /// Effective active runtime config (`base_cfg`, or `base_cfg` with an active `AppProfile` applied).
    cfg: AppConfig,
    active_profile_idx: Option<usize>,
    pending_profile_idx: Option<usize>,
    pending_profile_ticks: u8,
    telemetry: Option<Arc<SharedTelemetry>>,
    engine: Option<ReplayEngine>,
    live_rec: Option<LiveRecordingHandle>,
    rec_pill: Option<LiveRecPillHandle>,
    icon_active: HICON,
    icon_pause: HICON,
    icon_live_rec: HICON,
    tray_icon_added: bool,
    wts_registered: bool,
    auto_paused_for_lock: bool,
    auto_paused_for_suspend: bool,
    auto_paused_for_battery: bool,
    auto_paused_for_privacy: bool,
    privacy_manual_override_exe: Option<String>,
    save_hotkey_ok: bool,
    quick_save_hotkey_ok: bool,
    record_hotkey_ok: bool,
    bookmark_hotkey_ok: bool,
    bookmark_seq: u32,
    is_saving: Arc<AtomicBool>,
    is_reloading: Arc<AtomicBool>,
    pending_reload: bool,
    is_selecting_region: bool,
    hotkey_shared: Arc<HotkeyShared>,
    hotkey_thread: Option<HotkeyThread>,
    reload_worker: Option<JoinHandle<()>>,
    save_mailbox: Arc<Mutex<Option<SaveOutcome>>>,
    reload_mailbox: Arc<Mutex<Option<EngineReloadOutcome>>>,
    region_mailbox: Arc<Mutex<Option<Option<SelectedRegion>>>>,
    last_saved: String,
    last_status_msg: String,
    last_tray_tip: String,
    last_tray_icon_raw: isize,
    last_click_open: Instant,
    last_auto_reinit: Option<Instant>,
    timer_ticks: u64,
}

thread_local! {
    static STATE: RefCell<Option<DaemonState>> = const { RefCell::new(None) };
}

pub fn notify_daemon_reload() -> bool {
    post_to_daemon(WM_RELOAD_CONFIG)
}

#[allow(dead_code)]
pub fn notify_daemon_save() -> bool {
    post_to_daemon(WM_SAVE_REPLAY_IPC)
}

pub fn notify_daemon_test_overlay() -> bool {
    post_to_daemon(WM_TEST_OVERLAY_IPC)
}

pub fn notify_daemon_redetect() -> bool {
    post_to_daemon(WM_REDETECT_DEVICES_IPC)
}

pub fn notify_daemon_toggle_pause() -> bool {
    post_to_daemon(WM_TOGGLE_PAUSE_IPC)
}

pub fn notify_daemon_toggle_record() -> bool {
    post_to_daemon(WM_TOGGLE_RECORD_IPC)
}

pub fn notify_daemon_ensure_tray() -> bool {
    post_to_daemon(WM_ENSURE_TRAY_ICON)
}

pub fn notify_daemon_refresh_telemetry() -> bool {
    post_to_daemon(WM_REFRESH_TELEMETRY)
}

pub fn is_daemon_running() -> bool {
    unsafe {
        let cls = to_wide(DAEMON_CLASS_NAME);
        FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null())
            .map(|h| !h.0.is_null())
            .unwrap_or(false)
    }
}

/// Detect whether the Settings UI process is open via its named single-instance mutex
/// (immune to window title collisions or minimized state).
pub fn is_settings_window_open() -> bool {
    unsafe {
        let name = to_wide(SETTINGS_UI_MUTEX_NAME);
        match OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) {
            Ok(h) => {
                let _ = CloseHandle(h);
                true
            }
            Err(_) => false,
        }
    }
}

fn post_to_daemon(msg: u32) -> bool {
    unsafe {
        let cls = to_wide(DAEMON_CLASS_NAME);
        if let Ok(hwnd) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                return PostMessageW(hwnd, msg, WPARAM(0), LPARAM(0)).is_ok();
            }
        }
        false
    }
}

pub fn run_daemon() {
    diag::install_panic_hook();
    crate::rt_prio::ensure_process_power_throttling_disabled();

    unsafe {
        let mutex_name = to_wide("Local\\ReplayRS_Daemon_SingleInstance");
        let mutex_handle = CreateMutexW(None, true, PCWSTR(mutex_name.as_ptr()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = mutex_handle {
                let _ = CloseHandle(h);
            }
            let _ = notify_daemon_ensure_tray();
            spawn_settings_ui();
            return;
        }
        let _mutex = mutex_handle;

        let elevated = crate::compat::is_current_process_elevated();
        diag::log_info(
            "daemon",
            &format!("Starting ReplayRS daemon (elevated={})", elevated),
        );

        let hinstance = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(DAEMON_CLASS_NAME);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            Default::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(to_wide("ReplayRS_Daemon").as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                diag::log_error("daemon", &format!("CreateWindowExW failed: {}", e));
                return;
            }
        };

        let wm_taskbar_created = RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr()));
        for allowed_msg in [
            wm_taskbar_created,
            WM_ENSURE_TRAY_ICON,
            WM_RELOAD_CONFIG,
            WM_SAVE_REPLAY_IPC,
            WM_TEST_OVERLAY_IPC,
            WM_TOGGLE_RECORD_IPC,
            WM_REDETECT_DEVICES_IPC,
            WM_TOGGLE_PAUSE_IPC,
            WM_REFRESH_TELEMETRY,
            WM_ADD_BOOKMARK_IPC,
        ] {
            if allowed_msg != 0 {
                let _ = ChangeWindowMessageFilterEx(hwnd, allowed_msg, MSGFLT_ALLOW, None);
            }
        }

        let wts_registered = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok();
        if wts_registered {
            diag::log_info("daemon", "Registered WTS session lock/unlock notifications on top-level daemon HWND");
        }

        let (icon_active, icon_pause, icon_live_rec) = build_dpi_tray_icons();
        let telemetry = SharedTelemetry::create_or_open().map(Arc::new);

        let cfg = config::load_config();
        config::sync_autostart_migration_if_needed(cfg.auto_start_windows);
        apply_process_priority(cfg.process_priority);
        let start_msg = i18n::strings(cfg.resolved_lang()).status_starting.to_string();
        let is_saving = Arc::new(AtomicBool::new(false));
        let is_reloading = Arc::new(AtomicBool::new(false));
        let save_mailbox = Arc::new(Mutex::new(None));
        let hotkey_shared = Arc::new(HotkeyShared {
            daemon_hwnd: hwnd.0 as usize,
            save_hotkey_ok: AtomicBool::new(true),
            quick_save_hotkey_ok: AtomicBool::new(true),
            record_hotkey_ok: AtomicBool::new(true),
            bookmark_hotkey_ok: AtomicBool::new(true),
            is_saving: is_saving.clone(),
            is_reloading: is_reloading.clone(),
            hotkey_cfg: Mutex::new(HotkeyConfigBundle {
                save_hk: cfg.save_hotkey.clone(),
                enable_quick_save: cfg.enable_quick_save_hotkey,
                quick_save_hk: cfg.quick_save_hotkey.clone(),
                enable_rec: cfg.enable_record_hotkey,
                rec_hk: cfg.record_hotkey.clone(),
                enable_bookmark: cfg.enable_bookmark_hotkey,
                bookmark_hk: cfg.bookmark_hotkey.clone(),
                enable_gamepad: cfg.enable_gamepad_hotkey,
                gamepad_btn1: cfg.gamepad_save_btn1,
                gamepad_btn2: cfg.gamepad_save_btn2,
            }),
            save_target: Mutex::new(None),
            save_mailbox: save_mailbox.clone(),
            save_worker: Mutex::new(None),
        });
        let hotkey_thread = HotkeyThread::start(hotkey_shared.clone());
        let mut state = DaemonState {
            hwnd,
            wm_taskbar_created,
            base_cfg: cfg.clone(),
            cfg,
            active_profile_idx: None,
            pending_profile_idx: None,
            pending_profile_ticks: 0,
            telemetry,
            engine: None,
            live_rec: None,
            rec_pill: None,
            icon_active,
            icon_pause,
            icon_live_rec,
            tray_icon_added: false,
            wts_registered,
            auto_paused_for_lock: false,
            auto_paused_for_suspend: false,
            auto_paused_for_battery: false,
            auto_paused_for_privacy: false,
            privacy_manual_override_exe: None,
            save_hotkey_ok: true,
            quick_save_hotkey_ok: true,
            record_hotkey_ok: true,
            bookmark_hotkey_ok: true,
            bookmark_seq: 0,
            is_saving,
            is_reloading,
            pending_reload: false,
            is_selecting_region: false,
            hotkey_shared,
            hotkey_thread,
            reload_worker: None,
            save_mailbox,
            reload_mailbox: Arc::new(Mutex::new(None)),
            region_mailbox: Arc::new(Mutex::new(None)),
            last_saved: String::new(),
            last_status_msg: start_msg,
            last_tray_tip: String::new(),
            last_tray_icon_raw: 0,
            last_click_open: Instant::now() - Duration::from_secs(5),
            last_auto_reinit: None,
            timer_ticks: 0,
        };

        // Add tray icon immediately (with startup retry timer if Explorer shell is still booting)
        ensure_tray_icon_added(&mut state);
        if !state.tray_icon_added {
            let _ = SetTimer(hwnd, TIMER_ID_TRAY_RETRY, 1500, None);
        }

        start_engine_sync(&mut state);
        if state.cfg.auto_pause_on_battery && is_on_battery_power() {
            if let Some(ref eng) = state.engine {
                if !eng.is_paused() {
                    eng.set_paused(true);
                    state.auto_paused_for_battery = true;
                    state.last_status_msg = i18n::strings(state.cfg.resolved_lang())
                        .status_paused
                        .to_string();
                    diag::log_info("power", "Started on DC battery with auto_pause_on_battery=true; paused buffer");
                }
            }
        }
        sync_hotkey_save_target(&state);
        register_hotkeys(&mut state);
        sync_tray_icon(&mut state);
        publish_telemetry(&state);

        let _ = SetTimer(hwnd, TIMER_ID_STATUS, 1000, None);

        STATE.with(|s| *s.borrow_mut() = Some(state));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, TIMER_ID_STATUS);
        let _ = KillTimer(hwnd, TIMER_ID_TRAY_RETRY);

        shutdown_daemon_state();
        let _ = DestroyWindow(hwnd);
    }
}

unsafe fn shutdown_daemon_state() {
    STATE.with(|s| {
        if let Ok(mut guard) = s.try_borrow_mut() {
            if let Some(mut st) = guard.take() {
                diag::log_info("daemon", "Shutting down ReplayRS daemon cleanly");
                if st.wts_registered {
                    let _ = WTSUnRegisterSessionNotification(st.hwnd);
                    st.wts_registered = false;
                }
                if let Some(ht) = st.hotkey_thread.take() {
                    ht.stop();
                }
                let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_SAVE);
                let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_QUICK_SAVE);
                let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_RECORD);
                let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_BOOKMARK);
                remove_tray_icon(st.hwnd);

                if let Some(pill) = st.rec_pill.take() {
                    pill.stop();
                }
                if let Some(rec) = st.live_rec.take() {
                    let _ = rec.stop();
                }
                if let Ok(mut sw) = st.hotkey_shared.save_worker.lock() {
                    if let Some(h) = sw.take() {
                        let _ = h.join();
                    }
                }
                if let Some(h) = st.reload_worker.take() {
                    let _ = h.join();
                }
                // Stop any newly created ReplayEngine sitting unconsumed in `reload_mailbox`
                // if shutdown arrived mid-reload, so capture/encoder/audio threads exit cleanly.
                if let Ok(mut mb) = st.reload_mailbox.lock() {
                    if let Some(outcome) = mb.take() {
                        if let Ok(eng) = outcome.result {
                            eng.stop();
                        }
                    }
                }
                if let Some(eng) = st.engine.take() {
                    eng.stop();
                }
                if let Some(ref shm) = st.telemetry {
                    shm.write_snapshot(&TelemetrySnapshot::default());
                }
                let _ = DestroyIcon(st.icon_active);
                let _ = DestroyIcon(st.icon_pause);
                let _ = DestroyIcon(st.icon_live_rec);
            }
        }
    });
}

fn query_tray_icon_pixel_size() -> i32 {
    unsafe {
        // Query live taskbar monitor DPI via Shell_TrayWnd first (reflects runtime DPI/monitor changes),
        // falling back to GetDpiForSystem() if taskbar window is temporarily absent during Explorer restart.
        let tray_dpi = FindWindowW(PCWSTR(to_wide("Shell_TrayWnd").as_ptr()), PCWSTR::null())
            .ok()
            .filter(|h| !h.0.is_null())
            .map(|h| GetDpiForWindow(h))
            .unwrap_or(0);
        let dpi = if tray_dpi >= 96 {
            tray_dpi
        } else {
            GetDpiForSystem()
        };
        let sz = if dpi >= 96 {
            GetSystemMetricsForDpi(SM_CXSMICON, dpi)
        } else {
            GetSystemMetrics(SM_CXSMICON)
        };
        sz.clamp(16, 64)
    }
}

unsafe fn build_dpi_tray_icons() -> (HICON, HICON, HICON) {
    let sz = query_tray_icon_pixel_size();
    diag::log_info("tray", &format!("Rendering native DPI tray icons at {}x{}px", sz, sz));
    (
        brand_icon::create_hicon_for_size(IconState::Active, sz),
        brand_icon::create_hicon_for_size(IconState::Paused, sz),
        brand_icon::create_hicon_for_size(IconState::LiveRecording, sz),
    )
}

unsafe fn rebuild_tray_icons(st: &mut DaemonState) {
    let (a, p, r) = build_dpi_tray_icons();
    let old_a = std::mem::replace(&mut st.icon_active, a);
    let old_p = std::mem::replace(&mut st.icon_pause, p);
    let old_r = std::mem::replace(&mut st.icon_live_rec, r);
    let _ = DestroyIcon(old_a);
    let _ = DestroyIcon(old_p);
    let _ = DestroyIcon(old_r);
}

fn is_on_battery_power() -> bool {
    let mut sps = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut sps) }.is_ok() {
        sps.ACLineStatus == 0
    } else {
        false
    }
}

fn any_system_auto_pause(st: &DaemonState) -> bool {
    st.auto_paused_for_lock
        || st.auto_paused_for_suspend
        || st.auto_paused_for_battery
        || st.auto_paused_for_privacy
}

/// Pure state-machine transition for `WTS_SESSION_LOCK`:
/// latches `lock` both when actively running AND when already paused by another system cause
/// (e.g. `PBT_APMSUSPEND` arriving before `WTS_SESSION_LOCK` on lid-close), while never disturbing
/// a manual user pause or an active live recording. Returns `true` if the engine should be paused.
fn transition_on_session_lock(
    engine_paused: bool,
    has_live_rec: bool,
    lock: &mut bool,
    suspend: bool,
    battery: bool,
) -> bool {
    if has_live_rec {
        return false;
    }
    let any_sys = *lock || suspend || battery;
    if !engine_paused || any_sys {
        *lock = true;
        return !engine_paused;
    }
    false
}

/// Pure state-machine transition for `PBT_APMRESUME*`:
/// clears `suspend`, re-checks DC battery power if `auto_pause_on_battery` is enabled, and
/// returns `(should_pause, should_resume)` without ever overriding a manual user pause or an
/// active Windows Lock Screen latch.
fn transition_on_system_resume(
    engine_paused: bool,
    has_live_rec: bool,
    auto_pause_on_battery: bool,
    on_battery: bool,
    lock: bool,
    suspend: &mut bool,
    battery: &mut bool,
) -> (bool, bool) {
    let was_susp = *suspend;
    *suspend = false;
    if auto_pause_on_battery && on_battery && !has_live_rec {
        if was_susp || !engine_paused || lock || *battery {
            *battery = true;
            return (!engine_paused, false);
        }
    } else if !on_battery && *battery {
        *battery = false;
        if !lock && engine_paused {
            return (false, true);
        }
    }
    if was_susp && !lock && !*battery {
        return (false, true);
    }
    (false, false)
}

fn format_running_status_msg(st: &DaemonState, eng: &ReplayEngine) -> String {
    let lang = st.cfg.resolved_lang();
    let tr = i18n::strings(lang);
    let pipe_codec = eng.pipeline_info().codec_label;
    let codec_str = if pipe_codec.is_empty() {
        st.cfg.codec.short_name().to_string()
    } else {
        pipe_codec
    };
    format!(
        "{} ({} {}fps {}Mbps)",
        tr.status_running, codec_str, st.cfg.fps, st.cfg.video_bitrate_mbps
    )
}

unsafe fn wnd_proc_inner(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Check dynamic Explorer "TaskbarCreated" broadcast first!
    let is_taskbar_created = STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|g| g.as_ref().map(|st| st.wm_taskbar_created != 0 && msg == st.wm_taskbar_created))
            .unwrap_or(false)
    });
    if is_taskbar_created {
        diag::log_info("tray", "Received TaskbarCreated (Explorer restart); restoring tray icon");
        STATE.with(|s| {
            if let Ok(mut guard) = s.try_borrow_mut() {
                if let Some(st) = guard.as_mut() {
                    rebuild_tray_icons(st);
                    st.tray_icon_added = false;
                    ensure_tray_icon_added(st);
                    if !st.tray_icon_added {
                        let _ = SetTimer(st.hwnd, TIMER_ID_TRAY_RETRY, 1500, None);
                    }
                }
            }
        });
        return LRESULT(0);
    }

    match msg {
        WM_ENSURE_TRAY_ICON => {
            STATE.with(|s| {
                if let Ok(mut guard) = s.try_borrow_mut() {
                    if let Some(st) = guard.as_mut() {
                        force_recreate_tray_icon(st);
                        publish_telemetry(st);
                    }
                }
            });
            LRESULT(0)
        }
        WM_REFRESH_TELEMETRY => {
            STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(st) = guard.as_ref() {
                        publish_telemetry(st);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            STATE.with(|s| {
                if let Ok(mut guard) = s.try_borrow_mut() {
                    if let Some(st) = guard.as_mut() {
                        rebuild_tray_icons(st);
                        sync_tray_icon(st);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            STATE.with(|s| {
                if let Ok(mut guard) = s.try_borrow_mut() {
                    if let Some(st) = guard.as_mut() {
                        let debounced = st
                            .last_auto_reinit
                            .map(|t| t.elapsed() < Duration::from_millis(1500))
                            .unwrap_or(false);
                        if !debounced {
                            st.last_auto_reinit = Some(Instant::now());
                            diag::log_info(
                                "daemon",
                                "WM_DISPLAYCHANGE received; requesting capture re-init",
                            );
                            if let Some(ref eng) = st.engine {
                                eng.request_reinit();
                            }
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE => {
            let ev = wparam.0 as u32;
            if ev == WTS_SESSION_LOCK {
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            if let Some(ref eng) = st.engine {
                                let should_pause = transition_on_session_lock(
                                    eng.is_paused(),
                                    st.live_rec.is_some(),
                                    &mut st.auto_paused_for_lock,
                                    st.auto_paused_for_suspend,
                                    st.auto_paused_for_battery || st.auto_paused_for_privacy,
                                );
                                if should_pause {
                                    eng.set_paused(true);
                                    st.last_status_msg =
                                        i18n::strings(st.cfg.resolved_lang()).status_paused.to_string();
                                    diag::log_info(
                                        "daemon",
                                        "WTS_SESSION_LOCK detected; auto-paused capture & trimmed GPU memory",
                                    );
                                    publish_telemetry(st);
                                    sync_tray_icon(st);
                                }
                            }
                        }
                    }
                });
            } else if ev == WTS_SESSION_UNLOCK {
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            let was_lock_paused = st.auto_paused_for_lock;
                            st.auto_paused_for_lock = false;
                            if was_lock_paused && !any_system_auto_pause(st) {
                                if let Some(ref eng) = st.engine {
                                    eng.set_paused(false);
                                    eng.request_reinit();
                                    st.last_status_msg = format_running_status_msg(st, eng);
                                }
                                diag::log_info(
                                    "daemon",
                                    "WTS_SESSION_UNLOCK detected; resumed capture & requested re-init",
                                );
                                publish_telemetry(st);
                                sync_tray_icon(st);
                            }
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let ev = wparam.0 as u32;
            if ev == PBT_APMSUSPEND {
                // Synchronously finalize any active Hybrid MP4 recording (ms-level zero-copy Soft-Remux!)
                // and pause the capture engine BEFORE Windows enters sleep.
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            if let Some(pill) = st.rec_pill.take() {
                                pill.stop();
                            }
                            if let Some(rec) = st.live_rec.take() {
                                match rec.stop() {
                                    Ok((p, dur)) => {
                                        st.last_saved = p.to_string_lossy().to_string();
                                        diag::log_info(
                                            "power",
                                            &format!(
                                                "Finalized live Hybrid MP4 before sleep: {} ({:.1}s)",
                                                p.display(),
                                                dur
                                            ),
                                        );
                                    }
                                    Err(e) => diag::log_warn(
                                        "power",
                                        &format!("Live recording finalize on sleep failed: {}", e),
                                    ),
                                }
                            }
                            if let Some(ref eng) = st.engine {
                                if !eng.is_paused() {
                                    eng.set_paused(true);
                                    st.auto_paused_for_suspend = true;
                                    st.last_status_msg =
                                        i18n::strings(st.cfg.resolved_lang()).status_paused.to_string();
                                }
                            }
                            diag::log_info("power", "PBT_APMSUSPEND: paused engine & trimmed GPU before sleep");
                            publish_telemetry(st);
                            sync_tray_icon(st);
                        }
                    }
                });
            } else if ev == PBT_APMRESUMEAUTOMATIC || ev == PBT_APMRESUMESUSPEND {
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            let on_bat = st.cfg.auto_pause_on_battery && is_on_battery_power();
                            let eng_paused = st.engine.as_ref().map(|e| e.is_paused()).unwrap_or(true);
                            let (should_pause, should_resume) = transition_on_system_resume(
                                eng_paused,
                                st.live_rec.is_some(),
                                st.cfg.auto_pause_on_battery,
                                on_bat,
                                st.auto_paused_for_lock || st.auto_paused_for_privacy,
                                &mut st.auto_paused_for_suspend,
                                &mut st.auto_paused_for_battery,
                            );
                            if should_pause {
                                if let Some(ref eng) = st.engine {
                                    eng.set_paused(true);
                                }
                                st.last_status_msg =
                                    i18n::strings(st.cfg.resolved_lang()).status_paused.to_string();
                            } else if should_resume && !st.auto_paused_for_privacy {
                                if let Some(ref eng) = st.engine {
                                    eng.set_paused(false);
                                    st.last_status_msg = format_running_status_msg(st, eng);
                                }
                            }
                            let debounced = st
                                .last_auto_reinit
                                .map(|t| t.elapsed() < Duration::from_millis(1500))
                                .unwrap_or(false);
                            if !debounced {
                                st.last_auto_reinit = Some(Instant::now());
                                diag::log_info(
                                    "daemon",
                                    "System wake from sleep detected; requesting capture/audio re-init",
                                );
                                if let Some(ref eng) = st.engine {
                                    eng.request_reinit();
                                }
                            }
                            publish_telemetry(st);
                            sync_tray_icon(st);
                        }
                    }
                });
            } else if ev == PBT_APMPOWERSTATUSCHANGE {
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            if st.cfg.auto_pause_on_battery {
                                let on_bat = is_on_battery_power();
                                if on_bat {
                                    if let Some(ref eng) = st.engine {
                                        if st.live_rec.is_none() {
                                            if !eng.is_paused() {
                                                eng.set_paused(true);
                                                st.auto_paused_for_battery = true;
                                                st.last_status_msg =
                                                    i18n::strings(st.cfg.resolved_lang())
                                                        .status_paused
                                                        .to_string();
                                                diag::log_info(
                                                    "power",
                                                    "Switched to DC battery power; auto-paused replay buffer",
                                                );
                                                publish_telemetry(st);
                                                sync_tray_icon(st);
                                            } else if any_system_auto_pause(st) {
                                                // Latch battery over an existing system auto-pause (e.g. privacy/lock)
                                                // so leaving the other state while still on DC does not resume prematurely.
                                                st.auto_paused_for_battery = true;
                                            }
                                        }
                                    }
                                } else if st.auto_paused_for_battery {
                                    st.auto_paused_for_battery = false;
                                    if !any_system_auto_pause(st) {
                                        if let Some(ref eng) = st.engine {
                                            eng.set_paused(false);
                                            st.last_status_msg = format_running_status_msg(st, eng);
                                        }
                                        diag::log_info(
                                            "power",
                                            "AC power restored; auto-resumed replay buffer",
                                        );
                                        publish_telemetry(st);
                                        sync_tray_icon(st);
                                    }
                                }
                            }
                        }
                    }
                });
            }
            LRESULT(1)
        }
        WM_HOTKEY => {
            let id = wparam.0 as i32;
            if id == HOTKEY_ID_SAVE {
                begin_async_save_replay();
            } else if id == HOTKEY_ID_QUICK_SAVE {
                let shared_opt = STATE.with(|s| {
                    s.try_borrow().ok().and_then(|g| {
                        g.as_ref()
                            .map(|st| (st.hotkey_shared.clone(), st.cfg.quick_save_duration_sec))
                    })
                });
                if let Some((shared, sec)) = shared_opt {
                    trigger_fast_snapshot_save(&shared, Some(sec));
                }
            } else if id == HOTKEY_ID_RECORD {
                toggle_live_recording();
            } else if id == HOTKEY_ID_BOOKMARK {
                handle_add_bookmark();
            }
            LRESULT(0)
        }
        WM_RELOAD_CONFIG => {
            handle_reload_config_ipc();
            LRESULT(0)
        }
        WM_ENGINE_READY => {
            handle_engine_ready();
            LRESULT(0)
        }
        WM_REDETECT_DEVICES_IPC => {
            diag::log_info("daemon", "Manual audio/monitor redetect requested from Settings UI");
            STATE.with(|s| {
                if let Ok(guard) = s.try_borrow() {
                    if let Some(st) = guard.as_ref() {
                        if let Some(ref eng) = st.engine {
                            eng.request_reinit();
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_TOGGLE_PAUSE_IPC => {
            toggle_pause_state();
            LRESULT(0)
        }
        WM_SAVE_REPLAY_IPC => {
            begin_async_save_replay();
            LRESULT(0)
        }
        WM_TOGGLE_RECORD_IPC => {
            toggle_live_recording();
            LRESULT(0)
        }
        WM_ADD_BOOKMARK_IPC => {
            handle_add_bookmark();
            LRESULT(0)
        }
        WM_TEST_OVERLAY_IPC => {
            let info = STATE.with(|s| {
                s.try_borrow().ok().and_then(|g| {
                    g.as_ref().map(|st| {
                        (
                            st.cfg.monitor_index,
                            st.cfg.overlay_corner,
                            st.cfg.overlay_duration_ms,
                            st.cfg.exclude_from_capture,
                            st.cfg.resolved_lang(),
                            st.cfg.codec.short_name().to_string(),
                            st.cfg.replay_duration_sec,
                        )
                    })
                })
            });
            if let Some((mon, corner, dur_ms, exclude, lang, codec, sec)) = info {
                let tr = i18n::strings(lang);
                overlay::show_overlay_notification(
                    mon,
                    corner,
                    dur_ms,
                    exclude,
                    lang,
                    OverlayTone::Success,
                    tr.ov_title_replay_saved.to_string(),
                    format!("{}{}  •  {}  •  {}", sec, tr.unit_sec, tr.ov_preview_label, codec),
                );
            }
            LRESULT(0)
        }
        WM_SAVE_FINISHED => {
            handle_save_finished();
            LRESULT(0)
        }
        WM_REGION_SELECTED => {
            handle_region_selected();
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID_TRAY_RETRY {
                STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            if !st.tray_icon_added {
                                ensure_tray_icon_added(st);
                            }
                            if st.tray_icon_added {
                                let _ = KillTimer(st.hwnd, TIMER_ID_TRAY_RETRY);
                            }
                        }
                    }
                });
            } else if wparam.0 == TIMER_ID_STATUS {
                let (privacy_sound, profile_sound, pending_profile_reload) = STATE.with(|s| {
                    if let Ok(mut guard) = s.try_borrow_mut() {
                        if let Some(st) = guard.as_mut() {
                            st.timer_ticks = st.timer_ticks.wrapping_add(1);
                            let need_fg = st.cfg.privacy_auto_pause
                                || st.base_cfg.app_profiles.iter().any(|p| p.enabled);
                            let fg_exe = if need_fg {
                                app_detect::query_hwnd_exe_stem(GetForegroundWindow())
                            } else {
                                String::new()
                            };
                            let priv_ev = evaluate_privacy_auto_pause(st, &fg_exe);
                            let priv_snd = priv_ev
                                .map(|ev| SoundPlaybackSnapshot::from_config(&st.cfg, ev));
                            let (profile_changed, profile_switch) =
                                evaluate_app_profiles(st, &fg_exe);
                            let prof_snd = if profile_changed {
                                Some(SoundPlaybackSnapshot::from_config(
                                    &st.cfg,
                                    SoundEvent::ProfileSwitch,
                                ))
                            } else {
                                None
                            };
                            if is_settings_window_open() {
                                publish_telemetry(st);
                            }
                            let rec_active = st.live_rec.is_some();
                            if rec_active || !st.tray_icon_added || (st.timer_ticks % 5 == 0) {
                                let verify_rect = st.timer_ticks % 30 == 0;
                                sync_tray_icon_checked(st, verify_rect);
                            }
                            return (priv_snd, prof_snd, profile_switch);
                        }
                    }
                    (None, None, None)
                });
                if let Some(snd) = privacy_sound.filter(|s| s.will_play()) {
                    sound::play_snapshot(snd);
                } else if let Some(snd) = profile_sound.filter(|s| s.will_play()) {
                    sound::play_snapshot(snd);
                }
                if let Some((eff_cfg, toast)) = pending_profile_reload {
                    begin_async_reload_inner(Some(eff_cfg), toast, true);
                }
            }
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                let monitors = enumerate_monitors();
                let windows: Vec<WindowInfo> = enumerate_capturable_windows()
                    .into_iter()
                    .take(32)
                    .collect();

                let menu_params = STATE.with(|s| {
                    s.try_borrow().ok().and_then(|g| {
                        g.as_ref().map(|st| {
                            let paused = st.engine.as_ref().map(|e| e.is_paused()).unwrap_or(true);
                            let rec_elapsed = st.live_rec.as_ref().map(|r| r.started_at.elapsed().as_secs());
                            let rec_hk = if st.cfg.enable_record_hotkey {
                                Some(st.cfg.record_hotkey.display_string())
                            } else {
                                None
                            };
                            let has_last = !st.last_saved.is_empty() && PathBuf::from(&st.last_saved).exists();
                            (
                                st.hwnd,
                                st.cfg.save_hotkey.display_string(),
                                rec_hk,
                                rec_elapsed,
                                paused,
                                st.is_saving.load(Ordering::Acquire)
                                    || st.is_reloading.load(Ordering::Acquire),
                                st.is_selecting_region,
                                has_last,
                                st.cfg.clone(),
                            )
                        })
                    })
                });

                if let Some((
                    h,
                    save_hk,
                    rec_hk,
                    rec_elapsed,
                    paused,
                    busy,
                    selecting_region,
                    has_last,
                    cfg_snap,
                )) = menu_params
                {
                    let cmd = show_context_menu_sync(
                        h,
                        &save_hk,
                        rec_hk.as_deref(),
                        rec_elapsed,
                        paused,
                        busy,
                        selecting_region,
                        has_last,
                        &cfg_snap,
                        &monitors,
                        &windows,
                    );
                    dispatch_menu_command(cmd, &monitors, &windows);
                }
            } else if ev == WM_LBUTTONUP {
                // Single left-click opens or focuses Settings UI (debounced 450ms against double-click)
                let should_open = STATE.with(|s| {
                    s.try_borrow_mut()
                        .ok()
                        .and_then(|mut g| {
                            g.as_mut().map(|st| {
                                if st.last_click_open.elapsed() >= Duration::from_millis(450) {
                                    st.last_click_open = Instant::now();
                                    true
                                } else {
                                    false
                                }
                            })
                        })
                        .unwrap_or(true)
                });
                if should_open {
                    spawn_settings_ui();
                }
            }
            LRESULT(0)
        }
        WM_QUERYENDSESSION => LRESULT(1),
        WM_ENDSESSION => {
            if wparam.0 != 0 {
                // Synchronously finalize active MP4s & engine BEFORE returning to Windows shutdown
                shutdown_daemon_state();
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wnd_proc_inner(hwnd, msg, wparam, lparam)
    }))
    .unwrap_or(LRESULT(0))
}

#[allow(clippy::too_many_arguments)]
unsafe fn show_context_menu_sync(
    hwnd: HWND,
    save_hk: &str,
    rec_hk: Option<&str>,
    rec_elapsed: Option<u64>,
    paused: bool,
    busy: bool,
    selecting_region: bool,
    has_last_saved: bool,
    cfg: &AppConfig,
    monitors: &[MonitorInfo],
    windows: &[WindowInfo],
) -> u32 {
    let Ok(menu) = CreatePopupMenu() else {
        return 0;
    };

    let lang = cfg.resolved_lang();
    let tr = i18n::strings(lang);

    let save_lbl = if busy {
        tr.tray_busy.to_string()
    } else {
        i18n::fmt_tray_save(lang, save_hk)
    };

    let rec_lbl = match (rec_elapsed, rec_hk) {
        (Some(secs), _) => i18n::fmt_tray_stop_rec(lang, secs),
        (None, Some(hk)) => i18n::fmt_tray_start_rec_hk(lang, hk),
        (None, None) => tr.tray_start_rec.to_string(),
    };

    let save_flags = if busy { MF_STRING | MF_GRAYED } else { MF_STRING };
    let _ = AppendMenuW(
        menu,
        save_flags,
        CMD_SAVE_REPLAY as usize,
        PCWSTR(to_wide(&save_lbl).as_ptr()),
    );

    let rec_flags = if rec_elapsed.is_some() {
        MF_STRING | MF_CHECKED
    } else if busy {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        menu,
        rec_flags,
        CMD_TOGGLE_RECORD as usize,
        PCWSTR(to_wide(&rec_lbl).as_ptr()),
    );

    // Preserved user preference: checkmark = paused ONLY
    let pause_flags = if rec_elapsed.is_some() || busy {
        MF_STRING | MF_GRAYED
    } else if paused {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        menu,
        pause_flags,
        CMD_TOGGLE_PAUSE as usize,
        PCWSTR(to_wide(tr.tray_pause_buffer).as_ptr()),
    );

    let bm_flags = if paused || busy {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    let bm_lbl = if cfg.enable_bookmark_hotkey {
        format!(
            "{} ({})",
            tr.tray_add_bookmark,
            cfg.bookmark_hotkey.display_string()
        )
    } else {
        tr.tray_add_bookmark.to_string()
    };
    let _ = AppendMenuW(
        menu,
        bm_flags,
        CMD_ADD_BOOKMARK as usize,
        PCWSTR(to_wide(&bm_lbl).as_ptr()),
    );

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    if let Ok(target_sub) = CreatePopupMenu() {
        for (i, m) in monitors.iter().enumerate() {
            let lbl = i18n::fmt_monitor_full(lang, i + 1, m.width, m.height);
            let mut flags = MF_STRING;
            if cfg.capture_target == CaptureTargetMode::Monitor && cfg.monitor_index == m.index {
                flags |= MF_CHECKED;
            }
            if busy {
                flags |= MF_GRAYED;
            }
            let _ = AppendMenuW(
                target_sub,
                flags,
                (CMD_TARGET_MON_BASE as usize) + i,
                PCWSTR(to_wide(&lbl).as_ptr()),
            );
        }

        let reg_lbl = if cfg.capture_target == CaptureTargetMode::Region {
            format!("{} ({}×{})", tr.tray_drag_region, cfg.region_width, cfg.region_height)
        } else {
            tr.tray_drag_region.to_string()
        };
        let mut reg_flags = MF_STRING;
        if cfg.capture_target == CaptureTargetMode::Region {
            reg_flags |= MF_CHECKED;
        }
        if busy || selecting_region {
            reg_flags |= MF_GRAYED;
        }
        let _ = AppendMenuW(
            target_sub,
            reg_flags,
            CMD_TARGET_SELECT_REGION as usize,
            PCWSTR(to_wide(&reg_lbl).as_ptr()),
        );

        let _ = AppendMenuW(target_sub, MF_SEPARATOR, 0, PCWSTR::null());

        if windows.is_empty() {
            let _ = AppendMenuW(
                target_sub,
                MF_STRING | MF_GRAYED,
                0,
                PCWSTR(to_wide(tr.tray_no_windows).as_ptr()),
            );
        } else {
            for (i, w) in windows.iter().enumerate() {
                let lbl = i18n::fmt_window_item(lang, &w.menu_label());
                let is_cur = cfg.capture_target == CaptureTargetMode::Window
                    && matches_target_window(cfg, w);
                let mut flags = MF_STRING;
                if is_cur {
                    flags |= MF_CHECKED;
                }
                if busy {
                    flags |= MF_GRAYED;
                }
                let _ = AppendMenuW(
                    target_sub,
                    flags,
                    (CMD_TARGET_WIN_BASE as usize) + i,
                    PCWSTR(to_wide(&lbl).as_ptr()),
                );
            }
        }

        let target_title = i18n::fmt_tray_target_menu(lang, &target_short_summary(cfg, lang));
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            target_sub.0 as usize,
            PCWSTR(to_wide(&target_title).as_ptr()),
        );
    }

    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let last_flags = if has_last_saved {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    let _ = AppendMenuW(
        menu,
        last_flags,
        CMD_OPEN_LAST_SAVED as usize,
        PCWSTR(to_wide(tr.tray_open_last).as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_OPEN_FOLDER as usize,
        PCWSTR(to_wide(tr.tray_open_folder).as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_OPEN_SETTINGS as usize,
        PCWSTR(to_wide(tr.tray_settings).as_ptr()),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_EXIT as usize,
        PCWSTR(to_wide(tr.tray_exit).as_ptr()),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let chosen = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    chosen.0 as u32
}

unsafe fn dispatch_menu_command(cmd: u32, monitors: &[MonitorInfo], windows: &[WindowInfo]) {
    if cmd >= CMD_TARGET_MON_BASE && cmd < CMD_TARGET_MON_BASE + (monitors.len() as u32) {
        let idx = (cmd - CMD_TARGET_MON_BASE) as usize;
        if let Some(m) = monitors.get(idx) {
            let mut new_cfg = config::load_config();
            new_cfg.capture_target = CaptureTargetMode::Monitor;
            new_cfg.monitor_index = m.index;
            new_cfg.sanitize();
            let lang = new_cfg.resolved_lang();
            let _ = config::save_config(&new_cfg);
            begin_async_reload(
                Some(new_cfg),
                Some(i18n::fmt_monitor_full(lang, m.index + 1, m.width, m.height)),
            );
        }
        return;
    }

    if cmd >= CMD_TARGET_WIN_BASE && cmd < CMD_TARGET_WIN_BASE + (windows.len() as u32) {
        let idx = (cmd - CMD_TARGET_WIN_BASE) as usize;
        if let Some(w) = windows.get(idx) {
            let mut new_cfg = config::load_config();
            new_cfg.capture_target = CaptureTargetMode::Window;
            new_cfg.target_window_hwnd = w.hwnd;
            new_cfg.target_window_exe = w.exe_stem.clone();
            new_cfg.target_window_title = w.title.clone();
            new_cfg.sanitize();
            let lang = new_cfg.resolved_lang();
            let _ = config::save_config(&new_cfg);
            begin_async_reload(Some(new_cfg), Some(i18n::fmt_window_item(lang, &w.menu_label())));
        }
        return;
    }

    match cmd {
        CMD_TARGET_SELECT_REGION => begin_async_region_select(),
        CMD_SAVE_REPLAY => begin_async_save_replay(),
        CMD_TOGGLE_RECORD => toggle_live_recording(),
        CMD_TOGGLE_PAUSE => toggle_pause_state(),
        CMD_ADD_BOOKMARK => handle_add_bookmark(),
        CMD_OPEN_LAST_SAVED => {
            let path = STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.last_saved.clone()))
            });
            if let Some(p) = path {
                if !p.is_empty() && PathBuf::from(&p).exists() {
                    open_path(&p);
                }
            }
        }
        CMD_OPEN_FOLDER => {
            let dir = STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.cfg.output_dir.clone()))
            });
            if let Some(d) = dir {
                open_folder(&d);
            }
        }
        CMD_OPEN_SETTINGS => spawn_settings_ui(),
        CMD_EXIT => PostQuitMessage(0),
        _ => {}
    }
}

unsafe fn toggle_pause_state() {
    let snd_snap = STATE.with(|s| {
        if let Ok(mut guard) = s.try_borrow_mut() {
            if let Some(st) = guard.as_mut() {
                if st.live_rec.is_some() || st.is_reloading.load(Ordering::Acquire) {
                    return None;
                }
                let mut ev_opt = None;
                if let Some(ref eng) = st.engine {
                    let lang = st.cfg.resolved_lang();
                    let tr = i18n::strings(lang);
                    let new_pause = !eng.is_paused();
                    eng.set_paused(new_pause);
                    ev_opt = Some(if new_pause {
                        SoundEvent::Pause
                    } else {
                        SoundEvent::Resume
                    });
                    if !new_pause {
                        // Explicit user resume clears any prior system auto-pause latches
                        st.auto_paused_for_lock = false;
                        st.auto_paused_for_suspend = false;
                        st.auto_paused_for_battery = false;
                        st.auto_paused_for_privacy = false;
                        if st.cfg.privacy_auto_pause {
                            let fg = app_detect::query_hwnd_exe_stem(GetForegroundWindow());
                            if config::matches_privacy_app(&fg, &st.cfg.privacy_auto_pause_apps) {
                                st.privacy_manual_override_exe = Some(fg);
                            }
                        }
                    }
                    st.last_status_msg = if new_pause {
                        tr.status_paused.to_string()
                    } else {
                        format_running_status_msg(st, eng)
                    };
                }
                publish_telemetry(st);
                sync_tray_icon(st);
                return ev_opt.map(|ev| SoundPlaybackSnapshot::from_config(&st.cfg, ev));
            }
        }
        None
    });
    if let Some(snap) = snd_snap {
        sound::play_snapshot(snap);
    }
}

fn apply_process_priority(prio: ProcessPriority) {
    unsafe {
        let cls = match prio {
            ProcessPriority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            ProcessPriority::Normal => NORMAL_PRIORITY_CLASS,
        };
        let _ = SetPriorityClass(GetCurrentProcess(), cls);
    }
}

/// Apply lightweight config changes (language, hotkeys, overlay, sound, output dir, FastStart, priority)
/// immediately WITHOUT restarting the capture engine or clearing the RAM replay buffer!
unsafe fn handle_reload_config_ipc() {
    let new_cfg = config::load_config();
    let need_restart = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return true;
        };
        let Some(st) = guard.as_mut() else {
            return true;
        };
        if st.engine.is_none()
            || st.is_reloading.load(Ordering::Acquire)
            || st.cfg.requires_engine_restart(&new_cfg)
        {
            return true;
        }
        st.base_cfg = new_cfg.clone();
        st.active_profile_idx = None;
        st.pending_profile_idx = None;
        st.pending_profile_ticks = 0;
        let hotkeys_changed = st.cfg.save_hotkey != new_cfg.save_hotkey
            || st.cfg.enable_quick_save_hotkey != new_cfg.enable_quick_save_hotkey
            || st.cfg.quick_save_hotkey != new_cfg.quick_save_hotkey
            || st.cfg.enable_record_hotkey != new_cfg.enable_record_hotkey
            || st.cfg.record_hotkey != new_cfg.record_hotkey
            || st.cfg.enable_bookmark_hotkey != new_cfg.enable_bookmark_hotkey
            || st.cfg.bookmark_hotkey != new_cfg.bookmark_hotkey
            || st.cfg.enable_gamepad_hotkey != new_cfg.enable_gamepad_hotkey
            || st.cfg.gamepad_save_btn1 != new_cfg.gamepad_save_btn1
            || st.cfg.gamepad_save_btn2 != new_cfg.gamepad_save_btn2;
        let prio_changed = st.cfg.process_priority != new_cfg.process_priority;
        let pill_changed = st.cfg.show_live_rec_pill != new_cfg.show_live_rec_pill
            || st.cfg.overlay_corner != new_cfg.overlay_corner
            || st.cfg.exclude_from_capture != new_cfg.exclude_from_capture
            || st.cfg.monitor_index != new_cfg.monitor_index;
        let battery_opt_changed = st.cfg.auto_pause_on_battery != new_cfg.auto_pause_on_battery;
        let privacy_opt_changed = st.cfg.privacy_auto_pause != new_cfg.privacy_auto_pause
            || st.cfg.privacy_auto_pause_apps != new_cfg.privacy_auto_pause_apps;
        st.cfg = new_cfg.clone();
        sync_hotkey_save_target(st);
        if hotkeys_changed {
            register_hotkeys(st);
        }
        if prio_changed {
            apply_process_priority(st.cfg.process_priority);
        }
        if privacy_opt_changed {
            st.privacy_manual_override_exe = None;
            if !st.cfg.privacy_auto_pause && st.auto_paused_for_privacy {
                st.auto_paused_for_privacy = false;
                if !any_system_auto_pause(st) {
                    if let Some(ref eng) = st.engine {
                        eng.set_paused(false);
                    }
                }
            }
        }
        if battery_opt_changed {
            if st.cfg.auto_pause_on_battery {
                if is_on_battery_power() && st.live_rec.is_none() {
                    if let Some(ref eng) = st.engine {
                        if !eng.is_paused() {
                            eng.set_paused(true);
                            st.auto_paused_for_battery = true;
                        } else if any_system_auto_pause(st) {
                            st.auto_paused_for_battery = true;
                        }
                    }
                }
            } else if st.auto_paused_for_battery {
                st.auto_paused_for_battery = false;
                if !any_system_auto_pause(st) {
                    if let Some(ref eng) = st.engine {
                        eng.set_paused(false);
                    }
                }
            }
        }
        if pill_changed && st.live_rec.is_some() {
            if let Some(old_pill) = st.rec_pill.take() {
                old_pill.stop();
            }
            if st.cfg.show_live_rec_pill {
                st.rec_pill = LiveRecPillHandle::start(
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.exclude_from_capture,
                );
            }
        }
        // Refresh status message in the newly active language
        let lang = st.cfg.resolved_lang();
        let tr = i18n::strings(lang);
        if let Some(ref rec) = st.live_rec {
            st.last_status_msg = format!("{} ({})", tr.status_live_rec, rec.app_name);
        } else if let Some(ref eng) = st.engine {
            if eng.is_paused() {
                st.last_status_msg = tr.status_paused.to_string();
            } else {
                let pipe_codec = eng.pipeline_info().codec_label;
                let codec_str = if pipe_codec.is_empty() {
                    st.cfg.codec.short_name().to_string()
                } else {
                    pipe_codec
                };
                st.last_status_msg = format!(
                    "{} ({} {}fps {}Mbps)",
                    tr.status_running, codec_str, st.cfg.fps, st.cfg.video_bitrate_mbps
                );
            }
        }
        st.last_tray_tip.clear();
        publish_telemetry(st);
        sync_tray_icon(st);
        diag::log_info("daemon", "Applied lightweight config live (replay buffer preserved)");
        false
    });

    if need_restart {
        begin_async_reload(Some(new_cfg), None);
    }
}

/// Async engine reload off `wnd_proc` so the tray menu and message loop stay 100% responsive.
unsafe fn begin_async_reload(explicit_cfg: Option<AppConfig>, notify_toast: Option<String>) {
    begin_async_reload_inner(explicit_cfg, notify_toast, false);
}

unsafe fn begin_async_reload_inner(
    explicit_cfg: Option<AppConfig>,
    notify_toast: Option<String>,
    is_profile_switch: bool,
) {
    let job = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        if st.is_reloading.load(Ordering::Acquire) {
            st.pending_reload = true;
            return None;
        }
        if let Some(h) = st.reload_worker.take() {
            let _ = h.join();
        }
        st.is_reloading.store(true, Ordering::Release);
        st.pending_reload = false;
        if let Some(ref ht) = st.hotkey_thread {
            ht.clear_hotkeys();
        } else {
            let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_SAVE);
            let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_QUICK_SAVE);
            let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_RECORD);
            let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_BOOKMARK);
        }

        let loaded = explicit_cfg.unwrap_or_else(config::load_config);
        if !is_profile_switch {
            st.base_cfg = loaded.clone();
            st.active_profile_idx = None;
            st.pending_profile_idx = None;
            st.pending_profile_ticks = 0;
        }
        st.cfg = loaded;
        apply_process_priority(st.cfg.process_priority);
        register_hotkeys(st);
        st.last_status_msg = i18n::strings(st.cfg.resolved_lang()).status_applying.to_string();

        let old_pill = st.rec_pill.take();
        let old_rec = st.live_rec.take();
        let old_eng = st.engine.take();
        sync_hotkey_save_target(st);
        publish_telemetry(st);
        sync_tray_icon(st);

        Some((
            st.hwnd.0 as usize,
            st.cfg.clone(),
            st.telemetry.clone(),
            st.reload_mailbox.clone(),
            old_pill,
            old_rec,
            old_eng,
        ))
    });

    if let Some((hwnd_raw, cfg, telemetry, mailbox, old_pill, old_rec, old_eng)) = job {
        let handle = thread::Builder::new()
            .name("engine_reload".to_string())
            .spawn(move || {
                if let Some(pill) = old_pill {
                    pill.stop();
                }
                let finalized_live_rec = if let Some(rec) = old_rec {
                    match rec.stop() {
                        Ok((p, dur)) => {
                            diag::log_info(
                                "save",
                                &format!(
                                    "Finalized active live recording before reload: {} ({:.1}s)",
                                    p.display(),
                                    dur
                                ),
                            );
                            Some((p, dur))
                        }
                        Err(e) => {
                            diag::log_warn(
                                "save",
                                &format!("Active live recording finalize on reload failed: {}", e),
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some(eng) = old_eng {
                    eng.stop();
                }
                let result = ReplayEngine::start(cfg, telemetry);
                if let Ok(mut mb) = mailbox.lock() {
                    *mb = Some(EngineReloadOutcome {
                        result,
                        notify_toast,
                        is_profile_switch,
                        finalized_live_rec,
                    });
                }
                let _ = PostMessageW(
                    HWND(hwnd_raw as *mut _),
                    WM_ENGINE_READY,
                    WPARAM(0),
                    LPARAM(0),
                );
            })
            .ok();

        STATE.with(|s| {
            if let Ok(mut guard) = s.try_borrow_mut() {
                if let Some(st) = guard.as_mut() {
                    if handle.is_some() {
                        st.reload_worker = handle;
                    } else {
                        st.is_reloading.store(false, Ordering::Release);
                        st.last_status_msg =
                            i18n::strings(st.cfg.resolved_lang()).err_reload_thread.to_string();
                        publish_telemetry(st);
                    }
                }
            }
        });
    }
}

unsafe fn handle_engine_ready() {
    let mut trigger_pending = false;
    let toast_info = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        if let Some(h) = st.reload_worker.take() {
            let _ = h.join();
        }
        trigger_pending = st.pending_reload;
        st.pending_reload = false;

        let outcome = st.reload_mailbox.lock().ok().and_then(|mut mb| mb.take());
        let Some(outcome) = outcome else {
            st.is_reloading.store(false, Ordering::Release);
            publish_telemetry(st);
            sync_tray_icon(st);
            return None;
        };
        if let Some((saved_path, _dur)) = outcome.finalized_live_rec {
            st.last_saved = saved_path.to_string_lossy().to_string();
        }
        let lang = st.cfg.resolved_lang();
        let tr = i18n::strings(lang);
        let res_toast = match outcome.result {
            Ok(eng) => {
                st.auto_paused_for_lock = false;
                st.auto_paused_for_suspend = false;
                st.auto_paused_for_battery = false;
                st.auto_paused_for_privacy = false;
                st.privacy_manual_override_exe = None;
                st.bookmark_seq = 0;
                if st.cfg.auto_pause_on_battery && is_on_battery_power() && !eng.is_paused() {
                    eng.set_paused(true);
                    st.auto_paused_for_battery = true;
                }
                let pipe = eng.pipeline_info();
                st.last_status_msg = if eng.is_paused() {
                    tr.status_paused.to_string()
                } else {
                    format!(
                        "{} ({} {}fps {}Mbps)",
                        tr.status_running,
                        pipe.codec_label,
                        st.cfg.fps,
                        st.cfg.video_bitrate_mbps
                    )
                };
                st.engine = Some(eng);
                outcome.notify_toast.map(|sub| {
                    let title = if outcome.is_profile_switch {
                        tr.ov_title_profile_changed
                    } else {
                        tr.ov_title_target_changed
                    };
                    (
                        OverlayTone::Info,
                        title.to_string(),
                        sub,
                        None::<SoundPlaybackSnapshot>,
                        st.cfg.show_save_overlay,
                        st.cfg.monitor_index,
                        st.cfg.overlay_corner,
                        st.cfg.overlay_duration_ms.min(2200),
                        st.cfg.exclude_from_capture,
                        lang,
                    )
                })
            }
            Err(e) => {
                st.last_status_msg = format!("Init error: {}", e);
                Some((
                    OverlayTone::Error,
                    tr.ov_title_engine_failed.to_string(),
                    e,
                    Some(SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Error)),
                    st.cfg.show_save_overlay,
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.overlay_duration_ms,
                    st.cfg.exclude_from_capture,
                    lang,
                ))
            }
        };

        // Publish the new HotkeySaveTarget BEFORE clearing `is_reloading` so the dedicated hotkey
        // thread never observes `is_reloading == false` paired with a stale `None` save target.
        sync_hotkey_save_target(st);
        st.is_reloading.store(false, Ordering::Release);
        publish_telemetry(st);
        sync_tray_icon(st);
        res_toast
    });

    if let Some((tone, title, sub, snd_opt, show_ov, mon, corner, dur_ms, exclude, lang)) =
        toast_info
    {
        if let Some(snd) = snd_opt {
            sound::play_snapshot(snd);
        }
        if show_ov {
            overlay::show_overlay_notification(mon, corner, dur_ms, exclude, lang, tone, title, sub);
        }
    }

    if trigger_pending {
        begin_async_reload(None, None);
    }
}

fn toggle_live_recording() {
    enum RecAction {
        Started {
            app: String,
            stop_hint: String,
            mon: usize,
            corner: config::OverlayCorner,
            dur_ms: u32,
            exclude: bool,
            show_ov: bool,
            snd: SoundPlaybackSnapshot,
            lang: ResolvedLang,
        },
        Stopping {
            hwnd_raw: usize,
            handle: LiveRecordingHandle,
            codec_name: String,
            mailbox: Arc<Mutex<Option<SaveOutcome>>>,
        },
        Error {
            msg: String,
            mon: usize,
            corner: config::OverlayCorner,
            dur_ms: u32,
            exclude: bool,
            show_ov: bool,
            snd: SoundPlaybackSnapshot,
            lang: ResolvedLang,
        },
        None,
    }

    let detected_app = app_detect::detect_foreground_app_name();

    let action = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return RecAction::None;
        };
        let Some(st) = guard.as_mut() else {
            return RecAction::None;
        };
        let lang = st.cfg.resolved_lang();
        let tr = i18n::strings(lang);

        if st.is_reloading.load(Ordering::Acquire) {
            return RecAction::None;
        }

        if st.live_rec.is_some() {
            // Atomically claim the single save slot before stopping live recording so we never
            // race with an in-flight hotkey snapshot save sharing `save_mailbox` / `save_worker`.
            if st
                .is_saving
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return RecAction::None;
            }
            let handle = st.live_rec.take().expect("live_rec checked above");
            if let Some(pill) = st.rec_pill.take() {
                pill.stop();
            }
            st.last_status_msg = tr.tray_busy.to_string();
            publish_telemetry(st);
            unsafe {
                sync_tray_icon(st);
            }
            let active_codec = st
                .engine
                .as_ref()
                .map(|e| e.pipeline_info().codec_label)
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| st.cfg.codec.short_name().to_string());
            return RecAction::Stopping {
                hwnd_raw: st.hwnd.0 as usize,
                handle,
                codec_name: active_codec,
                mailbox: st.save_mailbox.clone(),
            };
        }

        if st.is_saving.load(Ordering::Acquire) {
            return RecAction::None;
        }

        let Some(ref eng) = st.engine else {
            return RecAction::Error {
                msg: tr.err_engine_not_running.to_string(),
                mon: st.cfg.monitor_index,
                corner: st.cfg.overlay_corner,
                dur_ms: st.cfg.overlay_duration_ms,
                exclude: st.cfg.exclude_from_capture,
                show_ov: st.cfg.show_save_overlay,
                snd: SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Error),
                lang,
            };
        };

        let target_app = if st.cfg.capture_target == CaptureTargetMode::Window {
            eng.target_app_name().unwrap_or_else(|| detected_app.clone())
        } else {
            detected_app.clone()
        };

        match eng.start_live_recording(
            target_app.clone(),
            st.cfg.output_dir.clone(),
            st.cfg.organize_by_app,
            st.cfg.mp4_faststart,
            lang,
        ) {
            Ok(handle) => {
                st.live_rec = Some(handle);
                if st.cfg.show_live_rec_pill {
                    st.rec_pill = LiveRecPillHandle::start(
                        st.cfg.monitor_index,
                        st.cfg.overlay_corner,
                        st.cfg.exclude_from_capture,
                    );
                }
                st.last_status_msg = format!("{} ({})", tr.status_live_rec, target_app);
                publish_telemetry(st);
                unsafe {
                    sync_tray_icon(st);
                }
                let stop_hint = if st.cfg.enable_record_hotkey {
                    i18n::fmt_stop_hint_hk(lang, &st.cfg.record_hotkey.display_string())
                } else {
                    tr.ov_stop_from_tray.to_string()
                };
                RecAction::Started {
                    app: target_app,
                    stop_hint,
                    mon: st.cfg.monitor_index,
                    corner: st.cfg.overlay_corner,
                    dur_ms: st.cfg.overlay_duration_ms.min(2000),
                    exclude: st.cfg.exclude_from_capture,
                    show_ov: st.cfg.show_save_overlay,
                    snd: SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::RecStart),
                    lang,
                }
            }
            Err(e) => RecAction::Error {
                msg: e,
                mon: st.cfg.monitor_index,
                corner: st.cfg.overlay_corner,
                dur_ms: st.cfg.overlay_duration_ms,
                exclude: st.cfg.exclude_from_capture,
                show_ov: st.cfg.show_save_overlay,
                snd: SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Error),
                lang,
            },
        }
    });

    match action {
        RecAction::Started {
            app,
            stop_hint,
            mon,
            corner,
            dur_ms,
            exclude,
            show_ov,
            snd,
            lang,
        } => {
            sound::play_snapshot(snd);
            if show_ov {
                overlay::show_overlay_notification(
                    mon,
                    corner,
                    dur_ms,
                    exclude,
                    lang,
                    OverlayTone::Recording,
                    i18n::strings(lang).ov_title_rec_started.to_string(),
                    format!("{}  •  {}", app, stop_hint),
                );
            }
        }
        RecAction::Stopping {
            hwnd_raw,
            handle,
            codec_name,
            mailbox,
        } => {
            let shared_opt = STATE.with(|s| {
                s.try_borrow()
                    .ok()
                    .and_then(|g| g.as_ref().map(|st| st.hotkey_shared.clone()))
            });
            if let Some(ref shared) = shared_opt {
                if let Some(prev) = shared
                    .save_worker
                    .lock()
                    .ok()
                    .and_then(|mut sw| sw.take())
                {
                    let _ = prev.join();
                }
            }
            let mut sw_guard = shared_opt
                .as_ref()
                .and_then(|shared| shared.save_worker.lock().ok());

            let app_name = handle.app_name.clone();
            let worker = thread::Builder::new()
                .name("mp4_live_finalize".to_string())
                .spawn(move || {
                    let mut finish_guard = SaveFinishNotifyGuard::new(hwnd_raw);
                    let t0 = Instant::now();
                    let outcome = match handle.stop() {
                        Ok((path, dur_sec)) => {
                            let size_mb = fs::metadata(&path)
                                .map(|m| m.len() as f64 / (1024.0 * 1024.0))
                                .unwrap_or(0.0);
                            SaveOutcome::Ok {
                                path,
                                app_name,
                                dur_sec,
                                size_mb,
                                elapsed_ms: t0.elapsed().as_millis() as u64,
                                codec_name,
                                is_manual: true,
                            }
                        }
                        Err(msg) => SaveOutcome::Err {
                            msg,
                            is_manual: true,
                        },
                    };
                    if let Ok(mut mb) = mailbox.lock() {
                        *mb = Some(outcome);
                    }
                    finish_guard.notify_now();
                })
                .ok();
            if let Some(h) = worker {
                if let Some(ref mut sw) = sw_guard {
                    **sw = Some(h);
                }
            } else {
                drop(sw_guard);
                if let Some(ref shared) = shared_opt {
                    shared.is_saving.store(false, Ordering::Release);
                }
            }
        }
        RecAction::Error {
            msg,
            mon,
            corner,
            dur_ms,
            exclude,
            show_ov,
            snd,
            lang,
        } => {
            sound::play_snapshot(snd);
            if show_ov {
                overlay::show_overlay_notification(
                    mon,
                    corner,
                    dur_ms,
                    exclude,
                    lang,
                    OverlayTone::Error,
                    i18n::strings(lang).ov_title_rec_start_failed.to_string(),
                    msg,
                );
            }
        }
        RecAction::None => {}
    }
}

fn begin_async_save_replay() {
    let shared_opt = STATE.with(|s| {
        s.try_borrow().ok().and_then(|g| {
            g.as_ref().map(|st| {
                (
                    st.hotkey_shared.clone(),
                    st.engine.is_some(),
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.overlay_duration_ms,
                    st.cfg.exclude_from_capture,
                    st.cfg.show_save_overlay,
                    SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Error),
                    st.cfg.resolved_lang(),
                )
            })
        })
    });
    let Some((shared, has_engine, mon, corner, dur_ms, exclude, show_ov, err_snd, lang)) =
        shared_opt
    else {
        return;
    };
    if !has_engine {
        let err_msg = i18n::strings(lang).err_engine_not_running.to_string();
        sound::play_snapshot(err_snd);
        if show_ov {
            overlay::show_overlay_notification(
                mon,
                corner,
                dur_ms,
                exclude,
                lang,
                OverlayTone::Error,
                i18n::strings(lang).ov_title_replay_failed.to_string(),
                err_msg,
            );
        }
        return;
    }
    trigger_fast_snapshot_save(&shared, None);
}

unsafe fn handle_save_finished() {
    let ui_action = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        // Join the finished saver thread and drain `save_mailbox` BEFORE releasing `is_saving`
        // so a concurrent hotkey snapshot save cannot overwrite `save_worker` or `save_mailbox`.
        let finished_worker = st
            .hotkey_shared
            .save_worker
            .lock()
            .ok()
            .and_then(|mut sw| sw.take());
        if let Some(h) = finished_worker {
            let _ = h.join();
        }
        let outcome = st.save_mailbox.lock().ok().and_then(|mut mb| mb.take());
        st.is_saving.store(false, Ordering::Release);
        let outcome = outcome?;

        let lang = st.cfg.resolved_lang();
        let tr = i18n::strings(lang);
        match outcome {
            SaveOutcome::Ok {
                path,
                app_name,
                dur_sec,
                size_mb,
                elapsed_ms,
                codec_name,
                is_manual,
            } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                st.last_saved = path.to_string_lossy().to_string();
                let subtitle = if st.cfg.organize_by_app {
                    format!("{}  •  {:.1}{}  •  {:.1} MB", app_name, dur_sec, tr.unit_sec, size_mb)
                } else {
                    format!("{:.1}{}  •  {:.1} MB  •  {}", dur_sec, tr.unit_sec, size_mb, codec_name)
                };
                let title = if is_manual {
                    tr.ov_title_rec_saved.to_string()
                } else {
                    tr.ov_title_replay_saved.to_string()
                };
                st.last_status_msg = if st.cfg.organize_by_app {
                    format!(
                        "Saved: {}\\{} ({:.1}s / {:.1} MB in {}ms)",
                        app_name, name, dur_sec, size_mb, elapsed_ms
                    )
                } else {
                    format!(
                        "Saved: {} ({:.1}s / {:.1} MB in {}ms)",
                        name, dur_sec, size_mb, elapsed_ms
                    )
                };
                diag::log_info("save", &st.last_status_msg);
                publish_telemetry(st);
                sync_tray_icon(st);

                let ev = if is_manual {
                    SoundEvent::RecStop
                } else {
                    SoundEvent::ClipSaved
                };
                Some((
                    OverlayTone::Success,
                    title,
                    subtitle,
                    st.cfg.show_save_overlay,
                    SoundPlaybackSnapshot::from_config(&st.cfg, ev),
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.overlay_duration_ms,
                    st.cfg.exclude_from_capture,
                    lang,
                ))
            }
            SaveOutcome::Err { msg, is_manual } => {
                st.last_status_msg = format!("Save failed: {}", msg);
                diag::log_error("save", &st.last_status_msg);
                publish_telemetry(st);
                sync_tray_icon(st);
                let title = if is_manual {
                    tr.ov_title_rec_failed.to_string()
                } else {
                    tr.ov_title_replay_failed.to_string()
                };
                Some((
                    OverlayTone::Error,
                    title,
                    msg,
                    st.cfg.show_save_overlay,
                    SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Error),
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.overlay_duration_ms,
                    st.cfg.exclude_from_capture,
                    lang,
                ))
            }
        }
    });

    if let Some((tone, title, subtitle, show_ov, snd, mon, corner, dur_ms, exclude, lang)) =
        ui_action
    {
        sound::play_snapshot(snd);
        if show_ov {
            overlay::show_overlay_notification(
                mon,
                corner,
                dur_ms,
                exclude,
                lang,
                tone,
                title,
                subtitle,
            );
        }
    }
}

fn start_engine_sync(st: &mut DaemonState) {
    if let Some(pill) = st.rec_pill.take() {
        pill.stop();
    }
    if let Some(rec) = st.live_rec.take() {
        let _ = rec.stop();
    }
    if let Some(eng) = st.engine.take() {
        eng.stop();
    }
    let lang = st.cfg.resolved_lang();
    let tr = i18n::strings(lang);
    match ReplayEngine::start(st.cfg.clone(), st.telemetry.clone()) {
        Ok(eng) => {
            let pipe = eng.pipeline_info();
            st.last_status_msg = if eng.is_paused() {
                tr.status_paused.to_string()
            } else {
                format!(
                    "{} ({} {}fps {}Mbps)",
                    tr.status_running,
                    pipe.codec_label,
                    st.cfg.fps,
                    st.cfg.video_bitrate_mbps
                )
            };
            st.engine = Some(eng);
        }
        Err(e) => {
            st.last_status_msg = format!("Init error: {}", e);
            sound::play_event(&st.cfg, SoundEvent::Error);
            if st.cfg.show_save_overlay {
                overlay::show_overlay_notification(
                    st.cfg.monitor_index,
                    st.cfg.overlay_corner,
                    st.cfg.overlay_duration_ms,
                    st.cfg.exclude_from_capture,
                    lang,
                    OverlayTone::Error,
                    tr.ov_title_engine_failed.to_string(),
                    e,
                );
            }
        }
    }
}

fn sync_hotkey_save_target(st: &DaemonState) {
    let target = st.engine.as_ref().map(|eng| HotSaveTarget {
        ring: eng.ring_arc(),
        replay_duration_sec: st.cfg.replay_duration_sec,
        quick_save_duration_sec: st.cfg.quick_save_duration_sec,
        output_dir: st.cfg.output_dir.clone(),
        filename_prefix: st.cfg.filename_prefix.clone(),
        organize_by_app: st.cfg.organize_by_app,
        mp4_faststart: st.cfg.mp4_faststart,
        lang: st.cfg.resolved_lang(),
        capture_target: st.cfg.capture_target,
        fixed_window_app_slot: eng.target_app_arc(),
        pipeline_info: eng.pipeline_info_arc(),
        codec_fallback_name: st.cfg.codec.short_name().to_string(),
    });
    if let Ok(mut g) = st.hotkey_shared.save_target.lock() {
        *g = target;
    }
}

fn register_hotkeys(st: &mut DaemonState) {
    if let Some(ref ht) = st.hotkey_thread {
        if let Ok(mut cfg) = st.hotkey_shared.hotkey_cfg.lock() {
            *cfg = HotkeyConfigBundle {
                save_hk: st.cfg.save_hotkey.clone(),
                enable_quick_save: st.cfg.enable_quick_save_hotkey,
                quick_save_hk: st.cfg.quick_save_hotkey.clone(),
                enable_rec: st.cfg.enable_record_hotkey,
                rec_hk: st.cfg.record_hotkey.clone(),
                enable_bookmark: st.cfg.enable_bookmark_hotkey,
                bookmark_hk: st.cfg.bookmark_hotkey.clone(),
                enable_gamepad: st.cfg.enable_gamepad_hotkey,
                gamepad_btn1: st.cfg.gamepad_save_btn1,
                gamepad_btn2: st.cfg.gamepad_save_btn2,
            };
        }
        ht.reconfigure();
        st.save_hotkey_ok = st.hotkey_shared.save_hotkey_ok.load(Ordering::Acquire);
        st.quick_save_hotkey_ok = st.hotkey_shared.quick_save_hotkey_ok.load(Ordering::Acquire);
        st.record_hotkey_ok = st.hotkey_shared.record_hotkey_ok.load(Ordering::Acquire);
        st.bookmark_hotkey_ok = st.hotkey_shared.bookmark_hotkey_ok.load(Ordering::Acquire);
        return;
    }

    unsafe {
        let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_SAVE);
        let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_QUICK_SAVE);
        let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_RECORD);
        let _ = UnregisterHotKey(st.hwnd, HOTKEY_ID_BOOKMARK);

        let save_mods = HOT_KEY_MODIFIERS(st.cfg.save_hotkey.modifiers_win32());
        st.save_hotkey_ok =
            RegisterHotKey(st.hwnd, HOTKEY_ID_SAVE, save_mods, st.cfg.save_hotkey.vk_code).is_ok();
        if !st.save_hotkey_ok {
            diag::log_warn(
                "hotkey",
                &format!(
                    "Save hotkey conflict: {} could not be registered",
                    st.cfg.save_hotkey.display_string()
                ),
            );
        }

        if st.cfg.enable_quick_save_hotkey {
            let qs_mods = HOT_KEY_MODIFIERS(st.cfg.quick_save_hotkey.modifiers_win32());
            st.quick_save_hotkey_ok = RegisterHotKey(
                st.hwnd,
                HOTKEY_ID_QUICK_SAVE,
                qs_mods,
                st.cfg.quick_save_hotkey.vk_code,
            )
            .is_ok();
        } else {
            st.quick_save_hotkey_ok = true;
        }

        if st.cfg.enable_record_hotkey {
            let rec_mods = HOT_KEY_MODIFIERS(st.cfg.record_hotkey.modifiers_win32());
            st.record_hotkey_ok = RegisterHotKey(
                st.hwnd,
                HOTKEY_ID_RECORD,
                rec_mods,
                st.cfg.record_hotkey.vk_code,
            )
            .is_ok();
            if !st.record_hotkey_ok {
                diag::log_warn(
                    "hotkey",
                    &format!(
                        "Record hotkey conflict: {} could not be registered",
                        st.cfg.record_hotkey.display_string()
                    ),
                );
            }
        } else {
            st.record_hotkey_ok = true;
        }

        if st.cfg.enable_bookmark_hotkey {
            let bm_mods = HOT_KEY_MODIFIERS(st.cfg.bookmark_hotkey.modifiers_win32());
            st.bookmark_hotkey_ok = RegisterHotKey(
                st.hwnd,
                HOTKEY_ID_BOOKMARK,
                bm_mods,
                st.cfg.bookmark_hotkey.vk_code,
            )
            .is_ok();
        } else {
            st.bookmark_hotkey_ok = true;
        }
    }
}

/// 1 Hz handle-less foreground check for Safe Privacy Auto-Pause (password managers / sensitive apps).
/// Returns `Some(SoundEvent::Pause | SoundEvent::Resume)` when privacy auto-pause transitions.
unsafe fn evaluate_privacy_auto_pause(st: &mut DaemonState, fg_exe: &str) -> Option<SoundEvent> {
    if !st.cfg.privacy_auto_pause
        || st.live_rec.is_some()
        || st.is_reloading.load(Ordering::Acquire)
    {
        return None;
    }
    let is_private = config::matches_privacy_app(fg_exe, &st.cfg.privacy_auto_pause_apps);

    if !is_private {
        st.privacy_manual_override_exe = None;
        if st.auto_paused_for_privacy {
            st.auto_paused_for_privacy = false;
            if !any_system_auto_pause(st) {
                if let Some(ref eng) = st.engine {
                    eng.set_paused(false);
                    st.last_status_msg = format_running_status_msg(st, eng);
                }
                diag::log_info("privacy", "Foreground left sensitive app; auto-resumed buffer");
                publish_telemetry(st);
                sync_tray_icon(st);
                return Some(SoundEvent::Resume);
            }
        }
        return None;
    }

    if st
        .privacy_manual_override_exe
        .as_deref()
        .map(|o| o.eq_ignore_ascii_case(fg_exe))
        .unwrap_or(false)
    {
        return None;
    }

    if let Some(ref eng) = st.engine {
        if !eng.is_paused() {
            eng.set_paused(true);
            st.auto_paused_for_privacy = true;
            st.last_status_msg = i18n::strings(st.cfg.resolved_lang())
                .status_paused
                .to_string();
            diag::log_info(
                "privacy",
                &format!("Sensitive app '{}' focused; auto-paused buffer", fg_exe),
            );
            publish_telemetry(st);
            sync_tray_icon(st);
            return Some(SoundEvent::Pause);
        } else if any_system_auto_pause(st) {
            st.auto_paused_for_privacy = true;
        }
    }
    None
}

/// 1 Hz foreground Per-App Auto Profile evaluator with 3-second steady debounce (prevents Alt-Tab
/// thrashing) and strict protection against interrupting active live recording or clip saves.
/// Returns `(profile_switched, optional_engine_reload)`.
fn evaluate_app_profiles(
    st: &mut DaemonState,
    fg_exe: &str,
) -> (bool, Option<(AppConfig, Option<String>)>) {
    const PROFILE_DEBOUNCE_SECS: u8 = 3;
    if st.base_cfg.app_profiles.is_empty()
        || !st.base_cfg.app_profiles.iter().any(|p| p.enabled)
        || st.live_rec.is_some()
        || any_system_auto_pause(st)
        || st.is_saving.load(Ordering::Acquire)
        || st.is_reloading.load(Ordering::Acquire)
    {
        st.pending_profile_idx = None;
        st.pending_profile_ticks = 0;
        return (false, None);
    }

    let matched = st.base_cfg.match_app_profile(fg_exe);
    let desired_idx = matched.as_ref().map(|(i, _)| *i);

    if desired_idx == st.active_profile_idx {
        st.pending_profile_idx = None;
        st.pending_profile_ticks = 0;
        return (false, None);
    }

    if st.pending_profile_idx == desired_idx {
        st.pending_profile_ticks = st.pending_profile_ticks.saturating_add(1);
    } else {
        st.pending_profile_idx = desired_idx;
        st.pending_profile_ticks = 1;
    }

    if st.pending_profile_ticks < PROFILE_DEBOUNCE_SECS {
        return (false, None);
    }

    st.active_profile_idx = desired_idx;
    st.pending_profile_idx = None;
    st.pending_profile_ticks = 0;

    let (eff_cfg, toast_label) = match matched {
        Some((idx, eff)) => {
            let p = &st.base_cfg.app_profiles[idx];
            let label = if p.name.trim().is_empty() {
                p.process_exe.trim().to_string()
            } else {
                p.name.trim().to_string()
            };
            diag::log_info(
                "profile",
                &format!(
                    "Activated Per-App Profile '{}' ({}fps / {}Mbps / {}s / {:?})",
                    label, eff.fps, eff.video_bitrate_mbps, eff.replay_duration_sec, eff.codec
                ),
            );
            (
                eff,
                Some(format!("Profile: {}", label)),
            )
        }
        None => {
            diag::log_info(
                "profile",
                "Foreground left profiled app; restored base capture settings",
            );
            (st.base_cfg.clone(), None)
        }
    };

    if st.cfg.requires_engine_restart(&eff_cfg) {
        (true, Some((eff_cfg, toast_label)))
    } else {
        st.cfg = eff_cfg;
        sync_hotkey_save_target(st);
        (true, None)
    }
}

/// Record a timeline chapter bookmark in both the RAM replay buffer and any active live Hybrid MP4.
unsafe fn handle_add_bookmark() {
    let toast_info = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        let eng = st.engine.as_ref()?;
        if eng.is_paused() || st.is_reloading.load(Ordering::Acquire) {
            return None;
        }
        st.bookmark_seq = st.bookmark_seq.wrapping_add(1).max(1);
        let label = format!("Bookmark {}", st.bookmark_seq);
        let ev = eng.add_bookmark(label)?;
        let elapsed_s = if let Some(ref rec) = st.live_rec {
            rec.started_at.elapsed().as_secs()
        } else {
            eng.stats().buffered_seconds.round() as u64
        };
        let sub = format!("{}  •  {:02}:{:02}", ev.label, elapsed_s / 60, elapsed_s % 60);
        diag::log_info("bookmark", &format!("Added timeline chapter marker: {}", sub));
        Some((
            st.cfg.monitor_index,
            st.cfg.overlay_corner,
            st.cfg.overlay_duration_ms.min(2200),
            st.cfg.exclude_from_capture,
            st.cfg.show_save_overlay,
            SoundPlaybackSnapshot::from_config(&st.cfg, SoundEvent::Bookmark),
            st.cfg.resolved_lang(),
            sub,
        ))
    });

    if let Some((mon, corner, dur_ms, exclude, show_ov, snd, lang, sub)) = toast_info {
        sound::play_snapshot(snd);
        if show_ov {
            overlay::show_overlay_notification(
                mon,
                corner,
                dur_ms,
                exclude,
                lang,
                OverlayTone::Info,
                i18n::strings(lang).ov_title_bookmark.to_string(),
                sub,
            );
        }
    }
}

unsafe fn ensure_tray_icon_added(st: &mut DaemonState) {
    let (mut nid, tip, icon_raw) = make_nid_and_meta(st);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
        st.tray_icon_added = true;
        st.last_tray_tip = tip;
        st.last_tray_icon_raw = icon_raw;
        diag::log_info("tray", "System tray icon added successfully");
    } else {
        nid.uFlags = NIF_ICON | NIF_TIP;
        if Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
            st.tray_icon_added = true;
            st.last_tray_tip = tip;
            st.last_tray_icon_raw = icon_raw;
            diag::log_info("tray", "System tray icon already present; refreshed via NIM_MODIFY");
        } else {
            st.tray_icon_added = false;
            diag::log_warn("tray", "Shell_NotifyIconW(NIM_ADD & NIM_MODIFY) failed; will retry");
        }
    }
}

unsafe fn force_recreate_tray_icon(st: &mut DaemonState) {
    remove_tray_icon(st.hwnd);
    rebuild_tray_icons(st);
    st.tray_icon_added = false;
    st.last_tray_tip.clear();
    st.last_tray_icon_raw = 0;
    ensure_tray_icon_added(st);
    if !st.tray_icon_added {
        let _ = SetTimer(st.hwnd, TIMER_ID_TRAY_RETRY, 1500, None);
    }
}

unsafe fn is_tray_icon_registered_in_shell(hwnd: HWND) -> bool {
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: hwnd,
        uID: 1,
        guidItem: Default::default(),
    };
    Shell_NotifyIconGetRect(&id).is_ok()
}

unsafe fn sync_tray_icon(st: &mut DaemonState) {
    sync_tray_icon_checked(st, false);
}

unsafe fn sync_tray_icon_checked(st: &mut DaemonState, verify_rect: bool) {
    let (mut nid, tip, icon_raw) = make_nid_and_meta(st);
    if !st.tray_icon_added {
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            st.tray_icon_added = true;
            st.last_tray_tip = tip;
            st.last_tray_icon_raw = icon_raw;
            diag::log_info("tray", "Tray icon self-healed via NIM_ADD");
        }
        return;
    }

    // Optimization: skip Explorer Shell_NotifyIconW(NIM_MODIFY) IPC when tooltip & icon are unchanged
    let unchanged = st.last_tray_tip == tip && st.last_tray_icon_raw == icon_raw;
    if unchanged && !verify_rect {
        return;
    }

    let modify_ok = if !unchanged {
        nid.uFlags = NIF_ICON | NIF_TIP;
        let ok = Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool();
        if ok {
            st.last_tray_tip = tip;
            st.last_tray_icon_raw = icon_raw;
        }
        ok
    } else {
        true
    };

    let rect_ok = if modify_ok && verify_rect {
        is_tray_icon_registered_in_shell(st.hwnd)
    } else {
        true
    };

    if !modify_ok || !rect_ok {
        if !rect_ok {
            remove_tray_icon(st.hwnd);
        }
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
            st.tray_icon_added = true;
            let (_nid2, tip2, icon2) = make_nid_and_meta(st);
            st.last_tray_tip = tip2;
            st.last_tray_icon_raw = icon2;
            diag::log_warn(
                "tray",
                if !rect_ok {
                    "Shell_NotifyIconGetRect failed; self-healed tray icon via NIM_DELETE+NIM_ADD"
                } else {
                    "NIM_MODIFY failed; self-healed tray icon via NIM_ADD"
                },
            );
        } else {
            st.tray_icon_added = false;
            let _ = SetTimer(st.hwnd, TIMER_ID_TRAY_RETRY, 1500, None);
        }
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

fn make_nid_and_meta(st: &DaemonState) -> (NOTIFYICONDATAW, String, isize) {
    let lang = st.cfg.resolved_lang();
    let tr = i18n::strings(lang);
    let paused = st.engine.as_ref().map(|e| e.is_paused()).unwrap_or(true);
    let stats = st.engine.as_ref().map(|e| e.stats()).unwrap_or_default();
    let tip = if let Some(ref rec) = st.live_rec {
        let secs = rec.started_at.elapsed().as_secs();
        i18n::fmt_tray_tip_rec(lang, secs, &rec.app_name)
    } else if st.is_reloading.load(Ordering::Acquire) {
        tr.tray_tip_applying.to_string()
    } else if paused {
        tr.tray_tip_paused.to_string()
    } else {
        i18n::fmt_tray_tip_standby(
            lang,
            stats.buffered_seconds,
            stats.ram_bytes as f64 / (1024.0 * 1024.0),
            &st.cfg.save_hotkey.display_string(),
        )
    };
    let icon = if st.live_rec.is_some() {
        st.icon_live_rec
    } else if paused {
        st.icon_pause
    } else {
        st.icon_active
    };
    let mut nid = NOTIFYICONDATAW::default();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = st.hwnd;
    nid.uID = 1;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;
    nid.hIcon = icon;
    let mut tip_buf = [0u16; 128];
    copy_wide_fixed(&mut tip_buf, &tip);
    nid.szTip = tip_buf;
    (nid, tip, icon.0 as isize)
}

pub fn target_short_summary(cfg: &AppConfig, lang: ResolvedLang) -> String {
    let tr = i18n::strings(lang);
    match cfg.capture_target {
        CaptureTargetMode::Monitor => i18n::fmt_monitor_short(lang, cfg.monitor_index + 1),
        CaptureTargetMode::Region => i18n::fmt_region_short(lang, cfg.region_width, cfg.region_height),
        CaptureTargetMode::Window => {
            let label = if !cfg.target_window_exe.is_empty() {
                cfg.target_window_exe.as_str()
            } else if !cfg.target_window_title.is_empty() {
                cfg.target_window_title.as_str()
            } else {
                tr.tray_unselected
            };
            let short: String = label.chars().take(18).collect();
            i18n::fmt_window_item(lang, &short)
        }
    }
}

fn begin_async_region_select() {
    let job = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        if st.is_selecting_region
            || st.is_saving.load(Ordering::Acquire)
            || st.is_reloading.load(Ordering::Acquire)
        {
            return None;
        }
        st.is_selecting_region = true;
        Some((
            st.hwnd.0 as usize,
            st.cfg.exclude_from_capture,
            st.cfg.resolved_lang(),
            st.region_mailbox.clone(),
        ))
    });

    if let Some((hwnd_raw, exclude, lang, mailbox)) = job {
        let spawned = thread::Builder::new()
            .name("tray_region_select".to_string())
            .spawn(move || {
                let res = region_select::select_region_interactive(exclude, lang);
                if let Ok(mut mb) = mailbox.lock() {
                    *mb = Some(res);
                }
                unsafe {
                    let _ = PostMessageW(
                        HWND(hwnd_raw as *mut _),
                        WM_REGION_SELECTED,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            });
        if spawned.is_err() {
            STATE.with(|s| {
                if let Ok(mut g) = s.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.is_selecting_region = false;
                    }
                }
            });
        }
    }
}

unsafe fn handle_region_selected() {
    let selected = STATE.with(|s| {
        let Ok(mut guard) = s.try_borrow_mut() else {
            return None;
        };
        let st = guard.as_mut()?;
        st.is_selecting_region = false;
        let res = st.region_mailbox.lock().ok()?.take()?;
        res
    });

    if let Some(reg) = selected {
        let mut new_cfg = config::load_config();
        let lang = new_cfg.resolved_lang();
        let sub = format!(
            "{} × {} px  •  {} (X:{}, Y:{})",
            reg.width,
            reg.height,
            i18n::fmt_monitor_short(lang, reg.monitor_index + 1),
            reg.x,
            reg.y
        );
        new_cfg.capture_target = CaptureTargetMode::Region;
        new_cfg.monitor_index = reg.monitor_index;
        new_cfg.region_x = reg.x;
        new_cfg.region_y = reg.y;
        new_cfg.region_width = reg.width;
        new_cfg.region_height = reg.height;
        new_cfg.sanitize();
        let _ = config::save_config(&new_cfg);
        begin_async_reload(Some(new_cfg), Some(sub));
    }
}

/// Publish telemetry purely in RAM (SharedMemory) — 0 bytes/sec SSD I/O!
fn publish_telemetry(st: &DaemonState) {
    let Some(ref shm) = st.telemetry else {
        return;
    };
    let lang = st.cfg.resolved_lang();
    let stats = st.engine.as_ref().map(|e| e.stats()).unwrap_or_default();
    let paused = st.engine.as_ref().map(|e| e.is_paused()).unwrap_or(true);
    let live_rec_sec = st
        .live_rec
        .as_ref()
        .map(|r| r.started_at.elapsed().as_secs())
        .unwrap_or(0);
    let err = st
        .engine
        .as_ref()
        .and_then(|e| e.last_error())
        .unwrap_or_default();
    let recovery_count = st.engine.as_ref().map(|e| e.recovery_count()).unwrap_or(0);
    let last_recovery = st
        .engine
        .as_ref()
        .map(|e| e.last_recovery())
        .unwrap_or_default();
    let audio_switch_count = st
        .engine
        .as_ref()
        .map(|e| e.audio_switch_count())
        .unwrap_or(0);
    let (sys_audio_dev, mic_audio_dev) = st
        .engine
        .as_ref()
        .map(|e| e.active_audio_devices())
        .unwrap_or_default();
    let pipe = st
        .engine
        .as_ref()
        .map(|e| e.pipeline_info())
        .unwrap_or_default();

    shm.write_snapshot(&TelemetrySnapshot {
        running: st.engine.is_some(),
        paused,
        live_rec: st.live_rec.is_some(),
        live_rec_sec,
        buffered_sec: stats.buffered_seconds,
        ram_mb: stats.ram_bytes as f64 / (1024.0 * 1024.0),
        frames: stats.encoded_frames_total,
        dropped: stats.dropped_frames_total,
        recovery_count,
        audio_switch_count,
        save_hotkey_ok: st.save_hotkey_ok,
        quick_save_hotkey_ok: st.quick_save_hotkey_ok,
        record_hotkey_ok: st.record_hotkey_ok,
        bookmark_hotkey_ok: st.bookmark_hotkey_ok,
        target: target_short_summary(&st.cfg, lang),
        message: st.last_status_msg.clone(),
        last_saved: st.last_saved.clone(),
        error: err,
        last_recovery,
        sys_audio_dev,
        mic_audio_dev,
        active_encoder: pipe.encoder_name,
        active_backend: pipe.backend_label,
        active_codec: pipe.codec_label,
    });
}

/// Find an already-open Settings UI window belonging to ReplayRS and bring it to foreground
/// without un-maximizing it (only calls SW_RESTORE when minimized).
pub fn focus_existing_settings_window() -> bool {
    struct Ctx {
        found: Option<HWND>,
        self_stem: String,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        let mut buf = [0u16; 64];
        let len = GetWindowTextW(hwnd, &mut buf);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == "ReplayRS" {
                let exe = app_detect::query_hwnd_exe_stem(hwnd).to_lowercase();
                if matches!(exe.as_str(), "replayrs" | "replay_rs")
                    || (!ctx.self_stem.is_empty() && exe == ctx.self_stem)
                {
                    ctx.found = Some(hwnd);
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }

    let self_stem = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let mut ctx = Ctx {
        found: None,
        self_stem,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
        if let Some(hwnd) = ctx.found {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(hwnd);
            return true;
        }
    }
    false
}

pub fn spawn_settings_ui() {
    if focus_existing_settings_window() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).arg("--settings").spawn();
    }
}

pub fn open_folder(dir: &str) {
    let _ = fs::create_dir_all(dir);
    open_path(dir);
}

pub fn open_path(target: &str) {
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(to_wide("open").as_ptr()),
            PCWSTR(to_wide(target).as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open Windows Explorer with a specific saved video file highlighted.
/// Uses `raw_arg` so Rust does NOT escape `"` into `\"` (which breaks explorer.exe /select).
pub fn reveal_in_explorer(file_path: &str) {
    let raw = format!("/select,\"{}\"", file_path);
    let _ = Command::new("explorer.exe").raw_arg(raw).spawn();
}

/// Move a saved `.mp4` clip to the Windows Recycle Bin safely via `SHFileOperationW`.
/// Rejects directories and non-`.mp4` files so arbitrary paths can never be deleted.
pub fn move_clip_to_recycle_bin(path: &std::path::Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("Target path is not an existing file".to_string());
    }
    let is_mp4 = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);
    if !is_mp4 {
        return Err("Refusing to delete non-MP4 file".to_string());
    }

    let raw = path.to_string_lossy();
    let normalized = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let from_wide: Vec<u16> = normalized
        .encode_utf16()
        .chain([0u16, 0u16])
        .collect();

    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from_wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };

    let ret = unsafe { SHFileOperationW(&mut op) };
    let aborted = op.fAnyOperationsAborted.as_bool();
    if ret == 0 && !aborted && !path.exists() {
        Ok(())
    } else {
        Err(format!(
            "SHFileOperationW failed (code={}, aborted={})",
            ret, aborted
        ))
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn copy_wide_fixed(dst: &mut [u16], src: &str) {
    dst.fill(0);
    for (i, ch) in src.encode_utf16().take(dst.len().saturating_sub(1)).enumerate() {
        dst[i] = ch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn make_test_hotkey_shared() -> Arc<HotkeyShared> {
        // Use an obscure Ctrl+Alt+Shift+F24 combo so tests never collide with a running daemon's hotkeys
        let hk = HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: true,
            vk_code: 0x87, // VK_F24
        };
        Arc::new(HotkeyShared {
            daemon_hwnd: 0,
            is_saving: Arc::new(AtomicBool::new(false)),
            is_reloading: Arc::new(AtomicBool::new(false)),
            save_hotkey_ok: AtomicBool::new(true),
            quick_save_hotkey_ok: AtomicBool::new(true),
            record_hotkey_ok: AtomicBool::new(true),
            bookmark_hotkey_ok: AtomicBool::new(true),
            save_mailbox: Arc::new(Mutex::new(None)),
            save_worker: Mutex::new(None),
            hotkey_cfg: Mutex::new(HotkeyConfigBundle {
                save_hk: hk.clone(),
                enable_quick_save: false,
                quick_save_hk: hk.clone(),
                enable_rec: false,
                rec_hk: hk.clone(),
                enable_bookmark: false,
                bookmark_hk: hk,
                enable_gamepad: false,
                gamepad_btn1: 7,
                gamepad_btn2: 9,
            }),
            save_target: Mutex::new(None),
        })
    }

    #[test]
    fn hotkey_thread_starts_reconfigures_and_stops_cleanly_via_wm_hotkey_stop() {
        let shared = make_test_hotkey_shared();
        let ht = HotkeyThread::start(shared.clone()).expect("HotkeyThread::start must succeed");
        assert_ne!(ht.hwnd_raw, 0);
        // Exercise synchronous WM_HOTKEY_RECONFIG both normal & clear paths
        ht.reconfigure();
        ht.clear_hotkeys();
        // Exercise clean WM_HOTKEY_STOP -> DestroyWindow -> WM_DESTROY -> PostQuitMessage(0) shutdown
        ht.stop();
        // Calling trigger_fast_snapshot_save with no save_target must release is_saving cleanly
        trigger_fast_snapshot_save(&shared, None);
        assert!(
            !shared.is_saving.load(Ordering::Acquire),
            "is_saving must be released when save_target is None"
        );
        trigger_fast_snapshot_save(&shared, Some(30));
        assert!(
            !shared.is_saving.load(Ordering::Acquire),
            "is_saving must be released for quick save when save_target is None"
        );
    }

    #[test]
    fn save_slot_protocol_serializes_concurrent_snapshot_and_live_rec_stop() {
        let shared = make_test_hotkey_shared();
        let completed = Arc::new(AtomicU32::new(0));
        let mut live_rec_active = true;

        // Simulate 40 rounds of concurrent hotkey snapshot save vs live-recording stop contention
        for round in 0..40u32 {
            assert!(shared
                .is_saving
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok());

            // Hold save_worker lock across worker spawn (matching trigger_fast_snapshot_save)
            let mut sw_guard = shared.save_worker.lock().unwrap();
            let mb_c = shared.save_mailbox.clone();
            let done_c = completed.clone();
            let h = thread::spawn(move || {
                let mut mb = mb_c.lock().unwrap();
                assert!(mb.is_none(), "save_mailbox must never be clobbered while is_saving=true");
                *mb = Some(SaveOutcome::Err {
                    msg: format!("round-{}", round),
                    is_manual: false,
                });
                done_c.fetch_add(1, Ordering::Release);
            });
            *sw_guard = Some(h);
            drop(sw_guard);

            // Concurrent toggle_live_recording stop attempt while save is in flight MUST fail CAS
            // and MUST leave live_rec_active intact without touching save_mailbox or save_worker.
            let stop_claimed = shared
                .is_saving
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
            assert!(!stop_claimed, "Live rec stop must be rejected while snapshot save holds is_saving");
            assert!(live_rec_active, "live_rec must stay intact when stop attempt is rejected");

            // Simulate handle_save_finished: join worker + drain mailbox BEFORE clearing is_saving
            let finished = shared.save_worker.lock().unwrap().take();
            if let Some(w) = finished {
                w.join().unwrap();
            }
            let outcome = shared.save_mailbox.lock().unwrap().take();
            shared.is_saving.store(false, Ordering::Release);
            match outcome {
                Some(SaveOutcome::Err { msg, is_manual: false }) => {
                    assert_eq!(msg, format!("round-{}", round));
                }
                other => panic!("unexpected mailbox outcome: {:?}", other.is_some()),
            }
        }

        // Now that is_saving == false, live_rec stop claims the slot cleanly
        assert!(shared
            .is_saving
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok());
        live_rec_active = false;
        assert!(!live_rec_active);
        shared.is_saving.store(false, Ordering::Release);
        assert_eq!(completed.load(Ordering::Acquire), 40);
    }

    #[test]
    fn move_clip_to_recycle_bin_deletes_mp4_and_rejects_non_mp4() {
        let unique = format!(
            "replayrs_recycle_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).expect("create temp dir");
        let mp4_path = dir.join("clip.mp4");
        let txt_path = dir.join("keep.txt");
        fs::write(&mp4_path, b"dummy").expect("write mp4");
        fs::write(&txt_path, b"keep").expect("write txt");

        assert!(move_clip_to_recycle_bin(&dir).is_err());
        assert!(dir.exists());

        assert!(move_clip_to_recycle_bin(&txt_path).is_err());
        assert!(txt_path.exists());

        let res = move_clip_to_recycle_bin(&mp4_path);
        assert!(res.is_ok(), "move_clip_to_recycle_bin failed: {:?}", res);
        assert!(!mp4_path.exists());

        let _ = fs::remove_file(&txt_path);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn power_lock_battery_auto_pause_state_machine() {
        // 1. Suspend -> Lock -> Wake (still locked) -> Unlock: must NOT resume until Unlock!
        let (mut lock, mut susp, mut bat) = (false, true, false);
        let should_pause_on_lock = transition_on_session_lock(true, false, &mut lock, susp, bat);
        assert!(!should_pause_on_lock, "Already paused by suspend");
        assert!(lock, "Lock latch must still be recorded over suspend auto-pause");
        let (p_wake, r_wake) =
            transition_on_system_resume(true, false, false, false, lock, &mut susp, &mut bat);
        assert!(!p_wake && !r_wake, "Must stay paused on lock screen after wake");
        assert!(!susp && lock);

        // 2. Manual user pause -> Lock -> Unlock: lock must NOT latch or unpause on unlock!
        let (mut lock2, susp2, bat2) = (false, false, false);
        assert!(!transition_on_session_lock(true, false, &mut lock2, susp2, bat2));
        assert!(!lock2, "Manual pause must not be converted into lock auto-pause");

        // 3. Sleep on AC -> Unplug during sleep -> Wake on DC battery with auto_pause_on_battery=true
        let (lock3, mut susp3, mut bat3) = (false, true, false);
        let (p3, r3) =
            transition_on_system_resume(true, false, true, true, lock3, &mut susp3, &mut bat3);
        assert!(!p3 && !r3, "Must remain paused when waking onto DC battery");
        assert!(!susp3 && bat3, "Battery latch must take over cleanly on wake");

        // 4. Active live recording -> Lock must never pause recording
        let (mut lock4, susp4, bat4) = (false, false, false);
        assert!(!transition_on_session_lock(false, true, &mut lock4, susp4, bat4));
        assert!(!lock4);
    }

    #[test]
    fn gamepad_chord_tracker_edge_trigger_cooldown_and_rawinput_lifecycle() {
        let mut gp = GamepadChordTracker::default();
        gp.configure(true, 7, 9);
        let t0 = Instant::now();
        let dev_a = 0x1001usize;
        let dev_b = 0x2002usize;

        // Single button pressed -> no trigger
        assert!(!gp.on_pressed_buttons(dev_a, &[7], t0));
        assert!(!gp.on_pressed_buttons(dev_a, &[9], t0));
        // Both buttons pressed on Device A -> fires ONCE on rising edge
        assert!(gp.on_pressed_buttons(dev_a, &[7, 9], t0));
        // Idle report from a SECOND HID device (e.g. joystick/analog keyboard) must NOT reset
        // Device A's chord_held latch even after cooldown elapses!
        assert!(!gp.on_pressed_buttons(dev_b, &[], t0 + Duration::from_millis(200)));
        assert!(!gp.on_pressed_buttons(dev_a, &[7, 9], t0 + Duration::from_millis(2000)));
        // Released and re-pressed on Device A within 1500ms cooldown -> debounced
        assert!(!gp.on_pressed_buttons(dev_a, &[], t0 + Duration::from_millis(2100)));
        assert!(gp.on_pressed_buttons(dev_a, &[7, 9], t0 + Duration::from_millis(2200)));
        assert!(!gp.on_pressed_buttons(dev_a, &[], t0 + Duration::from_millis(2300)));
        assert!(!gp.on_pressed_buttons(dev_a, &[7, 9], t0 + Duration::from_millis(2400)));
        // Released and re-pressed after 1500ms cooldown -> fires again
        assert!(!gp.on_pressed_buttons(dev_a, &[], t0 + Duration::from_millis(3800)));
        assert!(gp.on_pressed_buttons(dev_a, &[7, 9], t0 + Duration::from_millis(3900)));

        // Single-button mode (btn2 == 0)
        gp.configure(true, 13, 0);
        assert!(gp.on_pressed_buttons(dev_a, &[13], t0 + Duration::from_millis(6000)));

        // Live Win32 RegisterRawInputDevices(RIDEV_INPUTSINK) + RIDEV_REMOVE on HotkeyThread
        // Use distinct F23 VK (0x86) so parallel hotkey_thread test (F24 / 0x87) never collides
        let shared = make_test_hotkey_shared();
        if let Ok(mut cfg) = shared.hotkey_cfg.lock() {
            cfg.save_hk.vk_code = 0x86; // VK_F23
            cfg.enable_gamepad = true;
            cfg.gamepad_btn1 = 7;
            cfg.gamepad_btn2 = 9;
        }
        let ht = HotkeyThread::start(shared.clone()).expect("start HotkeyThread w/ RawInput");
        if let Ok(mut cfg) = shared.hotkey_cfg.lock() {
            cfg.enable_gamepad = false;
        }
        ht.reconfigure();
        ht.stop();
    }
}

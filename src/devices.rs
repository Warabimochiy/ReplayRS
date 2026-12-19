use crate::app_detect;
use crate::config::AppConfig;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Media::Audio::{
    eCapture, eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowLongW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, GWL_EXSTYLE, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub index: usize,
    pub adapter_index: u32,
    pub output_index: u32,
    pub gdi_name: String,
    pub adapter_name: String,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub hwnd: usize,
    pub pid: u32,
    pub title: String,
    pub exe_stem: String,
    pub app_name: String,
    pub width: u32,
    pub height: u32,
    pub is_minimized: bool,
}

impl WindowInfo {
    pub fn display_label(&self) -> String {
        let short_title: String = if self.title.chars().count() > 42 {
            format!("{}…", self.title.chars().take(42).collect::<String>())
        } else {
            self.title.clone()
        };
        let min_tag = if self.is_minimized { " [Min]" } else { "" };
        if !self.app_name.is_empty()
            && self.app_name != "Desktop"
            && !short_title
                .to_lowercase()
                .contains(&self.app_name.to_lowercase())
        {
            format!(
                "[{}] {} ({}×{}){}",
                self.app_name, short_title, self.width, self.height, min_tag
            )
        } else {
            format!("{} ({}×{}){}", short_title, self.width, self.height, min_tag)
        }
    }

    pub fn menu_label(&self) -> String {
        let short_title: String = if self.title.chars().count() > 34 {
            format!("{}…", self.title.chars().take(34).collect::<String>())
        } else {
            self.title.clone()
        };
        let min_tag = if self.is_minimized { " [Min]" } else { "" };
        if !self.app_name.is_empty()
            && self.app_name != "Desktop"
            && !short_title
                .to_lowercase()
                .contains(&self.app_name.to_lowercase())
        {
            format!("[{}] {}{}", self.app_name, short_title, min_tag)
        } else {
            format!("{}{}", short_title, min_tag)
        }
    }
}

impl MonitorInfo {
    pub fn display_label(&self) -> String {
        format!(
            "#{} {} ({}×{}) - {}",
            self.index + 1,
            self.gdi_name,
            self.width,
            self.height,
            self.adapter_name
        )
    }

    pub fn hmonitor(&self) -> HMONITOR {
        let center = POINT {
            x: (self.left + self.right) / 2,
            y: (self.top + self.bottom) / 2,
        };
        unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) }
    }
}

#[derive(Debug, Clone)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut monitors = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return monitors;
        };
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
            let adapter_name = adapter
                .GetDesc1()
                .map(|d| utf16_slice_to_string(&d.Description))
                .unwrap_or_else(|_| format!("GPU {}", adapter_idx));

            let mut out_idx = 0u32;
            while let Ok(output) = adapter.EnumOutputs(out_idx) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                        let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left)
                            .unsigned_abs();
                        let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top)
                            .unsigned_abs();
                        let gdi = utf16_slice_to_string(&desc.DeviceName);
                        let index = monitors.len();
                        monitors.push(MonitorInfo {
                            index,
                            adapter_index: adapter_idx,
                            output_index: out_idx,
                            gdi_name: gdi,
                            adapter_name: adapter_name.clone(),
                            left: desc.DesktopCoordinates.left,
                            top: desc.DesktopCoordinates.top,
                            right: desc.DesktopCoordinates.right,
                            bottom: desc.DesktopCoordinates.bottom,
                            width: w,
                            height: h,
                        });
                    }
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }
    }
    monitors
}

pub fn enumerate_audio_devices(is_capture: bool) -> Vec<AudioDeviceInfo> {
    let mut list = Vec::new();
    unsafe {
        let hr_com = CoInitializeEx(None, COINIT_MULTITHREADED);
        let com_inited = hr_com.is_ok();

        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            let flow = if is_capture { eCapture } else { eRender };
            if let Ok(coll) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
                if let Ok(count) = coll.GetCount() {
                    for i in 0..count {
                        if let Ok(dev) = coll.Item(i) {
                            let id = dev
                                .GetId()
                                .map(|pw| {
                                    let s = pw.to_string().unwrap_or_default();
                                    CoTaskMemFree(Some(pw.0 as *const _));
                                    s
                                })
                                .unwrap_or_default();

                            let name = dev
                                .OpenPropertyStore(STGM_READ)
                                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                                .and_then(|pv| {
                                    let pw = PropVariantToStringAlloc(&pv)?;
                                    let s = pw.to_string().unwrap_or_default();
                                    CoTaskMemFree(Some(pw.0 as *const _));
                                    Ok(s)
                                })
                                .unwrap_or_else(|_| format!("Audio Device {}", i + 1));

                            if !id.is_empty() {
                                list.push(AudioDeviceInfo { id, name });
                            }
                        }
                    }
                }
            }
        }

        if com_inited {
            CoUninitialize();
        }
    }
    list
}

fn utf16_slice_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}

fn rect_is_valid_capture_size(r: &RECT) -> bool {
    (r.right - r.left).unsigned_abs() >= 64 && (r.bottom - r.top).unsigned_abs() >= 64
}

unsafe fn get_monitor_rect_for_window(hwnd: HWND) -> Option<RECT> {
    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(hmon, &mut mi).as_bool() && rect_is_valid_capture_size(&mi.rcMonitor) {
        Some(mi.rcMonitor)
    } else {
        None
    }
}

pub fn get_window_bounds(hwnd: HWND) -> Option<RECT> {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return None;
        }
        // Exclusive fullscreen games (e.g. PUBG) automatically minimize (`IsIconic == true`)
        // when the user Alt-Tabs to ReplayRS Settings/Tray. Their live rect becomes
        // (-32000, -32000, 160x28), so read the restored placement rect or monitor bounds instead.
        let is_iconic = IsIconic(hwnd).as_bool();
        if !is_iconic {
            let mut rect = RECT::default();
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                && rect_is_valid_capture_size(&rect)
            {
                return Some(rect);
            }
            if GetWindowRect(hwnd, &mut rect).is_ok() && rect_is_valid_capture_size(&rect) {
                return Some(rect);
            }
        }

        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_ok() {
            // If the minimized window will restore maximized/fullscreen, report the monitor's
            // full resolution rather than a stale smaller normal rect.
            if (wp.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0 {
                if let Some(mon_r) = get_monitor_rect_for_window(hwnd) {
                    return Some(mon_r);
                }
            }
            let r = wp.rcNormalPosition;
            if rect_is_valid_capture_size(&r) {
                return Some(r);
            }
        }
        get_monitor_rect_for_window(hwnd)
    }
}

pub fn enumerate_capturable_windows() -> Vec<WindowInfo> {
    struct EnumCtx {
        self_pid: u32,
        list: Vec<WindowInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);

        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }

        let is_minimized = IsIconic(hwnd).as_bool();

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && (ex_style & WS_EX_APPWINDOW.0) == 0 {
            return BOOL(1);
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }

        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return BOOL(1);
        }
        let mut title_buf = vec![0u16; (title_len + 1) as usize];
        let got = GetWindowTextW(hwnd, &mut title_buf);
        if got <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&title_buf[..got as usize])
            .trim()
            .to_string();
        if title.is_empty()
            || title == "ReplayRS"
            || title == "ReplayRS_Daemon"
            || title == "AMDReplayRS"
            || title == "AMDReplayRS_Daemon"
        {
            return BOOL(1);
        }

        let mut cls_buf = [0u16; 128];
        let cls_len = GetClassNameW(hwnd, &mut cls_buf);
        let cls = if cls_len > 0 {
            String::from_utf16_lossy(&cls_buf[..cls_len as usize])
        } else {
            String::new()
        };
        if matches!(
            cls.as_str(),
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "Windows.UI.Core.CoreWindow"
                | "NotifyIconOverflowWindow"
        ) {
            return BOOL(1);
        }

        // Skip cloaked UWP background/suspended apps (`ApplicationFrameWindow`) and app-cloaked
        // hidden helper windows (`DWM_CLOAKED_APP = 1` / `DWM_CLOAKED_INHERITED = 4`), while
        // keeping minimized Win32/DirectX fullscreen games (e.g. PUBG Alt-Tabbed to taskbar)
        // and Win32 windows hosted on another Virtual Desktop (`DWM_CLOAKED_SHELL = 2`).
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            let is_uwp_frame = cls == "ApplicationFrameWindow";
            let is_shell_only_cloak = cloaked == 2; // DWM_CLOAKED_SHELL
            if is_uwp_frame || (!is_minimized && !is_shell_only_cloak) {
                return BOOL(1);
            }
        }

        let Some(rect) = get_window_bounds(hwnd) else {
            return BOOL(1);
        };
        let w = (rect.right - rect.left).unsigned_abs();
        let h = (rect.bottom - rect.top).unsigned_abs();
        if w < 64 || h < 64 {
            return BOOL(1);
        }

        let (exe_stem, app_name) = app_detect::detect_window_exe_and_app_name(hwnd);
        let exe_lower = exe_stem.to_lowercase();
        if matches!(
            exe_lower.as_str(),
            "replayrs"
                | "replay_rs"
                | "amdreplayrs"
                | "amd_replay"
                | "textinputhost"
                | "shellexperiencehost"
                | "searchhost"
        ) {
            return BOOL(1);
        }

        ctx.list.push(WindowInfo {
            hwnd: hwnd.0 as usize,
            pid,
            title,
            exe_stem,
            app_name,
            width: w,
            height: h,
            is_minimized,
        });
        BOOL(1)
    }

    let mut ctx = EnumCtx {
        self_pid: unsafe { GetCurrentProcessId() },
        list: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    ctx.list
}

/// Resolve a configured target window by exact HWND first, then by executable stem + title match.
pub fn resolve_target_window(
    preferred_hwnd: usize,
    target_exe: &str,
    target_title: &str,
) -> Option<WindowInfo> {
    let windows = enumerate_capturable_windows();
    if preferred_hwnd != 0 {
        if let Some(exact) = windows.iter().find(|w| w.hwnd == preferred_hwnd) {
            if target_exe.is_empty() || exact.exe_stem.eq_ignore_ascii_case(target_exe) {
                return Some(exact.clone());
            }
        }
    }
    if !target_exe.is_empty() && !target_title.is_empty() {
        if let Some(m) = windows.iter().find(|w| {
            w.exe_stem.eq_ignore_ascii_case(target_exe)
                && w.title.eq_ignore_ascii_case(target_title)
        }) {
            return Some(m.clone());
        }
    }
    if !target_exe.is_empty() {
        if let Some(m) = windows
            .iter()
            .find(|w| w.exe_stem.eq_ignore_ascii_case(target_exe))
        {
            return Some(m.clone());
        }
    }
    if !target_title.is_empty() {
        let needle = target_title.to_lowercase();
        if let Some(m) = windows
            .iter()
            .find(|w| w.title.to_lowercase().contains(&needle))
        {
            return Some(m.clone());
        }
    }
    None
}

/// Consistent target-window matcher shared by Settings UI (current label, dropdown selection,
/// Native resolution lookup) and the System Tray menu checkmark.
/// Guards HWND reuse against an unrelated executable while supporting empty-`exe_stem`
/// anti-cheat/elevated windows cleanly via HWND or title match.
pub fn matches_target_window(cfg: &AppConfig, w: &WindowInfo) -> bool {
    let hwnd_matches = cfg.target_window_hwnd != 0
        && w.hwnd == cfg.target_window_hwnd
        && (cfg.target_window_exe.is_empty()
            || w.exe_stem.is_empty()
            || w.exe_stem.eq_ignore_ascii_case(&cfg.target_window_exe));
    hwnd_matches
        || (!cfg.target_window_exe.is_empty()
            && w.exe_stem.eq_ignore_ascii_case(&cfg.target_window_exe)
            && w.title == cfg.target_window_title)
        || (cfg.target_window_exe.is_empty()
            && !cfg.target_window_title.is_empty()
            && w.title == cfg.target_window_title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, ShowWindow, SW_SHOWMINIMIZED, WINDOW_EX_STYLE,
        WS_OVERLAPPEDWINDOW,
    };

    #[test]
    fn get_window_bounds_recovers_restored_rect_for_minimized_window() {
        unsafe {
            // Use 640x360 so Windows does not clamp the restored window width on smaller
            // headless/CI virtual displays (e.g. 1024x768), while still proving we recover
            // the non-minimized rect instead of the minimized (-32000, -32000) coordinates.
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("ReplayRS_MinimizedTest"),
                WS_OVERLAPPEDWINDOW,
                60,
                60,
                640,
                360,
                HWND::default(),
                None,
                None,
                None,
            )
            .expect("CreateWindowExW test window");

            let _ = ShowWindow(hwnd, SW_SHOWMINIMIZED);
            assert!(IsIconic(hwnd).as_bool(), "Test window should be minimized");

            let bounds = get_window_bounds(hwnd).expect("Minimized window must return restored bounds");
            let w = (bounds.right - bounds.left).unsigned_abs();
            let h = (bounds.bottom - bounds.top).unsigned_abs();
            let _ = DestroyWindow(hwnd);

            assert!(
                w >= 600 && h >= 320 && bounds.left > -10000 && bounds.top > -10000,
                "Expected restored ~640x360 bounds for minimized window, got {}x{} ({:?})",
                w,
                h,
                bounds
            );
        }
    }
}

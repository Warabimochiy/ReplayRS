use crate::app_detect;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTONEAREST};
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
    EnumWindows, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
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
}

impl WindowInfo {
    pub fn display_label(&self) -> String {
        let short_title: String = if self.title.chars().count() > 42 {
            format!("{}…", self.title.chars().take(42).collect::<String>())
        } else {
            self.title.clone()
        };
        if !self.app_name.is_empty()
            && self.app_name != "Desktop"
            && !short_title
                .to_lowercase()
                .contains(&self.app_name.to_lowercase())
        {
            format!(
                "[{}] {} ({}×{})",
                self.app_name, short_title, self.width, self.height
            )
        } else {
            format!("{} ({}×{})", short_title, self.width, self.height)
        }
    }

    pub fn menu_label(&self) -> String {
        let short_title: String = if self.title.chars().count() > 34 {
            format!("{}…", self.title.chars().take(34).collect::<String>())
        } else {
            self.title.clone()
        };
        if !self.app_name.is_empty()
            && self.app_name != "Desktop"
            && !short_title
                .to_lowercase()
                .contains(&self.app_name.to_lowercase())
        {
            format!("[{}] {}", self.app_name, short_title)
        } else {
            short_title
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

pub fn get_window_bounds(hwnd: HWND) -> Option<RECT> {
    unsafe {
        if hwnd.0.is_null() || !IsWindow(hwnd).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && rect.right > rect.left
            && rect.bottom > rect.top
        {
            return Some(rect);
        }
        if GetWindowRect(hwnd, &mut rect).is_ok() && rect.right > rect.left && rect.bottom > rect.top
        {
            return Some(rect);
        }
        None
    }
}

pub fn enumerate_capturable_windows() -> Vec<WindowInfo> {
    struct EnumCtx {
        self_pid: u32,
        list: Vec<WindowInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);

        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }

        // Skip cloaked UWP / virtual desktop background windows
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }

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
        if cls_len > 0 {
            let cls = String::from_utf16_lossy(&cls_buf[..cls_len as usize]);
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
        }

        let Some(rect) = get_window_bounds(hwnd) else {
            return BOOL(1);
        };
        let w = (rect.right - rect.left).unsigned_abs();
        let h = (rect.bottom - rect.top).unsigned_abs();
        if w < 64 || h < 64 {
            return BOOL(1);
        }

        let exe_stem = app_detect::query_hwnd_exe_stem(hwnd);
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

        let app_name = app_detect::detect_app_name_for_hwnd(hwnd);
        ctx.list.push(WindowInfo {
            hwnd: hwnd.0 as usize,
            pid,
            title,
            exe_stem,
            app_name,
            width: w,
            height: h,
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

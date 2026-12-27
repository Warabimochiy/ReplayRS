use crate::config::OverlayCorner;
use crate::i18n::ResolvedLang;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
    D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_REGULAR,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmIsCompositionEnabled, DwmSetWindowAttribute,
    DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, EndPaint,
    GetMonitorInfoW, InvalidateRect, MonitorFromPoint, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};
#[cfg(target_pointer_width = "32")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
    RegisterClassW, SetLayeredWindowAttributes, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, TranslateMessage, GWLP_USERDATA, HWND_TOPMOST, LWA_ALPHA, MSG, PM_REMOVE,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

#[cfg(target_pointer_width = "64")]
#[inline]
unsafe fn get_window_userdata(hwnd: HWND) -> isize {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA)
}

#[cfg(target_pointer_width = "32")]
#[inline]
unsafe fn get_window_userdata(hwnd: HWND) -> isize {
    GetWindowLongW(hwnd, GWLP_USERDATA) as isize
}

#[cfg(target_pointer_width = "64")]
#[inline]
unsafe fn set_window_userdata(hwnd: HWND, val: isize) {
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, val);
}

#[cfg(target_pointer_width = "32")]
#[inline]
unsafe fn set_window_userdata(hwnd: HWND, val: isize) {
    SetWindowLongW(hwnd, GWLP_USERDATA, val as i32);
}

static OVERLAY_GEN: AtomicU64 = AtomicU64::new(0);
static TOAST_VISIBLE_COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const OVERLAY_CLASS: &str = "ReplayRS_AcrylicHudClass";
const PILL_CLASS: &str = "ReplayRS_RecPillClass";

const TOAST_LOGICAL_W: f32 = 340.0;
const TOAST_LOGICAL_H: f32 = 68.0;
const PILL_LOGICAL_W: f32 = 128.0;
const PILL_LOGICAL_H: f32 = 32.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayTone {
    Success,
    Recording,
    Error,
    Info,
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut AccentPolicy,
    cb_data: usize,
}

type FnSetWindowCompositionAttribute =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32;

/// Premultiplied 32-bit DIB backing buffer owned by an Acrylic HUD window (RAII cleanup, zero GDI leaks).
struct HudBackbuffer {
    dc: HDC,
    hbm: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
}

impl HudBackbuffer {
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let mut bits = std::ptr::null_mut();
        let Ok(hbm) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let old_obj = SelectObject(dc, hbm);
        let slice = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        slice.fill(0);
        Some(Self {
            dc,
            hbm,
            old_obj,
            bits: bits as *mut u32,
            w,
            h,
        })
    }

    unsafe fn clear_transparent(&mut self) {
        if !self.bits.is_null() {
            let slice = std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize);
            slice.fill(0);
        }
    }
}

impl Drop for HudBackbuffer {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.dc, self.old_obj);
            let _ = DeleteObject(self.hbm);
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Show a subtle dark Acrylic glassmorphism notification toast (Direct2D + DirectWrite, Per-Monitor DPI,
/// rcWork-clamped, zero-idle-redraw during hold, optional WDA_EXCLUDEFROMCAPTURE).
pub fn show_overlay_notification(
    monitor_index: usize,
    corner: OverlayCorner,
    duration_ms: u32,
    exclude_from_capture: bool,
    lang: ResolvedLang,
    tone: OverlayTone,
    title: String,
    subtitle: String,
) {
    let my_gen = OVERLAY_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    let _ = thread::Builder::new()
        .name("hud_acrylic_toast".to_string())
        .spawn(move || {
            run_toast_thread(
                my_gen,
                monitor_index,
                corner,
                duration_ms,
                exclude_from_capture,
                lang,
                tone,
                &title,
                &subtitle,
            );
        });
}

/// Handle controlling the optional minimal frosted-glass live recording pill (`● REC 01:24`).
pub struct LiveRecPillHandle {
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LiveRecPillHandle {
    pub fn start(
        monitor_index: usize,
        corner: OverlayCorner,
        exclude_from_capture: bool,
    ) -> Option<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = stop_flag.clone();
        let worker = thread::Builder::new()
            .name("hud_rec_pill".to_string())
            .spawn(move || {
                run_rec_pill_thread(monitor_index, corner, exclude_from_capture, stop_c);
            })
            .ok()?;
        Some(Self {
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LiveRecPillHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

struct ToastVisibleGuard;

impl ToastVisibleGuard {
    fn enter(_my_gen: u64) -> Self {
        TOAST_VISIBLE_COUNT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ToastVisibleGuard {
    fn drop(&mut self) {
        let mut cur = TOAST_VISIBLE_COUNT.load(Ordering::Acquire);
        while cur > 0 {
            match TOAST_VISIBLE_COUNT.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

/// Query Per-Monitor work area (`rcWork` so taskbar is never obscured) and DPI scale factor.
fn get_monitor_work_and_dpi(monitor_index: usize) -> (RECT, f32) {
    let mut raw_rect = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    let mut first_rect: Option<RECT> = None;
    let mut found_exact = false;
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut idx = 0usize;
            let mut adapter_idx = 0u32;
            'outer: while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                let mut out_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(out_idx) {
                    if let Ok(desc) = output.GetDesc() {
                        if desc.AttachedToDesktop.as_bool() {
                            if first_rect.is_none() {
                                first_rect = Some(desc.DesktopCoordinates);
                            }
                            if idx == monitor_index {
                                raw_rect = desc.DesktopCoordinates;
                                found_exact = true;
                                break 'outer;
                            }
                            idx += 1;
                        }
                    }
                    out_idx += 1;
                }
                adapter_idx += 1;
            }
        }
        if !found_exact {
            if let Some(fr) = first_rect {
                raw_rect = fr;
            }
        }

        let center = POINT {
            x: (raw_rect.left + raw_rect.right) / 2,
            y: (raw_rect.top + raw_rect.bottom) / 2,
        };
        let hmon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        let mut work = raw_rect;
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            work = mi.rcWork;
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x >= 96
        {
            (dpi_x as f32 / 96.0).clamp(1.0, 3.0)
        } else {
            1.0
        };
        (work, scale)
    }
}

/// Enable Windows 10/11 dark Acrylic blur behind + rounded corners + subtle glass hairline border.
/// Returns `true` if DWM Acrylic backdrop succeeded, `false` if opaque dark backing should be drawn.
unsafe fn apply_acrylic_glass_style(hwnd: HWND, exclude_from_capture: bool, gradient_abgr: u32) -> bool {
    let affinity = if exclude_from_capture {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    let _ = SetWindowDisplayAffinity(hwnd, affinity);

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

    let corner = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &corner as *const _ as *const _,
        std::mem::size_of_val(&corner) as u32,
    );

    let border_bgr: u32 = 0x0046423E;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border_bgr as *const u32 as *const _,
        std::mem::size_of::<u32>() as u32,
    );

    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

    let dwm_ok = DwmIsCompositionEnabled().map(|b| b.as_bool()).unwrap_or(false);
    if !dwm_ok {
        return false;
    }

    if let Ok(user32) = GetModuleHandleW(PCWSTR(to_wide("user32.dll").as_ptr())) {
        if let Some(proc) = GetProcAddress(user32, windows::core::s!("SetWindowCompositionAttribute")) {
            let func: FnSetWindowCompositionAttribute = std::mem::transmute(proc);
            let mut policy = AccentPolicy {
                accent_state: 4, // ACCENT_ENABLE_ACRYLICBLURBEHIND
                accent_flags: 2,
                gradient_color: gradient_abgr,
                animation_id: 0,
            };
            let mut data = WindowCompositionAttribData {
                attrib: 19, // WCA_ACCENT_POLICY
                pv_data: &mut policy,
                cb_data: std::mem::size_of::<AccentPolicy>(),
            };
            return func(hwnd, &mut data) != 0;
        }
    }
    false
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let ptr = get_window_userdata(hwnd) as *const HudBackbuffer;
            if !ptr.is_null() {
                let bb = &*ptr;
                let _ = BitBlt(hdc, 0, 0, bb.w, bb.h, bb.dc, 0, 0, SRCCOPY);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }))
    .unwrap_or(LRESULT(0))
}

#[allow(clippy::too_many_arguments)]
fn run_toast_thread(
    my_gen: u64,
    monitor_index: usize,
    corner: OverlayCorner,
    duration_ms: u32,
    exclude_from_capture: bool,
    lang: ResolvedLang,
    tone: OverlayTone,
    title: &str,
    subtitle: &str,
) {
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(OVERLAY_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let (work, scale) = get_monitor_work_and_dpi(monitor_index);
        let w = (TOAST_LOGICAL_W * scale).round() as i32;
        let h = (TOAST_LOGICAL_H * scale).round() as i32;
        let margin = (22.0 * scale).round() as i32;

        let (base_x, base_y) = match corner {
            OverlayCorner::TopRight => (work.right - w - margin, work.top + margin),
            OverlayCorner::TopLeft => (work.left + margin, work.top + margin),
            OverlayCorner::BottomRight => (work.right - w - margin, work.bottom - h - margin),
            OverlayCorner::BottomLeft => (work.left + margin, work.bottom - h - margin),
        };

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            PCWSTR(cls.as_ptr()),
            PCWSTR(to_wide("ReplayRS HUD").as_ptr()),
            WS_POPUP,
            base_x,
            base_y,
            w,
            h,
            None,
            None,
            hinst,
            None,
        ) else {
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let Some(mut bb) = HudBackbuffer::new(w, h) else {
            let _ = DestroyWindow(hwnd);
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        // Dark smoked obsidian Acrylic tint (ABGR: alpha=0xB8, #16171B)
        let acrylic_ok = apply_acrylic_glass_style(hwnd, exclude_from_capture, 0xB81B_1716);
        if !render_toast_d2d(&mut bb, scale, lang, tone, title, subtitle, !acrylic_ok) {
            let _ = DestroyWindow(hwnd);
            if com_ok {
                CoUninitialize();
            }
            return;
        }
        set_window_userdata(hwnd, &bb as *const HudBackbuffer as isize);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(hwnd, None, false);

        let _visible_guard = ToastVisibleGuard::enter(my_gen);

        let slide_px = (12.0 * scale).round();
        let slide_y_dir = match corner {
            OverlayCorner::TopRight | OverlayCorner::TopLeft => -1.0f32,
            OverlayCorner::BottomRight | OverlayCorner::BottomLeft => 1.0f32,
        };

        // Phase 1: Smooth cubic ease-out fade-in (180ms)
        let fade_in_ms = 180.0f32;
        let t_in = Instant::now();
        let mut msg = MSG::default();
        loop {
            pump_messages(hwnd, &mut msg);
            if OVERLAY_GEN.load(Ordering::Relaxed) != my_gen {
                break;
            }
            let el = t_in.elapsed().as_secs_f32() * 1000.0;
            let p = (el / fade_in_ms).clamp(0.0, 1.0);
            let ease = 1.0 - (1.0 - p).powi(3);
            let alpha = (ease * 255.0).round().clamp(0.0, 255.0) as u8;
            let dy = ((1.0 - ease) * slide_px * slide_y_dir).round() as i32;
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                base_x,
                base_y + dy,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
            if p >= 1.0 {
                break;
            }
            thread::sleep(Duration::from_millis(14));
        }

        // Phase 2: Static Hold (ZERO 60Hz redraws! Only check gen/messages every 40ms)
        if OVERLAY_GEN.load(Ordering::Relaxed) == my_gen {
            let hold_dur = Duration::from_millis(duration_ms.clamp(900, 6000) as u64);
            let t_hold = Instant::now();
            while t_hold.elapsed() < hold_dur {
                pump_messages(hwnd, &mut msg);
                if OVERLAY_GEN.load(Ordering::Relaxed) != my_gen {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
        }

        // Phase 3: Smooth fade-out (280ms)
        if OVERLAY_GEN.load(Ordering::Relaxed) == my_gen {
            let fade_out_ms = 280.0f32;
            let t_out = Instant::now();
            loop {
                pump_messages(hwnd, &mut msg);
                if OVERLAY_GEN.load(Ordering::Relaxed) != my_gen {
                    break;
                }
                let el = t_out.elapsed().as_secs_f32() * 1000.0;
                let p = (el / fade_out_ms).clamp(0.0, 1.0);
                let ease = 1.0 - p * p;
                let alpha = (ease * 255.0).round().clamp(0.0, 255.0) as u8;
                let dy = (p * slide_px * 0.55 * slide_y_dir).round() as i32;
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    base_x,
                    base_y + dy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
                if p >= 1.0 {
                    break;
                }
                thread::sleep(Duration::from_millis(14));
            }
        }

        drop(_visible_guard);

        set_window_userdata(hwnd, 0);
        let _ = DestroyWindow(hwnd);
        drop(bb);

        if com_ok {
            CoUninitialize();
        }
    }
}

fn run_rec_pill_thread(
    monitor_index: usize,
    corner: OverlayCorner,
    exclude_from_capture: bool,
    stop: Arc<AtomicBool>,
) {
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(PILL_CLASS);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let (work, scale) = get_monitor_work_and_dpi(monitor_index);
        let w = (PILL_LOGICAL_W * scale).round() as i32;
        let h = (PILL_LOGICAL_H * scale).round() as i32;
        let margin = (22.0 * scale).round() as i32;
        let toast_offset = ((TOAST_LOGICAL_H + 10.0) * scale).round() as i32;

        let base_pos = |shifted: bool| -> (i32, i32) {
            let dy = if shifted { toast_offset } else { 0 };
            match corner {
                OverlayCorner::TopRight => (work.right - w - margin, work.top + margin + dy),
                OverlayCorner::TopLeft => (work.left + margin, work.top + margin + dy),
                OverlayCorner::BottomRight => (work.right - w - margin, work.bottom - h - margin - dy),
                OverlayCorner::BottomLeft => (work.left + margin, work.bottom - h - margin - dy),
            }
        };

        let (init_x, init_y) = base_pos(TOAST_VISIBLE_COUNT.load(Ordering::Acquire) > 0);

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;

        let Ok(hwnd) = CreateWindowExW(
            ex_style,
            PCWSTR(cls.as_ptr()),
            PCWSTR(to_wide("ReplayRS REC").as_ptr()),
            WS_POPUP,
            init_x,
            init_y,
            w,
            h,
            None,
            None,
            hinst,
            None,
        ) else {
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let Some(mut bb) = HudBackbuffer::new(w, h) else {
            let _ = DestroyWindow(hwnd);
            if com_ok {
                CoUninitialize();
            }
            return;
        };

        let acrylic_ok = apply_acrylic_glass_style(hwnd, exclude_from_capture, 0xC218_1615);
        set_window_userdata(hwnd, &bb as *const HudBackbuffer as isize);

        let started = Instant::now();
        let mut last_sec: u64 = u64::MAX;
        let mut last_shifted = TOAST_VISIBLE_COUNT.load(Ordering::Acquire) > 0;
        let pill_renderer = RecPillD2dRenderer::new(scale, !acrylic_ok);

        if let Some(ref r) = pill_renderer {
            r.render(&mut bb, 0);
        }
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 245, LWA_ALPHA);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = InvalidateRect(hwnd, None, false);

        let mut msg = MSG::default();
        while !stop.load(Ordering::Relaxed) {
            pump_messages(hwnd, &mut msg);

            let shifted = TOAST_VISIBLE_COUNT.load(Ordering::Acquire) > 0;
            if shifted != last_shifted {
                last_shifted = shifted;
                let (nx, ny) = base_pos(shifted);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }

            let cur_sec = started.elapsed().as_secs();
            if cur_sec != last_sec {
                last_sec = cur_sec;
                if let Some(ref r) = pill_renderer {
                    r.render(&mut bb, cur_sec);
                }
                let _ = InvalidateRect(hwnd, None, false);
            }

            thread::sleep(Duration::from_millis(80));
        }

        drop(pill_renderer);
        set_window_userdata(hwnd, 0);
        let _ = DestroyWindow(hwnd);
        drop(bb);

        if com_ok {
            CoUninitialize();
        }
    }
}

unsafe fn pump_messages(hwnd: HWND, msg: &mut MSG) {
    while PeekMessageW(msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
        let _ = TranslateMessage(msg);
        DispatchMessageW(msg);
    }
}

/// Direct2D + DirectWrite renderer for the Acrylic Glassmorphism notification toast.
unsafe fn render_toast_d2d(
    bb: &mut HudBackbuffer,
    scale: f32,
    lang: ResolvedLang,
    tone: OverlayTone,
    title: &str,
    subtitle: &str,
    solid_fallback: bool,
) -> bool {
    let Ok(d2d_factory): Result<ID2D1Factory, _> =
        D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
    else {
        return false;
    };
    let Ok(dw_factory): Result<IDWriteFactory, _> =
        DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
    else {
        return false;
    };

    let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        ..Default::default()
    };

    let Ok(rt): Result<ID2D1DCRenderTarget, _> = d2d_factory.CreateDCRenderTarget(&rt_props) else {
        return false;
    };

    let bind_rect = RECT {
        left: 0,
        top: 0,
        right: bb.w,
        bottom: bb.h,
    };
    if rt.BindDC(bb.dc, &bind_rect).is_err() {
        return false;
    }

    bb.clear_transparent();
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    rt.BeginDraw();
    rt.Clear(Some(&D2D1_COLOR_F {
        r: if solid_fallback { 0.095 } else { 0.0 },
        g: if solid_fallback { 0.098 } else { 0.0 },
        b: if solid_fallback { 0.115 } else { 0.0 },
        a: if solid_fallback { 0.94 } else { 0.0 },
    }));

    let lw = TOAST_LOGICAL_W;
    let lh = TOAST_LOGICAL_H;

    // Accent palette (Apple HIG Dark)
    let (acc_r, acc_g, acc_b) = match tone {
        OverlayTone::Success => (0.188f32, 0.820f32, 0.345f32),  // macOS Green #30D158
        OverlayTone::Recording => (1.000f32, 0.271f32, 0.227f32), // macOS Red #FF453A
        OverlayTone::Error => (1.000f32, 0.271f32, 0.227f32),     // macOS Red #FF453A
        OverlayTone::Info => (0.039f32, 0.518f32, 1.000f32),      // macOS Blue #0A84FF
    };

    // 1. Subtle glass surface wash + delicate top-down luminance sheen over real Acrylic blur
    let sheen_stops = [
        D2D1_GRADIENT_STOP {
            position: 0.0,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.085 },
        },
        D2D1_GRADIENT_STOP {
            position: 0.42,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.015 },
        },
        D2D1_GRADIENT_STOP {
            position: 1.0,
            color: D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.06 },
        },
    ];
    if let Ok(stop_coll) = rt.CreateGradientStopCollection(
        &sheen_stops,
        windows::Win32::Graphics::Direct2D::D2D1_GAMMA_2_2,
        windows::Win32::Graphics::Direct2D::D2D1_EXTEND_MODE_CLAMP,
    ) {
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 },
            endPoint: D2D_POINT_2F { x: 0.0, y: lh },
        };
        if let Ok(sheen_brush) = rt.CreateLinearGradientBrush(&props, None, &stop_coll) {
            rt.FillRectangle(
                &D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: lw,
                    bottom: lh,
                },
                &sheen_brush,
            );
        }
    }

    // 2. Delicate top-edge specular glass highlight line (Apple / Fluent 2 Acrylic signature)
    let top_stops = [
        D2D1_GRADIENT_STOP {
            position: 0.0,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.04 },
        },
        D2D1_GRADIENT_STOP {
            position: 0.25,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.24 },
        },
        D2D1_GRADIENT_STOP {
            position: 0.75,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.20 },
        },
        D2D1_GRADIENT_STOP {
            position: 1.0,
            color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.04 },
        },
    ];
    if let Ok(stop_coll) = rt.CreateGradientStopCollection(
        &top_stops,
        windows::Win32::Graphics::Direct2D::D2D1_GAMMA_2_2,
        windows::Win32::Graphics::Direct2D::D2D1_EXTEND_MODE_CLAMP,
    ) {
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: D2D_POINT_2F { x: 0.0, y: 0.5 },
            endPoint: D2D_POINT_2F { x: lw, y: 0.5 },
        };
        if let Ok(top_brush) = rt.CreateLinearGradientBrush(&props, None, &stop_coll) {
            rt.DrawLine(
                D2D_POINT_2F { x: 8.0, y: 0.75 },
                D2D_POINT_2F { x: lw - 8.0, y: 0.75 },
                &top_brush,
                1.25,
                None,
            );
        }
    }

    // 3. Frosted Accent Circular Badge on Left
    let cx = 34.0f32;
    let cy = lh * 0.5;
    let badge_r = 16.0f32;

    if let Ok(tint_brush) = rt.CreateSolidColorBrush(
        &D2D1_COLOR_F {
            r: acc_r,
            g: acc_g,
            b: acc_b,
            a: 0.20,
        },
        None,
    ) {
        rt.FillEllipse(
            &D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: badge_r,
                radiusY: badge_r,
            },
            &tint_brush,
        );
    }

    if let Ok(rim_brush) = rt.CreateSolidColorBrush(
        &D2D1_COLOR_F {
            r: acc_r,
            g: acc_g,
            b: acc_b,
            a: 0.55,
        },
        None,
    ) {
        rt.DrawEllipse(
            &D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: badge_r - 0.5,
                radiusY: badge_r - 0.5,
            },
            &rim_brush,
            1.15,
            None,
        );
    }

    if let Ok(glyph_brush) = rt.CreateSolidColorBrush(
        &D2D1_COLOR_F {
            r: acc_r * 0.45 + 0.55,
            g: acc_g * 0.45 + 0.55,
            b: acc_b * 0.45 + 0.55,
            a: 0.98,
        },
        None,
    ) {
        match tone {
            OverlayTone::Success => {
                rt.DrawLine(
                    D2D_POINT_2F { x: cx - 5.5, y: cy + 0.4 },
                    D2D_POINT_2F { x: cx - 1.4, y: cy + 4.4 },
                    &glyph_brush,
                    2.1,
                    None,
                );
                rt.DrawLine(
                    D2D_POINT_2F { x: cx - 1.4, y: cy + 4.4 },
                    D2D_POINT_2F { x: cx + 6.0, y: cy - 4.2 },
                    &glyph_brush,
                    2.1,
                    None,
                );
            }
            OverlayTone::Recording => {
                if let Ok(rec_brush) = rt.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: acc_r,
                        g: acc_g,
                        b: acc_b,
                        a: 1.0,
                    },
                    None,
                ) {
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: cx, y: cy },
                            radiusX: 5.5,
                            radiusY: 5.5,
                        },
                        &rec_brush,
                    );
                }
            }
            OverlayTone::Error => {
                rt.DrawLine(
                    D2D_POINT_2F { x: cx, y: cy - 6.0 },
                    D2D_POINT_2F { x: cx, y: cy + 1.2 },
                    &glyph_brush,
                    2.2,
                    None,
                );
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: cx, y: cy + 5.2 },
                        radiusX: 1.4,
                        radiusY: 1.4,
                    },
                    &glyph_brush,
                );
            }
            OverlayTone::Info => {
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: cx, y: cy - 4.8 },
                        radiusX: 1.35,
                        radiusY: 1.35,
                    },
                    &glyph_brush,
                );
                rt.DrawLine(
                    D2D_POINT_2F { x: cx, y: cy - 1.2 },
                    D2D_POINT_2F { x: cx, y: cy + 5.8 },
                    &glyph_brush,
                    2.1,
                    None,
                );
            }
        }
    }

    // 4. Crisp DirectWrite Title & Subtitle (language-native font + locale)
    let (font_name, loc_name) = lang.directwrite_font_and_locale();
    let font_family = to_wide(font_name);
    let locale = to_wide(loc_name);
    let title_fmt: Option<IDWriteTextFormat> = dw_factory
        .CreateTextFormat(
            PCWSTR(font_family.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            13.8,
            PCWSTR(locale.as_ptr()),
        )
        .ok();
    let sub_fmt: Option<IDWriteTextFormat> = dw_factory
        .CreateTextFormat(
            PCWSTR(font_family.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            11.4,
            PCWSTR(locale.as_ptr()),
        )
        .ok();

    let trimming = DWRITE_TRIMMING {
        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        delimiter: 0,
        delimiterCount: 0,
    };

    if let (Some(tf), Ok(title_brush)) = (
        title_fmt,
        rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 0.96,
                g: 0.96,
                b: 0.97,
                a: 0.98,
            },
            None,
        ),
    ) {
        let _ = tf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        let _ = tf.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = tf.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        if let Ok(ellipsis) = dw_factory.CreateEllipsisTrimmingSign(&tf) {
            let _ = tf.SetTrimming(&trimming, &ellipsis);
        }
        let w_title: Vec<u16> = title.encode_utf16().collect();
        rt.DrawText(
            &w_title,
            &tf,
            &D2D_RECT_F {
                left: 62.0,
                top: 12.0,
                right: lw - 16.0,
                bottom: 35.0,
            },
            &title_brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    if let (Some(sf), Ok(sub_brush)) = (
        sub_fmt,
        rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 0.69,
                g: 0.70,
                b: 0.74,
                a: 0.94,
            },
            None,
        ),
    ) {
        let _ = sf.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        let _ = sf.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = sf.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        if let Ok(ellipsis) = dw_factory.CreateEllipsisTrimmingSign(&sf) {
            let _ = sf.SetTrimming(&trimming, &ellipsis);
        }
        let w_sub: Vec<u16> = subtitle.encode_utf16().collect();
        rt.DrawText(
            &w_sub,
            &sf,
            &D2D_RECT_F {
                left: 62.0,
                top: 35.0,
                right: lw - 16.0,
                bottom: 56.0,
            },
            &sub_brush,
            windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }

    rt.EndDraw(None, None).is_ok()
}

/// Cached Direct2D + DirectWrite resources for the live recording pill (`● REC 01:24`)
/// so the 1Hz timer update avoids recreating COM factories every second.
struct RecPillD2dRenderer {
    _d2d_factory: ID2D1Factory,
    _dw_factory: IDWriteFactory,
    rt: ID2D1DCRenderTarget,
    text_fmt: Option<IDWriteTextFormat>,
    solid_fallback: bool,
}

impl RecPillD2dRenderer {
    unsafe fn new(scale: f32, solid_fallback: bool) -> Option<Self> {
        let d2d_factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
        let dw_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * scale,
            dpiY: 96.0 * scale,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            ..Default::default()
        };
        let rt: ID2D1DCRenderTarget = d2d_factory.CreateDCRenderTarget(&rt_props).ok()?;
        let locale = to_wide("en-US");
        // Verify family existence via IDWriteFontCollection::FindFamilyName before CreateTextFormat,
        // because CreateTextFormat returns S_OK even for non-existent font names (silently falling back
        // to proportional Segoe UI on Windows 10 where Cascadia Mono is absent!).
        let chosen_mono = pick_installed_dwrite_font(&dw_factory, &["Cascadia Mono", "Consolas", "Segoe UI"]);
        let font_family = to_wide(chosen_mono);
        let text_fmt = dw_factory
            .CreateTextFormat(
                PCWSTR(font_family.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                12.0,
                PCWSTR(locale.as_ptr()),
            )
            .ok();
        if let Some(ref fmt) = text_fmt {
            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
            let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        }
        Some(Self {
            _d2d_factory: d2d_factory,
            _dw_factory: dw_factory,
            rt,
            text_fmt,
            solid_fallback,
        })
    }

    unsafe fn render(&self, bb: &mut HudBackbuffer, elapsed_secs: u64) {
        let bind_rect = RECT {
            left: 0,
            top: 0,
            right: bb.w,
            bottom: bb.h,
        };
        if self.rt.BindDC(bb.dc, &bind_rect).is_err() {
            return;
        }
        let rt = &self.rt;

        bb.clear_transparent();
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F {
            r: if self.solid_fallback { 0.10 } else { 0.0 },
            g: if self.solid_fallback { 0.09 } else { 0.0 },
            b: if self.solid_fallback { 0.095 } else { 0.0 },
            a: if self.solid_fallback { 0.94 } else { 0.0 },
        }));

        let lw = PILL_LOGICAL_W;
        let lh = PILL_LOGICAL_H;

        // Subtle glass top edge highlight
        if let Ok(hi_brush) = rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 0.16,
            },
            None,
        ) {
            rt.DrawLine(
                D2D_POINT_2F { x: 8.0, y: 0.75 },
                D2D_POINT_2F { x: lw - 8.0, y: 0.75 },
                &hi_brush,
                1.0,
                None,
            );
        }

        // Subtle rounded inner sheen
        if let Ok(wash) = rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 0.27,
                b: 0.23,
                a: 0.055,
            },
            None,
        ) {
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 0.0,
                        top: 0.0,
                        right: lw,
                        bottom: lh,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                },
                &wash,
            );
        }

        // Subtle pulsing macOS Ruby REC dot
        let dot_x = 17.0f32;
        let dot_y = lh * 0.5;
        let pulse_halo = if elapsed_secs % 2 == 0 { 0.34 } else { 0.16 };
        if let Ok(halo) = rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 0.271,
                b: 0.227,
                a: pulse_halo,
            },
            None,
        ) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: dot_x, y: dot_y },
                    radiusX: 7.2,
                    radiusY: 7.2,
                },
                &halo,
            );
        }
        if let Ok(dot) = rt.CreateSolidColorBrush(
            &D2D1_COLOR_F {
                r: 1.0,
                g: 0.271,
                b: 0.227,
                a: 0.98,
            },
            None,
        ) {
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: dot_x, y: dot_y },
                    radiusX: 4.1,
                    radiusY: 4.1,
                },
                &dot,
            );
        }

        // Crisp tabular timer text: "REC 01:24" or "REC 1:02:04" (supports multi-hour recordings without clipping)
        let txt = if elapsed_secs >= 3600 {
            let hrs = elapsed_secs / 3600;
            let mins = (elapsed_secs % 3600) / 60;
            let secs = elapsed_secs % 60;
            format!("REC {}:{:02}:{:02}", hrs, mins, secs)
        } else {
            let mins = elapsed_secs / 60;
            let secs = elapsed_secs % 60;
            format!("REC {:02}:{:02}", mins, secs)
        };
        if let (Some(ref fmt), Ok(txt_brush)) = (
            &self.text_fmt,
            rt.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.96,
                    g: 0.96,
                    b: 0.97,
                    a: 0.96,
                },
                None,
            ),
        ) {
            let wide_txt: Vec<u16> = txt.encode_utf16().collect();
            rt.DrawText(
                &wide_txt,
                fmt,
                &D2D_RECT_F {
                    left: 30.0,
                    top: 0.0,
                    right: lw - 8.0,
                    bottom: lh,
                },
                &txt_brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
            );
        }

        let _ = rt.EndDraw(None, None);
    }
}

unsafe fn pick_installed_dwrite_font<'a>(
    dw_factory: &IDWriteFactory,
    candidates: &[&'a str],
) -> &'a str {
    let mut coll = None;
    if dw_factory.GetSystemFontCollection(&mut coll, false).is_ok() {
        if let Some(fc) = coll {
            for &fam in candidates {
                let w = to_wide(fam);
                let mut idx = 0u32;
                let mut exists = windows::Win32::Foundation::BOOL(0);
                if fc.FindFamilyName(PCWSTR(w.as_ptr()), &mut idx, &mut exists).is_ok()
                    && exists.as_bool()
                {
                    return fam;
                }
            }
        }
    }
    candidates.last().copied().unwrap_or("Segoe UI")
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

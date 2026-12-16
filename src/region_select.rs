use crate::devices::{enumerate_monitors, MonitorInfo};
use crate::i18n::{self, ResolvedLang};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject,
    InvalidateRect, LineTo, MoveToEx, Rectangle, RoundRect, SelectObject, SetBkMode, SetTextColor,
    ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_SEMIBOLD, HDC, NULL_BRUSH,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
#[cfg(target_pointer_width = "64")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW};
#[cfg(target_pointer_width = "32")]
use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongW, SetWindowLongW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, LoadCursorW, RegisterClassW, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, GWLP_USERDATA, IDC_CROSS, LWA_ALPHA,
    LWA_COLORKEY, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_SHOW, WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WM_ACTIVATE,
    WM_CAPTURECHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_PAINT, WM_RBUTTONUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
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

const SELECTOR_CLASS: &str = "ReplayRS_RegionSelectorClass";
// Magenta colorkey: becomes 100% transparent live-through cutout inside selection
const COLORKEY_BGR: u32 = 0x00FF00FF;
// macOS Blue #0A84FF in BGR (0x00BBGGRR)
const MACOS_BLUE_BGR: u32 = 0x00FF840A;

#[derive(Debug, Clone, Copy)]
pub struct SelectedRegion {
    pub monitor_index: usize,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

struct SelectorState {
    vx: i32,
    vy: i32,
    vw: i32,
    vh: i32,
    monitors: Vec<MonitorInfo>,
    dragging: bool,
    start_x: i32,
    start_y: i32,
    cur_x: i32,
    cur_y: i32,
    too_small_hint: bool,
    has_been_active: bool,
    created_at: Instant,
    done: bool,
    result: Option<SelectedRegion>,
    back_dc: HDC,
    font_bold: windows::Win32::Graphics::Gdi::HFONT,
    lang: ResolvedLang,
}

impl SelectorState {
    fn current_local_rect(&self) -> RECT {
        RECT {
            left: self.start_x.min(self.cur_x),
            top: self.start_y.min(self.cur_y),
            right: self.start_x.max(self.cur_x),
            bottom: self.start_y.max(self.cur_y),
        }
    }

    fn resolve_region(&self) -> Option<SelectedRegion> {
        let local = self.current_local_rect();
        let raw_w = local.right - local.left;
        let raw_h = local.bottom - local.top;
        if raw_w < 32 || raw_h < 32 {
            return None;
        }

        let abs_l = self.vx + local.left;
        let abs_t = self.vy + local.top;
        let abs_r = self.vx + local.right;
        let abs_b = self.vy + local.bottom;

        let mut best_mon: Option<&MonitorInfo> = None;
        let mut best_area: i64 = 0;
        for m in &self.monitors {
            let il = abs_l.max(m.left);
            let it = abs_t.max(m.top);
            let ir = abs_r.min(m.right);
            let ib = abs_b.min(m.bottom);
            if ir > il && ib > it {
                let area = (ir - il) as i64 * (ib - it) as i64;
                if area > best_area {
                    best_area = area;
                    best_mon = Some(m);
                }
            }
        }

        let mon = best_mon.or_else(|| self.monitors.first())?;
        let cl = abs_l.clamp(mon.left, mon.right - 64);
        let ct = abs_t.clamp(mon.top, mon.bottom - 64);
        let cr = abs_r.clamp(cl + 64, mon.right);
        let cb = abs_b.clamp(ct + 64, mon.bottom);

        let rx = (cl - mon.left).max(0);
        let ry = (ct - mon.top).max(0);
        let rw = (((cr - cl) as u32) / 2 * 2).clamp(64, mon.width);
        let rh = (((cb - ct) as u32) / 2 * 2).clamp(64, mon.height);

        let rx = rx.min((mon.width.saturating_sub(rw)) as i32);
        let ry = ry.min((mon.height.saturating_sub(rh)) as i32);

        Some(SelectedRegion {
            monitor_index: mon.index,
            x: rx,
            y: ry,
            width: rw,
            height: rh,
        })
    }
}

/// Launch a native multi-monitor interactive drag-to-select region overlay.
/// Cleanly cancels on ESC, Right-click, or focus loss (`WM_ACTIVATE(WA_INACTIVE)`).
pub fn select_region_interactive(exclude_from_capture: bool, lang: ResolvedLang) -> Option<SelectedRegion> {
    let monitors = enumerate_monitors();
    if monitors.is_empty() {
        return None;
    }

    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw <= 0 || vh <= 0 {
            return None;
        }

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let cls = to_wide(SELECTOR_CLASS);
        let cursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(selector_wnd_proc),
            hInstance: hinst.into(),
            hCursor: cursor,
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let tr = i18n::strings(lang);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(cls.as_ptr()),
            PCWSTR(to_wide(tr.region_win_title).as_ptr()),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            hinst,
            None,
        ) else {
            return None;
        };

        if exclude_from_capture {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }

        let _ = SetLayeredWindowAttributes(
            hwnd,
            COLORREF(COLORKEY_BGR),
            148,
            LWA_ALPHA | LWA_COLORKEY,
        );

        let screen_dc = windows::Win32::Graphics::Gdi::GetDC(hwnd);
        let back_dc = CreateCompatibleDC(screen_dc);
        let back_bmp = CreateCompatibleBitmap(screen_dc, vw, vh);
        let old_bmp = SelectObject(back_dc, back_bmp);
        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(hwnd, screen_dc);

        let font_face = to_wide(lang.gdi_font_face());
        let font_bold = CreateFontW(
            -16,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(font_face.as_ptr()),
        );

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);

        let mut state = Box::new(SelectorState {
            vx,
            vy,
            vw,
            vh,
            monitors,
            dragging: false,
            start_x: pt.x - vx,
            start_y: pt.y - vy,
            cur_x: pt.x - vx,
            cur_y: pt.y - vy,
            too_small_hint: false,
            has_been_active: false,
            created_at: Instant::now(),
            done: false,
            result: None,
            back_dc,
            font_bold,
            lang,
        });

        let state_ptr = &mut *state as *mut SelectorState;
        set_window_userdata(hwnd, state_ptr as isize);

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(hwnd, None, false);

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        set_window_userdata(hwnd, 0);
        let _ = ReleaseCapture();
        let _ = DestroyWindow(hwnd);

        let _ = SelectObject(back_dc, old_bmp);
        let _ = DeleteObject(back_bmp);
        let _ = DeleteDC(back_dc);
        let _ = DeleteObject(font_bold);

        state.result
    }
}

unsafe extern "system" fn selector_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = get_window_userdata(hwnd) as *mut SelectorState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let st = &mut *ptr;

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_ACTIVATE => {
            let state_code = (wparam.0 & 0xFFFF) as u32;
            if state_code == WA_INACTIVE {
                // Clean cancel if Alt+Tab or another window steals focus AFTER activation & startup grace
                if st.has_been_active && st.created_at.elapsed() >= Duration::from_millis(200) {
                    st.result = None;
                    st.done = true;
                }
            } else {
                st.has_been_active = true;
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 == 0x1B {
                st.result = None;
                st.done = true;
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            st.result = None;
            st.done = true;
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            st.dragging = true;
            st.too_small_hint = false;
            st.start_x = x;
            st.start_y = y;
            st.cur_x = x;
            st.cur_y = y;
            SetCapture(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            st.cur_x = x;
            st.cur_y = y;
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.dragging {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                st.cur_x = x;
                st.cur_y = y;
                st.dragging = false;
                let _ = ReleaseCapture();
                if let Some(reg) = st.resolve_region() {
                    st.result = Some(reg);
                    st.done = true;
                } else {
                    st.too_small_hint = true;
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            if st.dragging {
                st.dragging = false;
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_selector(st);
            let _ = BitBlt(hdc, 0, 0, st.vw, st.vh, st.back_dc, 0, 0, SRCCOPY);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint_selector(st: &SelectorState) {
    let dc = st.back_dc;
    let full = RECT {
        left: 0,
        top: 0,
        right: st.vw,
        bottom: st.vh,
    };

    // 1. Neutral Apple Obsidian Scrim
    let bg_brush = CreateSolidBrush(COLORREF(0x00151312)); // #121315
    FillRect(dc, &full, bg_brush);
    let _ = DeleteObject(bg_brush);

    // 2. Precision alignment crosshair guide before dragging
    if !st.dragging {
        let guide_pen = CreatePen(PS_SOLID, 1, COLORREF(0x00665848));
        let old_pen = SelectObject(dc, guide_pen);
        let _ = MoveToEx(dc, st.cur_x, 0, None);
        let _ = LineTo(dc, st.cur_x, st.vh);
        let _ = MoveToEx(dc, 0, st.cur_y, None);
        let _ = LineTo(dc, st.vw, st.cur_y);
        let _ = SelectObject(dc, old_pen);
        let _ = DeleteObject(guide_pen);
    }

    // 3. Sleek rounded instruction pill on the active monitor
    let abs_cx = st.vx + st.cur_x;
    let abs_cy = st.vy + st.cur_y;
    let active_mon = st
        .monitors
        .iter()
        .find(|m| abs_cx >= m.left && abs_cx < m.right && abs_cy >= m.top && abs_cy < m.bottom)
        .or_else(|| st.monitors.first());

    let old_font = SelectObject(dc, st.font_bold);
    let _ = SetBkMode(dc, TRANSPARENT);

    if let Some(m) = active_mon {
        let mon_center_x = (m.left + m.right) / 2 - st.vx;
        let mon_top_y = m.top - st.vy + 28;
        let pill_w = 596;
        let pill_h = 40;
        let mut pill = RECT {
            left: mon_center_x - pill_w / 2,
            top: mon_top_y,
            right: mon_center_x + pill_w / 2,
            bottom: mon_top_y + pill_h,
        };
        let pill_bg = CreateSolidBrush(COLORREF(0x00221E1D));
        let pill_pen = CreatePen(PS_SOLID, 1, COLORREF(MACOS_BLUE_BGR));
        let old_b = SelectObject(dc, pill_bg);
        let old_p = SelectObject(dc, pill_pen);
        let _ = RoundRect(dc, pill.left, pill.top, pill.right, pill.bottom, 14, 14);
        let _ = SelectObject(dc, old_b);
        let _ = SelectObject(dc, old_p);
        let _ = DeleteObject(pill_bg);
        let _ = DeleteObject(pill_pen);

        let tr = i18n::strings(st.lang);
        let hint_text = if st.too_small_hint {
            tr.region_hint_small
        } else {
            tr.region_hint_drag
        };
        let _ = SetTextColor(dc, COLORREF(0x00F7F5F5));
        let mut wide = to_wide(hint_text);
        let len = wide.len().saturating_sub(1);
        DrawTextW(
            dc,
            &mut wide[..len],
            &mut pill,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    }

    // 4. Active drag selection cutout + macOS Blue (#0A84FF) precision border + corner handles + size pill
    if st.dragging {
        let sel = st.current_local_rect();
        let sw = sel.right - sel.left;
        let sh = sel.bottom - sel.top;

        if sw > 2 && sh > 2 {
            let key_brush = CreateSolidBrush(COLORREF(COLORKEY_BGR));
            FillRect(dc, &sel, key_brush);
            let _ = DeleteObject(key_brush);

            let null_brush = GetStockObject(NULL_BRUSH);
            let old_b = SelectObject(dc, null_brush);

            let white_pen = CreatePen(PS_SOLID, 1, COLORREF(0x00FFFFFF));
            let old_p = SelectObject(dc, white_pen);
            let _ = Rectangle(dc, sel.left - 1, sel.top - 1, sel.right + 1, sel.bottom + 1);
            let _ = SelectObject(dc, old_p);
            let _ = DeleteObject(white_pen);

            let blue_pen = CreatePen(PS_SOLID, 2, COLORREF(MACOS_BLUE_BGR));
            let old_p2 = SelectObject(dc, blue_pen);
            let _ = Rectangle(dc, sel.left, sel.top, sel.right, sel.bottom);
            let _ = SelectObject(dc, old_p2);
            let _ = DeleteObject(blue_pen);

            let _ = SelectObject(dc, old_b);

            // Crisp white corner accent handles
            let handle_brush = CreateSolidBrush(COLORREF(0x00FFFFFF));
            let hs = 4;
            for (cx, cy) in [
                (sel.left, sel.top),
                (sel.right, sel.top),
                (sel.left, sel.bottom),
                (sel.right, sel.bottom),
            ] {
                let r = RECT {
                    left: cx - hs,
                    top: cy - hs,
                    right: cx + hs,
                    bottom: cy + hs,
                };
                FillRect(dc, &r, handle_brush);
            }
            let _ = DeleteObject(handle_brush);

            // Sleek rounded dimension badge
            let badge_txt = if let Some(reg) = st.resolve_region() {
                format!(
                    "{} × {} px   ({}  X:{}, Y:{})",
                    reg.width,
                    reg.height,
                    i18n::fmt_monitor_short(st.lang, reg.monitor_index + 1),
                    reg.x,
                    reg.y
                )
            } else {
                format!("{} × {} px", sw, sh)
            };

            let badge_w = 304;
            let badge_h = 30;
            let bx = sel.left.clamp(8, (st.vw - badge_w - 8).max(8));
            let by = if sel.top >= badge_h + 12 {
                sel.top - badge_h - 8
            } else {
                (sel.top + 10).min(st.vh - badge_h - 8)
            };
            let mut badge = RECT {
                left: bx,
                top: by,
                right: bx + badge_w,
                bottom: by + badge_h,
            };
            let b_bg = CreateSolidBrush(COLORREF(0x00221E1D));
            let b_pen = CreatePen(PS_SOLID, 1, COLORREF(MACOS_BLUE_BGR));
            let ob = SelectObject(dc, b_bg);
            let op = SelectObject(dc, b_pen);
            let _ = RoundRect(dc, badge.left, badge.top, badge.right, badge.bottom, 12, 12);
            let _ = SelectObject(dc, ob);
            let _ = SelectObject(dc, op);
            let _ = DeleteObject(b_bg);
            let _ = DeleteObject(b_pen);

            let _ = SetTextColor(dc, COLORREF(0x00FFFFFF));
            let mut wtxt = to_wide(&badge_txt);
            let wlen = wtxt.len().saturating_sub(1);
            DrawTextW(
                dc,
                &mut wtxt[..wlen],
                &mut badge,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
    }

    let _ = SelectObject(dc, old_font);
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

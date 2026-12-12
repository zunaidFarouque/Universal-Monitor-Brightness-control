//! Borderless, draggable, edge-resizable Color Checker window for visual
//! multi-monitor brightness matching during Calibration.

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VIRTUAL_KEY, VK_ESCAPE, VK_LEFT, VK_RIGHT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::backend;
use crate::gfx::Canvas;

const CHECKER_CLASS: PCWSTR = w!("BrightnessTray.Checker");
pub const WM_CHECKER_CLOSED: u32 = WM_APP + 6;
const WM_MOUSELEAVE: u32 = 0x02A3;
const CLOSE_SIZE: i32 = 28;
const EDGE_PX: i32 = 8;

#[derive(Clone, Copy, PartialEq)]
pub enum Pattern {
    Black,
    White,
    HalfHalf,
    Gradient,
    ThirdsGrad,
    ThirdsGray,
}

impl Pattern {
    const ALL: [Pattern; 6] = [
        Pattern::Black,
        Pattern::White,
        Pattern::HalfHalf,
        Pattern::Gradient,
        Pattern::ThirdsGrad,
        Pattern::ThirdsGray,
    ];

    fn label(self) -> &'static str {
        match self {
            Pattern::Black => "Pure Black",
            Pattern::White => "Pure White",
            Pattern::HalfHalf => "Half Black / Half White",
            Pattern::Gradient => "Gradient",
            Pattern::ThirdsGrad => "33% Black / 33% Gradient / 33% White",
            Pattern::ThirdsGray => "33% Black / 33% Gray / 33% White",
        }
    }

    fn next(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|&p| p == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

struct CheckerState {
    owner: HWND,
    pattern: Pattern,
    hover_close: bool,
    tracking: bool,
}

pub struct CheckerWindow {
    pub hwnd: HWND,
}

impl CheckerWindow {
    pub fn open(owner: HWND, index: usize) -> Option<Self> {
        unsafe {
            let hinst = HINSTANCE::from(GetModuleHandleW(None).ok()?);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(checker_proc),
                hInstance: hinst,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: CHECKER_CLASS,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let rc = span_rect(index);
            let state = Box::into_raw(Box::new(CheckerState {
                owner,
                pattern: Pattern::ThirdsGray,
                hover_close: false,
                tracking: false,
            }));

            let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CHECKER_CLASS,
                w!("Color Checker"),
                WS_POPUP | WS_VISIBLE,
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                None,
                None,
                hinst,
                Some(state as *const c_void),
            ) else {
                drop(Box::from_raw(state));
                return None;
            };
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Some(Self { hwnd })
        }
    }
}

impl Drop for CheckerWindow {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Computes an initial window RECT that spills across the seam between the
/// primary monitor and an adjacent monitor (or centers on a single monitor).
fn span_rect(index: usize) -> RECT {
    let mons = backend::hmonitors();
    let offset = (index as i32) * 32;
    if mons.is_empty() {
        return RECT { left: 100 + offset, top: 100 + offset, right: 740 + offset, bottom: 520 + offset };
    }
    let primary_idx = mons
        .iter()
        .position(|(_, _, r)| r.left <= 0 && r.right > 0 && r.top <= 0 && r.bottom > 0)
        .unwrap_or(0);
    let a = mons[primary_idx].2;
    let other = mons
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != primary_idx)
        .map(|(_, (_, _, r))| *r)
        .min_by_key(|b| {
            let ax = (a.left + a.right) / 2;
            let ay = (a.top + a.bottom) / 2;
            let bx = (b.left + b.right) / 2;
            let by = (b.top + b.bottom) / 2;
            (ax - bx).abs() + (ay - by).abs()
        });

    let mut rc = if let Some(b) = other {
        let horiz_sep = if b.left >= a.right {
            b.left - a.right
        } else if a.left >= b.right {
            a.left - b.right
        } else {
            0
        };
        let vert_sep = if b.top >= a.bottom {
            b.top - a.bottom
        } else if a.top >= b.bottom {
            a.top - b.bottom
        } else {
            0
        };
        if horiz_sep >= vert_sep {
            let seam_x = if b.left >= a.left { (a.right + b.left) / 2 } else { (b.right + a.left) / 2 };
            let aw = ((a.right - a.left) * 35 / 100).max(200);
            let bw = ((b.right - b.left) * 35 / 100).max(200);
            let top_ov = a.top.max(b.top);
            let bot_ov = a.bottom.min(b.bottom);
            let (t_ref, b_ref) = if bot_ov - top_ov >= 240 { (top_ov, bot_ov) } else { (a.top, a.bottom) };
            let h = ((b_ref - t_ref) * 60 / 100).max(240);
            let top = t_ref + (b_ref - t_ref - h) / 2;
            RECT { left: seam_x - aw, top, right: seam_x + bw, bottom: top + h }
        } else {
            let seam_y = if b.top >= a.top { (a.bottom + b.top) / 2 } else { (b.bottom + a.top) / 2 };
            let ah = ((a.bottom - a.top) * 35 / 100).max(160);
            let bh = ((b.bottom - b.top) * 35 / 100).max(160);
            let left_ov = a.left.max(b.left);
            let right_ov = a.right.min(b.right);
            let (l_ref, r_ref) = if right_ov - left_ov >= 320 { (left_ov, right_ov) } else { (a.left, a.right) };
            let w = ((r_ref - l_ref) * 60 / 100).max(320);
            let left = l_ref + (r_ref - l_ref - w) / 2;
            RECT { left, top: seam_y - ah, right: left + w, bottom: seam_y + bh }
        }
    } else {
        let w = ((a.right - a.left) * 50 / 100).clamp(420, 800);
        let h = ((a.bottom - a.top) * 50 / 100).clamp(300, 600);
        let left = a.left + (a.right - a.left - w) / 2;
        let top = a.top + (a.bottom - a.top - h) / 2;
        RECT { left, top, right: left + w, bottom: top + h }
    };

    rc.left += offset;
    rc.top += offset;
    rc.right += offset;
    rc.bottom += offset;
    rc
}

fn close_btn_rect(w: i32) -> RECT {
    RECT { left: w - CLOSE_SIZE - 8, top: 8, right: w - 8, bottom: 8 + CLOSE_SIZE }
}

fn row_color(y: i32, h: i32, pattern: Pattern) -> u32 {
    let h = h.max(1);
    match pattern {
        Pattern::Black => 0x000000,
        Pattern::White => 0xFFFFFF,
        Pattern::HalfHalf => {
            if y < h / 2 { 0x000000 } else { 0xFFFFFF }
        }
        Pattern::Gradient => {
            let v = ((y as f32 / (h - 1).max(1) as f32) * 255.0).round().clamp(0.0, 255.0) as u32;
            (v << 16) | (v << 8) | v
        }
        Pattern::ThirdsGrad => {
            let t1 = h / 3;
            let t2 = (h * 2) / 3;
            if y < t1 {
                0x000000
            } else if y >= t2 {
                0xFFFFFF
            } else {
                let span = (t2 - t1).max(1) as f32;
                let v = (((y - t1) as f32 / span) * 255.0).round().clamp(0.0, 255.0) as u32;
                (v << 16) | (v << 8) | v
            }
        }
        Pattern::ThirdsGray => {
            let t1 = h / 3;
            let t2 = (h * 2) / 3;
            if y < t1 {
                0x000000
            } else if y >= t2 {
                0xFFFFFF
            } else {
                0x808080
            }
        }
    }
}

unsafe fn paint_checker(hwnd: HWND, st: &CheckerState) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    if w > 0 && h > 0 {
        let mdc = CreateCompatibleDC(hdc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        if let Ok(bmp) = CreateDIBSection(mdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            let old = SelectObject(mdc, HGDIOBJ(bmp.0));
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            for y in 0..h {
                let c = row_color(y, h, st.pattern);
                let row_start = (y * w) as usize;
                px[row_start..row_start + w as usize].fill(c);
            }
            // Subtle 1px border so black/white edges stay distinguishable.
            let border = 0x555555;
            px[..w as usize].fill(border);
            px[((h - 1) * w) as usize..(h * w) as usize].fill(border);
            for y in 0..h {
                px[(y * w) as usize] = border;
                px[(y * w + w - 1) as usize] = border;
            }

            // Close button [×] in top-right corner
            let mut cv = Canvas { w, h, px };
            let cr = close_btn_rect(w);
            let pill_bg = if st.hover_close { 0xC42B1C } else { 0x2C2C2C };
            cv.rrect(cr.left as f32 - 1.0, cr.top as f32 - 1.0, cr.right as f32 + 1.0, cr.bottom as f32 + 1.0, 7.0, 0x666666);
            cv.rrect(cr.left as f32, cr.top as f32, cr.right as f32, cr.bottom as f32, 6.0, pill_bg);
            let cx = (cr.left + cr.right) as f32 / 2.0;
            let cy = (cr.top + cr.bottom) as f32 / 2.0;
            cv.line(cx - 4.5, cy - 4.5, cx + 4.5, cy + 4.5, 1.2, 0xFFFFFF);
            cv.line(cx - 4.5, cy + 4.5, cx + 4.5, cy - 4.5, 1.2, 0xFFFFFF);

            // Subtle hint pill in top-left corner
            let hint_w = 176;
            let hint_h = 22;
            if w > hint_w + CLOSE_SIZE + 28 {
                cv.rrect(7.0, 7.0, (8 + hint_w + 1) as f32, (8 + hint_h + 1) as f32, 6.0, 0x666666);
                cv.rrect(8.0, 8.0, (8 + hint_w) as f32, (8 + hint_h) as f32, 5.0, 0x2C2C2C);
                let font = crate::ui_font(12, w!("Segoe UI"));
                let old_f = SelectObject(mdc, HGDIOBJ(font.0));
                SetBkMode(mdc, TRANSPARENT);
                SetTextColor(mdc, COLORREF(0xDFDFDF));
                let mut txt: Vec<u16> = "Right-click to change type".encode_utf16().collect();
                let mut trc = RECT { left: 10, top: 8, right: 8 + hint_w - 2, bottom: 8 + hint_h };
                DrawTextW(mdc, &mut txt, &mut trc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                SelectObject(mdc, old_f);
                let _ = DeleteObject(HGDIOBJ(font.0));
            }

            let _ = BitBlt(hdc, 0, 0, w, h, mdc, 0, 0, SRCCOPY);
            SelectObject(mdc, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
        let _ = DeleteDC(mdc);
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn show_pattern_menu(hwnd: HWND, st: &mut CheckerState) {
    let Ok(m) = CreatePopupMenu() else { return };
    for (idx, &pat) in Pattern::ALL.iter().enumerate() {
        let flag = if st.pattern == pat { MF_CHECKED } else { MF_UNCHECKED };
        let wide: Vec<u16> = pat.label().encode_utf16().chain(Some(0)).collect();
        let _ = AppendMenuW(m, MF_STRING | flag, idx + 1, PCWSTR(wide.as_ptr()));
    }
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, 100, w!("Close"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(m);
    match cmd.0 as usize {
        id @ 1..=6 => {
            st.pattern = Pattern::ALL[id - 1];
            let _ = InvalidateRect(hwnd, None, false);
        }
        100 => {
            let _ = DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe extern "system" fn checker_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = &*(l.0 as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
        return LRESULT(1);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut CheckerState;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let st = &mut *ptr;
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_SIZE => {
            let _ = InvalidateRect(hwnd, None, false);
            return LRESULT(0);
        }
        WM_PAINT => {
            paint_checker(hwnd, st);
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let mut pt = POINT { x: (l.0 & 0xFFFF) as i16 as i32, y: ((l.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cr = close_btn_rect(rc.right);
            if pt.x >= cr.left && pt.x <= cr.right && pt.y >= cr.top && pt.y <= cr.bottom {
                return LRESULT(HTCLIENT as isize);
            }
            let left = pt.x < EDGE_PX;
            let right = pt.x >= rc.right - EDGE_PX;
            let top = pt.y < EDGE_PX;
            let bottom = pt.y >= rc.bottom - EDGE_PX;
            let hit = match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, _, _, _) => HTLEFT,
                (_, true, _, _) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ => HTCAPTION,
            };
            return LRESULT(hit as isize);
        }
        WM_MOUSEMOVE => {
            let (x, y) = ((l.0 & 0xFFFF) as i16 as i32, ((l.0 >> 16) & 0xFFFF) as i16 as i32);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cr = close_btn_rect(rc.right);
            let hover = x >= cr.left && x <= cr.right && y >= cr.top && y <= cr.bottom;
            if hover != st.hover_close {
                st.hover_close = hover;
                let _ = InvalidateRect(hwnd, None, false);
            }
            if !st.tracking {
                let mut t = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                st.tracking = TrackMouseEvent(&mut t).is_ok();
            }
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            st.tracking = false;
            if st.hover_close {
                st.hover_close = false;
                let _ = InvalidateRect(hwnd, None, false);
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = ((l.0 & 0xFFFF) as i16 as i32, ((l.0 >> 16) & 0xFFFF) as i16 as i32);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cr = close_btn_rect(rc.right);
            if x >= cr.left && x <= cr.right && y >= cr.top && y <= cr.bottom {
                let _ = DestroyWindow(hwnd);
            }
            return LRESULT(0);
        }
        WM_RBUTTONUP | WM_NCRBUTTONUP => {
            show_pattern_menu(hwnd, st);
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            match VIRTUAL_KEY(w.0 as u16) {
                VK_ESCAPE => {
                    let _ = DestroyWindow(hwnd);
                }
                VK_RIGHT => {
                    st.pattern = st.pattern.next();
                    let _ = InvalidateRect(hwnd, None, false);
                }
                VK_LEFT => {
                    st.pattern = st.pattern.prev();
                    let _ = InvalidateRect(hwnd, None, false);
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(l.0 as *mut MINMAXINFO);
            mmi.ptMinTrackSize = POINT { x: 160, y: 120 };
            return LRESULT(0);
        }
        WM_DESTROY => {
            let owner = st.owner;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            let _ = PostMessageW(owner, WM_CHECKER_CLOSED, WPARAM(hwnd.0 as usize), LPARAM(0));
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, w, l)
}

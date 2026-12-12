//! Brightness Tray: a tray icon that pops up a brightness slider per display.
//! Displays without hardware brightness control are dimmed with a
//! click-through overlay window instead.
//!
//! When idle the process is blocked in `GetMessageW` (UI thread) and `recv()`
//! (worker thread), holds no monitor/WMI handles, runs under EcoQoS and has
//! its working set trimmed.

#![windows_subsystem = "windows"]

mod backend;
mod checker;
mod config;
mod gfx;
mod shortcuts;

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::mpsc::Sender;

use backend::{logical_to_hw, Cmd, Row};
use checker::{CheckerWindow, WM_CHECKER_CLOSED};
use config::Config;
use gfx::Canvas;
use shortcuts::{Hotkeys, Settings, HK_DOWN, HK_UP, WM_SETTINGS};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_ROWS: u32 = WM_APP + 2;
const WM_SHOW: u32 = WM_APP + 3;
const WM_SHORTCUTS: u32 = WM_APP + 5; // WM_APP + 4 is shortcuts::WM_SETTINGS
const WM_MOUSELEAVE: u32 = 0x02A3;
const ID_AUTOSTART: usize = 1;
const ID_EXIT: usize = 2;
const ID_SHORTCUTS: usize = 3;
const ID_UNISON: usize = 4;
const ID_EDIT_RANGES: usize = 5;
const ID_CALIBRATE: usize = 6;
const ID_RESET_CALIBRATION: usize = 7;
const ID_EDIT_CONFIG: usize = 8;
const ID_RELOAD_CONFIG: usize = 9;
const TIMER_TRAY: usize = 1;
const TIMER_OSD: usize = 2;
const TIMER_RELEASE: usize = 3;
const TIMER_PROFILE: usize = 4;
const TIMER_FLUSH: usize = 5;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const CAL_STEPS: [u8; 4] = [0, 33, 66, 100];
const DRAG_THROTTLE_MS: u32 = 60;
const CURVE_COLORS: [u32; 4] = [0x4CC2FF, 0xFFB347, 0x6BCB77, 0xFF6B6B];
/// How long the popup stays up after a keyboard shortcut.
const OSD_MS: u32 = 1500;
/// After a shortcut used without the popup, how long to keep the monitor
/// handles open for the next press before releasing them.
const RELEASE_MS: u32 = 3000;

const CLASS: PCWSTR = w!("BrightnessTray.Popup");
const DIM_CLASS: PCWSTR = w!("BrightnessTray.Dim");
/// Overlay opacity at 0 % software brightness (out of 255), so the screen
/// never goes fully black.
const DIM_MAX_ALPHA: u32 = 220;
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: PCWSTR = w!("BrightnessTray");
const BACKGROUND_ARG: &str = "--background";
const SHORTCUTS_ARG: &str = "--shortcuts";

// Layout, in DIPs.
const WIDTH: f32 = 360.0;
const PAD_X: f32 = 20.0;
const PAD_TOP: f32 = 14.0;
const HEADER_H: f32 = 30.0;
const CAL_HEADER_H: f32 = 58.0;
const GRAPH_H: f32 = 116.0;
const CAL_FOOTER_H: f32 = 34.0;
const ROW_H: f32 = 56.0;
const WHEEL_STEP: i32 = 2;

static APP: AtomicPtr<App> = AtomicPtr::new(std::ptr::null_mut());

struct Theme {
    dark: bool,
    bg: u32,
    text: u32,
    sub: u32,
    track: u32,
    thumb: u32,
    thumb_edge: u32,
    accent: u32,
}

impl Theme {
    fn load() -> Self {
        let personalize = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
        let dark = match std::env::var("BRIGHTNESS_TRAY_THEME").as_deref() {
            Ok("light") => false,
            Ok("dark") => true,
            _ => reg_dword(personalize, w!("SystemUsesLightTheme")) == Some(0),
        };
        // AccentPalette holds 8 RGBA swatches, light3 → dark3. Windows 11 uses
        // light2 for controls in dark mode and dark1 in light mode.
        let mut pal = [0u8; 32];
        let accent = if reg_binary(w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Accent"), w!("AccentPalette"), &mut pal) {
            let i = if dark { 4 } else { 16 };
            (pal[i] as u32) << 16 | (pal[i + 1] as u32) << 8 | pal[i + 2] as u32
        } else if dark {
            0x4CC2FF
        } else {
            0x005FB8
        };
        if dark {
            Self { dark, bg: 0x2C2C2C, text: 0xFFFFFF, sub: 0xCFCFCF, track: 0x9A9A9A, thumb: 0x454545, thumb_edge: 0x575757, accent }
        } else {
            Self { dark, bg: 0xF3F3F3, text: 0x1A1A1A, sub: 0x5F5F5F, track: 0x8A8A8A, thumb: 0xFFFFFF, thumb_edge: 0xD5D5D5, accent }
        }
    }
}

struct Geo {
    top: f32,
    cy: f32,
    x0: f32,
    x1: f32,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    EditRanges,
    Calibrate(u8),
}

#[derive(Clone, Copy, PartialEq)]
enum HitTarget {
    Slider(usize),
    RangeMin(usize),
    RangeMax(usize),
    BtnPrimary,
    BtnCancel,
    BtnSaveNow,
    CalStep(u8),
    BtnChecker,
    BtnCheckerDrop,
}

struct App {
    hwnd: HWND,
    tx: Sender<Cmd>,
    config: Config,
    mode: Mode,
    rows: Vec<Row>,
    range_edits: Vec<(u8, u8)>,
    range_dirty: Vec<bool>,
    cal_points: Vec<[u8; 4]>,
    cal_has_existing: bool,
    checkers: Vec<CheckerWindow>,
    pending_hw: Vec<(usize, u32)>,
    last_hw_ticks: Vec<u32>,
    unison_dirty: bool,
    loaded: bool,
    /// A value was changed since the popup opened, so a late refresh must
    /// not overwrite what the user just picked.
    touched: bool,
    theme: Theme,
    dpi: u32,
    fonts: Option<(u32, HFONT, HFONT)>,
    icon: HICON,
    drag: Option<HitTarget>,
    hover: Option<HitTarget>,
    focus: usize,
    tracking: bool,
    wheel: i32,
    hidden_at: u32,
    /// Popup anchor: x, and the y of the edge nearest the taskbar.
    anchor: (i32, i32, bool),
    taskbar_created: u32,
    tray_retries: u32,
    face: PCWSTR,
    /// Software-dimming overlays, one per dimmed display.
    dims: Vec<Dim>,
    hotkeys: Hotkeys,
    settings: Option<Settings>,
    /// The popup was opened by a keyboard shortcut: shown without taking
    /// focus, and hidden again after `OSD_MS`.
    osd: bool,
}

struct Dim {
    dev: String,
    hwnd: HWND,
    value: u32,
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);

        let open_shortcuts = std::env::args().any(|a| a == SHORTCUTS_ARG);
        // Second launch: ask the running instance to open its popup (or the
        // shortcuts window) instead.
        let _mutex = CreateMutexW(None, true, w!("Local\\BrightnessTray.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(CLASS, None) {
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                let msg = if open_shortcuts { WM_SHORTCUTS } else { WM_SHOW };
                let _ = PostMessageW(h, msg, WPARAM(0), LPARAM(0));
            }
            return;
        }

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let dim = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(dim_proc),
            hInstance: hinst.into(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: DIM_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&dim);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            CLASS,
            w!("Brightness"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            HINSTANCE::from(hinst),
            None,
        ) else {
            return;
        };

        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner as *const _ as *const c_void, 4);

        let config = Config::load();
        let curves = config.curves_map();
        let app = Box::new(App {
            hwnd,
            tx: backend::spawn(hwnd, WM_ROWS, curves),
            config,
            mode: Mode::Normal,
            rows: Vec::new(),
            range_edits: Vec::new(),
            range_dirty: Vec::new(),
            cal_points: Vec::new(),
            cal_has_existing: false,
            checkers: Vec::new(),
            pending_hw: Vec::new(),
            last_hw_ticks: Vec::new(),
            unison_dirty: false,
            loaded: false,
            touched: false,
            theme: Theme::load(),
            dpi: 96,
            fonts: None,
            icon: HICON::default(),
            drag: None,
            hover: None,
            focus: 0,
            tracking: false,
            wheel: 0,
            hidden_at: 0,
            anchor: (0, 0, true),
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            tray_retries: 0,
            face: pick_font_face(),
            dims: Vec::new(),
            hotkeys: Hotkeys::load(),
            settings: None,
            osd: false,
        });
        let app = Box::into_raw(app);
        APP.store(app, Ordering::Relaxed);
        let app = &mut *app;
        app.update_icon();
        // At logon we can start before Explorer's taskbar is ready; keep
        // retrying for a while (TaskbarCreated alone isn't always sent).
        if !app.tray(NIM_ADD) {
            SetTimer(hwnd, TIMER_TRAY, 2000, None);
        }
        // Keep the Run entry pointing at this exe if it has been moved.
        if autostart_enabled() {
            set_autostart(true);
        }
        // A shortcut taken by another app since it was saved is skipped quietly.
        let _ = app.hotkeys.register(hwnd);
        if !app.config.profiles.is_empty() {
            app.apply_active_profile();
            app.arm_profile_timer();
        }

        if open_shortcuts {
            app.open_settings();
        } else if std::env::args().any(|a| a == BACKGROUND_ARG) {
            set_eco(true);
            let _ = app.tx.send(Cmd::Release); // trims the startup working set
        } else {
            app.show();
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Tab / Esc handling for the shortcuts window.
            if let Some(s) = &app.settings {
                if IsDialogMessageW(s.hwnd, &msg).as_bool() {
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn dim_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(-1); // HTTRANSPARENT: clicks go through
    }
    DefWindowProcW(hwnd, msg, w, l)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let p = APP.load(Ordering::Relaxed);
    if p.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    (*p).handle(msg, w, l).unwrap_or_else(|| DefWindowProcW(hwnd, msg, w, l))
}

fn loword(v: usize) -> u32 {
    (v & 0xFFFF) as u32
}

fn mouse_xy(l: LPARAM) -> (f32, f32) {
    ((l.0 & 0xFFFF) as i16 as f32, ((l.0 >> 16) & 0xFFFF) as i16 as f32)
}

impl App {
    fn handle(&mut self, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        unsafe {
            match msg {
                WM_TRAY => match loword(l.0 as usize) {
                    WM_LBUTTONUP => self.toggle(),
                    WM_RBUTTONUP => self.menu(),
                    _ => {}
                },
                WM_SHOW => self.show(),
                WM_SHORTCUTS => self.open_settings(),
                WM_ROWS => self.on_rows(*Box::from_raw(l.0 as *mut Vec<Row>), w.0 as isize as i32),
                WM_CHECKER_CLOSED => {
                    let closed = HWND(w.0 as *mut c_void);
                    self.checkers.retain(|c| c.hwnd != closed);
                    self.invalidate();
                }
                WM_ACTIVATE if loword(w.0) == WA_INACTIVE => {
                    if !matches!(self.mode, Mode::Calibrate(_)) {
                        self.hide();
                    }
                }
                WM_ACTIVATE => {
                    // Clicked while shown by a shortcut: now a normal popup.
                    self.end_osd();
                    return None;
                }
                WM_HOTKEY => {
                    let step = self.hotkeys.step as i32;
                    match w.0 as i32 {
                        HK_UP => self.shortcut(step),
                        HK_DOWN => self.shortcut(-step),
                        _ => {}
                    }
                }
                WM_SETTINGS => self.settings_done(w.0 != 0),
                WM_TIMER if w.0 == TIMER_OSD => {
                    if self.hover.is_some() || self.drag.is_some() {
                        SetTimer(self.hwnd, TIMER_OSD, OSD_MS, None);
                    } else {
                        self.hide();
                    }
                }
                WM_TIMER if w.0 == TIMER_RELEASE => {
                    let _ = KillTimer(self.hwnd, TIMER_RELEASE);
                    if !self.visible() {
                        let _ = self.tx.send(Cmd::Release);
                    }
                }
                WM_TIMER if w.0 == TIMER_PROFILE => {
                    let _ = KillTimer(self.hwnd, TIMER_PROFILE);
                    self.apply_active_profile();
                    self.arm_profile_timer();
                }
                WM_TIMER if w.0 == TIMER_FLUSH => {
                    let _ = KillTimer(self.hwnd, TIMER_FLUSH);
                    self.flush_pending_hw(false);
                }
                WM_POWERBROADCAST if w.0 == PBT_APMRESUMEAUTOMATIC => {
                    self.apply_active_profile();
                    self.arm_profile_timer();
                }
                WM_TIMECHANGE => {
                    self.apply_active_profile();
                    self.arm_profile_timer();
                }
                WM_CLOSE => self.hide(),
                WM_PAINT => self.paint(),
                WM_ERASEBKGND => return Some(LRESULT(1)),
                WM_LBUTTONDOWN => {
                    let (x, y) = mouse_xy(l);
                    match self.hit(x, y) {
                        Some(HitTarget::BtnPrimary) => self.on_primary_btn(),
                        Some(HitTarget::BtnCancel) => self.cancel_calibration(),
                        Some(HitTarget::BtnSaveNow) => self.save_calibration(),
                        Some(HitTarget::CalStep(step)) => self.select_cal_step(step),
                        Some(HitTarget::BtnChecker) => self.toggle_checker(),
                        Some(HitTarget::BtnCheckerDrop) => self.checker_menu(),
                        Some(target @ (HitTarget::Slider(i) | HitTarget::RangeMin(i) | HitTarget::RangeMax(i))) => {
                            self.drag = Some(target);
                            self.focus = i;
                            SetCapture(self.hwnd);
                            self.set_from_x(target, x);
                        }
                        None => {}
                    }
                }
                WM_MOUSEMOVE => {
                    let (x, y) = mouse_xy(l);
                    if let Some(target) = self.drag {
                        self.set_from_x(target, x);
                    } else {
                        let h = self.hit(x, y);
                        if h != self.hover {
                            self.hover = h;
                            self.invalidate();
                        }
                        if !self.tracking {
                            let mut t = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: self.hwnd,
                                dwHoverTime: 0,
                            };
                            self.tracking = TrackMouseEvent(&mut t).is_ok();
                        }
                    }
                }
                WM_MOUSELEAVE => {
                    self.tracking = false;
                    if self.hover.take().is_some() {
                        self.invalidate();
                    }
                }
                WM_LBUTTONUP => {
                    let _ = ReleaseCapture();
                    self.flush_pending_hw(false);
                }
                WM_RBUTTONUP => {
                    let (x, y) = mouse_xy(l);
                    if matches!(self.hit(x, y), Some(HitTarget::BtnChecker | HitTarget::BtnCheckerDrop)) {
                        self.checker_menu();
                    }
                }
                WM_CAPTURECHANGED => {
                    self.flush_pending_hw(false);
                    if self.drag.take().is_some() {
                        self.invalidate();
                    }
                }
                WM_MOUSEWHEEL => {
                    let mut pt = POINT { x: (l.0 & 0xFFFF) as i16 as i32, y: ((l.0 >> 16) & 0xFFFF) as i16 as i32 };
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                    let i = self.row_at(pt.y as f32).unwrap_or(self.focus);
                    self.wheel += ((w.0 >> 16) & 0xFFFF) as i16 as i32;
                    let steps = self.wheel / WHEEL_DELTA as i32;
                    self.wheel %= WHEEL_DELTA as i32;
                    self.nudge(i, steps * WHEEL_STEP);
                }
                WM_KEYDOWN => {
                    let i = self.focus;
                    match VIRTUAL_KEY(w.0 as u16) {
                        VK_ESCAPE => {
                            if matches!(self.mode, Mode::Calibrate(_)) {
                                self.cancel_calibration();
                            } else {
                                self.hide();
                            }
                        }
                        VK_RIGHT | VK_UP => self.nudge(i, 1),
                        VK_LEFT | VK_DOWN => self.nudge(i, -1),
                        VK_PRIOR => self.nudge(i, 10),
                        VK_NEXT => self.nudge(i, -10),
                        VK_HOME => self.nudge(i, -100),
                        VK_END => self.nudge(i, 100),
                        VK_TAB if !self.rows.is_empty() => {
                            let n = self.rows.len();
                            let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                            self.focus = if back { (i + n - 1) % n } else { (i + 1) % n };
                        }
                        _ => {}
                    }
                }
                WM_DPICHANGED => {
                    // The window was already sized for the target monitor.
                    if dpi_override().is_none() {
                        self.dpi = loword(w.0);
                    }
                    self.invalidate();
                }
                WM_SETTINGCHANGE => {
                    if l.0 != 0 && PCWSTR(l.0 as *const u16).to_string().is_ok_and(|s| s == "ImmersiveColorSet") {
                        self.theme = Theme::load();
                        self.update_icon();
                        self.tray(NIM_MODIFY);
                        self.invalidate();
                    }
                }
                WM_DESTROY => {
                    self.tray(NIM_DELETE);
                    PostQuitMessage(0);
                }
                WM_DISPLAYCHANGE => self.sync_dims(),
                WM_TIMER if w.0 == TIMER_TRAY => {
                    self.tray_retries += 1;
                    if self.tray(NIM_ADD) || self.tray_retries >= 60 {
                        let _ = KillTimer(self.hwnd, TIMER_TRAY);
                    }
                }
                m if m == self.taskbar_created && m != 0 => {
                    self.update_icon();
                    self.tray(NIM_ADD);
                }
                _ => return None,
            }
        }
        Some(LRESULT(0))
    }

    // ---- tray ---------------------------------------------------------------

    fn tray(&self, op: NOTIFY_ICON_MESSAGE) -> bool {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        let tip = match self.rows.first() {
            Some(r) if self.loaded => format!("Brightness: {}%", r.value),
            _ => "Brightness".to_string(),
        };
        for (d, s) in nid.szTip.iter_mut().zip(tip.encode_utf16()) {
            *d = s;
        }
        unsafe { Shell_NotifyIconW(op, &nid).as_bool() }
    }

    fn update_icon(&mut self) {
        unsafe {
            let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem());
            let rgb = if self.theme.dark { 0xFFFFFF } else { 0x1A1A1A };
            let old = std::mem::replace(&mut self.icon, make_icon(size, rgb));
            if !old.is_invalid() {
                let _ = DestroyIcon(old);
            }
        }
    }

    fn menu(&mut self) {
        unsafe {
            let Ok(m) = CreatePopupMenu() else { return };
            let auto = autostart_enabled();
            let flag = |b: bool| if b { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(m, MF_STRING | flag(self.config.unison), ID_UNISON, w!("Link Displays"));
            let _ = AppendMenuW(m, MF_STRING | flag(self.mode == Mode::EditRanges), ID_EDIT_RANGES, w!("Edit Ranges"));
            let _ = AppendMenuW(m, MF_STRING, ID_CALIBRATE, w!("Calibrate Unison…"));
            let _ = AppendMenuW(m, MF_STRING, ID_RESET_CALIBRATION, w!("Reset Calibration"));
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(m, MF_STRING, ID_EDIT_CONFIG, w!("Edit Config…"));
            let _ = AppendMenuW(m, MF_STRING, ID_RELOAD_CONFIG, w!("Reload Config"));
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(m, MF_STRING, ID_SHORTCUTS, w!("Keyboard shortcuts…"));
            let _ = AppendMenuW(m, MF_STRING | flag(auto), ID_AUTOSTART, w!("Start with Windows"));
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(m, MF_STRING, ID_EXIT, w!("Exit"));
            menu_dark_mode(self.theme.dark);
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, self.hwnd, None);
            let _ = PostMessageW(self.hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(m);
            match cmd.0 as usize {
                ID_UNISON => {
                    self.config.unison = !self.config.unison;
                    let _ = self.config.save();
                    self.invalidate();
                }
                ID_EDIT_RANGES => {
                    if self.mode == Mode::EditRanges {
                        self.finish_edit_ranges();
                    } else {
                        self.start_edit_ranges();
                    }
                }
                ID_CALIBRATE => self.start_calibration(),
                ID_RESET_CALIBRATION => self.reset_calibration(),
                ID_EDIT_CONFIG => config::open_in_editor(),
                ID_RELOAD_CONFIG => self.reload_config(),
                ID_SHORTCUTS => self.open_settings(),
                ID_AUTOSTART => set_autostart(!auto),
                ID_EXIT => {
                    let _ = DestroyWindow(self.hwnd);
                }
                _ => {}
            }
        }
    }

    // ---- keyboard shortcuts -------------------------------------------------

    /// A brighter/dimmer shortcut: move every display by `delta` and flash
    /// the popup as feedback without taking focus from the current app.
    fn shortcut(&mut self, delta: i32) {
        let _ = self.tx.send(Cmd::Nudge(delta));
        unsafe {
            if self.visible() {
                if self.osd {
                    SetTimer(self.hwnd, TIMER_OSD, OSD_MS, None);
                }
            } else if self.hotkeys.show_popup() {
                self.open(false);
                SetTimer(self.hwnd, TIMER_OSD, OSD_MS, None);
            } else {
                // No popup (e.g. over a full-screen game): change brightness
                // silently, and release the monitors once the presses stop.
                SetTimer(self.hwnd, TIMER_RELEASE, RELEASE_MS, None);
            }
        }
    }

    fn end_osd(&mut self) {
        if self.osd {
            self.osd = false;
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_OSD);
            }
        }
    }

    fn open_settings(&mut self) {
        if let Some(s) = &self.settings {
            unsafe {
                let _ = SetForegroundWindow(s.hwnd);
            }
            return;
        }
        // Released while the window is open, so pressing the current
        // shortcut types it into the box instead of changing brightness.
        shortcuts::unregister(self.hwnd);
        let icon = unsafe { make_icon(GetSystemMetricsForDpi(SM_CXICON, GetDpiForSystem()), 0xFFB347) };
        self.settings = Settings::open(self.hwnd, self.hotkeys, self.face, icon);
        if self.settings.is_none() {
            let _ = self.hotkeys.register(self.hwnd);
        }
    }

    fn settings_done(&mut self, save: bool) {
        let Some(s) = &self.settings else { return };
        if save {
            let new = s.read();
            if let Err(e) = new.validate().and_then(|_| new.register(self.hwnd)) {
                s.error(&e);
                return;
            }
            new.save();
            self.hotkeys = new;
            self.settings = None;
        } else {
            self.settings = None;
            let _ = self.hotkeys.register(self.hwnd);
        }
    }

    // ---- popup --------------------------------------------------------------

    fn visible(&self) -> bool {
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    fn toggle(&mut self) {
        // A click on the tray icon while the popup is open first deactivates
        // (and hides) the popup; don't immediately reopen it.
        let since_hide = unsafe { GetTickCount() }.wrapping_sub(self.hidden_at);
        if self.visible() && self.osd {
            // Shown by a shortcut: keep it open as a normal popup.
            self.end_osd();
            unsafe {
                let _ = SetForegroundWindow(self.hwnd);
            }
        } else if self.visible() {
            self.hide();
        } else if since_hide > 300 {
            self.show();
        }
    }

    fn show(&mut self) {
        self.open(true);
    }

    /// Shows the popup in the corner next to the taskbar. `interactive`
    /// takes focus and re-reads every display; otherwise it is the brief,
    /// non-focused feedback shown for keyboard shortcuts.
    fn open(&mut self, interactive: bool) {
        unsafe {
            set_eco(false);
            self.theme = Theme::load();
            let dark = BOOL::from(self.theme.dark);
            let _ = DwmSetWindowAttribute(self.hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let hm = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(hm, &mut mi);
            let (mut dx, mut dy) = (96, 96);
            let _ = GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            self.dpi = dpi_override().unwrap_or(dx);

            // Sit in the corner next to the taskbar, like the system flyouts.
            let margin = self.px(12.0);
            let (wa, mr) = (mi.rcWork, mi.rcMonitor);
            let (w, _) = self.size();
            let x = if wa.left > mr.left { wa.left + margin } else { wa.right - w - margin };
            self.anchor = if wa.top > mr.top { (x, wa.top + margin, false) } else { (x, wa.bottom - margin, true) };

            self.touched = false;
            self.hover = None;
            self.focus = self.focus.min(self.rows.len().saturating_sub(1));
            self.osd = !interactive;
            if interactive {
                self.place(SWP_SHOWWINDOW);
                let _ = SetForegroundWindow(self.hwnd);
                let _ = self.tx.send(Cmd::Refresh);
            } else {
                self.place(SWP_SHOWWINDOW | SWP_NOACTIVATE);
            }
        }
    }

    fn hide(&mut self) {
        self.end_osd();
        self.flush_pending_hw(true);
        if self.unison_dirty {
            self.unison_dirty = false;
            let _ = self.config.save();
        }
        self.close_all_checkers();
        if self.mode == Mode::EditRanges {
            self.finish_edit_ranges();
        } else if matches!(self.mode, Mode::Calibrate(_)) {
            self.mode = Mode::Normal;
        }
        if !self.visible() {
            return;
        }
        unsafe {
            let _ = ReleaseCapture();
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            self.hidden_at = GetTickCount();
        }
        self.tray(NIM_MODIFY);
        let _ = self.tx.send(Cmd::Release);
        set_eco(true);
    }

    fn place(&self, flags: SET_WINDOW_POS_FLAGS) {
        let (w, h) = self.size();
        let (x, y, bottom) = self.anchor;
        let y = if bottom { y - h } else { y };
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, flags);
            self.invalidate();
        }
    }

    /// Displays and levels from the worker. `delta` is the shortcut nudge the
    /// worker applied to hardware displays; software-dimmed ones get it here.
    fn on_rows(&mut self, mut rows: Vec<Row>, delta: i32) {
        for r in &mut rows {
            if let Some(dev) = r.soft.clone() {
                let curve = self.config.curve_for(&r.id);
                r.hw_value = self.dim_value(&dev);
                r.value = backend::hw_to_logical(curve, r.hw_value as u8) as u32;
                // An overlay appearing over an exclusive full-screen game
                // would knock it out of full screen, and it wouldn't be
                // visible there anyway.
                if delta != 0 && !shortcuts::fullscreen_game() {
                    r.value = (r.value as i32 + delta).clamp(0, 100) as u32;
                    r.hw_value = logical_to_hw(curve, r.value as u8) as u32;
                    self.set_dim(&dev, r.hw_value);
                }
            } else if self.config.unison && self.mode == Mode::Normal && delta == 0 {
                if let Some(u) = self.config.last_unison {
                    let expected_hw = logical_to_hw(self.config.curve_for(&r.id), u) as u32;
                    if r.hw_value == expected_hw {
                        r.value = u as u32;
                    }
                }
            }
        }
        let same = rows.len() == self.rows.len();
        if same && self.touched && delta == 0 {
            for (old, new) in self.rows.iter_mut().zip(rows) {
                if old.soft != new.soft {
                    old.value = new.value;
                    old.hw_value = new.hw_value;
                }
                old.id = new.id;
                old.name = new.name;
                old.soft = new.soft;
            }
        } else {
            self.rows = rows;
        }
        if self.mode == Mode::EditRanges && self.range_edits.len() != self.rows.len() {
            self.sync_range_edits();
        }
        if let Mode::Calibrate(step) = self.mode {
            if self.cal_points.len() != self.rows.len() {
                self.init_cal_points();
                self.init_cal_step(step);
            }
        }
        self.loaded = true;
        self.focus = self.focus.min(self.rows.len().saturating_sub(1));
        if self.drag.is_some_and(|d| matches!(d, HitTarget::Slider(i) | HitTarget::RangeMin(i) | HitTarget::RangeMax(i) if i >= self.rows.len())) {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if self.visible() {
            if same {
                self.invalidate();
            } else {
                self.place(SWP_NOACTIVATE);
            }
        }
        self.tray(NIM_MODIFY);
    }

    fn send_hw_throttled(&mut self, i: usize, hw: u32, force: bool) {
        if self.last_hw_ticks.len() <= i {
            self.last_hw_ticks.resize(i + 1, 0);
        }
        let now = unsafe { GetTickCount() };
        let elapsed = now.wrapping_sub(self.last_hw_ticks[i]);
        if force || elapsed >= DRAG_THROTTLE_MS {
            self.last_hw_ticks[i] = now;
            self.pending_hw.retain(|p| p.0 != i);
            let _ = self.tx.send(Cmd::SetHw(i, hw));
        } else {
            match self.pending_hw.iter_mut().find(|p| p.0 == i) {
                Some(p) => p.1 = hw,
                None => self.pending_hw.push((i, hw)),
            }
            let wait = (DRAG_THROTTLE_MS - elapsed).max(15);
            unsafe {
                let _ = SetTimer(self.hwnd, TIMER_FLUSH, wait, None);
            }
        }
    }

    fn flush_pending_hw(&mut self, force: bool) {
        if self.pending_hw.is_empty() {
            return;
        }
        let now = unsafe { GetTickCount() };
        let mut remaining = Vec::new();
        let mut min_wait = DRAG_THROTTLE_MS;
        for (i, hw) in self.pending_hw.drain(..) {
            if self.last_hw_ticks.len() <= i {
                self.last_hw_ticks.resize(i + 1, 0);
            }
            let elapsed = now.wrapping_sub(self.last_hw_ticks[i]);
            if force || elapsed >= DRAG_THROTTLE_MS {
                self.last_hw_ticks[i] = now;
                let _ = self.tx.send(Cmd::SetHw(i, hw));
            } else {
                min_wait = min_wait.min((DRAG_THROTTLE_MS - elapsed).max(15));
                remaining.push((i, hw));
            }
        }
        self.pending_hw = remaining;
        unsafe {
            if self.pending_hw.is_empty() {
                let _ = KillTimer(self.hwnd, TIMER_FLUSH);
            } else {
                let _ = SetTimer(self.hwnd, TIMER_FLUSH, min_wait, None);
            }
        }
    }

    fn set_hw_row(&mut self, i: usize, hw: u32) {
        let Some(r) = self.rows.get_mut(i) else { return };
        let hw = hw.min(100);
        r.hw_value = hw;
        r.value = backend::hw_to_logical(self.config.curve_for(&r.id), hw as u8) as u32;
        self.touched = true;
        match r.soft.clone() {
            Some(dev) => self.set_dim(&dev, hw),
            None => self.send_hw_throttled(i, hw, false),
        }
    }

    fn set_value(&mut self, i: usize, v: u32) {
        let v = v.min(100);
        if let Mode::Calibrate(step) = self.mode {
            if i < self.rows.len() {
                self.set_hw_row(i, v);
                if let Some(pts) = self.cal_points.get_mut(i) {
                    pts[step as usize] = v as u8;
                }
                self.invalidate();
            }
            return;
        }
        if self.config.unison && self.mode == Mode::Normal {
            let mut changed = false;
            if self.config.last_unison != Some(v as u8) {
                self.config.last_unison = Some(v as u8);
                self.unison_dirty = true;
            }
            for j in 0..self.rows.len() {
                let hw = logical_to_hw(self.config.curve_for(&self.rows[j].id), v as u8) as u32;
                if self.rows[j].value != v || self.rows[j].hw_value != hw {
                    self.rows[j].value = v;
                    self.rows[j].hw_value = hw;
                    self.touched = true;
                    match self.rows[j].soft.clone() {
                        Some(dev) => self.set_dim(&dev, hw),
                        None => self.send_hw_throttled(j, hw, false),
                    }
                    changed = true;
                }
            }
            if changed {
                self.invalidate();
            }
            return;
        }
        let Some(r) = self.rows.get_mut(i) else { return };
        let hw = logical_to_hw(self.config.curve_for(&r.id), v as u8) as u32;
        if r.value != v || r.hw_value != hw {
            r.value = v;
            r.hw_value = hw;
            self.touched = true;
            match r.soft.clone() {
                Some(dev) => self.set_dim(&dev, hw),
                None => self.send_hw_throttled(i, hw, false),
            }
            self.invalidate();
        }
    }

    // ---- software dimming ---------------------------------------------------

    fn dim_value(&self, dev: &str) -> u32 {
        self.dims.iter().find(|d| d.dev == dev).map_or(100, |d| d.value)
    }

    fn set_dim(&mut self, dev: &str, v: u32) {
        let pos = self.dims.iter().position(|d| d.dev == dev);
        unsafe {
            if v >= 100 {
                // Fully bright: no overlay at all, so no compositing cost.
                if let Some(i) = pos {
                    let _ = DestroyWindow(self.dims.remove(i).hwnd);
                }
                return;
            }
            let i = match pos {
                Some(i) => i,
                None => {
                    let Some((_, _, rc)) = backend::hmonitors().into_iter().find(|m| m.1 == dev) else { return };
                    let hinst = GetModuleHandleW(None).unwrap_or_default();
                    let Ok(h) = CreateWindowExW(
                        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        DIM_CLASS,
                        w!(""),
                        WS_POPUP,
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        None,
                        None,
                        HINSTANCE::from(hinst),
                        None,
                    ) else {
                        return;
                    };
                    // Keep screenshots and screen shares undimmed.
                    let _ = SetWindowDisplayAffinity(h, WINDOW_DISPLAY_AFFINITY(0x11));
                    self.dims.push(Dim { dev: dev.to_string(), hwnd: h, value: 100 });
                    self.dims.len() - 1
                }
            };
            let d = &mut self.dims[i];
            d.value = v;
            let alpha = ((100 - v) * DIM_MAX_ALPHA / 100) as u8;
            let _ = SetLayeredWindowAttributes(d.hwnd, COLORREF(0), alpha, LWA_ALPHA);
            let _ = ShowWindow(d.hwnd, SW_SHOWNOACTIVATE);
            if self.visible() {
                // Keep the popup above the overlay so it stays readable.
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }

    /// Follows resolution/layout changes and drops overlays of unplugged displays.
    fn sync_dims(&mut self) {
        let mons = backend::hmonitors();
        self.dims.retain(|d| unsafe {
            match mons.iter().find(|m| m.1 == d.dev) {
                Some((_, _, rc)) => {
                    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
                    let _ = SetWindowPos(d.hwnd, HWND_TOPMOST, rc.left, rc.top, w, h, SWP_NOACTIVATE);
                    true
                }
                None => {
                    let _ = DestroyWindow(d.hwnd);
                    false
                }
            }
        });
    }

    fn nudge(&mut self, i: usize, delta: i32) {
        if self.mode == Mode::EditRanges {
            return;
        }
        if let Some(r) = self.rows.get(i) {
            self.focus = i;
            let cur = if matches!(self.mode, Mode::Calibrate(_)) { r.hw_value } else { r.value };
            self.set_value(i, (cur as i32 + delta).clamp(0, 100) as u32);
        }
    }

    fn set_from_x(&mut self, target: HitTarget, x: f32) {
        match target {
            HitTarget::Slider(i) => {
                let g = self.geo(i);
                let t = ((x - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0);
                self.set_value(i, (t * 100.0).round() as u32);
            }
            HitTarget::RangeMin(i) => {
                let g = self.geo(i);
                let t = ((x - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0);
                if let Some((min_v, max_v)) = self.range_edits.get_mut(i) {
                    let v = (t * 100.0).round().clamp(0.0, *max_v as f32) as u8;
                    if *min_v != v {
                        *min_v = v;
                        if let Some(d) = self.range_dirty.get_mut(i) {
                            *d = true;
                        }
                        self.set_hw_row(i, v as u32);
                        self.invalidate();
                    }
                }
            }
            HitTarget::RangeMax(i) => {
                let g = self.geo(i);
                let t = ((x - g.x0) / (g.x1 - g.x0)).clamp(0.0, 1.0);
                if let Some((min_v, max_v)) = self.range_edits.get_mut(i) {
                    let v = (t * 100.0).round().clamp(*min_v as f32, 100.0) as u8;
                    if *max_v != v {
                        *max_v = v;
                        if let Some(d) = self.range_dirty.get_mut(i) {
                            *d = true;
                        }
                        self.set_hw_row(i, v as u32);
                        self.invalidate();
                    }
                }
            }
            HitTarget::BtnPrimary | HitTarget::BtnCancel | HitTarget::BtnSaveNow | HitTarget::CalStep(_) | HitTarget::BtnChecker | HitTarget::BtnCheckerDrop => {}
        }
    }

    // ---- modes & profiles ---------------------------------------------------

    fn sync_range_edits(&mut self) {
        self.range_edits = self.rows.iter().map(|r| self.config.range_for(&r.id)).collect();
        self.range_dirty = vec![false; self.rows.len()];
    }

    fn start_edit_ranges(&mut self) {
        self.mode = Mode::EditRanges;
        self.sync_range_edits();
        if !self.visible() {
            self.open(true);
        } else {
            self.place(SWP_NOACTIVATE);
        }
    }

    fn finish_edit_ranges(&mut self) {
        for (i, r) in self.rows.iter().enumerate() {
            if self.range_dirty.get(i).copied().unwrap_or(false) {
                if let Some(&(min_v, max_v)) = self.range_edits.get(i) {
                    self.config.set_range(&r.id, min_v, max_v);
                }
            }
        }
        let _ = self.config.save();
        let _ = self.tx.send(Cmd::SetCurves(self.config.curves_map()));
        self.mode = Mode::Normal;
        if self.visible() {
            let _ = self.tx.send(Cmd::Refresh);
            self.place(SWP_NOACTIVATE);
        }
    }

    fn init_cal_points(&mut self) {
        self.cal_has_existing = self.rows.iter().any(|r| self.config.curve_for(&r.id).len() > 2);
        self.cal_points = self
            .rows
            .iter()
            .map(|r| {
                let c = self.config.curve_for(&r.id);
                [
                    logical_to_hw(c, CAL_STEPS[0]),
                    logical_to_hw(c, CAL_STEPS[1]),
                    logical_to_hw(c, CAL_STEPS[2]),
                    logical_to_hw(c, CAL_STEPS[3]),
                ]
            })
            .collect();
    }

    fn init_cal_step(&mut self, step: u8) {
        for i in 0..self.rows.len() {
            let hw = self.cal_points.get(i).map_or(CAL_STEPS[step as usize], |p| p[step as usize]);
            self.set_hw_row(i, hw as u32);
        }
        self.flush_pending_hw(true);
        self.invalidate();
    }

    fn select_cal_step(&mut self, step: u8) {
        let step = step.min(3);
        if self.mode != Mode::Calibrate(step) {
            self.mode = Mode::Calibrate(step);
            self.init_cal_step(step);
        }
    }

    fn start_calibration(&mut self) {
        self.mode = Mode::Calibrate(0);
        self.init_cal_points();
        if !self.visible() {
            self.open(true);
        } else {
            self.init_cal_step(0);
            self.place(SWP_NOACTIVATE);
        }
    }

    fn spawn_checker(&mut self) {
        let idx = self.checkers.len();
        if let Some(win) = CheckerWindow::open(self.hwnd, idx) {
            self.checkers.push(win);
            unsafe {
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            self.invalidate();
        }
    }

    fn close_all_checkers(&mut self) {
        if !self.checkers.is_empty() {
            self.checkers.clear();
            self.invalidate();
        }
    }

    fn toggle_checker(&mut self) {
        if self.checkers.is_empty() {
            self.spawn_checker();
        } else {
            self.close_all_checkers();
        }
    }

    fn checker_menu(&mut self) {
        unsafe {
            let Ok(m) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(m, MF_STRING, 1, w!("Open / New Checker Window"));
            let close_flags = MF_STRING | if self.checkers.is_empty() { MF_GRAYED } else { MF_ENABLED };
            let _ = AppendMenuW(m, close_flags, 2, w!("Close All Checkers"));
            menu_dark_mode(self.theme.dark);
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, self.hwnd, None);
            let _ = PostMessageW(self.hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(m);
            match cmd.0 as usize {
                1 => self.spawn_checker(),
                2 => self.close_all_checkers(),
                _ => {}
            }
        }
    }

    fn save_calibration(&mut self) {
        self.close_all_checkers();
        for (i, r) in self.rows.iter().enumerate() {
            if let Some(pts) = self.cal_points.get(i) {
                self.config.set_curve(
                    &r.id,
                    vec![
                        (CAL_STEPS[0], pts[0]),
                        (CAL_STEPS[1], pts[1]),
                        (CAL_STEPS[2], pts[2]),
                        (CAL_STEPS[3], pts[3]),
                    ],
                );
            }
        }
        let _ = self.config.save();
        let _ = self.tx.send(Cmd::SetCurves(self.config.curves_map()));
        self.mode = Mode::Normal;
        let _ = self.tx.send(Cmd::Refresh);
        self.place(SWP_NOACTIVATE);
    }

    fn advance_calibration(&mut self, step: u8) {
        if step < 3 {
            self.select_cal_step(step + 1);
        } else {
            self.save_calibration();
        }
    }

    fn cancel_calibration(&mut self) {
        self.close_all_checkers();
        self.mode = Mode::Normal;
        if self.visible() {
            let _ = self.tx.send(Cmd::Refresh);
            self.place(SWP_NOACTIVATE);
        }
    }

    fn reset_calibration(&mut self) {
        self.config.reset_all_calibrations();
        let _ = self.config.save();
        let _ = self.tx.send(Cmd::SetCurves(self.config.curves_map()));
        if self.visible() {
            let _ = self.tx.send(Cmd::Refresh);
        }
    }

    fn reload_config(&mut self) {
        self.config = Config::load();
        let _ = self.tx.send(Cmd::SetCurves(self.config.curves_map()));
        if !self.config.profiles.is_empty() {
            self.apply_active_profile();
        }
        self.arm_profile_timer();
        if self.visible() {
            let _ = self.tx.send(Cmd::Refresh);
        }
    }

    fn on_primary_btn(&mut self) {
        match self.mode {
            Mode::Normal => {
                self.config.unison = !self.config.unison;
                let _ = self.config.save();
                self.invalidate();
            }
            Mode::EditRanges => self.finish_edit_ranges(),
            Mode::Calibrate(step) => self.advance_calibration(step),
        }
    }

    fn local_time_secs_ms() -> (u32, u32) {
        let st = unsafe { GetLocalTime() };
        let secs = st.wHour as u32 * 3600 + st.wMinute as u32 * 60 + st.wSecond as u32;
        (secs, st.wMilliseconds as u32)
    }

    fn arm_profile_timer(&self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_PROFILE);
            let (secs, ms) = Self::local_time_secs_ms();
            if let Some((_, delay_ms)) = config::next_profile_transition(&self.config.profiles, secs, ms) {
                SetTimer(self.hwnd, TIMER_PROFILE, delay_ms, None);
            }
        }
    }

    fn apply_active_profile(&mut self) {
        let (secs, _) = Self::local_time_secs_ms();
        let Some(target) = config::active_profile(&self.config.profiles, secs) else { return };
        let _ = self.tx.send(Cmd::SetAllLogical(target as u32));
        for i in 0..self.rows.len() {
            if let Some(dev) = self.rows[i].soft.clone() {
                let hw = logical_to_hw(self.config.curve_for(&self.rows[i].id), target) as u32;
                self.rows[i].value = target as u32;
                self.rows[i].hw_value = hw;
                self.set_dim(&dev, hw);
            }
        }
        if !self.visible() {
            unsafe {
                SetTimer(self.hwnd, TIMER_RELEASE, RELEASE_MS, None);
            }
        }
    }

    fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(self.hwnd, None, false);
        }
    }

    // ---- layout -------------------------------------------------------------

    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    fn px(&self, v: f32) -> i32 {
        (v * self.scale()).round() as i32
    }

    fn has_header(&self) -> bool {
        self.mode != Mode::Normal || self.rows.len() > 1
    }

    fn header_h(&self) -> f32 {
        if matches!(self.mode, Mode::Calibrate(_)) {
            CAL_HEADER_H
        } else if self.has_header() {
            HEADER_H
        } else {
            0.0
        }
    }

    fn graph_h(&self) -> f32 {
        if matches!(self.mode, Mode::Calibrate(_)) { GRAPH_H } else { 0.0 }
    }

    fn footer_h(&self) -> f32 {
        if matches!(self.mode, Mode::Calibrate(_)) { CAL_FOOTER_H } else { 0.0 }
    }

    fn size(&self) -> (i32, i32) {
        let n = self.rows.len().max(1) as f32;
        (self.px(WIDTH), self.px(PAD_TOP + self.header_h() + self.graph_h() + ROW_H * n + self.footer_h() + 8.0))
    }

    fn geo(&self, i: usize) -> Geo {
        let s = self.scale();
        let top = (PAD_TOP + self.header_h() + self.graph_h() + ROW_H * i as f32) * s;
        Geo { top, cy: top + 34.0 * s, x0: (PAD_X + 36.0) * s, x1: (WIDTH - PAD_X - 46.0) * s }
    }

    fn btn_primary_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        ((WIDTH - PAD_X - 54.0) * s, 8.0 * s, (WIDTH - PAD_X) * s, 28.0 * s)
    }

    fn btn_cancel_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        ((WIDTH - PAD_X - 114.0) * s, 8.0 * s, (WIDTH - PAD_X - 60.0) * s, 28.0 * s)
    }

    fn btn_save_now_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        ((WIDTH - PAD_X - 170.0) * s, 8.0 * s, (WIDTH - PAD_X - 120.0) * s, 28.0 * s)
    }

    fn cal_step_rect(&self, step: u8) -> (f32, f32, f32, f32) {
        let s = self.scale();
        let gap = 6.0;
        let total = WIDTH - PAD_X * 2.0;
        let w = (total - gap * 3.0) / 4.0;
        let x0 = PAD_X + (w + gap) * step as f32;
        (x0 * s, 34.0 * s, (x0 + w) * s, 54.0 * s)
    }

    fn graph_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        let top = PAD_TOP + CAL_HEADER_H;
        (PAD_X * s, top * s, (WIDTH - PAD_X) * s, (top + GRAPH_H - 10.0) * s)
    }

    fn btn_checker_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        let n = self.rows.len().max(1) as f32;
        let top = PAD_TOP + self.header_h() + self.graph_h() + ROW_H * n + 2.0;
        (PAD_X * s, top * s, (WIDTH - PAD_X - 26.0) * s, (top + 24.0) * s)
    }

    fn btn_checker_drop_rect(&self) -> (f32, f32, f32, f32) {
        let s = self.scale();
        let n = self.rows.len().max(1) as f32;
        let top = PAD_TOP + self.header_h() + self.graph_h() + ROW_H * n + 2.0;
        ((WIDTH - PAD_X - 24.0) * s, top * s, (WIDTH - PAD_X) * s, (top + 24.0) * s)
    }

    fn row_at(&self, y: f32) -> Option<usize> {
        let i = ((y / self.scale() - PAD_TOP - self.header_h() - self.graph_h()) / ROW_H).floor();
        (i >= 0.0 && (i as usize) < self.rows.len()).then_some(i as usize)
    }

    fn hit(&self, x: f32, y: f32) -> Option<HitTarget> {
        let s = self.scale();
        if self.has_header() {
            let (x0, y0, x1, y1) = self.btn_primary_rect();
            if x >= x0 && x <= x1 && y >= y0 && y <= y1 {
                return Some(HitTarget::BtnPrimary);
            }
            if let Mode::Calibrate(step) = self.mode {
                let (cx0, cy0, cx1, cy1) = self.btn_cancel_rect();
                if x >= cx0 && x <= cx1 && y >= cy0 && y <= cy1 {
                    return Some(HitTarget::BtnCancel);
                }
                if self.cal_has_existing && step < 3 {
                    let (sx0, sy0, sx1, sy1) = self.btn_save_now_rect();
                    if x >= sx0 && x <= sx1 && y >= sy0 && y <= sy1 {
                        return Some(HitTarget::BtnSaveNow);
                    }
                }
                for st in 0..4u8 {
                    let (px0, py0, px1, py1) = self.cal_step_rect(st);
                    if x >= px0 && x <= px1 && y >= py0 && y <= py1 {
                        return Some(HitTarget::CalStep(st));
                    }
                }
                let (bx0, by0, bx1, by1) = self.btn_checker_rect();
                if x >= bx0 && x <= bx1 && y >= by0 && y <= by1 {
                    return Some(HitTarget::BtnChecker);
                }
                let (dx0, dy0, dx1, dy1) = self.btn_checker_drop_rect();
                if x >= dx0 && x <= dx1 && y >= dy0 && y <= dy1 {
                    return Some(HitTarget::BtnCheckerDrop);
                }
            }
        }
        let i = self.row_at(y)?;
        let g = self.geo(i);
        if y < g.top + 16.0 * s || x < g.x0 - 12.0 * s || x > g.x1 + 12.0 * s {
            return None;
        }
        if self.mode == Mode::EditRanges {
            let (min_v, max_v) = self.range_edits.get(i).copied().unwrap_or((0, 100));
            let v = (((x - g.x0) / (g.x1 - g.x0)) * 100.0).clamp(0.0, 100.0);
            let d_min = (v - min_v as f32).abs();
            let d_max = (v - max_v as f32).abs();
            if d_min < d_max || (d_min == d_max && v < min_v as f32) {
                return Some(HitTarget::RangeMin(i));
            } else {
                return Some(HitTarget::RangeMax(i));
            }
        }
        Some(HitTarget::Slider(i))
    }

    fn fonts(&mut self) -> (HFONT, HFONT) {
        if let Some((dpi, a, b)) = self.fonts {
            if dpi == self.dpi {
                return (a, b);
            }
            unsafe {
                let _ = DeleteObject(HGDIOBJ(a.0));
                let _ = DeleteObject(HGDIOBJ(b.0));
            }
        }
        let mk = |size: f32| ui_font((size * self.scale()).round() as i32, self.face);
        let (small, value) = (mk(12.0), mk(14.0));
        self.fonts = Some((self.dpi, small, value));
        (small, value)
    }

    // ---- painting -----------------------------------------------------------

    fn paint(&mut self) {
        let (small, big) = self.fonts();
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(self.hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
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
                    self.draw(&mut Canvas { w, h, px });
                    self.draw_text(mdc, w, small, big);
                    let _ = BitBlt(hdc, 0, 0, w, h, mdc, 0, 0, SRCCOPY);
                    SelectObject(mdc, old);
                    let _ = DeleteObject(HGDIOBJ(bmp.0));
                }
                let _ = DeleteDC(mdc);
            }
            let _ = EndPaint(self.hwnd, &ps);
        }
    }

    fn draw(&self, cv: &mut Canvas) {
        let t = &self.theme;
        let s = self.scale();
        cv.clear(t.bg);
        if self.has_header() {
            let (px0, py0, px1, py1) = self.btn_primary_rect();
            let active_primary = match self.mode {
                Mode::Normal => self.config.unison,
                Mode::EditRanges | Mode::Calibrate(_) => true,
            };
            let p_bg = if active_primary { t.accent } else if self.hover == Some(HitTarget::BtnPrimary) { t.thumb_edge } else { t.thumb };
            if !active_primary {
                cv.rrect(px0 - 1.0 * s, py0 - 1.0 * s, px1 + 1.0 * s, py1 + 1.0 * s, 5.0 * s, t.thumb_edge);
            }
            cv.rrect(px0, py0, px1, py1, 4.0 * s, p_bg);
            if let Mode::Calibrate(step) = self.mode {
                let (cx0, cy0, cx1, cy1) = self.btn_cancel_rect();
                let c_bg = if self.hover == Some(HitTarget::BtnCancel) { t.thumb_edge } else { t.thumb };
                cv.rrect(cx0 - 1.0 * s, cy0 - 1.0 * s, cx1 + 1.0 * s, cy1 + 1.0 * s, 5.0 * s, t.thumb_edge);
                cv.rrect(cx0, cy0, cx1, cy1, 4.0 * s, c_bg);

                if self.cal_has_existing && step < 3 {
                    let (sx0, sy0, sx1, sy1) = self.btn_save_now_rect();
                    let s_bg = if self.hover == Some(HitTarget::BtnSaveNow) { t.thumb_edge } else { t.thumb };
                    cv.rrect(sx0 - 1.0 * s, sy0 - 1.0 * s, sx1 + 1.0 * s, sy1 + 1.0 * s, 5.0 * s, t.thumb_edge);
                    cv.rrect(sx0, sy0, sx1, sy1, 4.0 * s, s_bg);
                }

                for st in 0..4u8 {
                    let (bx0, by0, bx1, by1) = self.cal_step_rect(st);
                    let active = st == step;
                    let bg = if active { t.accent } else if self.hover == Some(HitTarget::CalStep(st)) { t.thumb_edge } else { t.thumb };
                    if !active {
                        cv.rrect(bx0 - 1.0 * s, by0 - 1.0 * s, bx1 + 1.0 * s, by1 + 1.0 * s, 5.0 * s, t.thumb_edge);
                    }
                    cv.rrect(bx0, by0, bx1, by1, 4.0 * s, bg);
                }

                self.draw_curve_graph(cv, step);

                let (bx0, by0, bx1, by1) = self.btn_checker_rect();
                let open = !self.checkers.is_empty();
                let b_bg = if open { t.accent } else if self.hover == Some(HitTarget::BtnChecker) { t.thumb_edge } else { t.thumb };
                if !open {
                    cv.rrect(bx0 - 1.0 * s, by0 - 1.0 * s, bx1 + 1.0 * s, by1 + 1.0 * s, 5.0 * s, t.thumb_edge);
                }
                cv.rrect(bx0, by0, bx1, by1, 4.0 * s, b_bg);

                let (dx0, dy0, dx1, dy1) = self.btn_checker_drop_rect();
                let d_bg = if self.hover == Some(HitTarget::BtnCheckerDrop) { t.thumb_edge } else { t.thumb };
                cv.rrect(dx0 - 1.0 * s, dy0 - 1.0 * s, dx1 + 1.0 * s, dy1 + 1.0 * s, 5.0 * s, t.thumb_edge);
                cv.rrect(dx0, dy0, dx1, dy1, 4.0 * s, d_bg);
            }
        }
        for (i, r) in self.rows.iter().enumerate() {
            let g = self.geo(i);
            let (ty0, ty1) = (g.cy - 2.0 * s, g.cy + 2.0 * s);
            if matches!(self.mode, Mode::Calibrate(_)) {
                let c = CURVE_COLORS[i % CURVE_COLORS.len()];
                cv.circle((PAD_X + 4.0) * s, g.top + 9.0 * s, 3.5 * s, c);
            }
            if self.mode == Mode::EditRanges {
                let (min_v, max_v) = self.range_edits.get(i).copied().unwrap_or((0, 100));
                let tx0 = g.x0 + (g.x1 - g.x0) * (min_v as f32 / 100.0);
                let tx1 = g.x0 + (g.x1 - g.x0) * (max_v as f32 / 100.0);
                cv.sun((PAD_X + 10.0) * s, g.cy, 20.0 * s, max_v as f32 / 100.0, t.text);
                cv.rrect(g.x0, ty0, g.x1, ty1, 2.0 * s, t.track);
                cv.rrect(tx0, ty0, tx1, ty1, 2.0 * s, t.accent);
                for (tx, target) in [(tx0, HitTarget::RangeMin(i)), (tx1, HitTarget::RangeMax(i))] {
                    cv.circle(tx, g.cy, 10.0 * s, t.thumb_edge);
                    cv.circle(tx, g.cy, 9.0 * s, t.thumb);
                    let inner = if self.drag == Some(target) {
                        5.0
                    } else if self.hover == Some(target) {
                        7.0
                    } else {
                        6.0
                    };
                    cv.circle(tx, g.cy, inner * s, t.accent);
                }
            } else {
                let raw = if matches!(self.mode, Mode::Calibrate(_)) { r.hw_value } else { r.value };
                let v = raw as f32 / 100.0;
                let tx = g.x0 + (g.x1 - g.x0) * v;
                cv.sun((PAD_X + 10.0) * s, g.cy, 20.0 * s, v, t.text);
                cv.rrect(g.x0, ty0, g.x1, ty1, 2.0 * s, t.track);
                cv.rrect(g.x0, ty0, tx, ty1, 2.0 * s, t.accent);
                cv.circle(tx, g.cy, 10.0 * s, t.thumb_edge);
                cv.circle(tx, g.cy, 9.0 * s, t.thumb);
                let inner = if self.drag == Some(HitTarget::Slider(i)) {
                    5.0
                } else if self.hover == Some(HitTarget::Slider(i)) {
                    7.0
                } else {
                    6.0
                };
                cv.circle(tx, g.cy, inner * s, t.accent);
            }
        }
    }

    fn draw_curve_graph(&self, cv: &mut Canvas, active_step: u8) {
        let t = &self.theme;
        let s = self.scale();
        let (rx0, ry0, rx1, ry1) = self.graph_rect();
        let card_bg = if t.dark { 0x222222 } else { 0xEAEAEA };
        cv.rrect(rx0 - 1.0 * s, ry0 - 1.0 * s, rx1 + 1.0 * s, ry1 + 1.0 * s, 7.0 * s, t.thumb_edge);
        cv.rrect(rx0, ry0, rx1, ry1, 6.0 * s, card_bg);

        let gx0 = rx0 + 12.0 * s;
        let gx1 = rx1 - 12.0 * s;
        let gy0 = ry0 + 10.0 * s;
        let gy1 = ry1 - 10.0 * s;
        let grid_c = if t.dark { 0x363636 } else { 0xD4D4D4 };

        for pct in [0.0f32, 0.5, 1.0] {
            let y = gy1 - (gy1 - gy0) * pct;
            cv.line(gx0, y, gx1, y, 0.5 * s, grid_c);
        }
        for &st in &CAL_STEPS {
            let x = gx0 + (gx1 - gx0) * (st as f32 / 100.0);
            let active = st == CAL_STEPS[active_step as usize];
            cv.line(x, gy0, x, gy1, if active { 1.0 * s } else { 0.5 * s }, if active { t.sub } else { grid_c });
        }

        for (i, pts) in self.cal_points.iter().enumerate() {
            let c = CURVE_COLORS[i % CURVE_COLORS.len()];
            let curve = [
                (CAL_STEPS[0], pts[0]),
                (CAL_STEPS[1], pts[1]),
                (CAL_STEPS[2], pts[2]),
                (CAL_STEPS[3], pts[3]),
            ];
            let steps = 32usize;
            for step_i in 0..steps {
                let l0 = (step_i as f32 / steps as f32) * 100.0;
                let l1 = ((step_i + 1) as f32 / steps as f32) * 100.0;
                let y0_pct = backend::eval_curve_f32(&curve, l0);
                let y1_pct = backend::eval_curve_f32(&curve, l1);
                let x0 = gx0 + (gx1 - gx0) * (l0 / 100.0);
                let y0 = gy1 - (gy1 - gy0) * (y0_pct / 100.0);
                let x1 = gx0 + (gx1 - gx0) * (l1 / 100.0);
                let y1 = gy1 - (gy1 - gy0) * (y1_pct / 100.0);
                cv.line(x0, y0, x1, y1, 1.5 * s, c);
            }
            for k in 0..4 {
                let x = gx0 + (gx1 - gx0) * (CAL_STEPS[k] as f32 / 100.0);
                let y = gy1 - (gy1 - gy0) * (pts[k] as f32 / 100.0);
                let r = if k == active_step as usize { 4.2 * s } else { 2.8 * s };
                cv.circle(x, y, r, c);
            }
        }
    }

    fn draw_text(&self, dc: HDC, w: i32, small: HFONT, big: HFONT) {
        let t = &self.theme;
        let s = self.scale();
        let right = w - self.px(PAD_X);
        unsafe {
            SetBkMode(dc, TRANSPARENT);
            if self.has_header() {
                let (px0, py0, px1, py1) = self.btn_primary_rect();
                let header_right = match self.mode {
                    Mode::Calibrate(step) if self.cal_has_existing && step < 3 => self.btn_save_now_rect().0 - 6.0 * s,
                    Mode::Calibrate(_) => self.btn_cancel_rect().0 - 6.0 * s,
                    _ => px0 - 8.0 * s,
                };
                let title = match self.mode {
                    Mode::Normal => "Displays".to_string(),
                    Mode::EditRanges => "Edit Ranges".to_string(),
                    Mode::Calibrate(step) => format!("Step {}/4 ({}%)", step + 1, CAL_STEPS[step as usize]),
                };
                let mut title_w: Vec<u16> = title.encode_utf16().collect();
                let mut hrc = RECT {
                    left: self.px(PAD_X),
                    top: py0 as i32,
                    right: header_right as i32,
                    bottom: py1 as i32,
                };
                SelectObject(dc, HGDIOBJ(small.0));
                SetTextColor(dc, colorref(t.text));
                DrawTextW(dc, &mut title_w, &mut hrc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);

                let (p_label, p_active) = match self.mode {
                    Mode::Normal => (if self.config.unison { "Linked" } else { "Link" }, self.config.unison),
                    Mode::EditRanges => ("Done", true),
                    Mode::Calibrate(3) => ("Save", true),
                    Mode::Calibrate(_) => ("Next", true),
                };
                let mut p_w: Vec<u16> = p_label.encode_utf16().collect();
                let mut prc = RECT { left: px0 as i32, top: py0 as i32, right: px1 as i32, bottom: py1 as i32 };
                SetTextColor(dc, colorref(if p_active && t.dark { 0x1A1A1A } else if p_active { 0xFFFFFF } else { t.text }));
                DrawTextW(dc, &mut p_w, &mut prc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

                if let Mode::Calibrate(step) = self.mode {
                    let (cx0, cy0, cx1, cy1) = self.btn_cancel_rect();
                    let mut c_w: Vec<u16> = "Cancel".encode_utf16().collect();
                    let mut crc = RECT { left: cx0 as i32, top: cy0 as i32, right: cx1 as i32, bottom: cy1 as i32 };
                    SetTextColor(dc, colorref(t.text));
                    DrawTextW(dc, &mut c_w, &mut crc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

                    if self.cal_has_existing && step < 3 {
                        let (sx0, sy0, sx1, sy1) = self.btn_save_now_rect();
                        let mut s_w: Vec<u16> = "Save".encode_utf16().collect();
                        let mut src = RECT { left: sx0 as i32, top: sy0 as i32, right: sx1 as i32, bottom: sy1 as i32 };
                        SetTextColor(dc, colorref(t.text));
                        DrawTextW(dc, &mut s_w, &mut src, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                    }

                    for st in 0..4u8 {
                        let (bx0, by0, bx1, by1) = self.cal_step_rect(st);
                        let active = st == step;
                        let mut lbl: Vec<u16> = format!("{}%", CAL_STEPS[st as usize]).encode_utf16().collect();
                        let mut brc = RECT { left: bx0 as i32, top: by0 as i32, right: bx1 as i32, bottom: by1 as i32 };
                        SetTextColor(dc, colorref(if active && t.dark { 0x1A1A1A } else if active { 0xFFFFFF } else { t.text }));
                        DrawTextW(dc, &mut lbl, &mut brc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                    }
                }
            }
            if self.rows.is_empty() {
                let msg = if self.loaded { "No displays with adjustable brightness" } else { "Looking for displays…" };
                let mut text: Vec<u16> = msg.encode_utf16().collect();
                let (_, h) = self.size();
                let mut rc = RECT { left: 0, top: 0, right: w, bottom: h };
                SelectObject(dc, HGDIOBJ(big.0));
                SetTextColor(dc, colorref(t.sub));
                DrawTextW(dc, &mut text, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
                return;
            }
            for (i, r) in self.rows.iter().enumerate() {
                let g = self.geo(i);
                let mut name = r.name.clone();
                let name_left = if matches!(self.mode, Mode::Calibrate(_)) {
                    self.px(PAD_X + 12.0)
                } else {
                    self.px(PAD_X)
                };
                let mut rc = RECT { left: name_left, top: g.top as i32, right, bottom: (g.top + 18.0 * s) as i32 };
                SelectObject(dc, HGDIOBJ(small.0));
                SetTextColor(dc, colorref(t.sub));
                DrawTextW(dc, &mut name, &mut rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS);

                let val_str = if self.mode == Mode::EditRanges {
                    let (min_v, max_v) = self.range_edits.get(i).copied().unwrap_or((0, 100));
                    format!("{min_v}-{max_v}")
                } else if matches!(self.mode, Mode::Calibrate(_)) {
                    r.hw_value.to_string()
                } else {
                    r.value.to_string()
                };
                let mut val: Vec<u16> = val_str.encode_utf16().collect();
                let mut rc = RECT {
                    left: (g.x1 + 6.0 * s) as i32,
                    top: (g.cy - 12.0 * s) as i32,
                    right,
                    bottom: (g.cy + 12.0 * s) as i32,
                };
                SelectObject(dc, HGDIOBJ(if self.mode == Mode::EditRanges { small.0 } else { big.0 }));
                SetTextColor(dc, colorref(t.text));
                DrawTextW(dc, &mut val, &mut rc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            }

            if matches!(self.mode, Mode::Calibrate(_)) {
                let (bx0, by0, bx1, by1) = self.btn_checker_rect();
                let open = !self.checkers.is_empty();
                let label = if self.checkers.is_empty() {
                    "Open Color Checker".to_string()
                } else if self.checkers.len() == 1 {
                    "Close Color Checker".to_string()
                } else {
                    format!("Close Color Checkers ({})", self.checkers.len())
                };
                let mut b_w: Vec<u16> = label.encode_utf16().collect();
                let mut brc = RECT { left: bx0 as i32, top: by0 as i32, right: bx1 as i32, bottom: by1 as i32 };
                SelectObject(dc, HGDIOBJ(small.0));
                SetTextColor(dc, colorref(if open && t.dark { 0x1A1A1A } else if open { 0xFFFFFF } else { t.text }));
                DrawTextW(dc, &mut b_w, &mut brc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);

                let (dx0, dy0, dx1, dy1) = self.btn_checker_drop_rect();
                let mut d_w: Vec<u16> = "▾".encode_utf16().collect();
                let mut drc = RECT { left: dx0 as i32, top: dy0 as i32, right: dx1 as i32, bottom: dy1 as i32 };
                SetTextColor(dc, colorref(t.text));
                DrawTextW(dc, &mut d_w, &mut drc, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            }
        }
    }
}

fn ui_font(px: i32, face: PCWSTR) -> HFONT {
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            0,
            face,
        )
    }
}

/// Segoe UI Variable ships with Windows 11; fall back to Segoe UI on Windows 10.
fn pick_font_face() -> PCWSTR {
    let want = w!("Segoe UI Variable Text");
    unsafe {
        let font = ui_font(12, want);
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, HGDIOBJ(font.0));
        let mut buf = [0u16; 64];
        let n = (GetTextFaceW(dc, Some(&mut buf)) as usize).min(buf.len());
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let got = String::from_utf16_lossy(&buf[..n]);
        if got.trim_end_matches('\0') == "Segoe UI Variable Text" {
            want
        } else {
            w!("Segoe UI")
        }
    }
}

/// `BRIGHTNESS_TRAY_DPI` renders the popup at a fixed DPI (for screenshots).
fn dpi_override() -> Option<u32> {
    std::env::var("BRIGHTNESS_TRAY_DPI").ok()?.parse().ok()
}

fn colorref(rgb: u32) -> COLORREF {
    COLORREF((rgb & 0xFF) << 16 | (rgb & 0xFF00) | (rgb >> 16) & 0xFF)
}

fn make_icon(size: i32, rgb: u32) -> HICON {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size,
                biHeight: -size,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return HICON::default();
        };
        let px = gfx::sun_icon(size, rgb);
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask = CreateBitmap(size, size, 1, 1, None);
        let info = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        icon
    }
}

/// EcoQoS: lets Windows run us on efficiency cores at low clocks while idle.
fn set_eco(on: bool) {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const c_void,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// Makes the tray context menu follow the system theme. Uses the
/// undocumented uxtheme `SetPreferredAppMode` (ordinal 135), as Explorer does.
fn menu_dark_mode(dark: bool) {
    unsafe {
        let Ok(ux) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        if let Some(f) = GetProcAddress(ux, PCSTR(135 as *const u8)) {
            let set_mode: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set_mode(if dark { 2 } else { 3 }); // ForceDark / ForceLight
        }
        if let Some(f) = GetProcAddress(ux, PCSTR(136 as *const u8)) {
            let flush: extern "system" fn() = std::mem::transmute(f);
            flush();
        }
    }
}

fn reg_dword(sub: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut v = 0u32;
    let mut n = 4u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, sub, name, RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as *mut c_void), Some(&mut n))
            .ok()
            .ok()?;
    }
    Some(v)
}

fn reg_binary(sub: PCWSTR, name: PCWSTR, buf: &mut [u8]) -> bool {
    let mut n = buf.len() as u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, sub, name, RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut n))
            .is_ok()
            && n as usize == buf.len()
    }
}

fn autostart_enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

fn set_autostart(on: bool) {
    unsafe {
        if !on {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME);
            return;
        }
        let mut buf = [0u16; 1024];
        let n = GetModuleFileNameW(None, &mut buf) as usize;
        let cmd = format!("\"{}\" {BACKGROUND_ARG}", String::from_utf16_lossy(&buf[..n]));
        let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_NAME,
            REG_SZ.0,
            Some(wide.as_ptr() as *const c_void),
            (wide.len() * 2) as u32,
        );
    }
}

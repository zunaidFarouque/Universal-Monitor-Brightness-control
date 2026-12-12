//! Display discovery and brightness control.
//!
//! Built-in laptop panels are driven through WMI (`WmiMonitorBrightnessMethods`),
//! external monitors through DDC/CI (VCP code 0x10). Displays that support
//! neither are reported as `soft` and dimmed by an overlay on the UI thread.
//! WMI and DDC/CI calls block for tens of
//! milliseconds per call, so everything runs on one worker thread that sleeps
//! in `recv()` (zero CPU) until the UI sends it a command.

use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::{mem::size_of, thread};

use windows::core::*;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

use windows::Win32::System::Wmi::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const VCP_BRIGHTNESS: u8 = 0x10;
const DEFAULT_CURVE: [(u8, u8); 2] = [(0, 0), (100, 100)];

/// Computes Fritsch-Carlson monotone cubic Hermite tangents for `curve`.
fn hermite_tangents(curve: &[(u8, u8)]) -> Vec<f32> {
    let n = curve.len();
    if n < 2 {
        return vec![0.0; n];
    }
    let mut h = Vec::with_capacity(n - 1);
    let mut d = Vec::with_capacity(n - 1);
    for w in curve.windows(2) {
        let dx = (w[1].0 as f32 - w[0].0 as f32).max(1e-4);
        let dy = w[1].1 as f32 - w[0].1 as f32;
        h.push(dx);
        d.push(dy / dx);
    }
    let mut m = vec![0.0f32; n];
    m[0] = d[0];
    m[n - 1] = d[n - 2];
    for i in 1..(n - 1) {
        if d[i - 1] * d[i] > 0.0 {
            let w1 = 2.0 * h[i] + h[i - 1];
            let w2 = h[i] + 2.0 * h[i - 1];
            m[i] = (w1 + w2) / (w1 / d[i - 1] + w2 / d[i]);
        }
    }
    for k in 0..(n - 1) {
        if d[k].abs() < 1e-6 {
            m[k] = 0.0;
            m[k + 1] = 0.0;
        } else {
            let a = m[k] / d[k];
            let b = m[k + 1] / d[k];
            let s = a * a + b * b;
            if s > 9.0 {
                let tau = 3.0 / s.sqrt();
                m[k] = tau * a * d[k];
                m[k + 1] = tau * b * d[k];
            }
        }
    }
    m
}

/// Evaluates `curve` at `logical` (`0.0..=100.0`) using linear interpolation for
/// 2-point curves and monotone cubic Hermite smoothing for 3+ point curves.
pub fn eval_curve_f32(curve: &[(u8, u8)], logical: f32) -> f32 {
    let logical = logical.clamp(0.0, 100.0);
    let curve = if curve.is_empty() { &DEFAULT_CURVE[..] } else { curve };
    if curve.len() == 1 || logical <= curve[0].0 as f32 {
        return curve[0].1.min(100) as f32;
    }
    let last = curve[curve.len() - 1];
    if logical >= last.0 as f32 {
        return last.1.min(100) as f32;
    }
    if curve.len() == 2 {
        let (l0, h0) = (curve[0].0 as f32, curve[0].1 as f32);
        let (l1, h1) = (last.0 as f32, last.1 as f32);
        if (l1 - l0).abs() < f32::EPSILON {
            return h0;
        }
        let t = (logical - l0) / (l1 - l0);
        return (h0 + t * (h1 - h0)).clamp(0.0, 100.0);
    }
    let m = hermite_tangents(curve);
    for k in 0..(curve.len() - 1) {
        let (l0, y0) = (curve[k].0 as f32, curve[k].1 as f32);
        let (l1, y1) = (curve[k + 1].0 as f32, curve[k + 1].1 as f32);
        if logical <= l1 {
            let h = l1 - l0;
            if h.abs() < f32::EPSILON {
                return y0;
            }
            let t = (logical - l0) / h;
            let u = 1.0 - t;
            let h00 = (1.0 + 2.0 * t) * u * u;
            let h10 = t * u * u;
            let h01 = t * t * (3.0 - 2.0 * t);
            let h11 = t * t * (t - 1.0);
            return (h00 * y0 + h10 * h * m[k] + h01 * y1 + h11 * h * m[k + 1]).clamp(0.0, 100.0);
        }
    }
    last.1.min(100) as f32
}

/// Maps a logical brightness percentage (0..=100) to raw hardware brightness (0..=100)
/// using monotone cubic Hermite interpolation (linear for 2-point ranges).
pub fn logical_to_hw(curve: &[(u8, u8)], logical: u8) -> u8 {
    eval_curve_f32(curve, logical.min(100) as f32).round().clamp(0.0, 100.0) as u8
}

/// Inverse of `logical_to_hw`: maps a raw hardware brightness percentage (0..=100)
/// back to a logical brightness percentage (0..=100).
pub fn hw_to_logical(curve: &[(u8, u8)], hw: u8) -> u8 {
    let hw = hw.min(100);
    let curve = if curve.is_empty() { &DEFAULT_CURVE[..] } else { curve };
    if curve.len() == 1 {
        return curve[0].0.min(100);
    }
    let first = curve[0];
    let last = curve[curve.len() - 1];
    let non_decreasing = last.1 >= first.1;
    if non_decreasing {
        if hw <= first.1 {
            return first.0.min(100);
        }
        if hw >= last.1 {
            return last.0.min(100);
        }
    } else {
        if hw >= first.1 {
            return first.0.min(100);
        }
        if hw <= last.1 {
            return last.0.min(100);
        }
    }
    let target = hw as f32;
    for w in curve.windows(2) {
        let (l0, h0) = (w[0].0 as f32, w[0].1 as f32);
        let (l1, h1) = (w[1].0 as f32, w[1].1 as f32);
        let bracketed = if h0 <= h1 { target >= h0 && target <= h1 } else { target <= h0 && target >= h1 };
        if bracketed {
            if (h1 - h0).abs() < f32::EPSILON {
                return w[0].0.min(100);
            }
            if curve.len() == 2 {
                let t = (target - h0) / (h1 - h0);
                return (l0 + t * (l1 - l0)).round().clamp(0.0, 100.0) as u8;
            }
            let (mut lo, mut hi) = (l0, l1);
            for _ in 0..20 {
                let mid = 0.5 * (lo + hi);
                let val = eval_curve_f32(curve, mid);
                if (h0 <= h1 && val < target) || (h0 > h1 && val > target) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            return (0.5 * (lo + hi)).round().clamp(0.0, 100.0) as u8;
        }
    }
    last.0.min(100)
}

pub enum Cmd {
    /// Re-enumerate displays and post their current brightness to the UI.
    Refresh,
    /// Set display `.0` to raw hardware `.1` percent.
    SetHw(usize, u32),
    /// Replace the per-monitor curve table used for `Nudge` and `SetAllLogical`.
    SetCurves(BTreeMap<String, Vec<(u8, u8)>>),
    /// Set every hardware display to logical `.0` percent (for profiles).
    SetAllLogical(u32),
    /// Change every display by this many logical percent (keyboard shortcuts),
    /// enumerating first if needed, then post the new levels to the UI.
    Nudge(i32),
    /// Drop every handle and COM object and trim the working set.
    Release,
}

pub struct Row {
    pub id: String,
    pub name: Vec<u16>,
    pub value: u32,
    pub hw_value: u32,
    /// GDI device name (`\\.\DISPLAY2`) of a display without hardware
    /// brightness control; the UI dims it with an overlay instead.
    pub soft: Option<String>,
}

/// Starts the worker. Results of `Refresh` and `Nudge` are posted to `hwnd`
/// as `msg` with a `Box<Vec<Row>>` in `lParam` and the applied nudge (0 for a
/// refresh) in `wParam`; software-dimmed rows still need that nudge applied.
pub fn spawn(hwnd: HWND, msg: u32, curves: BTreeMap<String, Vec<(u8, u8)>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let hwnd = hwnd.0 as isize; // HWND is not Send
    thread::Builder::new()
        .stack_size(256 * 1024)
        .spawn(move || run(rx, HWND(hwnd as _), msg, curves))
        .expect("worker thread");
    tx
}

fn run(rx: Receiver<Cmd>, hwnd: HWND, msg: u32, curves: BTreeMap<String, Vec<(u8, u8)>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = CoInitializeSecurity(
            None,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_DEFAULT,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
            None,
        );
    }
    let mut b = Backend { curves, ..Default::default() };
    // Latest requested value per display; slider drags produce far more
    // requests than DDC/CI can apply, so only the newest one is sent.
    // Held-down shortcuts are merged into one nudge the same way.
    let mut pending: Vec<(usize, u32)> = Vec::new();
    let mut nudge = 0i32;
    let post = |rows: Vec<Row>, delta: i32| unsafe {
        let rows = Box::into_raw(Box::new(rows));
        if PostMessageW(hwnd, msg, WPARAM(delta as isize as usize), LPARAM(rows as isize)).is_err() {
            drop(Box::from_raw(rows));
        }
    };
    let settle = |b: &mut Backend, pending: &mut Vec<(usize, u32)>, nudge: &mut i32| {
        b.flush(pending);
        if *nudge != 0 {
            post(b.nudge(*nudge), *nudge);
            *nudge = 0;
        }
    };
    while let Ok(cmd) = rx.recv() {
        let mut next = Some(cmd);
        while let Some(cmd) = next.take() {
            match cmd {
                Cmd::SetHw(i, v) => match pending.iter_mut().find(|p| p.0 == i) {
                    Some(p) => p.1 = v,
                    None => pending.push((i, v)),
                },
                Cmd::SetCurves(c) => b.curves = c,
                Cmd::SetAllLogical(v) => {
                    settle(&mut b, &mut pending, &mut nudge);
                    post(b.set_all_logical(v), 0);
                }
                Cmd::Nudge(d) => nudge += d,
                Cmd::Refresh => {
                    settle(&mut b, &mut pending, &mut nudge);
                    b.refresh();
                    post(b.rows(), 0);
                }
                Cmd::Release => {
                    settle(&mut b, &mut pending, &mut nudge);
                    b.release();
                    unsafe {
                        CoFreeUnusedLibraries();
                        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
                    }
                }
            }
            next = rx.try_recv().ok();
        }
        settle(&mut b, &mut pending, &mut nudge);
    }
}

enum Ctl {
    Wmi,
    /// `key` identifies the physical monitor in `Backend::known`.
    Ddc { h: HANDLE, max: u32, key: String },
    Soft(String),
}

struct Mon {
    id: String,
    ctl: Ctl,
    name: String,
    value: u32,
}

/// A monitor that has answered DDC/CI before, with its last known levels.
/// Kept across `release()` so that one missed reply (monitors often ignore a
/// read right after a write) can't turn it into a software-dimmed display.
struct Known {
    key: String,
    max: u32,
    value: u32,
}

#[derive(Default)]
struct Backend {
    mons: Vec<Mon>,
    wmi: Option<Wmi>,
    known: Vec<Known>,
    curves: BTreeMap<String, Vec<(u8, u8)>>,
}

impl Backend {
    fn curve_for(&self, id: &str) -> &[(u8, u8)] {
        self.curves
            .get(id)
            .map(|c| c.as_slice())
            .filter(|c| !c.is_empty())
            .unwrap_or(&DEFAULT_CURVE)
    }

    fn release(&mut self) {
        for m in self.mons.drain(..) {
            if let Ctl::Ddc { h, .. } = m.ctl {
                unsafe {
                    let _ = DestroyPhysicalMonitor(h);
                }
            }
        }
        self.wmi = None;
    }

    fn set(&mut self, i: usize, v: u32) {
        let Some(m) = self.mons.get_mut(i) else { return };
        m.value = v;
        match &m.ctl {
            Ctl::Wmi => {
                if let Some(w) = &self.wmi {
                    w.set(v);
                }
            }
            Ctl::Ddc { h, max, key } => {
                let raw = (v * max + 50) / 100;
                if retry(|| unsafe { SetVCPFeature(*h, VCP_BRIGHTNESS, raw) != 0 }) {
                    if let Some(k) = self.known.iter_mut().find(|k| &k.key == key) {
                        k.value = v;
                    }
                }
            }
            Ctl::Soft(_) => {} // handled by the UI thread
        }
    }

    fn flush(&mut self, pending: &mut Vec<(usize, u32)>) {
        for (i, v) in pending.drain(..) {
            self.set(i, v);
        }
    }

    /// Sets every hardware-controlled display to `logical` percent through its curve.
    fn set_all_logical(&mut self, logical: u32) -> Vec<Row> {
        if self.mons.is_empty() {
            self.refresh();
        }
        let logical = logical.min(100) as u8;
        for i in 0..self.mons.len() {
            if !matches!(self.mons[i].ctl, Ctl::Soft(_)) {
                let hw = logical_to_hw(self.curve_for(&self.mons[i].id), logical) as u32;
                if hw != self.mons[i].value {
                    self.set(i, hw);
                }
            }
        }
        self.rows()
    }

    /// Moves every hardware-controlled display by `delta` logical percent.
    fn nudge(&mut self, delta: i32) -> Vec<Row> {
        if self.mons.is_empty() {
            self.refresh();
        }
        for i in 0..self.mons.len() {
            let m = &self.mons[i];
            if !matches!(m.ctl, Ctl::Soft(_)) {
                let curve = self.curve_for(&m.id);
                let cur_logical = hw_to_logical(curve, m.value as u8) as i32;
                let new_logical = (cur_logical + delta).clamp(0, 100) as u8;
                let new_hw = logical_to_hw(curve, new_logical) as u32;
                if new_hw != m.value {
                    self.set(i, new_hw);
                }
            }
        }
        self.rows()
    }

    fn rows(&self) -> Vec<Row> {
        if demo() {
            return demo_rows(&self.curves);
        }
        self.mons
            .iter()
            .map(|m| {
                let soft = match &m.ctl {
                    Ctl::Soft(dev) => Some(dev.clone()),
                    _ => None,
                };
                let name = if soft.is_some() { format!("{} · software dimming", m.name) } else { m.name.clone() };
                let logical = hw_to_logical(self.curve_for(&m.id), m.value as u8) as u32;
                Row { id: m.id.clone(), name: name.encode_utf16().collect(), value: logical, hw_value: m.value, soft }
            })
            .collect()
    }

    fn refresh(&mut self) {
        self.release();
        if demo() {
            return;
        }
        let targets = display_targets();
        let mut hmons = hmonitors();
        hmons.sort_by_key(|m| m.2.left);
        // BRIGHTNESS_TRAY_SOFTWARE=1: skip DDC/CI and WMI, dim everything with overlays.
        let force_soft = std::env::var_os("BRIGHTNESS_TRAY_SOFTWARE").is_some();

        let mut internal = Vec::new();
        let mut external = Vec::new();
        for (hm, dev, _) in hmons {
            let t = targets.iter().find(|t| t.gdi == dev);
            let dev_path = t.map(|t| t.device_path.as_str()).filter(|p| !p.is_empty()).unwrap_or(&dev).to_string();
            if t.is_some_and(|t| t.internal) {
                internal.push((dev, dev_path));
                continue;
            }
            let name = t
                .map(|t| t.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("Display {}", external.len() + 1));
            if force_soft || !ddc_monitors(hm, &dev_path, &name, &mut external, &mut self.known) {
                external.push(Mon { id: dev_path, ctl: Ctl::Soft(dev), name, value: 100 });
            }
        }
        if !internal.is_empty() {
            let wmi = if force_soft { None } else { Wmi::connect().and_then(|w| w.get().map(|v| (w, v))) };
            match wmi {
                Some((w, value)) => {
                    let id = if !w.instance_name.is_empty() {
                        format!("wmi:{}", w.instance_name)
                    } else {
                        internal[0].1.clone()
                    };
                    self.mons.push(Mon { id, ctl: Ctl::Wmi, name: "Built-in display".into(), value });
                    self.wmi = Some(w);
                }
                None => {
                    for (dev, dev_path) in internal {
                        self.mons.push(Mon { id: dev_path, ctl: Ctl::Soft(dev), name: "Built-in display".into(), value: 100 });
                    }
                }
            }
        }
        self.mons.extend(external);
    }
}

fn demo() -> bool {
    std::env::var_os("BRIGHTNESS_TRAY_DEMO").is_some()
}

/// Fake displays for screenshots (`BRIGHTNESS_TRAY_DEMO=1`); nothing is changed.
fn demo_rows(curves: &BTreeMap<String, Vec<(u8, u8)>>) -> Vec<Row> {
    [("demo:0", "Built-in display", 70), ("demo:1", "DELL U2723QE", 45), ("demo:2", "LG TV · software dimming", 85)]
        .into_iter()
        .map(|(id, n, hw)| {
            let curve = curves.get(id).map(|c| c.as_slice()).unwrap_or(&DEFAULT_CURVE);
            let value = hw_to_logical(curve, hw as u8) as u32;
            Row { id: id.to_string(), name: n.encode_utf16().collect(), value, hw_value: hw, soft: None }
        })
        .collect()
}

/// Adds every DDC/CI-capable physical monitor behind `hm`; false if none.
/// A monitor that answered before but misses this read keeps DDC/CI control
/// with its last known levels instead of falling back to software dimming.
fn ddc_monitors(hm: HMONITOR, dev_path: &str, name: &str, out: &mut Vec<Mon>, known: &mut Vec<Known>) -> bool {
    let before = out.len();
    unsafe {
        let mut n = 0u32;
        if GetNumberOfPhysicalMonitorsFromHMONITOR(hm, &mut n).is_err() || n == 0 {
            return false;
        }
        let mut pms = vec![PHYSICAL_MONITOR::default(); n as usize];
        if GetPhysicalMonitorsFromHMONITOR(hm, &mut pms).is_err() {
            return false;
        }
        for (k, pm) in pms.iter().enumerate() {
            let h = pm.hPhysicalMonitor;
            let key = if n > 1 { format!("{dev_path}#{k}") } else { dev_path.to_string() };
            let (mut cur, mut max) = (0u32, 0u32);
            let read = retry(|| GetVCPFeatureAndVCPFeatureReply(h, VCP_BRIGHTNESS, None, &mut cur, Some(&mut max)) != 0);
            let levels = if read && max > 0 {
                let value = ((cur * 100 + max / 2) / max).min(100);
                match known.iter_mut().find(|c| c.key == key) {
                    Some(c) => (c.max, c.value) = (max, value),
                    None => known.push(Known { key: key.clone(), max, value }),
                }
                Some((max, value))
            } else {
                known.iter().find(|c| c.key == key).map(|c| (c.max, c.value))
            };
            let Some((max, value)) = levels else {
                let _ = DestroyPhysicalMonitor(h);
                continue;
            };
            let name = if n > 1 { format!("{name} ({})", k + 1) } else { name.to_string() };
            out.push(Mon { id: key.clone(), ctl: Ctl::Ddc { h, max, key }, name, value });
        }
    }
    out.len() > before
}

/// DDC/CI calls fail transiently, especially right after a write; try a few
/// times with a short pause (only costs anything when a call fails).
fn retry(mut f: impl FnMut() -> bool) -> bool {
    for attempt in 0..4 {
        if attempt > 0 {
            thread::sleep(std::time::Duration::from_millis(40));
        }
        if f() {
            return true;
        }
    }
    false
}

fn wide_str(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Active monitors as (handle, GDI device name, bounds).
pub fn hmonitors() -> Vec<(HMONITOR, String, RECT)> {
    unsafe extern "system" fn cb(hm: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let v = &mut *(lp.0 as *mut Vec<(HMONITOR, String, RECT)>);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hm, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
            v.push((hm, wide_str(&mi.szDevice), mi.monitorInfo.rcMonitor));
        }
        TRUE
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

struct Target {
    gdi: String,
    name: String,
    device_path: String,
    internal: bool,
}

/// Maps GDI device names (\\.\DISPLAY1) to friendly monitor names and
/// whether the panel is built in.
fn display_targets() -> Vec<Target> {
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None)
            .is_err()
        {
            return out;
        }
        for p in &paths[..np as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = p.targetInfo.adapterId;
            tgt.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                continue;
            }
            let tech = tgt.outputTechnology;
            let internal = tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
                || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS;
            out.push(Target {
                gdi: wide_str(&src.viewGdiDeviceName),
                name: wide_str(&tgt.monitorFriendlyDeviceName),
                device_path: wide_str(&tgt.monitorDevicePath),
                internal,
            });
        }
    }
    out
}

/// Connection to `ROOT\WMI` for the built-in panel.
struct Wmi {
    svc: IWbemServices,
    path: BSTR,
    instance_name: String,
    params: IWbemClassObject,
}

impl Wmi {
    fn connect() -> Option<Self> {
        unsafe {
            let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
            let empty = BSTR::new();
            let svc = loc
                .ConnectServer(&BSTR::from("ROOT\\WMI"), &empty, &empty, &empty, 0, &empty, None)
                .ok()?;
            CoSetProxyBlanket(
                &svc,
                10, // RPC_C_AUTHN_WINNT
                0,  // RPC_C_AUTHZ_NONE
                PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
            .ok()?;

            let inst = first(&svc, "SELECT __PATH, InstanceName FROM WmiMonitorBrightnessMethods WHERE Active=TRUE")?;
            let mut v = VARIANT::default();
            inst.Get(w!("__PATH"), 0, &mut v, None, None).ok()?;
            let path = BSTR::try_from(&v).ok()?;
            let mut v_inst = VARIANT::default();
            let instance_name = if inst.Get(w!("InstanceName"), 0, &mut v_inst, None, None).is_ok() {
                BSTR::try_from(&v_inst).map(|b| b.to_string()).unwrap_or_default()
            } else {
                String::new()
            };

            let mut class = None;
            svc.GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut class),
                None,
            )
            .ok()?;
            let mut sig = None;
            class?.GetMethod(w!("WmiSetBrightness"), 0, &mut sig, std::ptr::null_mut()).ok()?;
            let params = sig?.SpawnInstance(0).ok()?;
            params.Put(w!("Timeout"), 0, &VARIANT::from(1i32), 0).ok()?;
            Some(Self { svc, path, instance_name, params })
        }
    }

    fn get(&self) -> Option<u32> {
        unsafe {
            let o = first(&self.svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active=TRUE")?;
            let mut v = VARIANT::default();
            o.Get(w!("CurrentBrightness"), 0, &mut v, None, None).ok()?;
            u32::try_from(&v).ok().map(|b| b.min(100))
        }
    }

    fn set(&self, pct: u32) {
        unsafe {
            if self.params.Put(w!("Brightness"), 0, &VARIANT::from(pct.min(100) as u8), 0).is_ok() {
                let _ = self.svc.ExecMethod(
                    &self.path,
                    &BSTR::from("WmiSetBrightness"),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    &self.params,
                    None,
                    None,
                );
            }
        }
    }
}

fn first(svc: &IWbemServices, wql: &str) -> Option<IWbemClassObject> {
    unsafe {
        let e = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(wql),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .ok()?;
        let mut objs = [None];
        let mut n = 0u32;
        e.Next(WBEM_INFINITE, &mut objs, &mut n).ok().ok()?;
        objs[0].take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_range_interpolation_and_inverse() {
        let curve = [(0, 20), (100, 80)];
        assert_eq!(logical_to_hw(&curve, 0), 20);
        assert_eq!(logical_to_hw(&curve, 50), 50);
        assert_eq!(logical_to_hw(&curve, 100), 80);

        assert_eq!(hw_to_logical(&curve, 10), 0);
        assert_eq!(hw_to_logical(&curve, 20), 0);
        assert_eq!(hw_to_logical(&curve, 50), 50);
        assert_eq!(hw_to_logical(&curve, 80), 100);
        assert_eq!(hw_to_logical(&curve, 95), 100);
    }

    #[test]
    fn calibrated_curve_interpolation_and_inverse() {
        let curve = [(0, 10), (33, 25), (66, 60), (100, 95)];
        // Control points round-trip exactly
        for &(l, h) in &curve {
            assert_eq!(logical_to_hw(&curve, l), h);
            assert_eq!(hw_to_logical(&curve, h), l);
        }
        // Smoothness, monotonicity, and round-trip across 0..=100
        let mut prev_hw = 0u8;
        for l in 0..=100u8 {
            let hw = logical_to_hw(&curve, l);
            assert!(hw >= prev_hw, "non-monotonic at {l}: {hw} < {prev_hw}");
            prev_hw = hw;
            let back = hw_to_logical(&curve, hw);
            assert!(back.abs_diff(l) <= 2, "round-trip drift at {l}: hw={hw} back={back}");
        }
    }
}

//! Persistent configuration (`%APPDATA%\BrightnessTray\config.json`)
//! and time-of-day brightness profile scheduling helpers.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const DEFAULT_CURVE: [(u8, u8); 2] = [(0, 0), (100, 100)];

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub unison: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_unison: Option<u8>,
    pub monitors: BTreeMap<String, MonitorConfig>,
    pub profiles: Vec<Profile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MonitorConfig {
    /// Sorted list of `(logical_pct, hw_pct)` control points.
    /// Default linear: `[(0, 0), (100, 100)]`.
    /// Calibrated: `[(0, hw0), (33, hw1), (66, hw2), (100, hw3)]`.
    pub curve: Vec<(u8, u8)>,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self { curve: DEFAULT_CURVE.to_vec() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    /// 24-hour local time `"HH:MM"`, e.g. `"08:00"` or `"21:00"`.
    pub time: String,
    /// Target logical brightness `0..=100`.
    pub brightness: u8,
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => Self::load_from_str(&s),
            Err(_) => Self::default(),
        }
    }

    pub fn load_from_str(s: &str) -> Self {
        serde_json::from_str(s).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, json)
    }

    pub fn curve_for(&self, id: &str) -> &[(u8, u8)] {
        self.monitors
            .get(id)
            .map(|m| m.curve.as_slice())
            .filter(|c| !c.is_empty())
            .unwrap_or(&DEFAULT_CURVE)
    }

    pub fn curves_map(&self) -> BTreeMap<String, Vec<(u8, u8)>> {
        self.monitors
            .iter()
            .filter(|(_, m)| !m.curve.is_empty())
            .map(|(k, m)| (k.clone(), m.curve.clone()))
            .collect()
    }

    pub fn range_for(&self, id: &str) -> (u8, u8) {
        let c = self.curve_for(id);
        let min = c.first().map_or(0, |p| p.1).min(100);
        let max = c.last().map_or(100, |p| p.1).min(100);
        if min <= max { (min, max) } else { (max, min) }
    }

    pub fn set_range(&mut self, id: &str, min: u8, max: u8) {
        let (min, max) = (min.min(100), max.min(100));
        let (min, max) = if min <= max { (min, max) } else { (max, min) };
        self.monitors.insert(id.to_string(), MonitorConfig { curve: vec![(0, min), (100, max)] });
    }

    pub fn set_curve(&mut self, id: &str, mut curve: Vec<(u8, u8)>) {
        curve.sort_by_key(|p| p.0);
        for p in &mut curve {
            p.0 = p.0.min(100);
            p.1 = p.1.min(100);
        }
        self.monitors.insert(id.to_string(), MonitorConfig { curve });
    }

    pub fn reset_all_calibrations(&mut self) {
        for m in self.monitors.values_mut() {
            m.curve = DEFAULT_CURVE.to_vec();
        }
    }
}

pub fn config_path() -> PathBuf {
    if let Some(portable) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("config.json")))
        .filter(|p| p.exists())
    {
        return portable;
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("BrightnessTray").join("config.json")
}

/// Opens `%APPDATA%\BrightnessTray\config.json` in the default editor,
/// creating a default file first if it does not exist.
pub fn open_in_editor() {
    let path = config_path();
    if !path.exists() {
        let _ = Config::default().save();
    }
    let wide = HSTRING::from(path.to_string_lossy().as_ref());
    unsafe {
        ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOWNORMAL);
    }
}

/// Parses `"HH:MM"` into seconds since midnight (`0..86400`).
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let (hh, mm) = s.trim().split_once(':')?;
    let h: u32 = hh.parse().ok()?;
    let m: u32 = mm.parse().ok()?;
    if h < 24 && m < 60 {
        Some(h * 3600 + m * 60)
    } else {
        None
    }
}

fn sorted_profiles(profiles: &[Profile]) -> Vec<(u32, u8)> {
    let mut out: Vec<(u32, u8)> = profiles
        .iter()
        .filter_map(|p| parse_hhmm(&p.time).map(|s| (s, p.brightness.min(100))))
        .collect();
    out.sort_by_key(|p| p.0);
    out
}

/// Returns `(target_brightness, delay_ms)` for the next scheduled profile
/// transition after `now_secs` + `now_ms`, wrapping past midnight if needed.
pub fn next_profile_transition(profiles: &[Profile], now_secs: u32, now_ms: u32) -> Option<(u8, u32)> {
    let sorted = sorted_profiles(profiles);
    if sorted.is_empty() {
        return None;
    }
    let (target, delta_secs) = match sorted.iter().find(|&&(s, _)| s > now_secs) {
        Some(&(s, b)) => (b, s - now_secs),
        None => {
            let (s, b) = sorted[0];
            (b, (86_400 - now_secs) + s)
        }
    };
    let delay_ms = delta_secs.saturating_mul(1000).saturating_sub(now_ms.min(999)).max(1);
    Some((target, delay_ms))
}

/// Returns the brightness of the currently active profile at `now_secs`,
/// wrapping to the last profile of the previous day before the first entry.
pub fn active_profile(profiles: &[Profile], now_secs: u32) -> Option<u8> {
    let sorted = sorted_profiles(profiles);
    if sorted.is_empty() {
        return None;
    }
    sorted
        .iter()
        .rfind(|&&(s, _)| s <= now_secs)
        .or_else(|| sorted.last())
        .map(|&(_, b)| b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_fallback() {
        let mut cfg = Config::default();
        assert!(!cfg.unison);
        assert!(cfg.monitors.is_empty());
        assert!(cfg.profiles.is_empty());

        cfg.unison = true;
        cfg.set_range("WMI\\INT0", 10, 85);
        cfg.set_curve("DDC\\DEL0", vec![(0, 5), (33, 25), (66, 60), (100, 95)]);
        cfg.profiles.push(Profile { time: "08:00".into(), brightness: 80 });
        cfg.profiles.push(Profile { time: "21:00".into(), brightness: 30 });

        let json = serde_json::to_string_pretty(&cfg).unwrap();
        let parsed = Config::load_from_str(&json);
        assert_eq!(cfg, parsed);
        assert_eq!(parsed.range_for("WMI\\INT0"), (10, 85));
        assert_eq!(parsed.curve_for("DDC\\DEL0"), &[(0, 5), (33, 25), (66, 60), (100, 95)]);
        assert_eq!(parsed.curve_for("UNKNOWN"), &[(0, 0), (100, 100)]);

        // Invalid JSON falls back cleanly to default.
        let fallback = Config::load_from_str("{ not valid json");
        assert_eq!(fallback, Config::default());
    }

    #[test]
    fn profile_timer_and_midnight_wrap() {
        let profiles = vec![
            Profile { time: "21:00".into(), brightness: 30 },
            Profile { time: "08:00".into(), brightness: 80 },
        ];

        // 07:59:30.500 -> 29.5s until 08:00 (brightness 80)
        let now_secs = 7 * 3600 + 59 * 60 + 30;
        assert_eq!(active_profile(&profiles, now_secs), Some(30));
        assert_eq!(next_profile_transition(&profiles, now_secs, 500), Some((80, 29_500)));

        // Exactly 08:00:00.000 -> active is 80, next is 21:00 (13 hours)
        let eight_am = 8 * 3600;
        assert_eq!(active_profile(&profiles, eight_am), Some(80));
        assert_eq!(next_profile_transition(&profiles, eight_am, 0), Some((30, 13 * 3600 * 1000)));

        // 22:00:00.000 -> active is 30, next wraps past midnight to 08:00 (10 hours)
        let ten_pm = 22 * 3600;
        assert_eq!(active_profile(&profiles, ten_pm), Some(30));
        assert_eq!(next_profile_transition(&profiles, ten_pm, 0), Some((80, 10 * 3600 * 1000)));

        // Empty schedule
        assert_eq!(active_profile(&[], ten_pm), None);
        assert_eq!(next_profile_transition(&[], ten_pm, 0), None);
    }
}

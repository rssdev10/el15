//! Persistent settings stored under the platform's standard config dir
//! (macOS → `~/Library/Application Support/rs.el15/`, Linux →
//! `~/.config/el15/`, Windows → `%APPDATA%\el15\config\`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::i18n;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub theme: Theme,
    pub language: String,
    pub poll_interval_ms: u64,
    pub auto_connect: bool,
    /// Look for a newer release of the application at the start and when the settings are opened.
    #[serde(default = "default_check_updates")]
    pub check_updates: bool,
    pub last_device_id: Option<String>,
    pub last_export_dir: Option<std::path::PathBuf>,
    pub last_mode: ModeKind,
    pub scpi: ScpiSettings,
    pub defaults: Defaults,
    pub cap: CapSettings,
    pub dcr: DcrSettings,
    pub graph: GraphSettings,
    pub window_width: f32,
    pub window_height: f32,
}

fn default_check_updates() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Theme { Light, Dark }

/// Graph layout mode: single combined chart or separate per-trace charts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum GraphLayout { Combined, SplitVertical, SplitHorizontal }

impl GraphLayout {
    pub fn next(self) -> Self {
        match self {
            Self::Combined => Self::SplitVertical,
            Self::SplitVertical => Self::SplitHorizontal,
            Self::SplitHorizontal => Self::Combined,
        }
    }
}

/// Graph time mode: rolling window or infinite (all data).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum GraphTimeMode { Roll, Infinite }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSettings {
    pub layout: GraphLayout,
    pub show_voltage: bool,
    pub show_current: bool,
    pub show_power: bool,
    pub time_mode: GraphTimeMode,
    pub time_window_s: u32,
    /// How long raw samples are retained in the in-memory buffer, in seconds.
    ///
    /// That buffer is shared: the graph reads it and CSV export writes it out.
    /// Retention therefore bounds both — nothing the graph can show is missing
    /// from an export, and nothing exportable is hidden from the graph.
    ///
    /// `#[serde(default)]` is required: without it, a `settings.toml` written by
    /// an older build fails to deserialize and confy silently resets *every*
    /// setting to its default.
    #[serde(default = "default_retention_s")]
    pub history_retention_s: u32,
}

/// 24 hours.  Sized for the longest real runs — a car battery discharged in CAP
/// mode can log for the better part of a day, and a shorter default would cut
/// the head off exactly the measurement that needs the whole curve.
///
/// At the default 200 ms poll this is 432 000 samples, roughly 28 MB.
fn default_retention_s() -> u32 {
    86_400
}

/// Hard upper bound on the shared sample buffer, independent of retention.
///
/// A `Sample` is about 64 bytes, so this caps the buffer near 32 MB.  It sits
/// just above 24 h at the default 200 ms poll; a faster poll hits this ceiling
/// first and retains proportionally less wall-clock time (at 50 ms, ~7 h).
pub const MAX_BUFFERED_SAMPLES: usize = 500_000;

/// Lower bound, so a very short retention still leaves a usable graph.
pub const MIN_BUFFERED_SAMPLES: usize = 600;

/// Number of samples to retain for `retention_s` seconds at the given poll rate.
pub fn sample_capacity(poll_interval_ms: u64, retention_s: u32) -> usize {
    // Scale before dividing: at a poll slower than 1 s, a samples-per-second
    // rate would truncate to zero.
    let wanted = (retention_s as u64).saturating_mul(1000) / poll_interval_ms.max(1);
    (wanted as usize).clamp(MIN_BUFFERED_SAMPLES, MAX_BUFFERED_SAMPLES)
}

impl Default for GraphSettings {
    fn default() -> Self {
        Self {
            layout: GraphLayout::Combined,
            show_voltage: true,
            show_current: true,
            show_power: true,
            time_mode: GraphTimeMode::Roll,
            time_window_s: 60,
            history_retention_s: default_retention_s(),
        }
    }
}

/// Capacity-test settings.
///
/// Only `current_input` reaches the device. The BLE protocol exposes the CAP
/// discharge current (write `0x05`, read `0x0A`) but has **no** command for the
/// cutoff voltage or the timer — those are front-panel settings. The remaining
/// fields are therefore kept as local notes only; see `docs/BT_PROTOCOL.md`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapSettings {
    pub timer_enabled: bool,
    pub timer_input: String,
    pub cutoff_input: String,
    #[serde(default)]
    pub chemistry: String,
    #[serde(default = "default_cells")]
    pub cells: u8,
    /// Discharge current in Amps, as typed by the user. Sent to the device.
    #[serde(default = "default_cap_current")]
    pub current_input: String,
}

fn default_cells() -> u8 { 1 }

fn default_cap_current() -> String { "1.000".to_string() }

impl Default for CapSettings {
    fn default() -> Self {
        Self {
            timer_enabled: false,
            timer_input: "01:00:00".to_string(),
            cutoff_input: "3.0".to_string(),
            chemistry: String::new(),
            cells: 1,
            current_input: default_cap_current(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DcrSettings {
    pub i1_input: String,
    pub i2_input: String,
    pub timer_input: String,
}

impl Default for DcrSettings {
    fn default() -> Self {
        Self {
            i1_input: "20".to_string(),
            i2_input: "1000".to_string(),
            timer_input: "2".to_string(),
        }
    }
}

/// Mirrors `alientek_el15::Mode` but is Serde-stable across firmware tweaks.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum ModeKind { CC, CV, CR, CP, CAP, DCR }

impl ModeKind {
    pub fn to_proto(self) -> alientek_el15::Mode {
        match self {
            ModeKind::CC  => alientek_el15::Mode::CC,
            ModeKind::CV  => alientek_el15::Mode::CV,
            ModeKind::CR  => alientek_el15::Mode::CR,
            ModeKind::CP  => alientek_el15::Mode::CP,
            ModeKind::CAP => alientek_el15::Mode::CAP,
            ModeKind::DCR => alientek_el15::Mode::DCR,
        }
    }
    pub fn from_proto(m: alientek_el15::Mode) -> Option<Self> {
        Some(match m {
            alientek_el15::Mode::CC  => ModeKind::CC,
            alientek_el15::Mode::CV  => ModeKind::CV,
            alientek_el15::Mode::CR  => ModeKind::CR,
            alientek_el15::Mode::CP  => ModeKind::CP,
            alientek_el15::Mode::CAP => ModeKind::CAP,
            alientek_el15::Mode::DCR => ModeKind::DCR,
            _ => return None,
        })
    }
    #[allow(dead_code)]
    pub fn is_basic(self) -> bool {
        matches!(self, ModeKind::CC | ModeKind::CV | ModeKind::CR | ModeKind::CP)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScpiSettings {
    pub enabled: bool,
    pub port: u16,
    pub log_to_file: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Defaults {
    pub cc_amps: f32,
    pub cv_volts: f32,
    pub cr_ohms: f32,
    pub cp_watts: f32,
    pub dcr_a1_ma: f32,
    pub dcr_a2_ma: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            language: i18n::detect_system_language(),
            poll_interval_ms: 200,
            auto_connect: true,
            check_updates: default_check_updates(),
            last_device_id: None,
            last_export_dir: None,
            last_mode: ModeKind::CC,
            scpi: ScpiSettings {
                enabled: false,
                port: 5555,
                log_to_file: None,
            },
            defaults: Defaults {
                cc_amps: 12.0,
                cv_volts: 5.0,
                cr_ohms: 0.5,
                cp_watts: 100.0,
                dcr_a1_ma: 20.0,
                dcr_a2_ma: 1000.0,
            },
            cap: CapSettings::default(),
            dcr: DcrSettings::default(),
            graph: GraphSettings::default(),
            window_width: 900.0,
            window_height: 700.0,
        }
    }
}

const APP: &str = "el15";
const CFG: &str = "settings.toml";

/// The settings file, in the folder that confy used before 2.0. confy's own choice has
/// changed since, which would lose everybody's settings.
fn path() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("rs", "", APP)?;
    Some(dirs.config_dir().join(CFG))
}

pub fn load() -> Settings {
    path().and_then(|p| confy::load_path(p).ok()).unwrap_or_default()
}

pub fn save(s: &Settings) -> Result<(), confy::ConfyError> {
    // Unit tests drive the GUI's state machine; they must not overwrite the user's file.
    if cfg!(test) {
        return Ok(());
    }
    let path = path().ok_or_else(|| confy::ConfyError::BadConfigDirectory("no home directory".into()))?;
    confy::store_path(path, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Up to 0.1.4 the file kept the Pause button's state; now collecting always starts running.
    #[test]
    fn a_file_with_the_old_pause_state_still_loads() {
        let saved = Settings { poll_interval_ms: 500, ..Default::default() };
        let file = format!("logging_paused = true\n{}", toml::to_string(&saved).unwrap());
        assert_eq!(toml::from_str::<Settings>(&file).unwrap().poll_interval_ms, 500);
    }

    #[test]
    fn settings_stay_in_the_folder_used_by_earlier_versions() {
        let expected = if cfg!(target_os = "macos") {
            "Library/Application Support/rs.el15/settings.toml"
        } else if cfg!(target_os = "windows") {
            "el15/config/settings.toml"
        } else {
            "el15/settings.toml"
        };
        let path = path().unwrap();
        assert!(path.ends_with(expected), "{path:?}");
    }

    /// Settings of an earlier version must not be reset for lack of a new field.
    #[test]
    fn settings_without_the_update_check_still_load() {
        let text = toml::to_string(&Settings { poll_interval_ms: 321, ..Settings::default() }).unwrap();
        let old = text.replace("check_updates = true\n", "");
        assert_ne!(old, text);
        let loaded: Settings = toml::from_str(&old).unwrap();
        assert!(loaded.check_updates && loaded.poll_interval_ms == 321);
    }

    #[test]
    fn settings_survive_saving_and_loading() {
        let file = std::env::temp_dir().join(format!("el15-settings-{}.toml", std::process::id()));
        let settings = Settings { poll_interval_ms: 321, ..Settings::default() };
        confy::store_path(&file, &settings).unwrap();
        let loaded: Settings = confy::load_path(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(loaded.poll_interval_ms, 321);
    }
}

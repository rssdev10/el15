use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;

use alientek_el15::{Device, Status, Mode};

/// Errors kept for `SYST:ERR?`; when full, the newest becomes "Queue overflow".
const ERROR_QUEUE_LEN: usize = 16;

/// An error as `SYST:ERR?` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScpiError(pub i16, pub &'static str);

impl ScpiError {
    pub const NONE: Self = Self(0, "No error");
    pub const DATA_TYPE: Self = Self(-104, "Data type error");
    pub const SETTINGS_CONFLICT: Self = Self(-221, "Settings conflict");
    pub const OUT_OF_RANGE: Self = Self(-222, "Data out of range");
    pub const ILLEGAL_PARAMETER: Self = Self(-224, "Illegal parameter value");
    pub const QUEUE_OVERFLOW: Self = Self(-350, "Queue overflow");
}

impl std::fmt::Display for ScpiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},\"{}\"", self.0, self.1)
    }
}

/// A refused setting. Until it is corrected the device still has the previous mode
/// and setpoint, so the load must not be switched on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Setpoint(Mode),
    Function,
}

/// Shared device + last-known-status used by every SCPI session.
#[derive(Clone)]
pub struct SharedState {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    pub device: Option<Arc<Device>>,
    pub status: Status,
    pub setpoint_cc: f32,
    pub setpoint_cv: f32,
    pub setpoint_cr: f32,
    pub setpoint_cp: f32,
    pub last_mode: Mode,
    errors: VecDeque<ScpiError>,
    refused: Option<Refused>,
}

impl Default for SharedState {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                device: None,
                status: Status::default(),
                setpoint_cc: 12.0,
                setpoint_cv: 5.0,
                setpoint_cr: 0.5,
                setpoint_cp: 100.0,
                last_mode: Mode::CC,
                errors: VecDeque::new(),
                refused: None,
            })),
        }
    }
}

impl SharedState {
    pub async fn set_device(&self, dev: Option<Arc<Device>>) {
        self.inner.lock().await.device = dev;
    }

    pub async fn update_status(&self, status: Status) {
        let mut g = self.inner.lock().await;
        if let Some(m) = status.mode() {
            g.last_mode = m;
        }
        g.status = status;
    }

    pub async fn snapshot(&self) -> StateSnapshot {
        let g = self.inner.lock().await;
        StateSnapshot {
            device: g.device.clone(),
            status: g.status.clone(),
            setpoint_cc: g.setpoint_cc,
            setpoint_cv: g.setpoint_cv,
            setpoint_cr: g.setpoint_cr,
            setpoint_cp: g.setpoint_cp,
            last_mode: g.last_mode,
        }
    }

    pub async fn set_setpoint(&self, mode: Mode, value: f32) {
        let mut g = self.inner.lock().await;
        match mode {
            Mode::CC => g.setpoint_cc = value,
            Mode::CV => g.setpoint_cv = value,
            Mode::CR => g.setpoint_cr = value,
            Mode::CP => g.setpoint_cp = value,
            _ => {}
        }
    }

    pub async fn push_error(&self, error: ScpiError) {
        let mut g = self.inner.lock().await;
        if g.errors.len() < ERROR_QUEUE_LEN {
            g.errors.push_back(error);
        } else if let Some(last) = g.errors.back_mut() {
            *last = ScpiError::QUEUE_OVERFLOW;
        }
    }

    /// Remove and return the oldest error.
    pub async fn pop_error(&self) -> ScpiError {
        self.inner.lock().await.errors.pop_front().unwrap_or(ScpiError::NONE)
    }

    pub async fn clear_errors(&self) {
        self.inner.lock().await.errors.clear();
    }

    pub async fn refused(&self) -> Option<Refused> {
        self.inner.lock().await.refused
    }

    pub async fn set_refused(&self, refused: Option<Refused>) {
        self.inner.lock().await.refused = refused;
    }

    pub async fn set_mode(&self, mode: Mode) {
        self.inner.lock().await.last_mode = mode;
    }
}

pub struct StateSnapshot {
    pub device: Option<Arc<Device>>,
    pub status: Status,
    pub setpoint_cc: f32,
    pub setpoint_cv: f32,
    pub setpoint_cr: f32,
    pub setpoint_cp: f32,
    pub last_mode: Mode,
}

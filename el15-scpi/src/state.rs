use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;
use tokio::sync::{watch, Mutex, MutexGuard};

use alientek_el15::{build_mode_cmd, Device, Mode, Status};

/// How often a mode change is sent before it counts as refused, and how long the
/// device gets to report the new mode each time.
const MODE_ATTEMPTS: usize = 4;
const MODE_REPLY_TIMEOUT: Duration = Duration::from_millis(400);

/// Errors kept for `SYST:ERR?`; when full, the newest becomes "Queue overflow".
const ERROR_QUEUE_LEN: usize = 16;

/// An error as `SYST:ERR?` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScpiError(pub i16, pub &'static str);

impl ScpiError {
    pub const NONE: Self = Self(0, "No error");
    pub const DATA_TYPE: Self = Self(-104, "Data type error");
    pub const SETTINGS_CONFLICT: Self = Self(-221, "Settings conflict");
    pub const HARDWARE: Self = Self(-240, "Hardware error");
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

/// What the handlers need from the device; tests put a simulated one behind it.
pub trait Link: Send + Sync {
    /// Write a frame; `false` when that failed.
    fn send<'a>(&'a self, frame: &'a [u8]) -> BoxFuture<'a, bool>;
    /// Ask for a status packet, which arrives through [`SharedState::update_status`].
    fn poll(&self) -> BoxFuture<'_, bool>;
}

impl Link for Device {
    fn send<'a>(&'a self, frame: &'a [u8]) -> BoxFuture<'a, bool> {
        Device::send(self, frame).map(|r| r.is_ok()).boxed()
    }

    fn poll(&self) -> BoxFuture<'_, bool> {
        Device::poll(self).map(|r| r.is_ok()).boxed()
    }
}

/// Shared device + last-known-status used by every SCPI session.
#[derive(Clone)]
pub struct SharedState {
    inner: Arc<Mutex<Inner>>,
    /// The mode in the device's last status packet; `None` until it reported one.
    device_mode: Arc<watch::Sender<Option<Mode>>>,
    /// Held while mode and setpoint are changed, so clients cannot interleave.
    settings: Arc<Mutex<()>>,
}

struct Inner {
    pub device: Option<Arc<dyn Link>>,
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
            device_mode: Arc::new(watch::channel(None).0),
            settings: Arc::default(),
        }
    }
}

impl SharedState {
    pub async fn set_device(&self, dev: Option<Arc<Device>>) {
        self.set_link(dev.map(|d| d as Arc<dyn Link>)).await;
    }

    pub(crate) async fn set_link(&self, link: Option<Arc<dyn Link>>) {
        self.inner.lock().await.device = link;
        self.device_mode.send_replace(None);
    }

    pub async fn lock_settings(&self) -> MutexGuard<'_, ()> {
        self.settings.lock().await
    }

    /// Put the device in `mode` and wait until it reports that mode.
    ///
    /// `false` when it does not: the device refuses a mode change while the load is on.
    pub async fn switch_mode(&self, link: &dyn Link, mode: Mode) -> bool {
        let mut reported = self.device_mode.subscribe();
        for _ in 0..MODE_ATTEMPTS {
            link.send(&build_mode_cmd(mode)).await;
            link.poll().await;
            let confirmed = reported.wait_for(|m| *m == Some(mode));
            if tokio::time::timeout(MODE_REPLY_TIMEOUT, confirmed).await.is_ok() {
                return true;
            }
        }
        false
    }

    pub fn device_mode(&self) -> Option<Mode> {
        *self.device_mode.borrow()
    }

    pub async fn update_status(&self, status: Status) {
        let mut g = self.inner.lock().await;
        if let Some(m) = status.mode() {
            g.last_mode = m;
        }
        self.device_mode.send_replace(status.mode());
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
    pub device: Option<Arc<dyn Link>>,
    pub status: Status,
    pub setpoint_cc: f32,
    pub setpoint_cv: f32,
    pub setpoint_cr: f32,
    pub setpoint_cp: f32,
    pub last_mode: Mode,
}

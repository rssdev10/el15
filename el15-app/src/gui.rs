//! iced 0.14 GUI for the EL15.
//!
//! Layout (top → bottom):
//!   1. Status bar  (compact: load / BT / fan / mode / OK indicator)
//!   2. Measurement display (color-coded V/I/P + right info panel)
//!   3. Control area: mode buttons (Basic | spacer | Battery), setpoint /
//!      mode-specific parameters, Load ON/OFF toggle (color reflects state)
//!   4. Samples panel (count + Export button; export disabled when empty)
//!   5. Connection panel (Scan / device picker / Connect / Disconnect /
//!      Settings / Flash firmware)

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Local};
use iced::widget::{
    button, column, combo_box, container, pick_list, progress_bar, row, text, text_input, tooltip, Space,
};
use iced::widget::canvas::Cache;
use iced::{Background, Border, Color, Element, Font, Length, Size, Subscription, Task, Theme};
use iced::font::Family;
use iced::window;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use futures::SinkExt;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, info, warn};

use alientek_el15::{
    build_mode_cmd, build_set_cap_current_cmd, build_set_setpoint_cmd, scan_devices,
    scan_for_device, Device, DeviceEvent, DeviceInfo, Mode, Status, CAP_CURRENT_MAX_A,
    CMD_GET_CAP_CURRENT, CMD_LOAD_OFF, CMD_LOAD_ON, INTER_COMMAND_GAP,
};

use alientek_el15::firmware::{Firmware, FlashEvent};
use crate::flash::UsbState;
use el15_scpi::{ScpiServer, ScpiServerConfig, SharedState as ScpiSharedState};

use crate::cli::Cli;
use crate::i18n::{self, t};
use crate::settings::{self, GraphLayout, GraphTimeMode, ModeKind, Settings, Theme as AppTheme};

/// Initial allocation for the shared sample buffer.  The buffer may grow to
/// `settings::sample_capacity()`, which at a long retention is far larger than
/// most sessions need — preallocating that up front would waste tens of MB.
const SAMPLES_PREALLOC: usize = 8_192;

// ---- colors (EL15 device palette) ---------------------------------------
pub const COLOR_VOLTAGE: Color = Color::from_rgb(0.20, 0.85, 0.35); // green
pub const COLOR_CURRENT: Color = Color::from_rgb(0.95, 0.30, 0.30); // red
pub const COLOR_POWER:   Color = Color::from_rgb(0.70, 0.40, 0.95); // purple
/// Added to the time a burst of commands takes before polls go on.
const POLL_PAUSE_SLACK: Duration = Duration::from_millis(300);

/// How often the CAP discharge current is read in CAP mode, to follow the device's knob.
/// It is not in the status packets.
const CAP_CURRENT_INTERVAL: Duration = Duration::from_millis(500);

const COLOR_LOAD_ON: Color = Color::from_rgb(0.20, 0.78, 0.35);
const COLOR_LOAD_OFF: Color = Color::from_rgb(0.45, 0.45, 0.50);

// ---- public entry point -------------------------------------------------

#[derive(Debug, Clone)]
pub struct Sample {
    pub when: DateTime<Local>,
    pub voltage: f32,
    pub current: f32,
    pub power: f32,
    pub resistance: f32,
    pub temperature: f32,
    pub runtime_s: u32,
    /// Mode name as reported by the device.  `Arc<str>` rather than `String`:
    /// the buffer now holds hundreds of thousands of samples and the mode name
    /// is identical across nearly all of them, so consecutive samples share one
    /// allocation instead of allocating on every status packet.
    pub mode: Arc<str>,
    pub load_on: bool,
}

/// Decoded here, because iced's own function brings decoders for every image format.
fn window_icon() -> Option<window::Icon> {
    let png = include_bytes!("../../img/icon_el15_256.png");
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    window::icon::from_rgba(image.into_raw(), width, height).ok()
}

pub fn run(args: Cli) -> Result<()> {
    let settings = settings::load();
    i18n::set_language(&settings.language);
    info!("starting GUI; settings={:?}", settings);

    let icon = window_icon();

    let win_settings = window::Settings {
        size: Size::new(settings.window_width, settings.window_height),
        min_size: Some(Size::new(800.0, 600.0)),
        icon,
        // `Message::CloseRequested` asks before closing during a firmware update.
        exit_on_close_request: false,
        ..Default::default()
    };

    iced::application(
        move || AppState::new(args.clone(), settings.clone()),
        AppState::update,
        AppState::view,
    )
        .title(AppState::title)
        .theme(AppState::theme)
        .subscription(AppState::subscription)
        .default_font(Font {
            family: Family::SansSerif,
            ..Font::DEFAULT
        })
        .window(win_settings)
        .run()
        .map_err(|e| anyhow::anyhow!("iced error: {e}"))
}

// ---- messages -----------------------------------------------------------

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum Message {
    Tick,
    Scan,
    ScanResult(Vec<DeviceInfo>),
    /// Result of a targeted quick-scan for the last known device.
    /// `Some(info)` = found and should auto-connect; `None` = not found,
    /// a full scan has been triggered as fallback.
    QuickScanResult(Option<DeviceInfo>),
    SelectDevice(DeviceChoice),
    Connect,
    Connected(String),
    ConnectFailed(String),
    Disconnect,
    Disconnected,
    DeviceEvent(DeviceEvent),
    SetMode(ModeKind),
    SetpointChanged(String),
    ApplySetpoint,
    ToggleLoad,
    ChangeTheme(AppTheme),
    ChangeLanguage(String),
    OpenSettings,
    CloseSettings,
    OpenFlashPage,
    CloseFlashPage,
    SelectFirmwareFile,
    FirmwareFileSelected(String, Result<Arc<Firmware>, String>),
    /// The window's close button.
    CloseRequested,
    StartFlash,
    FlashEvent(FlashEvent),
    /// The final status byte, see `Flasher::flash`.
    FlashDone(Result<Option<u8>, String>),
    StopFlash,
    Export,
    ExportDone(Result<PathBuf, String>),
    ChartToggle,
    CapTimerToggle,
    CapTimerChanged(String),
    CapCutoffChanged(String),
    CapCurrentChanged(String),
    ApplyCapCurrent,
    CapRecordClear,
    CapChemistryChanged(String),
    CapCellsChanged(String),
    DcrI1Changed(String),
    DcrI2Changed(String),
    DcrTimerChanged(String),
    DcrStart,
    ConfirmApply,
    ConfirmCancel,
    ClearSamples,
    ToggleAutoConnect,
    ToggleLogging,
    ToggleGraphVoltage,
    ToggleGraphCurrent,
    ToggleGraphPower,
    SetGraphLayout(GraphLayout),
    ToggleGraphTimeMode,
    GraphTimeWindowChanged(String),
    ApplyGraphTimeWindow,
    GraphRetentionChanged(String),
    ApplyGraphRetention,
    ClearGraph,
    WindowResized(f32, f32),
    OpenRepo,
    // ---- Application updates ----
    CheckUpdates,
    UpdatesChecked(Result<semver::Version, String>),
    ToggleCheckUpdates,
    OpenReleases,
    // ---- Settings ----
    ToggleScpiEnabled,
    SetPollInterval(u64),
    ScpiPortChanged(String),
    ApplyScpiPort,
    ScpiServerStart,
    /// The server ended by itself, e.g. because its port is in use.
    ScpiServerFailed(String),
    // ---- DFU / Firmware ----
    DfuPollTick,
    DfuPollResult(UsbState),
    ConfirmFlash,
    CancelFlashConfirm,
    // ---- BT watchdog / auto-reconnect ----
    TriggerReconnect,
    ReconnectFound(DeviceInfo),
    ReconnectNotFound,
    /// Writing to the device failed on this connection (see `AppState::link`).
    LinkLost(u64),
    Noop,
}

// ---- device picker (DeviceInfo isn't Eq) --------------------------------

#[derive(Debug, Clone)]
pub struct DeviceChoice {
    pub id: String,
    pub label: String,
}
impl PartialEq for DeviceChoice {
    fn eq(&self, other: &Self) -> bool { self.id == other.id }
}
impl Eq for DeviceChoice {}
impl std::fmt::Display for DeviceChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

// ---- state --------------------------------------------------------------

pub struct AppState {
    #[allow(dead_code)]
    args: Cli,
    settings: Settings,

    devices: Vec<DeviceInfo>,
    selected_device: Option<DeviceChoice>,
    device: Option<Arc<Device>>,
    connecting: bool,
    /// The user pressed Disconnect while connecting.
    cancel_connect: bool,
    /// A scan for any EL15 is running.
    scanning: bool,
    /// `devices` was used for a connection. The system forgets a device after that, so it
    /// must be found again before the next connection.
    devices_stale: bool,
    last_status: Option<Status>,
    samples: VecDeque<Sample>,

    setpoint_input: String,
    last_command_ok: bool,
    show_settings: bool,
    show_confirm: bool,
    flashing: bool,
    firmware_version: Option<String>,
    graph_cache: Cache,
    chart_height: f32,
    graph_time_input: String,
    graph_retention_input: String,
    /// CAP discharge current last read back from the device (Amps), from a
    /// `DF 07 03 0A` reply. `None` until the device answers — it is never
    /// present in the periodic status packet.
    device_cap_current: Option<f32>,
    /// When the CAP discharge current was last asked for.
    cap_current_asked: Option<std::time::Instant>,
    /// Epoch set by the graph's **Clear** button: samples older than this are
    /// hidden from the graph but kept in the buffer for CSV export.  Set here
    /// and nowhere else, so nothing but Clear can hide recorded data.
    graph_start_time: Option<DateTime<Local>>,
    /// When collecting samples was paused; the graph stands still since. Not saved, so that
    /// a forgotten pause does not lose the samples of the next run.
    paused_at: Option<DateTime<Local>>,
    /// Retained for the CAP cells selector, which is commented out in
    /// `battery_params_panel` because the cutoff it feeds cannot be sent
    /// over BLE. Kept so that editor can be restored as-is.
    #[allow(dead_code)]
    cells_combo_state: combo_box::State<String>,

    // ---- flash / DFU page ----
    show_flash_page: bool,
    /// The selected file's name, and its content or why it is refused.
    flash_file: Option<(String, Result<Arc<Firmware>, String>)>,
    flash_event: Option<FlashEvent>,
    flash_progress: f32,
    flash_done: bool,
    /// Stop was pressed once after erasing had begun; the next press stops.
    flash_stop_armed: bool,
    /// The window was asked to close during an update; the next time it closes.
    flash_close_armed: bool,
    flash_error: Option<String>,
    flash_cancel_flag: Option<Arc<AtomicBool>>,

    /// No polls until then, after sending a command.  Prevents concurrent BLE
    /// writes (poll vs command) from racing on the same characteristic, which
    /// causes the device to silently ignore the command on some BLE stacks.
    pause_polls_until: Option<std::time::Instant>,

    // ---- DFU detection (flash page) ----
    usb_state: UsbState,

    // ---- Pending firmware flash confirmation ----
    flash_confirm: bool,

    // ---- Settings editable inputs ----
    scpi_port_input: String,

    // ---- SCPI server (GUI mode) ----
    scpi_state: ScpiSharedState,
    scpi_server_task: Option<tokio::task::JoinHandle<()>>,
    /// Told to stop, but its port may still be in use for a moment.
    scpi_stopping: Option<tokio::task::JoinHandle<()>>,
    /// Why the server is not running although it is switched on.
    scpi_error: Option<String>,

    // ---- Mode-switch guard ----
    /// When set, a mode-switch command is in-flight.  While active, status
    /// packets do not overwrite `settings.last_mode` and mode buttons are
    /// disabled.  Cleared when a status packet confirms the new mode, or
    /// after a 10-second timeout.
    pending_mode_switch: Option<(ModeKind, std::time::Instant)>,
    /// Connected, but no status packet has told us the device's state yet.
    sync_after_connect: bool,
    /// The setpoint in the last status packet and its mode, to notice a change on the device.
    device_setpoint: Option<(ModeKind, f32)>,

    // ---- BT watchdog / connection health ----
    /// Timestamp of the last received status packet. None until first packet or after disconnect.
    last_data_time: Option<std::time::Instant>,
    /// Timestamp when the last watchdog probe (init_handshake) was sent.
    handshake_sent_at: Option<std::time::Instant>,
    /// BLE link confirmed healthy: received ≥1 status packet since last connect.
    bt_healthy: bool,
    /// Auto-reconnect is pending: reconnect as soon as the current disconnect completes.
    reconnect_pending: bool,
    /// A reconnect scan is running; there must be only one.
    reconnect_scanning: bool,
    /// Counts connections, to tell a late error of an earlier one.
    link: u64,

    // ---- Application updates ----
    update_check: UpdateCheck,
    /// A released version newer than this one. Kept when a later check fails.
    new_version: Option<semver::Version>,
}

/// The last look for a newer version of the application.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateCheck {
    NotYet,
    Running,
    Done,
    Failed,
}


/// Wrapper for language display in pick_list
#[derive(Debug, Clone, PartialEq, Eq)]
struct LangOption {
    code: String,
    display: String,
}

impl std::fmt::Display for LangOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display)
    }
}

impl AppState {
    fn new(args: Cli, settings: Settings) -> (Self, Task<Message>) {
        let setpoint_default = format_setpoint(settings.last_mode, &settings.defaults);
        let time_window_str = settings.graph.time_window_s.to_string();
        let retention_str = settings.graph.history_retention_s.to_string();
        // Initialize the global event channel + device slot.
        let (tx, rx) = unbounded_channel();
        let _ = GLOBAL_TX.set(tx);
        let _ = GLOBAL_RX.set(StdMutex::new(Some(rx)));
        let _ = CONNECTED_DEVICE.set(StdMutex::new(None));

        let s = Self {
            args,
            settings: settings.clone(),
            devices: vec![],
            selected_device: None,
            device: None,
            connecting: false,
            cancel_connect: false,
            scanning: true,
            devices_stale: false,
            last_status: None,
            samples: VecDeque::with_capacity(SAMPLES_PREALLOC),
            setpoint_input: setpoint_default,
            last_command_ok: true,
            show_settings: false,
            show_confirm: false,
            flashing: false,
            firmware_version: None,
            graph_cache: Cache::new(),
            chart_height: 160.0,
            graph_time_input: time_window_str,
            graph_retention_input: retention_str,
            device_cap_current: None,
            cap_current_asked: None,
            graph_start_time: None,
            paused_at: None,
            cells_combo_state: combo_box::State::new((1u8..=20).map(|n| n.to_string()).collect()),
            show_flash_page: false,
            flash_file: None,
            flash_event: None,
            flash_progress: 0.0,
            flash_done: false,
            flash_stop_armed: false,
            flash_close_armed: false,
            flash_error: None,
            flash_cancel_flag: None,
            pause_polls_until: None,
            usb_state: UsbState::NotConnected,
            flash_confirm: false,
            scpi_port_input: settings.scpi.port.to_string(),
            scpi_state: ScpiSharedState::default(),
            scpi_server_task: None,
            scpi_stopping: None,
            scpi_error: None,
            pending_mode_switch: None,
            sync_after_connect: false,
            device_setpoint: None,
            last_data_time: None,
            handshake_sent_at: None,
            bt_healthy: false,
            reconnect_pending: false,
            reconnect_scanning: false,
            link: 0,
            update_check: UpdateCheck::NotYet,
            new_version: None,
        };

        // If a previously connected device ID is saved, do a quick targeted scan
        // rather than a full 5-second blind scan. Fallback to full scan if not found.
        let startup_task = if let Some(known_id) = settings.last_device_id.clone() {
            Task::perform(
                async move {
                    match scan_for_device(&known_id, Duration::from_secs(5)).await {
                        Ok(Some(info)) => Message::QuickScanResult(Some(info)),
                        _ => {
                            // Device not found — run full scan as fallback and
                            // surface results through the normal ScanResult path.
                            let devices = perform_scan().await;
                            Message::ScanResult(devices)
                        }
                    }
                },
                |m| m,
            )
        } else {
            Task::perform(perform_scan(), Message::ScanResult)
        };

        let font_task = Task::none();
        let scpi_start_task: Task<Message> = if settings.scpi.enabled {
            Task::perform(std::future::ready(()), |_| Message::ScpiServerStart)
        } else {
            Task::none()
        };
        let update_task: Task<Message> = if settings.check_updates {
            Task::done(Message::CheckUpdates)
        } else {
            Task::none()
        };
        (s, Task::batch([startup_task, font_task, scpi_start_task, update_task]))
    }

    fn title(&self) -> String {
        format!("{} v{}", t!("app.title"), env!("CARGO_PKG_VERSION"))
    }

    /// Whether the last status packet reported `mode`.
    ///
    /// The device applies a setpoint to whatever mode it is in, and refuses a mode
    /// change while the load is on, so nothing meant for `mode` may go out before this.
    fn device_in_mode(&self, mode: ModeKind) -> bool {
        self.pending_mode_switch.is_none()
            && !self.sync_after_connect
            && self.last_status.as_ref().and_then(Status::mode) == Some(mode.to_proto())
    }

    /// Give up the current link and look for the device again.
    fn reconnect(&mut self) -> Task<Message> {
        self.reconnect_pending = true;
        self.bt_healthy = false;
        self.handshake_sent_at = None;
        match self.device.take() {
            Some(dev) => close_link(dev),
            None => self.update(Message::TriggerReconnect),
        }
    }

    /// Ask the device to change to `mode`. Its setpoint follows once a status packet
    /// confirms the mode (see `sync_mode`).
    fn begin_mode_switch(&mut self, mode: ModeKind) -> Task<Message> {
        self.settings.last_mode = mode;
        self.setpoint_input = format_setpoint(mode, &self.settings.defaults);
        let _ = settings::save(&self.settings);
        let Some(dev) = self.device.clone() else { return Task::none() };
        self.last_command_ok = true;
        self.pending_mode_switch = Some((mode, std::time::Instant::now()));
        let mut frames = vec![build_mode_cmd(mode.to_proto())];
        // CAP's discharge current never appears in the status packet, so it must be
        // requested explicitly to be shown.
        if mode == ModeKind::CAP {
            frames.push(CMD_GET_CAP_CURRENT.to_vec());
        }
        self.pause_polls_for(frames.len());
        send_frames(dev, frames)
    }

    /// Take over the mode and setpoint the device reports.
    fn adopt_device_mode(&mut self, mode: ModeKind, st: &Status) {
        self.settings.last_mode = mode;
        if st.setpoint_in_packet && setpoint_frame(mode, st.setpoint).is_some() {
            store_setpoint(&mut self.settings, mode, st.setpoint);
        }
        self.setpoint_input = format_setpoint(mode, &self.settings.defaults);
    }

    /// Bring the selected mode and the device's mode together after a status packet.
    /// Returns the setpoint frame to send when the device has just confirmed a mode.
    fn sync_mode(&mut self, st: &Status) -> ModeSync {
        let device_mode = st.mode().and_then(ModeKind::from_proto);
        let knob = self.changed_on_device(st, device_mode);
        // Until then `last_status` is from an earlier connection.
        let first_after_connect = std::mem::take(&mut self.sync_after_connect);
        let first = first_after_connect || self.last_status.is_none();
        // Leave a test that is open on the device alone, also before it is started.
        if first_after_connect
            && !st.load_on
            && !st.mode().is_some_and(Mode::is_unreachable)
        {
            return ModeSync::Switch(self.settings.last_mode);
        }
        if st.load_on {
            // The device keeps its mode while the load is on, so a pending switch was
            // refused, and its setpoint must not be replaced behind the user's back.
            let pending = self.pending_mode_switch.take();
            if let Some((target, _)) = pending.filter(|(t, _)| Some(*t) != device_mode) {
                warn!("mode switch to {target:?} refused: the load is on");
            }
            if let Some(mode) = device_mode
                && (pending.is_some() || mode != self.settings.last_mode || first)
            {
                self.adopt_device_mode(mode, st);
            } else if let Some(value) = knob {
                self.follow_device_setpoint(value);
            }
            return ModeSync::Done;
        }
        match (self.pending_mode_switch, device_mode) {
            (Some((target, _)), Some(mode)) if mode == target => {
                info!("mode switch to {target:?} confirmed by device");
                self.pending_mode_switch = None;
                stored_setpoint(&self.settings, mode)
                    .and_then(|v| setpoint_frame(mode, v))
                    .map_or(ModeSync::Done, ModeSync::Send)
            }
            // Still the old mode: the switch is on its way.
            (Some(_), _) => ModeSync::Done,
            // Changed on the front panel or by a SCPI client.
            (None, Some(mode)) if mode != self.settings.last_mode => {
                self.adopt_device_mode(mode, st);
                ModeSync::Done
            }
            _ => {
                if let Some(value) = knob {
                    self.follow_device_setpoint(value);
                }
                ModeSync::Done
            }
        }
    }

    /// The setpoint in `st`, if it is another one than in the packet before. Only a change
    /// counts: after "Set" a packet may still carry the previous setpoint.
    fn changed_on_device(&mut self, st: &Status, mode: Option<ModeKind>) -> Option<f32> {
        let now = mode.filter(|_| st.setpoint_in_packet).map(|m| (m, st.setpoint));
        let before = std::mem::replace(&mut self.device_setpoint, now);
        match (before, now) {
            (Some((m0, v0)), Some((m, v))) if m0 == m && v0 != v => Some(v),
            _ => None,
        }
    }

    /// The setpoint of the selected mode was changed with the device's knob or by a SCPI
    /// client. Text that the user is typing stays.
    fn follow_device_setpoint(&mut self, value: f32) {
        let mode = self.settings.last_mode;
        if setpoint_frame(mode, value).is_none() {
            return;
        }
        let stored = stored_setpoint(&self.settings, mode);
        let untouched = self.setpoint_input == format_setpoint(mode, &self.settings.defaults)
            || self.setpoint_input.parse::<f32>().ok().is_some_and(|v| Some(v) == stored);
        store_setpoint(&mut self.settings, mode, value);
        if untouched {
            self.setpoint_input = format_setpoint(mode, &self.settings.defaults);
        }
    }

    /// Show the CAP discharge current the device reports: it may have been changed with the
    /// knob. Text that the user is typing stays.
    fn follow_cap_current(&mut self, amps: f32) {
        // The device answers 5.000001 for 5 A.
        let shown = |a: f32| format!("{a:.3}");
        let input = &mut self.settings.cap.current_input;
        let untouched = self
            .device_cap_current
            .is_none_or(|before| input.parse::<f32>().is_ok_and(|v| shown(v) == shown(before)));
        if untouched && is_cap_current_valid(&shown(amps)) {
            *input = shown(amps);
        }
        self.device_cap_current = Some(amps);
    }

    /// Whether to ask for the CAP discharge current now.
    fn cap_current_due(&self) -> bool {
        self.settings.last_mode == ModeKind::CAP
            && self.device_in_mode(ModeKind::CAP)
            && self.cap_current_asked.is_none_or(|t| t.elapsed() >= CAP_CURRENT_INTERVAL)
    }

    /// Store and send the setpoint in the input field, unless it is invalid or the
    /// device is in another mode.
    fn apply_setpoint(&mut self) -> Task<Message> {
        let mode = self.settings.last_mode;
        let Ok(value) = self.setpoint_input.parse::<f32>() else { return Task::none() };
        if !is_setpoint_valid(&self.setpoint_input, mode) {
            return Task::none();
        }
        if self.device.is_some() && !self.device_in_mode(mode) {
            warn!("setpoint not sent: the device is not in mode {mode:?}");
            self.last_command_ok = false;
            return Task::none();
        }
        info!("apply setpoint {value} for mode {mode:?}");
        self.last_command_ok = true;
        store_setpoint(&mut self.settings, mode, value);
        let _ = settings::save(&self.settings);
        match (self.device.clone(), setpoint_frame(mode, value)) {
            (Some(dev), Some(frame)) => send_frames(dev, vec![frame]),
            _ => Task::none(),
        }
    }

    /// Whether the parameter the load would start with is one the device accepts.
    fn load_parameter_valid(&self) -> bool {
        match self.settings.last_mode {
            ModeKind::CAP => is_cap_current_valid(&self.settings.cap.current_input),
            mode => is_setpoint_valid(&self.setpoint_input, mode),
        }
    }

    /// The commands that switch the load on, or `None` when its parameter is invalid.
    ///
    /// Without the parameter the device would start with its previous one, so then
    /// nothing at all may be sent.
    fn load_on_frames(&mut self) -> Option<Vec<Vec<u8>>> {
        let mode = self.settings.last_mode;
        // Re-send mode + parameter to ensure the device uses the user-selected mode
        // (guards against a lost earlier mode command).
        let mut frames = vec![build_mode_cmd(mode.to_proto())];
        match mode {
            // The setpoint may not have been applied yet, so take it from the text input.
            ModeKind::CC | ModeKind::CV | ModeKind::CR | ModeKind::CP => {
                let sp = self.setpoint_input.parse::<f32>().ok()?;
                frames.push(setpoint_frame(mode, sp)?);
                store_setpoint(&mut self.settings, mode, sp);
                let _ = settings::save(&self.settings);
            }
            // CAP has its own opcode; it ignores the ordinary setpoint command.
            ModeKind::CAP => {
                let amps = self.settings.cap.current_input.parse::<f32>().ok()?;
                frames.push(cap_current_frame(amps)?);
            }
            // DCR takes its parameters from the front panel.
            ModeKind::DCR => {}
        }
        frames.push(CMD_LOAD_ON.to_vec());
        Some(frames)
    }

    /// Hold the poll timer off while a burst of `frames` commands is sent.
    ///
    /// A burst takes `(frames - 1) * INTER_COMMAND_GAP` to drain, and a poll landing in the
    /// middle of it would delay it. By time, not by ticks: at a slow poll rate a few skipped
    /// ticks look like a lost link.
    fn pause_polls_for(&mut self, frames: usize) {
        let burst = INTER_COMMAND_GAP * frames.saturating_sub(1) as u32;
        self.pause_polls_until = Some(std::time::Instant::now() + burst + POLL_PAUSE_SLACK);
    }

    fn polls_paused(&self) -> bool {
        self.pause_polls_until.is_some_and(|t| std::time::Instant::now() < t)
    }

    /// Upper bound on the shared sample buffer at the current poll rate.
    fn sample_capacity(&self) -> usize {
        settings::sample_capacity(
            self.settings.poll_interval_ms,
            self.settings.graph.history_retention_s,
        )
    }

    /// Drop samples that have aged out of the retention window, so the buffer
    /// stays bounded before the next sample is appended.
    ///
    /// This is the *only* place samples expire on their own.  Retention bounds
    /// the graph and CSV export together: the two read the same buffer, so the
    /// graph can never show something an export would miss, or vice versa.
    fn trim_samples(&mut self, now: DateTime<Local>) {
        let cutoff = now - chrono::Duration::seconds(self.settings.graph.history_retention_s as i64);
        while self.samples.front().is_some_and(|s| s.when < cutoff) {
            self.samples.pop_front();
        }
        // Memory backstop, in case the device reports faster than the poll rate.
        let cap = self.sample_capacity();
        while self.samples.len() >= cap {
            self.samples.pop_front();
        }
    }

    /// Wall-clock span currently held in the buffer, in seconds.
    fn buffered_span_s(&self) -> i64 {
        match (self.samples.front(), self.samples.back()) {
            (Some(first), Some(last)) => (last.when - first.when).num_seconds().max(0),
            _ => 0,
        }
    }

    fn theme(&self) -> Theme {
        match self.settings.theme {
            AppTheme::Light => Theme::Light,
            AppTheme::Dark => Theme::Dark,
        }
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        debug!("gui msg: {:?}", msg);
        match msg {
            Message::Tick => {
                // Roll's time domain is anchored to "now", so the window has to
                // keep scrolling even while no samples are arriving, unless collecting
                // is paused.  Infinite's domain is the data itself and only changes
                // when data does.
                if self.settings.graph.time_mode == GraphTimeMode::Roll && self.paused_at.is_none() {
                    self.graph_cache.clear();
                }
                // ---- Mode-switch timeout & retry guard --------------------------
                if let Some((target, started)) = self.pending_mode_switch {
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_secs(10) {
                        warn!(
                            "mode switch to {:?} timed out after 10s — reverting",
                            target
                        );
                        self.pending_mode_switch = None;
                        self.last_command_ok = false;
                        // Next status packet will set the real mode from device.
                    } else if elapsed > Duration::from_millis(1500)
                        && !self.polls_paused()
                    {
                        // The device hasn't confirmed the mode yet and the initial
                        // write window has passed.  Re-send the mode command every
                        // ~2 s in case the BLE write was silently dropped.
                        let secs = elapsed.as_millis();
                        // Fire at 1.5s, 3.5s, 5.5s, 7.5s (every 2s after initial 1.5s)
                        let tick_ms = self.settings.poll_interval_ms as u128;
                        let bucket = (secs - 1500) / 2000;
                        let bucket_start = 1500 + bucket * 2000;
                        if secs >= bucket_start && secs < bucket_start + tick_ms
                            && let Some(dev) = self.device.clone()
                        {
                            info!("retrying mode switch to {:?} (elapsed {}ms)", target, secs);
                            let frames = vec![build_mode_cmd(target.to_proto())];
                            self.pause_polls_for(frames.len());
                            return send_frames(dev, frames);
                        }
                    }
                }
                if self.polls_paused() {
                    return Task::none();
                }
                if let Some(dev) = self.device.clone() {
                    // ---- BT watchdog -----------------------------------------------
                    // If a probe was sent and there is still no response after 3 s,
                    // treat the connection as dead and initiate a reconnect.
                    if let Some(sent_at) = self.handshake_sent_at
                        && sent_at.elapsed() > Duration::from_secs(3)
                    {
                        warn!("watchdog: probe timeout — forcing reconnect");
                        return self.reconnect();
                    }
                    // If no status packet received for 5 s and no probe is in flight,
                    // send a handshake to check whether the device is still responsive.
                    let since_data = self.last_data_time
                        .map(|t| t.elapsed())
                        .unwrap_or(Duration::from_secs(u64::MAX));
                    if since_data > Duration::from_secs(5) && self.handshake_sent_at.is_none() {
                        info!(
                            "watchdog: no data for {}s — sending probe",
                            since_data.as_secs()
                        );
                        self.handshake_sent_at = Some(std::time::Instant::now());
                        // Mark link as unhealthy immediately so control buttons
                        // are disabled while we wait for the probe response.
                        self.bt_healthy = false;
                        let dev2 = dev.clone();
                        return Task::perform(
                            async move {
                                let _ = dev2.init_handshake().await;
                                let _ = dev2.poll().await;
                                Message::Noop
                            },
                            |m| m,
                        );
                    }
                    // ----------------------------------------------------------------
                    let link = self.link;
                    let cap_current = self.cap_current_due();
                    if cap_current {
                        self.cap_current_asked = Some(std::time::Instant::now());
                    }
                    return Task::perform(
                        async move {
                            let mut sent = dev.poll().await;
                            if cap_current && sent.is_ok() {
                                sent = dev.request_cap_current().await;
                            }
                            match sent {
                                Ok(_) => Message::Noop,
                                Err(e) => {
                                    warn!("poll failed: {e}");
                                    Message::LinkLost(link)
                                }
                            }
                        },
                        |m| m,
                    );
                }
            }
            Message::Scan => {
                if self.scanning { return Task::none(); }
                info!("user requested scan");
                self.scanning = true;
                return Task::perform(perform_scan(), Message::ScanResult);
            }
            Message::QuickScanResult(Some(info)) => {
                info!("quick-scan found known device {}", info.id);
                self.scanning = false;
                self.devices_stale = false;
                let choice = DeviceChoice { id: info.id.clone(), label: info.display_label() };
                self.selected_device = Some(choice);
                self.devices = vec![info];
                if self.settings.auto_connect && self.device.is_none() && !self.connecting {
                    return self.update(Message::Connect);
                }
            }
            Message::QuickScanResult(None) => {
                // Fallback handled in the startup task — ScanResult will arrive next.
            }
            Message::ScanResult(list) => {
                info!("scan -> {} EL15 devices", list.len());
                self.scanning = false;
                // A connected EL15 cannot be found, but it must stay in the list.
                let mut list = list;
                let current = self.selected_device.as_ref().filter(|_| self.device.is_some());
                if let Some(cur) = current.and_then(|c| self.devices.iter().find(|d| d.id == c.id))
                    && !list.iter().any(|d| d.id == cur.id)
                {
                    list.push(cur.clone());
                }
                self.devices_stale = self.device.is_some();
                if let Some(want) = &self.settings.last_device_id
                    && let Some(d) = list.iter().find(|d| &d.id == want)
                {
                    self.selected_device = Some(DeviceChoice {
                        id: d.id.clone(),
                        label: d.display_label(),
                    });
                }
                if self.selected_device.is_none()
                    && let Some(d) = list.first()
                {
                    self.selected_device = Some(DeviceChoice {
                        id: d.id.clone(),
                        label: d.display_label(),
                    });
                }
                self.devices = list;
                // Keep looking for a known device that is off or out of range.
                if self.devices.is_empty()
                    && self.settings.auto_connect
                    && self.settings.last_device_id.is_some()
                    && self.device.is_none()
                {
                    self.reconnect_pending = true;
                    return self.update(Message::TriggerReconnect);
                }
                // Auto-connect if enabled and not already connected
                if self.settings.auto_connect && self.device.is_none() && !self.connecting
                    && self.selected_device.is_some()
                {
                    return self.update(Message::Connect);
                }
            }
            Message::SelectDevice(choice) => {
                info!("user selected device {}", choice.label);
                self.selected_device = Some(choice);
            }
            Message::Connect => {
                if self.connecting || self.device.is_some() { return Task::none(); }
                let Some(picked) = self.selected_device.as_ref() else {
                    warn!("connect: no device selected");
                    return Task::none();
                };
                let id = picked.id.clone();
                let fresh = self.devices.iter().find(|d| d.id == id && !self.devices_stale).cloned();
                self.devices_stale = true;
                self.cancel_connect = false;
                self.connecting = true;
                let tx = GLOBAL_TX.get().cloned();
                return Task::perform(
                    async move {
                        let info = match fresh {
                            Some(info) => info,
                            None => match scan_for_device(&id, Duration::from_secs(8)).await {
                                Ok(Some(info)) => info,
                                Ok(None) => return Message::ConnectFailed("device not found".into()),
                                Err(e) => return Message::ConnectFailed(e.to_string()),
                            },
                        };
                        match Device::connect(&info).await {
                            Ok((dev, mut events)) => {
                                let dev = Arc::new(dev);
                                if let Some(tx) = tx {
                                    tokio::spawn(async move {
                                        while let Some(ev) = events.next().await {
                                            if tx.send(ev).is_err() { break; }
                                        }
                                    });
                                }
                                let _ = dev.init_handshake().await;
                                let _ = dev.poll().await;
                                // Park the connected handle for `update()` to pick up.
                                CONNECTED_DEVICE.get().unwrap().lock().unwrap().replace(dev);
                                Message::Connected(info.id)
                            }
                            Err(e) => Message::ConnectFailed(e.to_string()),
                        }
                    },
                    |m| m,
                );
            }
            Message::Connected(id) => {
                info!("connected to {id}");
                self.connecting = false;
                if std::mem::take(&mut self.cancel_connect) {
                    let parked = CONNECTED_DEVICE.get().and_then(|d| d.lock().unwrap().take());
                    return parked.map_or_else(Task::none, close_link);
                }
                self.reconnect_pending = false;
                self.last_command_ok = true;
                self.link += 1;
                // Until the first packet the screen keeps the readings from before the link
                // was lost, unless they are of another device.
                if self.settings.last_device_id.as_ref() != Some(&id) {
                    self.last_status = None;
                }
                self.device_setpoint = None;
                self.device_cap_current = None;
                self.settings.last_device_id = Some(id);
                let _ = settings::save(&self.settings);
                self.last_data_time = Some(std::time::Instant::now());
                self.bt_healthy = false;
                self.handshake_sent_at = None;
                if let Some(d) = CONNECTED_DEVICE.get().unwrap().lock().unwrap().take() {
                    self.device = Some(d.clone());
                    let scpi_state = self.scpi_state.clone();
                    let d_scpi = d.clone();
                    tokio::spawn(async move { scpi_state.set_device(Some(d_scpi)).await; });
                    // Pause the poll timer so it does not delay the init frames.
                    self.pause_polls_until = Some(std::time::Instant::now() + Duration::from_secs(1));
                    // The first status packet decides what happens next: with the load
                    // off our mode and setpoint are sent, with the load on the device's
                    // are taken over and nothing is sent (see `sync_mode`).
                    self.sync_after_connect = true;
                    self.pending_mode_switch = None;
                    // Re-send init handshake now that the event-forwarding chain is
                    // fully established.  The first init inside the connect task may
                    // race with the subscription setup on some BLE stacks, causing
                    // the firmware-version notification to be lost.
                    return Task::perform(
                        async move {
                            let _ = d.init_handshake().await;
                            // Give the device time to process the init sequence
                            // before asking for its state.  After a power cycle
                            // the firmware needs ~300-500 ms to become ready for
                            // application-level commands.
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            let _ = d.poll().await;
                            Message::Noop
                        },
                        |m| m,
                    );
                }
            }
            Message::ConnectFailed(e) => {
                warn!("connect failed: {e}");
                self.connecting = false;
                if std::mem::take(&mut self.cancel_connect) {
                    return self.update(Message::Disconnected);
                }
                self.last_command_ok = false;
                if self.reconnect_pending {
                    return self.update(Message::TriggerReconnect);
                }
            }
            Message::LinkLost(link) => {
                if link == self.link && self.device.is_some() {
                    return self.reconnect();
                }
            }
            Message::Disconnect => {
                // User-initiated: cancel any pending auto-reconnect and clear
                // the stale version so the status bar resets to "---".
                self.reconnect_pending = false;
                self.bt_healthy = false;
                self.handshake_sent_at = None;
                self.firmware_version = None;
                if let Some(dev) = self.device.take() {
                    return close_link(dev);
                }
                // `Connected` or `ConnectFailed` finishes this.
                self.cancel_connect = self.connecting;
                return self.update(Message::Disconnected);
            }
            Message::Disconnected => {
                // The old link is closed; do not touch one opened in the meantime.
                if self.device.is_some() || self.connecting {
                    return Task::none();
                }
                info!("disconnected");
                // While looking for the device again, the last readings stay: it keeps its
                // load on, so the screen must not say that it is off.
                if !self.reconnect_pending {
                    self.last_status = None;
                }
                // Keep firmware_version so it remains visible while reconnecting.
                // It will be refreshed by the next successful handshake.
                self.last_data_time = None;
                self.bt_healthy = false;
                self.handshake_sent_at = None;
                self.pending_mode_switch = None;
                let scpi_state = self.scpi_state.clone();
                let clear_scpi = Task::perform(
                    async move { scpi_state.set_device(None).await },
                    |()| Message::Noop,
                );
                let next = if self.reconnect_pending {
                    self.update(Message::TriggerReconnect)
                } else {
                    Task::none()
                };
                return Task::batch([clear_scpi, next]);
            }
            Message::DeviceEvent(ev) => match ev {
                DeviceEvent::Status(st) => {
                    // Mark link as healthy on every received status packet.
                    self.last_data_time = Some(std::time::Instant::now());
                    self.bt_healthy = true;
                    self.handshake_sent_at = None;
                    let now = Local::now();
                    let resistance = if st.current.abs() > 1e-6 {
                        st.voltage / st.current
                    } else {
                        f32::INFINITY
                    };
                    if self.paused_at.is_none() {
                        self.trim_samples(now);
                        // Reuse the previous sample's mode allocation — the name
                        // only changes on an actual mode switch.
                        let mode_name = if st.in_menu { "MENU" } else { st.mode().map_or("?", Mode::as_str) };
                        let mode = match self.samples.back() {
                            Some(prev) if *prev.mode == *mode_name => Arc::clone(&prev.mode),
                            _ => Arc::from(mode_name),
                        };
                        self.samples.push_back(Sample {
                            when: now,
                            voltage: st.voltage,
                            current: st.current,
                            power: st.power,
                            resistance,
                            temperature: st.temperature,
                            runtime_s: st.runtime_s,
                            mode,
                            load_on: st.load_on,
                        });
                        self.graph_cache.clear();
                    }
                    // While connecting, wait for `Connected`: it starts the sync, and the
                    // saved mode must survive until then.
                    let sync = if self.connecting { ModeSync::Done } else { self.sync_mode(&st) };
                    // The SCPI server answers queries and confirms mode changes from this.
                    if self.device.is_some() {
                        let (scpi_state, status) = (self.scpi_state.clone(), st.clone());
                        tokio::spawn(async move { scpi_state.update_status(status).await; });
                    }
                    self.last_status = Some(st);
                    match (sync, self.device.clone()) {
                        (ModeSync::Switch(mode), _) => return self.begin_mode_switch(mode),
                        (ModeSync::Send(frame), Some(dev)) => return send_frames(dev, vec![frame]),
                        _ => {}
                    }
                }
                DeviceEvent::FirmwareVersion(ver) => {
                    self.firmware_version = Some(ver.to_string());
                }
                DeviceEvent::CapCurrent(amps) => {
                    debug!("device CAP discharge current: {amps} A");
                    self.follow_cap_current(amps);
                }
                DeviceEvent::RawNotification(_) => {}
                DeviceEvent::Disconnected => {
                    // If device is already None, this is a stale notification from
                    // an old BLE connection (the watchdog or an explicit disconnect
                    // already cleared self.device and started the reconnect path).
                    // Ignore it — acting on it would clobber firmware_version and
                    // start a redundant reconnect loop.
                    if self.device.is_none() {
                        return Task::none();
                    }
                    info!("device pushed disconnect");
                    return self.reconnect();
                }
            },
            Message::SetMode(mk) => {
                info!("user selected mode {:?}", mk);
                return self.begin_mode_switch(mk);
            }
            Message::SetpointChanged(v) => { self.setpoint_input = v; }
            Message::ApplySetpoint => {
                let mode = self.settings.last_mode;
                let Ok(value) = self.setpoint_input.parse::<f32>() else { return Task::none() };
                if !is_setpoint_valid(&self.setpoint_input, mode) {
                    return Task::none();
                }
                // Check for drastic change when load is ON
                let load_on = self.last_status.as_ref().map(|s| s.load_on).unwrap_or(false);
                if load_on
                    && let Some(current_sp) = stored_setpoint(&self.settings, mode)
                {
                    let ratio = if current_sp.abs() > 1e-6 {
                        (value / current_sp).max(current_sp / value)
                    } else {
                        f32::INFINITY
                    };
                    if ratio > 10.0 {
                        self.show_confirm = true;
                        return Task::none();
                    }
                }
                return self.apply_setpoint();
            }
            Message::ToggleLoad => {
                let want_on = !self.last_status.as_ref().map(|s| s.load_on).unwrap_or(false);
                info!("toggle load -> {}", if want_on {"ON"} else {"OFF"});
                if let Some(dev) = self.device.clone() {
                    let frames = if want_on {
                        if !self.device_in_mode(self.settings.last_mode) {
                            info!("load stays off: switching the device's mode first");
                            return self.begin_mode_switch(self.settings.last_mode);
                        }
                        let Some(frames) = self.load_on_frames() else {
                            warn!("load stays off: invalid parameter");
                            return Task::none();
                        };
                        frames
                    } else {
                        vec![CMD_LOAD_OFF.to_vec()]
                    };
                    self.last_command_ok = true;
                    // Pause polls so the burst doesn't race one on the same
                    // characteristic (same as SetMode).
                    self.pause_polls_for(frames.len());
                    return send_frames(dev, frames);
                }
            }
            Message::ChangeTheme(th) => {
                info!("theme -> {:?}", th);
                self.settings.theme = th;
                let _ = settings::save(&self.settings);
                // Invalidate graph cache so grid/axis colors redraw with new theme.
                self.graph_cache.clear();
            }
            Message::ChangeLanguage(l) => {
                info!("language -> {l}");
                self.settings.language = l.clone(); i18n::set_language(&l);
                self.graph_cache.clear(); // its texts are translated too
                let _ = settings::save(&self.settings);
            }
            Message::OpenSettings => {
                info!("open settings");
                self.show_settings = true;
                if self.settings.check_updates {
                    return self.update(Message::CheckUpdates);
                }
            }
            Message::CloseSettings => { self.show_settings = false; }
            Message::OpenFlashPage => {
                self.show_settings = false;
                self.show_flash_page = true;
                self.flash_error = None;
                self.flash_event = None;
                self.flash_progress = 0.0;
                self.flash_done = false;
                self.usb_state = UsbState::NotConnected;
                return check_dfu_task();
            }
            Message::CloseFlashPage => {
                // Don't close while actively flashing
                if !self.flashing {
                    self.show_flash_page = false;
                }
            }
            Message::SelectFirmwareFile => {
                let title = t!("btn.select_firmware").to_string();
                // Not the blocking dialog: polls and Load OFF must go on while it is open.
                return Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new().add_filter("Firmware", &["atk"]).set_title(title);
                        let Some(file) = dialog.pick_file().await else { return Message::Noop };
                        let firmware = crate::flash::load(file.path()).map(Arc::new).map_err(|e| format!("{e:#}"));
                        Message::FirmwareFileSelected(file.file_name(), firmware)
                    },
                    |m| m,
                );
            }
            Message::FirmwareFileSelected(name, firmware) => {
                if self.flashing { return Task::none(); }
                // The question on screen was about another file.
                self.flash_confirm = false;
                self.flash_file = Some((name, firmware));
                self.flash_error = None;
                self.flash_event = None;
                self.flash_progress = 0.0;
                self.flash_done = false;
            }
            Message::CloseRequested => {
                if self.flashing && !self.flash_close_armed {
                    self.flash_close_armed = true;
                } else {
                    return iced::exit();
                }
            }
            Message::StartFlash => {
                // Ask before flashing.
                self.flash_confirm = self.firmware_for_device().is_ok();
            }
            Message::ConfirmFlash => {
                self.flash_confirm = false;
                // The device may have changed while the question was open.
                let Ok((firmware, _)) = self.firmware_for_device() else { return Task::none(); };
                info!("flash firmware {}", crate::flash::describe(&firmware));
                self.flashing = true;
                self.flash_event = None;
                self.flash_progress = 0.0;
                self.flash_done = false;
                self.flash_stop_armed = false;
                self.flash_close_armed = false;
                self.flash_error = None;
                let cancel = Arc::new(AtomicBool::new(false));
                self.flash_cancel_flag = Some(Arc::clone(&cancel));

                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
                tokio::spawn(async move {
                    let tx_done = tx.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        crate::flash::flash(
                            &firmware,
                            false,
                            || cancel.load(Ordering::Relaxed),
                            |event| { let _ = tx.send(Message::FlashEvent(event)); },
                        )
                    }).await;
                    let _ = tx_done.send(Message::FlashDone(match result {
                        Ok(r) => r.map_err(|e| format!("{e:#}")),
                        Err(e) => Err(e.to_string()),
                    }));
                });
                return Task::stream(
                    UnboundedReceiverStream::new(rx)
                );
            }
            Message::CancelFlashConfirm => {
                self.flash_confirm = false;
            }
            Message::FlashEvent(event) => {
                self.flash_event = Some(event);
                match event {
                    FlashEvent::Writing { done, total, .. } => {
                        self.flash_progress = done as f32 / total as f32;
                    }
                    FlashEvent::Starting => self.flash_progress = 1.0,
                    _ => {}
                }
            }
            Message::StopFlash => {
                // From the first event on the old firmware is gone.
                if self.flash_event.is_some() && !self.flash_stop_armed {
                    self.flash_stop_armed = true;
                } else if let Some(flag) = &self.flash_cancel_flag {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            Message::FlashDone(res) => {
                self.flashing = false;
                self.flash_cancel_flag = None;
                self.flash_stop_armed = false;
                self.flash_close_armed = false;
                match res {
                    Ok(status) => {
                        info!("flash complete, final status {status:?}");
                        self.flash_done = true;
                    }
                    Err(e) => {
                        warn!("flash failed: {e}");
                        self.flash_error = Some(e);
                    }
                }
            }
            Message::Export => {
                if self.samples.is_empty() {
                    warn!("export requested but no samples");
                    return Task::none();
                }
                let snap: Vec<Sample> = self.samples.iter().cloned().collect();
                let start_dir = self.settings.last_export_dir.clone()
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                return Task::perform(
                    async move {
                        let mut dlg = rfd::AsyncFileDialog::new()
                            .add_filter("CSV", &["csv"])
                            .set_file_name(format!("el15-{}.csv", Local::now().format("%Y%m%d-%H%M%S")));
                        dlg = dlg.set_directory(&start_dir);
                        match dlg.save_file().await {
                            Some(handle) => {
                                let path = handle.path().to_path_buf();
                                match tokio::task::spawn_blocking(move || {
                                    write_csv(&path, &snap).map(|_| path)
                                })
                                .await
                                {
                                    Ok(Ok(p)) => Message::ExportDone(Ok(p)),
                                    Ok(Err(e)) => Message::ExportDone(Err(e.to_string())),
                                    Err(e) => Message::ExportDone(Err(e.to_string())),
                                }
                            }
                            None => Message::Noop,
                        }
                    },
                    |m| m,
                );
            }
            Message::ExportDone(Ok(p)) => {
                info!("CSV exported: {}", p.display());
                if let Some(parent) = p.parent() {
                    self.settings.last_export_dir = Some(parent.to_path_buf());
                    let _ = settings::save(&self.settings);
                }
            }
            Message::ExportDone(Err(e)) => warn!("CSV export failed: {e}"),
            Message::ClearSamples => {
                self.samples.clear();
                // The buffer is gone, so a view epoch into it is meaningless —
                // drop it rather than let it outlive the data it referred to.
                self.graph_start_time = None;
                self.graph_cache.clear();
            }
            Message::ToggleAutoConnect => {
                self.settings.auto_connect = !self.settings.auto_connect;
                let _ = settings::save(&self.settings);
            }
            Message::ToggleScpiEnabled => {
                self.settings.scpi.enabled = !self.settings.scpi.enabled;
                let _ = settings::save(&self.settings);
                if self.settings.scpi.enabled {
                    return self.start_scpi_server();
                } else {
                    self.stop_scpi_server();
                }
            }
            Message::SetPollInterval(ms) => {
                self.settings.poll_interval_ms = ms;
                let _ = settings::save(&self.settings);
            }
            Message::ScpiPortChanged(s) => {
                self.scpi_port_input = s;
            }
            Message::ApplyScpiPort => {
                if let Ok(port) = self.scpi_port_input.trim().parse::<u16>()
                    && port > 0
                {
                    self.stop_scpi_server();
                    self.settings.scpi.port = port;
                    let _ = settings::save(&self.settings);
                    if self.settings.scpi.enabled {
                        return self.start_scpi_server();
                    }
                }
            }
            Message::ScpiServerStart => {
                if self.settings.scpi.enabled {
                    return self.start_scpi_server();
                }
            }
            Message::ScpiServerFailed(e) => {
                warn!("SCPI server stopped: {e}");
                self.scpi_server_task = None;
                self.scpi_error = Some(e);
            }
            Message::DfuPollTick => {
                return check_dfu_task();
            }
            Message::DfuPollResult(state) => {
                self.usb_state = state;
            }
            Message::ToggleLogging => {
                self.paused_at = self.paused_at.is_none().then(Local::now);
                self.graph_cache.clear();
            }
            Message::ToggleGraphVoltage => {
                self.settings.graph.show_voltage = !self.settings.graph.show_voltage;
                let _ = settings::save(&self.settings);
                self.graph_cache.clear();
            }
            Message::ToggleGraphCurrent => {
                self.settings.graph.show_current = !self.settings.graph.show_current;
                let _ = settings::save(&self.settings);
                self.graph_cache.clear();
            }
            Message::ToggleGraphPower => {
                self.settings.graph.show_power = !self.settings.graph.show_power;
                let _ = settings::save(&self.settings);
                self.graph_cache.clear();
            }
            Message::SetGraphLayout(layout) => {
                self.settings.graph.layout = layout;
                let _ = settings::save(&self.settings);
                self.graph_cache.clear();
            }
            Message::ToggleGraphTimeMode => {
                // Deliberately a view-only switch: it must never touch
                // `self.samples`, so toggling mid-run cannot lose data.
                self.settings.graph.time_mode = match self.settings.graph.time_mode {
                    GraphTimeMode::Roll => GraphTimeMode::Infinite,
                    GraphTimeMode::Infinite => GraphTimeMode::Roll,
                };
                let _ = settings::save(&self.settings);
                self.graph_cache.clear();
            }
            Message::GraphTimeWindowChanged(v) => {
                self.graph_time_input = v;
            }
            Message::ApplyGraphTimeWindow => {
                if let Ok(secs) = self.graph_time_input.parse::<u32>() {
                    // A window wider than retention can never be filled, so
                    // clamp to what the buffer can actually hold.
                    let max_window = self.settings.graph.history_retention_s.max(5);
                    let secs = secs.clamp(5, max_window);
                    self.settings.graph.time_window_s = secs;
                    self.graph_time_input = secs.to_string();
                    let _ = settings::save(&self.settings);
                    self.graph_cache.clear();
                }
            }
            Message::GraphRetentionChanged(v) => {
                self.graph_retention_input = v;
            }
            Message::ApplyGraphRetention => {
                if let Ok(secs) = self.graph_retention_input.parse::<u32>() {
                    let secs = secs.clamp(60, 86_400);
                    self.settings.graph.history_retention_s = secs;
                    self.graph_retention_input = secs.to_string();
                    // Keep the roll window inside the new retention.
                    if self.settings.graph.time_window_s > secs {
                        self.settings.graph.time_window_s = secs;
                        self.graph_time_input = secs.to_string();
                    }
                    // Shrinking retention takes effect immediately.
                    self.trim_samples(Local::now());
                    let _ = settings::save(&self.settings);
                    self.graph_cache.clear();
                }
            }
            Message::ClearGraph => {
                // The one and only way to drop data out of the graph's view.
                // The buffer is left intact, so a CSV export still contains
                // everything recorded before the clear.
                self.graph_start_time = Some(Local::now());
                self.graph_cache.clear();
            }
            Message::WindowResized(w, h) => {
                self.settings.window_width = w;
                self.settings.window_height = h;
                let _ = settings::save(&self.settings);
            }
            Message::ChartToggle => {
                self.chart_height = if self.chart_height > 0.0 { 0.0 } else { 160.0 };
            }
            Message::CheckUpdates => {
                if self.update_check == UpdateCheck::Running {
                    return Task::none();
                }
                self.update_check = UpdateCheck::Running;
                return Task::perform(
                    async {
                        tokio::task::spawn_blocking(crate::update::latest)
                            .await
                            .map_err(|e| e.to_string())?
                            .map_err(|e| format!("{e:#}"))
                    },
                    Message::UpdatesChecked,
                );
            }
            Message::UpdatesChecked(Ok(latest)) => {
                info!("latest released version: {latest}");
                self.update_check = UpdateCheck::Done;
                self.new_version = (latest > crate::update::current()).then_some(latest);
            }
            Message::UpdatesChecked(Err(e)) => {
                warn!("update check failed: {e}");
                self.update_check = UpdateCheck::Failed;
            }
            Message::ToggleCheckUpdates => {
                self.settings.check_updates = !self.settings.check_updates;
                let _ = settings::save(&self.settings);
                if self.settings.check_updates {
                    return self.update(Message::CheckUpdates);
                }
            }
            Message::OpenReleases => {
                let _ = open::that(crate::update::RELEASES_PAGE);
            }
            Message::OpenRepo => {
                let _ = open::that(crate::update::REPOSITORY);
            }
            Message::CapTimerToggle => {
                self.settings.cap.timer_enabled = !self.settings.cap.timer_enabled;
                let _ = settings::save(&self.settings);
            }
            Message::CapTimerChanged(v) => {
                self.settings.cap.timer_input = v;
                let _ = settings::save(&self.settings);
            }
            Message::CapCutoffChanged(v) => {
                // Local note only — the device has no BLE command for the CAP
                // cutoff voltage, so this value is never transmitted.
                self.settings.cap.cutoff_input = v;
                let _ = settings::save(&self.settings);
            }
            Message::CapCurrentChanged(v) => {
                self.settings.cap.current_input = v;
            }
            Message::ApplyCapCurrent => {
                let Ok(amps) = self.settings.cap.current_input.parse::<f32>() else {
                    return Task::none();
                };
                // Refused, not clamped: 50 must not become 12 A.
                let Some(cap_frame) = cap_current_frame(amps) else {
                    return Task::none();
                };
                self.settings.cap.current_input = format!("{amps:.3}");
                let _ = settings::save(&self.settings);
                if let Some(dev) = self.device.clone() {
                    // Write, then read straight back: the device quantises to
                    // milliamps, so the stored value is the truth.
                    let frames = vec![cap_frame, CMD_GET_CAP_CURRENT.to_vec()];
                    self.pause_polls_for(frames.len());
                    return send_frames(dev, frames);
                }
            }
            Message::CapRecordClear => {
                self.samples.clear();
                self.graph_start_time = None;
                self.graph_cache.clear();
            }
            Message::CapChemistryChanged(v) => {
                self.settings.cap.chemistry = v.clone();
                // Update cutoff based on chemistry and cells
                if let Some(cutoff) = chemistry_cutoff(&v, self.settings.cap.cells) {
                    self.settings.cap.cutoff_input = format!("{:.2}", cutoff);
                }
                let _ = settings::save(&self.settings);
            }
            Message::CapCellsChanged(v) => {
                if let Ok(n) = v.parse::<u8>() {
                    let n = n.max(1);
                    self.settings.cap.cells = n;
                    if let Some(cutoff) = chemistry_cutoff(&self.settings.cap.chemistry, n) {
                        self.settings.cap.cutoff_input = format!("{:.2}", cutoff);
                    }
                    let _ = settings::save(&self.settings);
                }
            }
            Message::DcrI1Changed(v) => {
                self.settings.dcr.i1_input = v;
                let _ = settings::save(&self.settings);
            }
            Message::DcrI2Changed(v) => {
                self.settings.dcr.i2_input = v;
                let _ = settings::save(&self.settings);
            }
            Message::DcrTimerChanged(v) => {
                self.settings.dcr.timer_input = v;
                let _ = settings::save(&self.settings);
            }
            Message::DcrStart => {
                // DCR mode: ensure mode is set, then enable load to start test.
                // In another mode Load ON would start a discharge instead of the test.
                if !self.device_in_mode(ModeKind::DCR) {
                    return self.begin_mode_switch(ModeKind::DCR);
                }
                if let Some(dev) = self.device.clone() {
                    // Paced: sent back-to-back, the load command is dropped and
                    // the test never starts until the button is pressed again.
                    let frames = vec![build_mode_cmd(Mode::DCR), CMD_LOAD_ON.to_vec()];
                    self.pause_polls_for(frames.len());
                    return send_frames(dev, frames);
                }
            }
            Message::ConfirmApply => {
                self.show_confirm = false;
                return self.apply_setpoint();
            }
            Message::ConfirmCancel => {
                self.show_confirm = false;
                // Restore setpoint input to stored value
                self.setpoint_input = format_setpoint(self.settings.last_mode, &self.settings.defaults);
            }
            Message::TriggerReconnect => {
                if !self.reconnect_pending { return Task::none(); }
                if self.connecting || self.device.is_some() || self.reconnect_scanning {
                    return Task::none();
                }
                if let Some(known_id) = self.settings.last_device_id.clone() {
                    self.reconnect_scanning = true;
                    info!("auto-reconnect: scanning for {known_id}");
                    return Task::perform(
                        async move {
                            // Brief pause so the device has time to reboot / re-advertise.
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            match scan_for_device(&known_id, Duration::from_secs(5)).await {
                                Ok(Some(info)) => Message::ReconnectFound(info),
                                Ok(None) => Message::ReconnectNotFound,
                                Err(e) => {
                                    warn!("auto-reconnect: scan failed: {e}");
                                    Message::ReconnectNotFound
                                }
                            }
                        },
                        |m| m,
                    );
                }
            }
            Message::ReconnectNotFound => {
                self.reconnect_scanning = false;
                return self.update(Message::TriggerReconnect);
            }
            Message::ReconnectFound(info) => {
                self.reconnect_scanning = false;
                if !self.reconnect_pending { return Task::none(); }
                info!("auto-reconnect: found device {}", info.id);
                self.devices_stale = false;
                self.devices = vec![info.clone()];
                self.selected_device = Some(DeviceChoice {
                    id: info.id.clone(),
                    label: info.display_label(),
                });
                return self.update(Message::Connect);
            }
            Message::Noop => {}
        }
        Task::none()
    }

    fn subscription(&self) -> Subscription<Message> {
        let interval = Duration::from_millis(self.settings.poll_interval_ms.max(50));
        let tick = iced::time::every(interval).map(|_| Message::Tick);
        let events = self.subscribe_to_events();
        let win_resize = window::resize_events().map(|(_id, size)| {
            Message::WindowResized(size.width, size.height)
        });
        let dfu_poll: Subscription<Message> = if self.show_flash_page && !self.flashing {
            iced::time::every(Duration::from_secs(2)).map(|_| Message::DfuPollTick)
        } else {
            Subscription::none()
        };
        let close = window::close_requests().map(|_| Message::CloseRequested);
        Subscription::batch([tick, events, win_resize, dfu_poll, close])
    }

    fn subscribe_to_events(&self) -> Subscription<Message> {
        Subscription::run(|| {
            iced::stream::channel(64, |mut output: futures::channel::mpsc::Sender<Message>| async move {
                let rx_opt: Option<UnboundedReceiver<DeviceEvent>> = GLOBAL_RX
                    .get()
                    .and_then(|cell| cell.lock().unwrap().take());
                if let Some(mut rx) = rx_opt {
                    while let Some(ev) = rx.recv().await {
                        // Wait when the GUI is busy; giving up would leave it without data for good.
                        if output.send(Message::DeviceEvent(ev)).await.is_err() {
                            break;
                        }
                    }
                }
                std::future::pending::<()>().await;
            })
        })
    }

    // ---- SCPI server management (GUI mode) ----------------------------------

    fn start_scpi_server(&mut self) -> Task<Message> {
        self.stop_scpi_server();
        let stopping = self.scpi_stopping.take();
        let bind = std::net::SocketAddr::from(([0, 0, 0, 0], self.settings.scpi.port));
        let state = self.scpi_state.clone();
        let (tx, ended) = tokio::sync::oneshot::channel();
        self.scpi_server_task = Some(tokio::spawn(async move {
            // The previous server must have released its port.
            if let Some(old) = stopping {
                let _ = old.await;
            }
            if let Err(e) = ScpiServer::new(state, ScpiServerConfig { bind }).run().await {
                let _ = tx.send(e.to_string());
            }
        }));
        info!("SCPI server started on port {}", self.settings.scpi.port);
        // When the server is stopped, `tx` is dropped without a message.
        Task::perform(ended, |e| e.map_or(Message::Noop, Message::ScpiServerFailed))
    }

    fn stop_scpi_server(&mut self) {
        self.scpi_error = None;
        if let Some(handle) = self.scpi_server_task.take() {
            handle.abort();
            self.scpi_stopping = Some(handle);
            info!("SCPI server stopped");
        }
    }

    // ---- view -----------------------------------------------------------

    fn view(&self) -> Element<'_, Message> {
        if self.show_settings { return self.view_settings(); }
        if self.show_confirm { return self.view_confirm(); }
        if self.flash_confirm { return self.view_flash_confirm(); }
        if self.show_flash_page { return self.view_flash_page(); }

        let st = self.last_status.clone().unwrap_or_default();
        let connected = self.device.is_some();

        // 1) status bar
        let load_label = if st.load_on { t!("label.load_on").to_string() } else { t!("label.load_off").to_string() };
        let conn_label = if self.connecting {
            t!("label.connecting").to_string()
        } else if connected && !self.bt_healthy && self.handshake_sent_at.is_some() {
            t!("label.bt_probing").to_string()
        } else if connected && !self.bt_healthy {
            t!("label.bt_no_data").to_string()
        } else if connected {
            t!("label.connected").to_string()
        } else if self.reconnect_pending {
            t!("label.reconnecting").to_string()
        } else if self.scanning {
            t!("label.searching").to_string()
        } else {
            t!("label.disconnected").to_string()
        };
        let conn_color = if self.connecting {
            Color::from_rgb(0.85, 0.75, 0.10)
        } else if connected && !self.bt_healthy {
            Color::from_rgb(0.90, 0.50, 0.10) // orange — no data / probing
        } else if connected {
            COLOR_LOAD_ON
        } else if self.reconnect_pending || self.scanning {
            Color::from_rgb(0.85, 0.75, 0.10)
        } else {
            COLOR_LOAD_OFF
        };
        let status_bar = container(
            row![
                badge(
                    &format!("{}: {}", t!("label.bluetooth"), conn_label),
                    conn_color,
                ),
                Space::new().width(12.0),
                // Takes the space the badges leave, so a long mode name cannot push them out.
                container(
                    row![
                        text(format!("{}: {}/5", t!("label.fan"), st.fan_speed)).size(13).wrapping(text::Wrapping::None),
                        text(format!("{}: {}", t!("label.mode"), mode_label(&st))).size(13).wrapping(text::Wrapping::None),
                        text(format!("{}: {}", t!("label.dev_versions"), self.firmware_version.as_deref().unwrap_or("---"))).size(13).wrapping(text::Wrapping::None),
                    ]
                    .spacing(12),
                )
                .width(Length::Fill)
                .clip(true),
                Space::new().width(8.0),
                self.new_version.as_ref().map(|v| {
                    container(tooltip(
                        button(text(t!("update.badge", version = v)).size(12).wrapping(text::Wrapping::None))
                            .padding([2, 8])
                            .on_press(Message::OpenReleases),
                        text(t!("update.tip")).size(12),
                        tooltip::Position::Bottom,
                    )
                    .style(container::bordered_box))
                    .padding(iced::Padding::ZERO.right(12.0))
                }),
                indicator(&match st.warning {
                        Some(w) => w.to_string(),
                        None if self.last_command_ok => "OK".to_string(),
                        None => "ERR".to_string(),
                    },
                    if st.warning.is_none() && self.last_command_ok { COLOR_LOAD_ON } else { COLOR_CURRENT }),
                Space::new().width(12.0),
                badge(
                    &load_label,
                    if st.load_on { COLOR_LOAD_ON } else { COLOR_LOAD_OFF },
                )
            ]
            .spacing(0)
            .align_y(iced::Alignment::Center),
        )
        .padding(6)
        .style(container::bordered_box)
        .width(Length::Fill);

        // 2) measurement area: left V/I/P + right info cells + battery params
        let right_panel = self.right_panel(&st);
        // The device shows its menu or a test that only its front panel controls, so the
        // selected mode and its parameters do not apply.
        let on_front_panel = front_panel_screen(&st).is_some();
        let battery_params_panel = if on_front_panel {
            Space::new().height(0.0).into()
        } else {
            self.battery_params_panel()
        };
        // In a low window smaller digits leave the chart enough height.
        let digits = if self.low_window() { 36.0 } else { 48.0 };
        let measurement = row![
            column![
                colored_block(&format!("{} (V)", t!("label.voltage")), &format!("{:.4}", st.voltage), "V", COLOR_VOLTAGE, digits),
                colored_block(&format!("{} (A)", t!("label.current")), &format!("{:.5}", st.current), "A", COLOR_CURRENT, digits),
                colored_block(&format!("{} (W)", t!("label.power")),   &format!("{:.5}", st.power),   "W", COLOR_POWER, digits),
            ]
            .spacing(6)
            .width(Length::FillPortion(3)),
            Space::new().width(8.0),
            column![
                container(right_panel)
                    .padding(6)
                    .style(container::bordered_box)
                    .width(Length::Fill),
                battery_params_panel,
            ]
            .spacing(6)
            .width(Length::FillPortion(2)),
        ];

        // 3) mode/output row
        let mode_enabled = connected && !st.load_on && self.bt_healthy
            && self.pending_mode_switch.is_none();
        let active = (!on_front_panel).then_some(self.settings.last_mode);
        let mode_buttons = row![
            mode_btn_tip("CC",  t!("tip.cc").to_string(),  ModeKind::CC,  active, mode_enabled),
            mode_btn_tip("CV",  t!("tip.cv").to_string(),  ModeKind::CV,  active, mode_enabled),
            mode_btn_tip("CR",  t!("tip.cr").to_string(),  ModeKind::CR,  active, mode_enabled),
            mode_btn_tip("CP",  t!("tip.cp").to_string(),  ModeKind::CP,  active, mode_enabled),
            Space::new().width(20.0),
            mode_btn_tip("CAP", t!("tip.cap").to_string(), ModeKind::CAP, active, mode_enabled),
            mode_btn_tip("DCR", t!("tip.dcr").to_string(), ModeKind::DCR, active, mode_enabled),
        ]
        .spacing(4);

        let load_btn = {
            let on = st.load_on;
            let label = if on { t!("btn.disable_load").to_string() } else { t!("btn.enable_load").to_string() };
            let color = if on { COLOR_LOAD_ON } else { Color::from_rgb(0.85, 0.55, 0.10) };
            let setpoint_ok = on || (!on_front_panel && self.load_parameter_valid());
            let mut b = button(
                    row![
                        text(label).size(14).color(Color::WHITE),
                        Space::new().width(6.0),
                        text("⏻").size(18),
                    ].align_y(iced::Alignment::Center)
                )
                .padding([8, 18])
                .style(move |_, _| iced::widget::button::Style {
                    background: Some(Background::Color(color)),
                    text_color: Color::WHITE,
                    border: Border { color, width: 2.0, radius: 6.0.into() },
                    ..Default::default()
                });
            if connected && setpoint_ok && self.bt_healthy && self.pending_mode_switch.is_none() {
                b = b.on_press(Message::ToggleLoad);
            }
            b
        };

        // let output_label = text(format!("{}: {}", t!("label.output"), if st.load_on { t!("btn.load_on") } else { t!("btn.load_off") }))
        //     .size(13)
        //     .color(if st.load_on { COLOR_LOAD_ON } else { COLOR_LOAD_OFF });

        let control_row = container(
            row![
                mode_buttons,
                Space::new().width(Length::Fill),
                // output_label,
                // Space::new().width(10.0),
                load_btn,
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .padding([6, 10])
        .style(container::bordered_box)
        .width(Length::Fill);

        // 4) chart (flexible, fills remaining space)
        let graph_settings = &self.settings.graph;
        let any_trace = graph_settings.show_voltage || graph_settings.show_current || graph_settings.show_power;
        let chart_section: Element<'_, Message> = if self.chart_height > 0.0 && any_trace {
            let graph = crate::graph::view_configurable(
                &self.samples,
                &self.graph_cache,
                graph_settings.layout,
                graph_settings.show_voltage,
                graph_settings.show_current,
                graph_settings.show_power,
                graph_settings.time_mode,
                graph_settings.time_window_s,
                self.graph_start_time,
                self.paused_at,
                self.settings.poll_interval_ms,
            );
            let v_toggle = toggle_btn("V", graph_settings.show_voltage, Message::ToggleGraphVoltage, COLOR_VOLTAGE);
            let i_toggle = toggle_btn("I", graph_settings.show_current, Message::ToggleGraphCurrent, COLOR_CURRENT);
            let p_toggle = toggle_btn("P", graph_settings.show_power, Message::ToggleGraphPower, COLOR_POWER);
            let layout_label = match graph_settings.layout {
                GraphLayout::Combined => t!("graph.combined").to_string(),
                GraphLayout::SplitVertical => t!("graph.split_v").to_string(),
                GraphLayout::SplitHorizontal => t!("graph.split_h").to_string(),
            };
            let next_layout = graph_settings.layout.next();
            let time_mode_label = match graph_settings.time_mode {
                settings::GraphTimeMode::Roll => format!("⟳ {}", t!("graph.roll")),
                settings::GraphTimeMode::Infinite => format!("∞ {}", t!("graph.infinite")),
            };
            let mut time_controls = row![
                button(text(time_mode_label).size(11)).padding([2, 6]).on_press(Message::ToggleGraphTimeMode),
            ].spacing(4).align_y(iced::Alignment::Center);
            if graph_settings.time_mode == settings::GraphTimeMode::Roll {
                time_controls = time_controls.push(Space::new().width(4.0));
                time_controls = time_controls.push(text(format!("{}:", t!("graph.time_window"))).size(11));
                time_controls = time_controls.push(
                    text_input("60", &self.graph_time_input)
                        .on_input(Message::GraphTimeWindowChanged)
                        .on_submit(Message::ApplyGraphTimeWindow)
                        .width(Length::Fixed(45.0))
                        .size(12),
                );
                time_controls = time_controls.push(text(t!("unit.s")).size(11));
                time_controls = time_controls.push(
                    button(text(t!("btn.set")).size(11)).padding([2, 6]).on_press(Message::ApplyGraphTimeWindow)
                );
            }
            // Clear is available in both modes: it sets one view epoch that both
            // modes honour, so its effect no longer depends on which mode
            // happened to be active when it was pressed.
            time_controls = time_controls.push(Space::new().width(6.0));
            time_controls = time_controls.push(
                button(text(t!("graph.clear")).size(11)).padding([2, 6]).on_press(Message::ClearGraph)
            );
            // How much history actually exists, so a window larger than the
            // buffer is visibly explained rather than silently ignored.
            time_controls = time_controls.push(Space::new().width(8.0));
            time_controls = time_controls.push(
                text(format!(
                    "{}: {}",
                    t!("graph.buffer"),
                    fmt_duration_short(self.buffered_span_s())
                ))
                .size(11),
            );
            let resize_row = row![
                v_toggle,
                i_toggle,
                p_toggle,
                Space::new().width(8.0),
                button(text(layout_label).size(12)).padding([2, 8]).on_press(Message::SetGraphLayout(next_layout)),
                Space::new().width(12.0),
                time_controls,
                Space::new().width(Length::Fill),
                button(text(t!("btn.hide_chart")).size(12)).padding([2, 8]).on_press(Message::ChartToggle),
            ].spacing(4).align_y(iced::Alignment::Center);
            column![graph, resize_row].spacing(2).height(Length::Fill).into()
        } else if self.chart_height > 0.0 {
            // Chart visible but all traces disabled
            container(
                row![
                    toggle_btn("V", graph_settings.show_voltage, Message::ToggleGraphVoltage, COLOR_VOLTAGE),
                    toggle_btn("I", graph_settings.show_current, Message::ToggleGraphCurrent, COLOR_CURRENT),
                    toggle_btn("P", graph_settings.show_power, Message::ToggleGraphPower, COLOR_POWER),
                    Space::new().width(12.0),
                    text(t!("graph.no_traces")).size(12),
                    Space::new().width(Length::Fill),
                    button(text(t!("btn.hide_chart")).size(12)).padding([4, 10]).on_press(Message::ChartToggle),
                ]
                .spacing(4)
                .align_y(iced::Alignment::Center),
            )
            .padding(6)
            .style(container::bordered_box)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        } else {
            container(
                row![
                    text(t!("label.chart_hidden")).size(12),
                    Space::new().width(Length::Fill),
                    button(text(t!("btn.show_chart")).size(12)).padding([4, 10]).on_press(Message::ChartToggle),
                ]
                .align_y(iced::Alignment::Center),
            )
            .padding(6)
            .style(container::bordered_box)
            .width(Length::Fill)
            .into()
        };

        // 6) samples panel
        let export_btn = {
            let mut b = button(
                row![
                    text(t!("btn.export")).size(12),
                    Space::new().width(5.0),
                    text("📄").size(15)
                ].align_y(iced::Alignment::Center).height(15)
            ).padding([4, 10]);
            if !self.samples.is_empty() {
                b = b.on_press(Message::Export);
            }
            b
        };
        let clear_btn = {
            let mut b = button(text(t!("btn.clear")).size(12)).padding([4, 10]);
            if !self.samples.is_empty() {
                b = b.on_press(Message::ClearSamples);
            }
            b
        };
        let pause_label = if self.paused_at.is_some() { t!("btn.resume").to_string() } else { t!("btn.pause").to_string() };
        let pause_btn = button(text(pause_label).size(12)).padding([4, 10]).on_press(Message::ToggleLogging);
        let samples_panel = container(
            row![
                text(format!("{}: {}", t!("label.samples"), self.samples.len())).size(12),
                Space::new().width(6.0),
                if self.paused_at.is_some() {
                    text("⏸").size(12)
                } else {
                    text("⏺").size(12).color(COLOR_CURRENT)
                },
                Space::new().width(12.0),
                text(samples_summary(&self.samples)).size(11),
                Space::new().width(Length::Fill),
                pause_btn,
                Space::new().width(6.0),
                clear_btn,
                Space::new().width(15.0),
                export_btn,
            ]
            .align_y(iced::Alignment::Center),
        )
        .padding(6)
        .style(container::bordered_box)
        .width(Length::Fill);

        // 7) connection panel
        let device_picker = pick_list(
            self.devices
                .iter()
                .map(|d| DeviceChoice { id: d.id.clone(), label: d.display_label() })
                .collect::<Vec<_>>(),
            self.selected_device.clone(),
            Message::SelectDevice,
        )
        .placeholder(t!("label.no_devices").to_string());

        // Disconnect also stops connecting and the search for a lost device.
        let connect_btn = {
            let active = connected || self.connecting || self.reconnect_pending;
            let label = if active { t!("btn.disconnect") } else { t!("btn.connect") };
            let press = if active {
                (!self.cancel_connect).then_some(Message::Disconnect)
            } else {
                self.selected_device.is_some().then_some(Message::Connect)
            };
            button(text(label).size(12)).padding([4, 10]).on_press_maybe(press)
        };
        let conn_badge_label = if connected { t!("label.connected").to_string() } else { t!("label.disconnected").to_string() };
        let conn_status = badge(
            &conn_badge_label,
            if connected { COLOR_LOAD_ON } else { COLOR_LOAD_OFF },
        );

        let connection = container(
            row![
                text(format!("{}:", t!("label.bluetooth"))).size(12),
                device_picker,
                button(text(t!("btn.scan")).size(12)).padding([4, 10]).on_press_maybe((!self.scanning).then_some(Message::Scan)),
                connect_btn,
                Space::new().width(12.0),
                conn_status,
                Space::new().width(Length::Fill),
                button(
                    row![
                        text(t!("btn.settings")).size(12),
                        Space::new().width(5.0),
                        text("⛭").size(15)
                    ].align_y(iced::Alignment::Center).height(15)
                )
                .padding([4, 10])
                .on_press(Message::OpenSettings),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center),
        )
        .padding(6)
        .style(container::bordered_box)
        .width(Length::Fill);

        // BT health warning: no telemetry is arriving, or the link is lost and the
        // readings on screen are old.
        let bt_warning: Option<Element<'_, Message>> = if (connected && !self.bt_healthy) || (!connected && self.reconnect_pending && self.last_status.is_some()) {
            let msg = if self.reconnect_pending || self.handshake_sent_at.is_some() {
                t!("warn.bt_reconnecting").to_string()
            } else {
                t!("warn.bt_no_data").to_string()
            };
            Some(
                container(
                    text(format!("⚠  {msg}")).size(13),
                )
                .padding([6, 12])
                .style(|_: &Theme| iced::widget::container::Style {
                    background: Some(Background::Color(Color::from_rgb(0.45, 0.28, 0.00))),
                    text_color: Some(Color::from_rgb(1.0, 0.85, 0.45)),
                    border: Border {
                        color: Color::from_rgb(0.70, 0.45, 0.00),
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                })
                .width(Length::Fill)
                .into(),
            )
        } else {
            None
        };

        container(
            {
                let mut col = column![status_bar];
                if let Some(w) = bt_warning { col = col.push(w); }
                col.push(measurement)
                    .push(control_row)
                    .push(chart_section)
                    .push(samples_panel)
                    .push(connection)
                    .spacing(6)
                    .padding(8)
                    .height(Length::Fill)
            },
        )
        .height(Length::Fill)
        .into()
    }

    /// The window is too low for full-size readings and a usable chart.
    fn low_window(&self) -> bool {
        self.settings.window_height < 700.0
    }

    fn right_panel(&self, st: &Status) -> Element<'_, Message> {
        let low = self.low_window();
        let runtime_secs = st.runtime_s;
        let runtime = format!(
            "{:02}:{:02}:{:02}",
            runtime_secs / 3600,
            (runtime_secs % 3600) / 60,
            runtime_secs % 60,
        );
        let lbl_runtime = t!("label.runtime").to_string();
        let lbl_temperature = t!("label.temperature").to_string();
        let lbl_capacity = t!("label.capacity").to_string();
        let lbl_energy = t!("label.energy").to_string();
        let lbl_resistance = t!("label.resistance").to_string();

        if let Some(screen) = front_panel_screen(st) {
            let hint = if st.in_menu { t!("mode.menu_hint") } else { t!("mode.front_panel_hint") };
            let note = container(
                column![text(screen).size(16), text(hint.to_string()).size(12)].spacing(4),
            )
            .padding(8)
            .style(container::bordered_box)
            .width(Length::Fill);
            return column![
                info_card(low, &lbl_runtime, "---"),
                info_card(low, &lbl_temperature, "---"),
                note,
            ]
            .spacing(6)
            .into();
        }

        let runtime_card = info_card(low, &lbl_runtime, &runtime);

        match self.settings.last_mode {
            ModeKind::CC | ModeKind::CV | ModeKind::CR | ModeKind::CP => {
                let temperature = if st.setpoint_in_packet {
                    format!("{:.2} °C", st.temperature)
                } else {
                    "---".to_string()
                };
                let temp_card = info_card(low, &lbl_temperature, &temperature);
                let setpoint_cell = self.setpoint_editor();
                column![runtime_card, temp_card, setpoint_cell].spacing(6).into()
            }
            ModeKind::CAP => {
                let cap_card = info_card(low, &lbl_capacity, &format!("{:.4} Ah", st.capacity_ah));
                let energy_card = info_card(low, &lbl_energy, &format!("{:.4} Wh", st.energy_wh));
                column![runtime_card, cap_card, energy_card].spacing(6).into()
            }
            ModeKind::DCR => {
                // DCR packets carry the test currents where the temperature
                // usually is; there is no reading to show.
                let temp_card = info_card(low, &lbl_temperature, "---");
                let dcr_card = info_card(low, &lbl_resistance, &format!("{:.1} mΩ", st.dcr_mohm));
                column![runtime_card, temp_card, dcr_card].spacing(6).into()
            }
        }
    }

    fn setpoint_editor(&self) -> Element<'_, Message> {
        let mode = self.settings.last_mode;
        let (label, unit, hint) = match mode {
            ModeKind::CC  => (t!("label.set_current").to_string(),    "A", "0.000–12.000"),
            ModeKind::CV  => (t!("label.set_voltage").to_string(),    "V", "0.100–60.000"),
            ModeKind::CR  => (t!("label.set_resistance").to_string(), "Ω", "0.1–7500.0"),
            ModeKind::CP  => (t!("label.set_power").to_string(),      "W", "0.00–150.00"),
            ModeKind::CAP => (t!("label.cutoff_v").to_string(),       "V", "0.1–60.0"),
            ModeKind::DCR => (t!("label.current").to_string(),        "mA", "20–12000"),
        };
        let valid = is_setpoint_valid(&self.setpoint_input, mode);
        let pending = self.pending_mode_switch.is_some();
        let border_color = if valid || pending { Color::from_rgb(0.4, 0.4, 0.4) } else { Color::from_rgb(0.9, 0.2, 0.2) };

        let mut set_btn = button(text(t!("btn.set").to_string()).size(12)).padding([4, 10]);
        if valid && !pending {
            set_btn = set_btn.on_press(Message::ApplySetpoint);
        }

        let mut input = text_input("0.0", &self.setpoint_input)
            .width(Length::Fixed(100.0))
            .size(16);
        if !pending {
            input = input
                .on_input(Message::SetpointChanged)
                .on_submit(Message::ApplySetpoint);
        }

        container(
            column![
                text(format!("{} ({})", label, hint)).size(11),
                row![
                    input,
                    text(unit).size(14),
                    Space::new().width(Length::Fill),
                    set_btn,
                ]
                .spacing(6)
                .align_y(iced::Alignment::Center),
            ]
            .spacing(2),
        )
        .padding(6)
        .style(move |_| container::Style {
            border: Border { color: border_color, width: 1.5, radius: 6.0.into() },
            ..Default::default()
        })
        .width(Length::Fill)
        .into()
    }

    fn battery_params_panel(&self) -> Element<'_, Message> {
        // Don't show mode-specific parameters until the device confirms the
        // mode switch.  This prevents editing settings that aren't active yet.
        if self.pending_mode_switch.is_some() {
            return Space::new().height(0.0).into();
        }
        match self.settings.last_mode {
            ModeKind::CAP => {
                // Of the device's CAP parameters, only the discharge current is
                // reachable over BLE (write `0x05`, read `0x0A`).  Verified on
                // HW:2.0 / SW:1.7 — see `docs/BT_PROTOCOL.md`.
                //
                // The cutoff voltage and the timer have **no** BLE command at
                // all: every opcode in the device's command space was probed and
                // none of them writes either value.  The editors for them are
                // commented out below rather than deleted, so they can be
                // restored the day a firmware revision exposes them.  Leaving
                // them enabled was the original bug — they looked like device
                // controls but were never transmitted anywhere.

                // Line 1: discharge current — editable, and actually sent.
                let current_valid = is_cap_current_valid(&self.settings.cap.current_input);
                let mut set_current_btn =
                    button(text(t!("btn.set")).size(11)).padding([3, 8]);
                if current_valid && self.device.is_some() {
                    set_current_btn = set_current_btn.on_press(Message::ApplyCapCurrent);
                }
                let current_row = row![
                    text(format!("{}:", t!("label.discharge_current"))).size(12),
                    text_input("1.000", &self.settings.cap.current_input)
                        .on_input(Message::CapCurrentChanged)
                        .on_submit(Message::ApplyCapCurrent)
                        .width(Length::Fixed(70.0))
                        .size(13),
                    text("A").size(12),
                    set_current_btn,
                ]
                .spacing(6)
                .align_y(iced::Alignment::Center);

                // Line 2: the parameters the protocol cannot reach.
                let device_only_row = row![
                    text(format!(
                        "{}: {}",
                        t!("label.cap_device_only"),
                        t!("label.device_only_hint")
                    ))
                    .size(11),
                ]
                .spacing(6)
                .align_y(iced::Alignment::Center);

                // // Line 3: what the device actually holds, read back after every
                // // write.  On its own line rather than beside the input, so the
                // // editable value and the device's value are not confused.
                // let on_device_row = row![
                //     text(match self.device_cap_current {
                //         Some(a) => format!(
                //             "{}: {:.3} A ({:.0} mA)",
                //             t!("label.on_device"),
                //             a,
                //             a * 1000.0
                //         ),
                //         None => format!("{}: —", t!("label.on_device")),
                //     })
                //     .size(12),
                // ]
                // .spacing(6)
                // .align_y(iced::Alignment::Center);

                // ---- Not sendable over BLE — kept for a future firmware ----
                //
                // let timer_btn_label = if self.settings.cap.timer_enabled { t!("btn.disable").to_string() } else { t!("btn.enable").to_string() };
                // let timer_state = if self.settings.cap.timer_enabled { t!("btn.load_on").to_string() } else { t!("btn.load_off").to_string() };
                //
                // let mut timer_row = row![
                //     text(format!("{}:", t!("label.timer"))).size(12),
                //     text(timer_state).size(12),
                //     Space::new().width(8.0),
                //     button(text(timer_btn_label).size(11))
                //         .padding([3, 8])
                //         .on_press(Message::CapTimerToggle),
                // ].spacing(6).align_y(iced::Alignment::Center);
                //
                // if self.settings.cap.timer_enabled {
                //     timer_row = timer_row.push(Space::new().width(16.0));
                //     timer_row = timer_row.push(text(format!("{}:", t!("label.duration"))).size(12));
                //     timer_row = timer_row.push(
                //         text_input("01:00:00", &self.settings.cap.timer_input)
                //             .on_input(Message::CapTimerChanged)
                //             .width(Length::Fixed(90.0))
                //             .size(13),
                //     );
                // }
                //
                // let chemistry_display = if self.settings.cap.chemistry.is_empty() {
                //     t!("label.na").to_string()
                // } else {
                //     self.settings.cap.chemistry.clone()
                // };
                //
                // let has_chemistry = !self.settings.cap.chemistry.is_empty()
                //     && self.settings.cap.chemistry != t!("label.na").as_ref();
                //
                // let mut cutoff_row = row![
                //     text(format!("{}:", t!("label.cutoff_v"))).size(12),
                //     text_input("3.0", &self.settings.cap.cutoff_input)
                //         .on_input(Message::CapCutoffChanged)
                //         .width(Length::Fixed(60.0))
                //         .size(13),
                //     text("V").size(12),
                //     Space::new().width(16.0),
                //     text(format!("{}:", t!("label.chemistry_type"))).size(12),
                //     pick_list(
                //         chemistry_names(),
                //         Some(chemistry_display),
                //         Message::CapChemistryChanged,
                //     ).text_size(12),
                // ].spacing(6).align_y(iced::Alignment::Center);
                //
                // if has_chemistry {
                //     let cells_str = self.settings.cap.cells.to_string();
                //     let cells_selected = Some(&cells_str);
                //     cutoff_row = cutoff_row.push(Space::new().width(12.0));
                //     cutoff_row = cutoff_row.push(
                //         combo_box(&self.cells_combo_state, "#", cells_selected, Message::CapCellsChanged)
                //             .on_input(Message::CapCellsChanged)
                //             .width(Length::Fixed(75.0))
                //             .size(13.0),
                //     );
                // }

                container(
                    column![
                        text(t!("label.cap_params").to_string()).size(13),
                        current_row,
                        device_only_row,
                        // on_device_row,
                    ]
                    .spacing(6),
                )
                .padding(8)
                .style(container::bordered_box)
                .width(Length::Fill)
                .into()
            }
            ModeKind::DCR => {
                // Like the CAP cutoff, the DCR test currents and timer have no
                // BLE command — they are front-panel settings (manual §3.4.2,
                // "DCR Params").  Verified on HW:2.0 / SW:1.7: neither `0x04`
                // nor `0x05` moves them, and they are the only writable opcodes
                // whose payload shape is known.  The editors below are commented
                // out rather than deleted; see `docs/BT_PROTOCOL.md`.
                //
                // They *are* readable, though: the status packet reports both
                // test currents in DCR mode, so show what the device holds.
                let (i1, i2) = match self.last_status.as_ref() {
                    Some(st) => (
                        format!("{:.0} mA", st.dcr_i1 * 1000.0),
                        format!("{:.0} mA", st.dcr_i2 * 1000.0),
                    ),
                    None => ("—".to_string(), "—".to_string()),
                };

                container(
                    column![
                        text(t!("label.dcr_params").to_string()).size(13),
                        // Same order as the CAP panel: the device-only notice
                        // first, then the read-back values on their own line.
                        text(format!(
                            "{}: {}",
                            t!("label.dcr_device_only"),
                            t!("label.device_only_hint")
                        )).size(11),
                        row![
                            text(format!("{}:", t!("label.on_device"))).size(12),
                            Space::new().width(6.0),
                            text(format!("I1: {i1}")).size(12),
                            Space::new().width(16.0),
                            text(format!("I2: {i2}")).size(12),
                        ].align_y(iced::Alignment::Center),
                    ]
                    .spacing(6),
                )
                .padding(8)
                .style(container::bordered_box)
                .width(Length::Fill)
                .into()

                // ---- Not sendable over BLE — kept for a future firmware ----
                //
                // row![
                //     text("I1: ").size(12),
                //     text_input("20", &self.settings.dcr.i1_input)
                //         .on_input(Message::DcrI1Changed)
                //         .width(Length::Fixed(40.0))
                //         .size(13),
                //     text("mA").size(12),
                //     Space::new().width(12.0),
                //     text("I2: ").size(12),
                //     text_input("1000", &self.settings.dcr.i2_input)
                //         .on_input(Message::DcrI2Changed)
                //         .width(Length::Fixed(60.0))
                //         .size(13),
                //     text("mA").size(12)
                // ].align_y(iced::Alignment::Center),
                // row![
                //     text(format!("{}:", t!("label.timer"))).size(12),
                //     text_input("2", &self.settings.dcr.timer_input)
                //         .on_input(Message::DcrTimerChanged)
                //         .width(Length::Fixed(30.0))
                //         .size(13),
                //     text("s").size(12),
                // ].spacing(6).align_y(iced::Alignment::Center),
            }
            _ => Space::new().height(0.0).into(),
        }
    }

    fn view_confirm(&self) -> Element<'_, Message> {
        container(
            column![
                text(format!("⚠ {}", t!("label.confirm_title"))).size(18),
                Space::new().height(10.0),
                text(format!(
                    "{}\n{}: {} {}",
                    t!("label.confirm_msg"),
                    t!("btn.set"),
                    self.setpoint_input,
                    match self.settings.last_mode {
                        ModeKind::CC => "A", ModeKind::CV => "V",
                        ModeKind::CR => "Ω", ModeKind::CP => "W",
                        _ => "",
                    }
                )).size(14),
                Space::new().height(16.0),
                row![
                    button(text(t!("btn.cancel").to_string())).padding([8, 20]).on_press(Message::ConfirmCancel),
                    Space::new().width(20.0),
                    button(text(t!("btn.confirm").to_string())).padding([8, 20]).on_press(Message::ConfirmApply),
                ],
            ]
            .spacing(4)
            .padding(30),
        )
        .center(Length::Fill)
        .into()
    }

    /// The selected firmware and the image the connected device will get, or why it
    /// cannot be updated.
    fn firmware_for_device(&self) -> Result<(Arc<Firmware>, String), String> {
        match (&self.flash_file, &self.usb_state) {
            (Some((_, Ok(fw))), UsbState::Ready(id)) => crate::flash::describe_image(fw, id)
                .map(|image| (fw.clone(), image))
                .map_err(|e| e.to_string()),
            _ => Err(String::new()),
        }
    }

    fn view_flash_page(&self) -> Element<'_, Message> {
        let instructions = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            t!("flash.step_header"),
            t!("flash.step_1"),
            t!("flash.step_2"),
            t!("flash.step_3"),
            t!("flash.step_4"),
            t!("flash.step_5"),
        );

        // DFU connection status
        let amber = Color::from_rgb(0.85, 0.50, 0.10);
        let (dfu_label, dfu_color) = match &self.usb_state {
            UsbState::Ready(id) => (
                format!("{} — {}, S/N {}", t!("flash.dfu_ready"), id.hardware, id.serial.as_deref().unwrap_or("?")),
                COLOR_LOAD_ON,
            ),
            UsbState::NotInDfuMode(e) => (format!("{}\n{e}", t!("flash.dfu_no_answer")), amber),
            UsbState::NotConnected => (t!("flash.dfu_not_detected").to_string(), amber),
        };
        let dfu_status = container(
            column![
                text(t!("flash.dfu_status")).size(13),
                Space::new().height(4.0),
                text(dfu_label).size(13).color(dfu_color),
            ]
            .spacing(0),
        )
        .padding(12)
        .style(container::bordered_box)
        .width(Length::Fill);

        // Firmware file display
        let red = Color::from_rgb(0.85, 0.2, 0.2);
        let (firmware_label, firmware_info) = match &self.flash_file {
            None => (t!("flash.no_file").to_string(), text("")),
            Some((name, Ok(fw))) => {
                (name.clone(), text(format!("{}: {}", t!("flash.file_ok"), crate::flash::describe(fw))).color(COLOR_LOAD_ON))
            }
            Some((name, Err(e))) => (name.clone(), text(format!("{}: {e}", t!("flash.file_bad"))).color(red)),
        };
        let firmware_info = firmware_info.size(12);

        let select_btn = button(text(t!("btn.select_firmware")).size(13))
            .padding([6, 14])
            .on_press_maybe((!self.flashing).then_some(Message::SelectFirmwareFile));

        // Determine whether Start Upgrade is enabled
        let has_file = matches!(&self.flash_file, Some((_, Ok(_))));
        let dfu_ready = matches!(self.usb_state, UsbState::Ready(_));
        let fits = self.firmware_for_device();
        let can_start = fits.is_ok() && !self.flashing;

        let start_btn = {
            let b = button(text(t!("btn.start_flash")).size(13)).padding([6, 14]);
            if can_start {
                b.on_press(Message::StartFlash)
            } else {
                b
            }
        };

        let stop_btn = {
            let b = button(text(t!("btn.stop_flash")).size(13)).padding([6, 14]);
            if self.flashing {
                b.on_press(Message::StopFlash)
            } else {
                b
            }
        };

        let close_btn = {
            let b = button(text(t!("btn.close")).size(13)).padding([6, 14]);
            if !self.flashing {
                b.on_press(Message::CloseFlashPage)
            } else {
                b
            }
        };

        // Helper text explaining why Start Upgrade is disabled
        let helper_text: Element<'_, Message> = if !self.flashing && !can_start {
            let msg = match (has_file, dfu_ready) {
                (false, false) => t!("flash.help_no_file_no_dfu").to_string(),
                (false, true)  => t!("flash.help_no_file").to_string(),
                (true, false)  => t!("flash.help_no_dfu").to_string(),
                (true, true)   => fits.err().unwrap_or_default(),
            };
            if !msg.is_empty() {
                text(msg).size(12).color(Color::from_rgb(0.75, 0.75, 0.40)).into()
            } else {
                Space::new().height(0.0).into()
            }
        } else {
            Space::new().height(0.0).into()
        };

        let progress = self.flash_progress;
        let status_text: Element<'_, Message> = if self.flashing && self.flash_close_armed {
            text(t!("flash.close_warning")).size(13).color(red).into()
        } else if self.flashing && self.flash_stop_armed {
            text(t!("flash.stop_warning")).size(13).color(red).into()
        } else if self.flashing {
            let stage = match self.flash_event {
                Some(FlashEvent::Erasing { .. }) => t!("flash.erasing"),
                Some(FlashEvent::Starting | FlashEvent::Committing { .. }) => t!("flash.starting"),
                _ => t!("flash.progress"),
            };
            text(format!("{stage} {:.0}%", progress * 100.0)).size(13).into()
        } else if let Some(err) = &self.flash_error {
            text(format!("{}: {}", t!("flash.error"), err)).size(13).color(red).into()
        } else if self.flash_done {
            text(t!("flash.done")).size(13).color(COLOR_LOAD_ON).into()
        } else {
            Space::new().height(0.0).into()
        };

        container(
            column![
                text(t!("flash.title")).size(20),
                Space::new().height(12.0),
                container(text(instructions).size(13))
                    .padding(12)
                    .style(container::bordered_box)
                    .width(Length::Fill),
                Space::new().height(12.0),
                dfu_status,
                Space::new().height(12.0),
                text(format!("{} {}", t!("flash.firmware_file"), firmware_label)).size(13),
                firmware_info,
                Space::new().height(6.0),
                select_btn,
                Space::new().height(12.0),
                row![
                    start_btn,
                    Space::new().width(10.0),
                    stop_btn,
                ].spacing(0).align_y(iced::Alignment::Center),
                Space::new().height(6.0),
                helper_text,
                Space::new().height(12.0),
                container(progress_bar(0.0..=1.0, progress))
                    .height(20)
                    .width(Length::Fill),
                Space::new().height(6.0),
                status_text,
                Space::new().height(Length::Fill),
                close_btn,
            ]
            .padding(24)
            .spacing(0),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_settings(&self) -> Element<'_, Message> {
        let wide = self.settings.window_width >= 720.0;

        // ---- Application card ----
        let theme_pick = pick_list(
            vec![AppTheme::Light, AppTheme::Dark],
            Some(self.settings.theme),
            Message::ChangeTheme,
        );
        let lang_display_names = crate::i18n::language_display_names();
        let lang_options: Vec<LangOption> = lang_display_names
            .iter()
            .map(|(code, display)| LangOption {
                code: code.clone(),
                display: display.clone(),
            })
            .collect();
        let current_lang = lang_options
            .iter()
            .find(|o| o.code == self.settings.language)
            .cloned();
        let lang_pick = pick_list(
            lang_options,
            current_lang,
            |opt: LangOption| Message::ChangeLanguage(opt.code),
        );
        let poll_options: Vec<u64> = vec![50, 100, 200, 500, 1000, 2000];
        let poll_pick = pick_list(
            poll_options,
            Some(self.settings.poll_interval_ms),
            Message::SetPollInterval,
        );
        let auto_connect_toggle = button(
            text(on_off(self.settings.auto_connect)).size(12),
        )
        .padding([4, 12])
        .on_press(Message::ToggleAutoConnect);

        let retention_input = text_input("86400", &self.graph_retention_input)
            .width(Length::Fixed(70.0))
            .on_input(Message::GraphRetentionChanged)
            .on_submit(Message::ApplyGraphRetention)
            .size(12);

        let app_card = container(
            column![
                text(t!("settings.card.application")).size(15),
                Space::new().height(10.0),
                row![
                    text(t!("settings.theme")).size(13),
                    Space::new().width(Length::Fill),
                    theme_pick,
                ].align_y(iced::Alignment::Center),
                row![
                    text(t!("settings.language")).size(13),
                    Space::new().width(Length::Fill),
                    lang_pick,
                ].align_y(iced::Alignment::Center),
                row![
                    column![
                        text(t!("settings.poll")).size(13),
                        text(t!("settings.poll_hint")).size(11),
                    ].spacing(2).width(Length::Fill),
                    Space::new().width(12.0),
                    poll_pick,
                ].align_y(iced::Alignment::Center),
                row![
                    text(t!("settings.auto_connect")).size(13),
                    Space::new().width(Length::Fill),
                    auto_connect_toggle,
                ].align_y(iced::Alignment::Center),
                row![
                    column![
                        text(t!("settings.retention")).size(13),
                        text(t!("settings.retention_hint")).size(11),
                    ].spacing(2).width(Length::Fill),
                    Space::new().width(12.0),
                    retention_input,
                    Space::new().width(4.0),
                    text(t!("unit.s")).size(12),
                    Space::new().width(6.0),
                    button(text(t!("btn.set")).size(12))
                        .padding([4, 10])
                        .on_press(Message::ApplyGraphRetention),
                ].align_y(iced::Alignment::Center),
            ]
            .spacing(8),
        )
        .padding(16)
        .style(container::bordered_box)
        .width(Length::Fill);

        // ---- SCPI Server card ----
        let scpi_toggle = button(
            text(on_off(self.settings.scpi.enabled)).size(12),
        )
        .padding([4, 12])
        .on_press(Message::ToggleScpiEnabled);

        let scpi_port_input = text_input("5555", &self.scpi_port_input)
            .width(Length::Fixed(80.0))
            .on_input(Message::ScpiPortChanged)
            .on_submit(Message::ApplyScpiPort)
            .size(13);

        let scpi_card = container(
            column![
                text(t!("settings.scpi_section")).size(15),
                Space::new().height(10.0),
                row![
                    text(t!("settings.scpi.enable")).size(13),
                    Space::new().width(Length::Fill),
                    scpi_toggle,
                ].align_y(iced::Alignment::Center),
                row![
                    column![
                        text(t!("settings.scpi.port")).size(13),
                        text(t!("settings.scpi_port_hint")).size(11),
                    ].spacing(2).width(Length::Fill),
                    Space::new().width(12.0),
                    scpi_port_input,
                ].align_y(iced::Alignment::Center),
                self.scpi_error.as_ref().map(|e| {
                    text(format!("{}: {e}", t!("settings.scpi.failed"))).size(12).color(COLOR_CURRENT)
                }),
            ]
            .spacing(8),
        )
        .padding(16)
        .style(container::bordered_box)
        .width(Length::Fill);

        // ---- Maintenance card ----
        let maintenance_card = container(
            column![
                row![
                    text(t!("settings.firmware_section")).size(15),
                    Space::new().width(10.0),
                    text("🛠️").size(20),
                ].align_y(iced::Alignment::Center),
                Space::new().height(10.0),
                text(t!("settings.maintenance_desc")).size(12),
                Space::new().height(8.0),
                button(text(t!("btn.open_flash")).size(13))
                    .padding([6, 14])
                    .on_press(Message::OpenFlashPage),
            ]
            .spacing(4),
        )
        .padding(16)
        .style(container::bordered_box)
        .width(Length::Fill);

        // ---- About card ----
        let latest: Element<'_, Message> = match (self.update_check, &self.new_version) {
            (UpdateCheck::Running, _) => text(t!("update.checking")).size(13).into(),
            (_, Some(v)) => row![
                text(v.to_string()).size(13).color(COLOR_LOAD_ON),
                button(text(t!("btn.download")).size(12))
                    .padding([3, 8])
                    .on_press(Message::OpenReleases),
            ]
            .spacing(6)
            .align_y(iced::Alignment::Center)
            .into(),
            (UpdateCheck::Done, None) => text(t!("update.up_to_date")).size(13).into(),
            (UpdateCheck::Failed, None) => text(t!("update.failed")).size(13).into(),
            (UpdateCheck::NotYet, None) => text("—").size(13).into(),
        };
        let about_card = container(
            column![
                row![
                    text(t!("settings.about_section")).size(15), 
                    Space::new().width(10.0), 
                    text("ⓘ").size(20)
                ].align_y(iced::Alignment::Center),
                Space::new().height(10.0),
                text(t!("app.title")).size(13),
                text(format!("{} {}", t!("update.current"), env!("CARGO_PKG_VERSION"))).size(13),
                row![text(t!("update.latest")).size(13), latest]
                    .spacing(6)
                    .align_y(iced::Alignment::Center),
                button(text(t!("btn.check_updates")).size(12))
                    .padding([3, 8])
                    .on_press_maybe((self.update_check != UpdateCheck::Running).then_some(Message::CheckUpdates)),
                row![
                    text(t!("update.auto")).size(13).width(Length::Fill),
                    button(text(on_off(self.settings.check_updates)).size(12))
                        .padding([4, 12])
                        .on_press(Message::ToggleCheckUpdates),
                ].spacing(12).align_y(iced::Alignment::Center),
                row![
                    text(t!("settings.repository")).size(13),
                    button(text("GitHub").size(12))
                        .padding([3, 8])
                        .on_press(Message::OpenRepo),
                ].spacing(6).align_y(iced::Alignment::Center),
            ]
            .spacing(6),
        )
        .padding(16)
        .style(container::bordered_box)
        .width(Length::Fill);

        // ---- Responsive layout (two-column on wide windows) ----
        let cards: Element<'_, Message> = if wide {
            row![
                column![app_card, Space::new().height(16.0), maintenance_card]
                    .spacing(0)
                    .width(Length::FillPortion(1)),
                Space::new().width(20.0),
                column![scpi_card, Space::new().height(16.0), about_card]
                    .spacing(0)
                    .width(Length::FillPortion(1)),
            ]
            .into()
        } else {
            column![app_card, scpi_card, maintenance_card, about_card]
                .spacing(16)
                .into()
        };

        container(
            column![
                text(t!("settings.title")).size(22),
                Space::new().height(16.0),
                cards,
                Space::new().height(Length::Fill),
                row![
                    button(text(t!("btn.close").to_string())).on_press(Message::CloseSettings),
                    text(t!("settings.auto_saved")).size(11),
                ]
                .spacing(12)
                .align_y(iced::Alignment::Center),
            ]
            .spacing(0)
            .padding(20),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn view_flash_confirm(&self) -> Element<'_, Message> {
        let details = match (self.firmware_for_device(), &self.usb_state) {
            (Ok((fw, image)), UsbState::Ready(id)) => format!(
                "{} {}\n{} {}, S/N {}\n{} {image}",
                t!("flash.confirm_firmware"), crate::flash::describe(&fw),
                t!("flash.confirm_device"), id.hardware, id.serial.as_deref().unwrap_or("?"),
                t!("flash.confirm_image"),
            ),
            (Err(e), _) => e,
            _ => String::new(),
        };
        container(
            column![
                text(format!("⚠ {}", t!("flash.confirm_title"))).size(18),
                Space::new().height(12.0),
                text(details).size(13),
                Space::new().height(12.0),
                container(text(t!("flash.confirm_msg")).size(13))
                    .padding(12)
                    .style(container::bordered_box)
                    .width(Length::Fill),
                Space::new().height(20.0),
                row![
                    button(text(t!("btn.cancel").to_string()))
                        .padding([8, 20])
                        .on_press(Message::CancelFlashConfirm),
                    Space::new().width(16.0),
                    button(text(t!("btn.continue").to_string()))
                        .padding([8, 20])
                        .on_press_maybe(self.firmware_for_device().is_ok().then_some(Message::ConfirmFlash)),
                ],
            ]
            .spacing(4)
            .padding(30)
            .max_width(520),
        )
        .center(Length::Fill)
        .into()
    }
}

// ---- DFU poll helper ----------------------------------------------------

/// Look for the EL15 on USB and ask whether it is in DFU mode.
fn check_dfu_task() -> Task<Message> {
    Task::perform(
        async {
            tokio::task::spawn_blocking(crate::flash::usb_state)
                .await
                .unwrap_or(UsbState::NotConnected)
        },
        Message::DfuPollResult,
    )
}

// ---- helpers ------------------------------------------------------------

impl std::fmt::Display for AppTheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppTheme::Light => write!(f, "{}", t!("theme.light")),
            AppTheme::Dark  => write!(f, "{}", t!("theme.dark")),
        }
    }
}

fn colored_block<'a>(label: &str, value: &str, unit: &str, color: Color, digits: f32) -> Element<'a, Message> {
    container(
        column![
            text(label.to_string()).size(13),
            text(format!("{} {}", value, unit)).size(digits).color(color),
        ]
        .spacing(2),
    )
    .padding(10)
    .style(move |_| container::Style {
        border: Border { color, width: 1.5, radius: 6.0.into() },
        ..Default::default()
    })
    .width(Length::Fill)
    .into()
}

/// The name of the device's open screen, if it is one that only its front panel controls:
/// the menu, LIST, SCAN, or a power test.
fn front_panel_screen(st: &Status) -> Option<String> {
    let name = match st.mode() {
        None if st.in_menu => t!("mode.menu"),
        Some(Mode::List) => t!("mode.list"),
        Some(Mode::Scan) => t!("mode.scan"),
        Some(Mode::DynamicTest) => t!("mode.dynamic_test"),
        Some(Mode::AutoTest) => t!("mode.auto_test"),
        Some(Mode::AutoTestReport) => t!("mode.auto_test_report"),
        _ => return None,
    };
    Some(name.to_string())
}

fn mode_label(st: &Status) -> String {
    front_panel_screen(st)
        .unwrap_or_else(|| st.mode().map_or("---", Mode::as_str).to_string())
}

fn info_card<'a>(low: bool, label: &str, value: &str) -> Element<'a, Message> {
    container(
        column![
            text(label.to_string()).size(11),
            text(value.to_string()).size(if low { 18 } else { 22 }),
        ]
        .spacing(if low { 0 } else { 2 }),
    )
    .padding(if low { [5, 8] } else { [8, 8] })
    .style(container::bordered_box)
    .width(Length::Fill)
    .into()
}

fn badge<'a>(label: &str, color: Color) -> Element<'a, Message> {
    container(text(label.to_string()).size(12).color(Color::WHITE))
        .padding([2, 8])
        .style(move |_| container::Style {
            background: Some(Background::Color(color)),
            border: Border { color, width: 1.0, radius: 4.0.into() },
            text_color: Some(Color::WHITE),
            ..Default::default()
        })
        .into()
}

fn indicator<'a>(label: &str, color: Color) -> Element<'a, Message> {
    container(text(label.to_string()).size(12).color(color))
        .padding([2, 8])
        .style(move |_| container::Style {
            border: Border { color, width: 1.0, radius: 4.0.into() },
            ..Default::default()
        })
        .into()
}

fn toggle_btn<'a>(label: &'static str, active: bool, msg: Message, color: Color) -> Element<'a, Message> {
    let bg = if active { color } else { Color::from_rgb(0.3, 0.3, 0.3) };
    button(text(label).size(12).color(Color::WHITE))
        .padding([2, 8])
        .style(move |_, _| iced::widget::button::Style {
            background: Some(Background::Color(bg)),
            text_color: Color::WHITE,
            border: Border { color: bg, width: 1.0, radius: 4.0.into() },
            ..Default::default()
        })
        .on_press(msg)
        .into()
}

fn mode_btn_tip<'a>(
    label: &'static str,
    tip: String,
    mk: ModeKind,
    current: Option<ModeKind>,
    enabled: bool,
) -> Element<'a, Message> {
    let active = Some(mk) == current;
    let mut b = button(text(label))
        .padding([6, 16])
        .style(move |theme: &Theme, status| {
            let mut s = button::primary(theme, status);
            if active {
                s.background = Some(Background::Color(Color::from_rgb(0.20, 0.55, 0.95)));
                s.text_color = Color::WHITE;
            }
            s
        });
    if enabled {
        b = b.on_press(Message::SetMode(mk));
    }
    tooltip(b, text(tip).size(12), tooltip::Position::Bottom)
        .style(container::bordered_box)
        .into()
}

fn on_off(on: bool) -> String {
    if on { t!("btn.load_on") } else { t!("btn.load_off") }.to_string()
}

/// Compact duration for UI labels: `2h05m`, `12m34s`, `45s`.
pub(crate) fn fmt_duration_short(secs: i64) -> String {
    let s = secs.max(0);
    let (hour, min, sec) = (t!("unit.h"), t!("unit.min"), t!("unit.s"));
    if s >= 3600 {
        format!("{}{hour}{:02}{min}", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}{min}{:02}{sec}", s / 60, s % 60)
    } else {
        format!("{s}{sec}")
    }
}

fn samples_summary(samples: &VecDeque<Sample>) -> String {
    let (Some(first), Some(last)) = (samples.front(), samples.back()) else {
        return t!("samples.none").to_string();
    };
    format!(
        "{} – {} ({})   |   {}: {:.4} V  {:.4} A  {:.4} W",
        first.when.format("%H:%M:%S"),
        last.when.format("%H:%M:%S"),
        fmt_duration_short((last.when - first.when).num_seconds()),
        t!("samples.last"), last.voltage, last.current, last.power,
    )
}

fn format_setpoint(mode: ModeKind, d: &settings::Defaults) -> String {
    match mode {
        ModeKind::CC  => format!("{:.3}", d.cc_amps),
        ModeKind::CV  => format!("{:.3}", d.cv_volts),
        ModeKind::CR  => format!("{:.1}", d.cr_ohms),
        ModeKind::CP  => format!("{:.2}", d.cp_watts),
        ModeKind::CAP => "3.0".to_string(),       // cutoff vol
        ModeKind::DCR => format!("{}", d.dcr_a1_ma as i32),
    }
}

fn store_setpoint(s: &mut Settings, mode: ModeKind, value: f32) {
    match mode {
        ModeKind::CC  => s.defaults.cc_amps  = value,
        ModeKind::CV  => s.defaults.cv_volts = value,
        ModeKind::CR  => s.defaults.cr_ohms  = value,
        ModeKind::CP  => s.defaults.cp_watts = value,
        ModeKind::DCR => s.defaults.dcr_a1_ma = value,
        _ => {}
    }
}

/// What to do after a status packet was compared with the selected mode.
#[derive(Debug, PartialEq)]
enum ModeSync {
    Done,
    /// Ask the device for this mode.
    Switch(ModeKind),
    /// The mode is confirmed: send its setpoint.
    Send(Vec<u8>),
}

/// Send `frames` in the background, then poll so their effect shows up soon.
fn send_frames(dev: Arc<Device>, frames: Vec<Vec<u8>>) -> Task<Message> {
    Task::perform(
        async move {
            let _ = dev.send_sequence(&frames).await;
            let _ = dev.poll().await;
            Message::Noop
        },
        |m| m,
    )
}

/// The setpoint frame, or `None` (logged) for a value the device must not get.
fn setpoint_frame(mode: ModeKind, value: f32) -> Option<Vec<u8>> {
    build_set_setpoint_cmd(mode.to_proto(), value)
        .map_err(|e| warn!("not sending setpoint: {e}"))
        .ok()
}

/// The CAP discharge-current frame, or `None` (logged) for a value the device must not get.
fn cap_current_frame(amps: f32) -> Option<Vec<u8>> {
    build_set_cap_current_cmd(amps)
        .map_err(|e| warn!("not sending CAP current: {e}"))
        .ok()
}

/// Returns (min, max) allowed setpoint for the given mode.
fn setpoint_range(mode: ModeKind) -> (f32, f32) {
    match mode.to_proto().setpoint_range() {
        Some(range) => range,
        // No BLE setpoint: the cutoff voltage (V) and the first test current (mA).
        None if mode == ModeKind::CAP => (0.1, 60.0),
        None => (20.0, 12000.0),
    }
}

/// Check if the current setpoint input is within the valid range.
fn is_setpoint_valid(input: &str, mode: ModeKind) -> bool {
    match input.parse::<f32>() {
        Ok(v) => {
            let (lo, hi) = setpoint_range(mode);
            v >= lo && v <= hi
        }
        Err(_) => false,
    }
}

/// Check if the CAP discharge current input is a value the device accepts.
fn is_cap_current_valid(input: &str) -> bool {
    input.parse::<f32>().is_ok_and(|a| (0.0..=CAP_CURRENT_MAX_A).contains(&a))
}

/// Get the stored setpoint for a mode. Returns None for CAP/DCR (device-managed).
fn stored_setpoint(settings: &Settings, mode: ModeKind) -> Option<f32> {
    match mode {
        ModeKind::CC  => Some(settings.defaults.cc_amps),
        ModeKind::CV  => Some(settings.defaults.cv_volts),
        ModeKind::CR  => Some(settings.defaults.cr_ohms),
        ModeKind::CP  => Some(settings.defaults.cp_watts),
        ModeKind::CAP | ModeKind::DCR => None,
    }
}

/// Close the link even though the SCPI server also holds the device: while connected, the
/// EL15 does not advertise and could not be found again.
fn close_link(dev: Arc<Device>) -> Task<Message> {
    Task::perform(
        async move {
            if let Err(e) = dev.disconnect().await {
                warn!("disconnect: {e}");
            }
            Message::Disconnected
        },
        |m| m,
    )
}

/// Load platform-specific system fonts for CJK, Devanagari, and symbol fallback.
async fn perform_scan() -> Vec<DeviceInfo> {
    match scan_devices(Some(Duration::from_secs(5))).await {
        Ok(v) => v,
        Err(e) => { warn!("scan failed: {e}"); vec![] }
    }
}

/// Battery chemistry types with their per-cell cutoff voltages.
const CHEMISTRY_TYPES: &[(&str, f32)] = &[
    ("NiMH/NiCd", 1.00),
    ("NiZn", 1.20),
    ("Li-Ion", 3.00),
    ("LiPo", 3.00),
    ("LiFePO4", 2.50),
    ("Na-Ion", 2.00),
];

/// Retained for the commented-out CAP chemistry selector — see
/// `battery_params_panel`. The cutoff voltage it derives has no BLE command.
#[allow(dead_code)]
fn chemistry_names() -> Vec<String> {
    let mut v = vec![t!("label.na").to_string()];
    v.extend(CHEMISTRY_TYPES.iter().map(|(name, _)| name.to_string()));
    v
}

fn chemistry_cutoff(chem: &str, cells: u8) -> Option<f32> {
    if chem.is_empty() || chem == t!("label.na").as_ref() {
        return None;
    }
    CHEMISTRY_TYPES
        .iter()
        .find(|(name, _)| *name == chem)
        .map(|(_, v_per_cell)| v_per_cell * cells as f32)
}

fn write_csv(path: &std::path::Path, samples: &[Sample]) -> Result<()> {
    let mut wtr = csv::Writer::from_path(path)?;
    wtr.write_record([
        "timestamp", "voltage_v", "current_a", "power_w", "resistance_ohm",
        "temperature_c", "runtime_s", "mode", "load_on",
    ])?;
    for s in samples {
        let r = if s.resistance.is_finite() {
            format!("{:.6}", s.resistance)
        } else {
            String::new()
        };
        wtr.write_record([
            s.when.to_rfc3339(),
            format!("{:.6}", s.voltage),
            format!("{:.6}", s.current),
            format!("{:.6}", s.power),
            r,
            format!("{:.2}", s.temperature),
            s.runtime_s.to_string(),
            s.mode.to_string(),
            if s.load_on { "1".to_string() } else { "0".to_string() },
        ])?;
    }
    wtr.flush()?;
    Ok(())
}

// ---- global statics: BLE pump → subscription, connected-device hand-off -

static GLOBAL_TX: OnceLock<UnboundedSender<DeviceEvent>> = OnceLock::new();
static GLOBAL_RX: OnceLock<StdMutex<Option<UnboundedReceiver<DeviceEvent>>>> = OnceLock::new();
static CONNECTED_DEVICE: OnceLock<StdMutex<Option<Arc<Device>>>> = OnceLock::new();

// ---- tests --------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    /// Build a minimal AppState for testing without BLE or global statics.
    fn test_state() -> AppState {
        let settings = Settings::default();
        let setpoint_default = format_setpoint(settings.last_mode, &settings.defaults);
        let time_window_str = settings.graph.time_window_s.to_string();
        let retention_str = settings.graph.history_retention_s.to_string();
        AppState {
            args: Cli {
                flash_check: None,
                yes: false,
                no_gui: false,
                verbose: 0,
                verbose_ble: false,
                verbose_gui: false,
                log: None,
                port: 5555,
                no_scpi: false,
                scan: false,
                device: None,
                list_usb: false,
                flash: None,
                verbose_flash: false,
                dfu_probe: false,
                debug: false,
                usb_vid: None,
                usb_pid: None,
            },
            settings: settings.clone(),
            devices: vec![],
            selected_device: None,
            device: None,
            connecting: false,
            cancel_connect: false,
            scanning: false,
            devices_stale: false,
            last_status: None,
            samples: VecDeque::with_capacity(SAMPLES_PREALLOC),
            setpoint_input: setpoint_default,
            last_command_ok: true,
            show_settings: false,
            show_confirm: false,
            flashing: false,
            firmware_version: None,
            graph_cache: Cache::new(),
            chart_height: 160.0,
            graph_time_input: time_window_str,
            graph_retention_input: retention_str,
            device_cap_current: None,
            cap_current_asked: None,
            graph_start_time: None,
            paused_at: None,
            cells_combo_state: combo_box::State::new(
                (1u8..=20).map(|n| n.to_string()).collect(),
            ),
            show_flash_page: false,
            flash_file: None,
            flash_event: None,
            flash_progress: 0.0,
            flash_done: false,
            flash_stop_armed: false,
            flash_close_armed: false,
            flash_error: None,
            flash_cancel_flag: None,
            pause_polls_until: None,
            usb_state: UsbState::NotConnected,
            flash_confirm: false,
            scpi_port_input: "5555".to_string(),
            scpi_state: ScpiSharedState::default(),
            scpi_server_task: None,
            scpi_stopping: None,
            scpi_error: None,
            pending_mode_switch: None,
            sync_after_connect: false,
            device_setpoint: None,
            last_data_time: None,
            handshake_sent_at: None,
            bt_healthy: false,
            reconnect_pending: false,
            reconnect_scanning: false,
            link: 0,
            update_check: UpdateCheck::NotYet,
            new_version: None,
        }
    }

    #[test]
    fn the_window_icon_can_be_decoded() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn only_a_newer_release_is_announced() {
        let mut state = test_state();
        let mut check = |answer| {
            let _ = state.update(Message::CheckUpdates);
            assert_eq!(state.update_check, UpdateCheck::Running);
            let _ = state.update(Message::UpdatesChecked(answer));
            (state.update_check, state.new_version.clone())
        };
        let newer = semver::Version::new(999, 0, 0);
        assert_eq!(check(Ok(crate::update::current())), (UpdateCheck::Done, None));
        assert_eq!(check(Ok(semver::Version::new(0, 0, 1))), (UpdateCheck::Done, None));
        assert_eq!(check(Ok(newer.clone())), (UpdateCheck::Done, Some(newer.clone())));
        // Without a network the known version stays announced.
        assert_eq!(check(Err("offline".into())), (UpdateCheck::Failed, Some(newer)));
    }

    #[test]
    fn opening_the_settings_checks_for_updates() {
        let mut state = test_state();
        let _ = state.update(Message::OpenSettings);
        assert!(state.show_settings && state.update_check == UpdateCheck::Running);
    }

    #[test]
    fn updates_can_be_checked_by_hand_when_the_automatic_check_is_off() {
        let mut state = test_state();
        assert!(state.settings.check_updates);
        let _ = state.update(Message::ToggleCheckUpdates);
        let _ = state.update(Message::OpenSettings);
        assert!(!state.settings.check_updates && state.update_check == UpdateCheck::NotYet);
        let _ = state.update(Message::CheckUpdates);
        assert_eq!(state.update_check, UpdateCheck::Running);
    }

    fn sees(state: &AppState, label: &str) -> bool {
        iced_test::simulator(state.view()).find(label).is_ok()
    }

    /// The device keeps its load on when the link breaks.
    #[test]
    fn a_lost_link_does_not_show_the_load_as_off() {
        let mut state = test_state();
        state.last_status = Some(status(Mode::CC, 1.0, true));
        state.reconnect_pending = true;
        let _ = state.update(Message::Disconnected);
        assert!(state.last_status.as_ref().is_some_and(|s| s.load_on));
        assert!(sees(&state, "LOAD: ON"));
        // The user gives up: nothing is known any more.
        let _ = state.update(Message::Disconnect);
        assert!(state.last_status.is_none() && !state.reconnect_pending);
    }

    #[test]
    fn connecting_and_reconnecting_can_be_stopped() {
        let mut state = test_state();
        assert!(sees(&state, "Connect") && !sees(&state, "Disconnect"));
        state.reconnect_pending = true;
        assert!(sees(&state, "Disconnect") && !sees(&state, "Connect"));

        // Stopped in the middle of an attempt: its failure must not start the next one.
        state.connecting = true;
        let _ = state.update(Message::Disconnect);
        assert!(state.cancel_connect && !state.reconnect_pending);
        let _ = state.update(Message::ConnectFailed("x".into()));
        assert!(!state.connecting && !state.cancel_connect && !state.reconnect_scanning);
        assert!(state.last_command_ok, "stopping is not an error");
        // ... and its success is taken back.
        state.connecting = true;
        let _ = state.update(Message::Disconnect);
        let _ = state.update(Message::Connected("id".into()));
        assert!(state.device.is_none() && !state.connecting && state.settings.last_device_id.is_none());
    }

    #[test]
    fn searching_is_shown_only_during_a_scan() {
        let mut state = test_state();
        let _ = state.update(Message::Scan);
        assert!(sees(&state, "Bluetooth: Searching…"));
        let _ = state.update(Message::ScanResult(vec![]));
        assert!(!sees(&state, "Bluetooth: Searching…"));
    }

    #[test]
    fn a_failed_command_stays_visible_until_the_next_one() {
        let mut state = test_state();
        state.last_command_ok = false;
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, 1.0, false))));
        assert!(sees(&state, "ERR"));
        state.setpoint_input = "1.0".into();
        let _ = state.update(Message::ApplySetpoint);
        assert!(state.last_command_ok);
    }

    #[test]
    fn the_setpoint_follows_the_devices_knob() {
        for load_on in [false, true] {
            let mut state = test_state();
            let packet = |state: &mut AppState, setpoint| {
                let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, setpoint, load_on))));
            };
            packet(&mut state, 2.0);
            state.setpoint_input = "5".into();
            let _ = state.apply_setpoint();
            // Sent before the device took 5 A over.
            packet(&mut state, 2.0);
            assert_eq!((state.setpoint_input.as_str(), state.settings.defaults.cc_amps), ("5", 5.0));
            packet(&mut state, 5.0);
            packet(&mut state, 0.5);
            assert_eq!((state.setpoint_input.as_str(), state.settings.defaults.cc_amps), ("0.500", 0.5));
            // Text being typed is not replaced.
            state.setpoint_input = "0.7".into();
            packet(&mut state, 0.6);
            assert_eq!((state.setpoint_input.as_str(), state.settings.defaults.cc_amps), ("0.7", 0.6));
        }
    }

    #[test]
    fn a_mode_change_is_not_taken_for_the_knob() {
        let mut state = test_state();
        state.settings.defaults.cc_amps = 3.0;
        state.device_setpoint = Some((ModeKind::CV, 7.0));
        state.pending_mode_switch = Some((ModeKind::CC, std::time::Instant::now()));
        assert!(matches!(state.sync_mode(&status(Mode::CC, 1.0, false)), ModeSync::Send(_)));
        assert_eq!(state.settings.defaults.cc_amps, 3.0);
    }

    #[test]
    fn closing_the_window_during_an_update_asks_first() {
        let mut state = test_state();
        state.show_flash_page = true;
        state.flashing = true;
        let _ = state.update(Message::CloseRequested);
        assert!(state.flash_close_armed);
        assert!(sees(&state, &t!("flash.close_warning")));
    }

    #[tokio::test]
    async fn a_scpi_server_that_cannot_start_is_reported() {
        let taken = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let mut state = test_state();
        state.settings.scpi.enabled = true;
        state.settings.scpi.port = taken.local_addr().unwrap().port();
        let mut messages = iced_test::runtime::task::into_stream(state.start_scpi_server()).unwrap();
        let Some(iced_test::runtime::Action::Output(msg)) = messages.next().await else { panic!("no message") };
        let _ = state.update(msg);
        assert!(state.scpi_error.is_some() && state.scpi_server_task.is_none());

        // Restarting on the port of a server that is just being stopped works.
        drop(taken);
        let _task = state.start_scpi_server();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut messages = iced_test::runtime::task::into_stream(state.start_scpi_server()).unwrap();
        let failed = tokio::time::timeout(Duration::from_millis(300), messages.next()).await;
        assert!(failed.is_err() && state.scpi_error.is_none(), "still running");
    }

    #[test]
    fn open_settings_sets_flag() {
        let mut state = test_state();
        assert!(!state.show_settings);
        let _ = state.update(Message::OpenSettings);
        assert!(state.show_settings);
    }

    #[test]
    fn close_settings_clears_flag() {
        let mut state = test_state();
        state.show_settings = true;
        let _ = state.update(Message::CloseSettings);
        assert!(!state.show_settings);
    }

    #[test]
    fn open_flash_page_closes_settings() {
        let mut state = test_state();
        state.show_settings = true;
        let _ = state.update(Message::OpenFlashPage);
        assert!(state.show_flash_page);
        assert!(!state.show_settings);
    }

    /// A minimal valid firmware file for HW 2.0.
    fn firmware() -> Arc<Firmware> {
        let mut program = vec![0u8; 100];
        program[..4].copy_from_slice(&0x2000_1000u32.to_le_bytes());
        program[4..8].copy_from_slice(&0x0800_1041u32.to_le_bytes());
        let file: Vec<u8> = [0xA0, 0xA1]
            .into_iter()
            .flat_map(|kind| {
                let header = [0x07, 0x03, 0x14, 0x01, kind, 56, 100, 0, 0, 0, 26, 1, 2];
                [&header[..], &program].concat()
            })
            .collect();
        Arc::new(Firmware::parse(&file).unwrap())
    }

    /// A device in DFU mode that answers with this hardware version.
    fn dfu_device(hw: u8) -> UsbState {
        struct Reply(u8);
        impl alientek_el15::firmware::Transport for Reply {
            fn write(&mut self, _: &[u8; 64]) -> std::io::Result<()> {
                Ok(())
            }
            fn read(&mut self, _: Duration) -> std::io::Result<Option<[u8; 64]>> {
                let mut r = [0; 64];
                r[..8].copy_from_slice(&[0xDF, 0x10, 0, 4, 0x07, 0x03, self.0, 0x01]);
                r[8] = alientek_el15::checksum(&r[..8]);
                Ok(Some(r))
            }
        }
        UsbState::Ready(alientek_el15::firmware::Flasher::new(Reply(hw)).identify().unwrap())
    }

    #[test]
    fn an_update_needs_a_valid_file_and_a_matching_device() {
        let mut state = test_state();
        state.usb_state = dfu_device(0x14);
        assert!(state.firmware_for_device().is_err(), "no file");
        state.flash_file = Some(("bad.atk".into(), Err("damaged".into())));
        assert!(state.firmware_for_device().is_err(), "bad file");

        state.flash_file = Some(("ok.atk".into(), Ok(firmware())));
        assert_eq!(state.firmware_for_device().unwrap().1, "1/1, 200 bytes");
        let _ = state.update(Message::StartFlash);
        assert!(state.flash_confirm);

        // Swapped for another device while the question is open.
        for usb in [dfu_device(0x1E), UsbState::NotConnected, UsbState::NotInDfuMode(String::new())] {
            state.flash_confirm = true;
            state.usb_state = usb;
            let _ = state.update(Message::ConfirmFlash);
            assert!(!state.flashing && !state.flash_confirm);
        }
    }

    #[test]
    fn stopping_after_erasing_takes_two_presses() {
        let flag = Arc::new(AtomicBool::new(false));
        let mut state = test_state();
        state.flashing = true;
        state.flash_cancel_flag = Some(flag.clone());
        let _ = state.update(Message::FlashEvent(FlashEvent::Erasing { segment: 1 }));
        let _ = state.update(Message::StopFlash);
        assert!(state.flash_stop_armed && !flag.load(Ordering::Relaxed));
        let _ = state.update(Message::StopFlash);
        assert!(flag.load(Ordering::Relaxed));

        // Nothing erased yet: once is enough.
        flag.store(false, Ordering::Relaxed);
        state.flash_event = None;
        state.flash_stop_armed = false;
        let _ = state.update(Message::StopFlash);
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn an_update_without_a_final_reply_is_not_an_error() {
        let mut state = test_state();
        state.flashing = true;
        let _ = state.update(Message::FlashDone(Ok(None)));
        assert!(!state.flashing && state.flash_error.is_none() && state.flash_done);
    }

    #[test]
    fn setpoint_changed_updates_input() {
        let mut state = test_state();
        let _ = state.update(Message::SetpointChanged("5.123".to_string()));
        assert_eq!(state.setpoint_input, "5.123");
    }

    #[test]
    fn set_mode_changes_mode_and_setpoint() {
        let mut state = test_state();
        let _ = state.update(Message::SetMode(ModeKind::CV));
        assert_eq!(state.settings.last_mode, ModeKind::CV);
        // Should format the default CV setpoint
        let expected = format!("{:.3}", state.settings.defaults.cv_volts);
        assert_eq!(state.setpoint_input, expected);
    }

    #[test]
    fn toggle_graph_traces() {
        let mut state = test_state();
        let before = state.settings.graph.show_voltage;
        let _ = state.update(Message::ToggleGraphVoltage);
        assert_ne!(state.settings.graph.show_voltage, before);
    }

    #[test]
    fn change_theme() {
        let mut state = test_state();
        let _ = state.update(Message::ChangeTheme(AppTheme::Light));
        assert_eq!(state.settings.theme, AppTheme::Light);
        let _ = state.update(Message::ChangeTheme(AppTheme::Dark));
        assert_eq!(state.settings.theme, AppTheme::Dark);
    }

    #[test]
    fn window_resized_updates_settings() {
        let mut state = test_state();
        let _ = state.update(Message::WindowResized(1024.0, 768.0));
        assert_eq!(state.settings.window_width, 1024.0);
        assert_eq!(state.settings.window_height, 768.0);
    }

    #[test]
    fn clear_samples_empties_deque() {
        let mut state = test_state();
        state.samples.push_back(Sample {
            when: Local::now(),
            voltage: 12.0,
            current: 1.0,
            power: 12.0,
            resistance: 12.0,
            temperature: 25.0,
            runtime_s: 0,
            mode: "CC".into(),
            load_on: true,
        });
        assert!(!state.samples.is_empty());
        let _ = state.update(Message::ClearSamples);
        assert!(state.samples.is_empty());
    }

    fn sample_at(when: DateTime<Local>) -> Sample {
        Sample {
            when,
            voltage: 12.0,
            current: 1.0,
            power: 12.0,
            resistance: 12.0,
            temperature: 25.0,
            runtime_s: 0,
            mode: "CC".into(),
            load_on: true,
        }
    }

    /// Fill the buffer with `n` samples ending now, one second apart.
    fn fill(state: &mut AppState, n: usize) {
        let now = Local::now();
        for i in 0..n {
            state
                .samples
                .push_back(sample_at(now - chrono::Duration::seconds((n - i) as i64)));
        }
    }

    #[test]
    fn toggle_time_mode_never_touches_the_buffer() {
        let mut state = test_state();
        fill(&mut state, 500);
        let before = state.samples.len();
        let first = state.samples.front().unwrap().when;

        // Toggle back and forth mid-"run".
        for _ in 0..4 {
            let _ = state.update(Message::ToggleGraphTimeMode);
            assert_eq!(state.samples.len(), before);
            assert_eq!(state.samples.front().unwrap().when, first);
            // And it must not smuggle in a clear epoch either.
            assert!(state.graph_start_time.is_none());
        }
    }

    #[test]
    fn changing_the_window_never_touches_the_buffer() {
        let mut state = test_state();
        fill(&mut state, 500);
        let before = state.samples.len();

        state.graph_time_input = "600".to_string();
        let _ = state.update(Message::ApplyGraphTimeWindow);
        assert_eq!(state.samples.len(), before);
        assert!(state.graph_start_time.is_none());
    }

    #[test]
    fn pausing_stops_the_graph_until_collecting_resumes() {
        let mut state = test_state();
        fill(&mut state, 10);

        let _ = state.update(Message::ToggleLogging);
        let paused_at = state.paused_at.expect("the graph stands still");
        let _ = state.update(Message::Tick);
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, 1.0, true))));
        assert_eq!(state.paused_at, Some(paused_at));
        assert_eq!(state.samples.len(), 10);

        let _ = state.update(Message::ToggleLogging);
        assert!(state.paused_at.is_none());
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, 1.0, true))));
        assert_eq!(state.samples.len(), 11);
    }

    /// Clear affects the graph's view only — the buffer behind CSV export is
    /// untouched, so an export after a clear still contains the whole run.
    #[test]
    fn clear_graph_hides_data_but_keeps_it_exportable() {
        let mut state = test_state();
        fill(&mut state, 500);
        let before = state.samples.len();

        let _ = state.update(Message::ClearGraph);
        assert!(state.graph_start_time.is_some());
        assert_eq!(state.samples.len(), before);
    }

    /// Clearing the buffer must also drop the view epoch, so no stale cutoff
    /// outlives the data it referred to.
    #[test]
    fn clearing_samples_resets_the_graph_epoch() {
        let mut state = test_state();
        fill(&mut state, 10);
        let _ = state.update(Message::ClearGraph);
        assert!(state.graph_start_time.is_some());

        let _ = state.update(Message::ClearSamples);
        assert!(state.graph_start_time.is_none());

        let _ = state.update(Message::ClearGraph);
        let _ = state.update(Message::CapRecordClear);
        assert!(state.graph_start_time.is_none());
    }

    #[test]
    fn window_is_clamped_to_retention() {
        let mut state = test_state();
        state.settings.graph.history_retention_s = 600;

        // The old code clamped to 86400 regardless of how much was buffered.
        state.graph_time_input = "86400".to_string();
        let _ = state.update(Message::ApplyGraphTimeWindow);
        assert_eq!(state.settings.graph.time_window_s, 600);
        assert_eq!(state.graph_time_input, "600");

        state.graph_time_input = "1".to_string();
        let _ = state.update(Message::ApplyGraphTimeWindow);
        assert_eq!(state.settings.graph.time_window_s, 5);
    }

    #[test]
    fn shrinking_retention_pulls_the_window_in_with_it() {
        let mut state = test_state();
        state.settings.graph.time_window_s = 3600;

        state.graph_retention_input = "300".to_string();
        let _ = state.update(Message::ApplyGraphRetention);
        assert_eq!(state.settings.graph.history_retention_s, 300);
        assert_eq!(state.settings.graph.time_window_s, 300);
        assert_eq!(state.graph_time_input, "300");
    }

    #[test]
    fn trim_drops_only_samples_past_retention() {
        let mut state = test_state();
        state.settings.graph.history_retention_s = 60;
        let now = Local::now();
        // One well inside retention, one well outside it.
        state.samples.push_back(sample_at(now - chrono::Duration::seconds(600)));
        state.samples.push_back(sample_at(now - chrono::Duration::seconds(10)));

        state.trim_samples(now);
        assert_eq!(state.samples.len(), 1);
        assert!((now - state.samples.front().unwrap().when).num_seconds() < 60);
    }

    #[test]
    fn buffer_capacity_follows_poll_rate_and_retention() {
        // 1 h at 5 Hz — the old fixed 7200 cap held only ~24 min of this.
        assert_eq!(settings::sample_capacity(200, 3600), 18_000);
        // Slow poll, short retention: floored so the graph still has data.
        assert_eq!(settings::sample_capacity(2000, 60), settings::MIN_BUFFERED_SAMPLES);
        // A poll slower than 1 s must not truncate to a zero sample rate.
        assert_eq!(settings::sample_capacity(2000, 86_400), 43_200);
        // Very fast poll, long retention: capped for memory.
        assert_eq!(settings::sample_capacity(50, 86_400), settings::MAX_BUFFERED_SAMPLES);
    }

    /// The 24 h default exists for long CAP runs (car battery discharge), so the
    /// memory backstop must not quietly cut it short at the default poll rate.
    #[test]
    fn default_retention_is_reachable_at_the_default_poll_rate() {
        let s = Settings::default();
        assert_eq!(s.graph.history_retention_s, 86_400);

        let cap = settings::sample_capacity(s.poll_interval_ms, s.graph.history_retention_s);
        let held_s = cap as u64 * s.poll_interval_ms / 1000;
        assert_eq!(held_s, 86_400, "backstop truncates the default retention");
        assert!(cap < settings::MAX_BUFFERED_SAMPLES);
    }

    /// Guards the memory budget behind `MAX_BUFFERED_SAMPLES`: at 64 bytes a
    /// sample the full buffer is ~32 MB.  Adding an owned `String` here would
    /// silently multiply that, which is why `mode` is an `Arc<str>`.
    #[test]
    fn sample_stays_small() {
        assert!(
            std::mem::size_of::<Sample>() <= 64,
            "Sample grew to {} bytes",
            std::mem::size_of::<Sample>()
        );
    }

    /// The CAP discharge current is the one CAP parameter the protocol can
    /// write, so the input must normalise and clamp to the device's range.
    #[test]
    fn cap_current_is_normalised_and_never_replaced_on_apply() {
        let mut state = test_state();
        state.settings.cap.current_input = "2.5".to_string();
        let _ = state.update(Message::ApplyCapCurrent);
        assert_eq!(state.settings.cap.current_input, "2.500");
        for bad in ["99", "-3", "nan"] {
            state.settings.cap.current_input = bad.to_string();
            let _ = state.update(Message::ApplyCapCurrent);
            assert_eq!(state.settings.cap.current_input, bad);
        }
    }

    #[test]
    fn cap_load_stays_off_without_a_valid_current() {
        let mut state = test_state();
        state.settings.last_mode = ModeKind::CAP;
        for bad in ["", "abc", "99", "-1", "nan"] {
            state.settings.cap.current_input = bad.to_string();
            assert!(!state.load_parameter_valid(), "{bad:?}");
            assert_eq!(state.load_on_frames(), None, "{bad:?}");
        }
        state.settings.cap.current_input = "2.5".to_string();
        assert!(state.load_parameter_valid());
        assert_eq!(
            state.load_on_frames().unwrap(),
            vec![
                build_mode_cmd(Mode::CAP),
                build_set_cap_current_cmd(2.5).unwrap(),
                CMD_LOAD_ON.to_vec(),
            ]
        );
    }

    #[test]
    fn load_on_never_goes_out_without_its_setpoint() {
        let mut state = test_state();
        state.settings.last_mode = ModeKind::CC;
        // Refused, not clamped: 100 may be left over from CR.
        for bad in ["", "abc", "nan", "100", "-1"] {
            state.setpoint_input = bad.to_string();
            assert_eq!(state.load_on_frames(), None, "{bad:?}");
        }
        state.setpoint_input = "1.0".to_string();
        assert_eq!(
            state.load_on_frames().unwrap()[1],
            build_set_setpoint_cmd(Mode::CC, 1.0).unwrap()
        );
    }

    fn status(mode: Mode, setpoint: f32, load_on: bool) -> Status {
        let setpoint_in_packet = mode.setpoint_range().is_some();
        Status { mode_byte: mode as u8, setpoint, load_on, setpoint_in_packet, ..Default::default() }
    }

    /// Connected, with the GUI set to 100 Ω in CR.
    fn just_connected() -> AppState {
        let mut state = test_state();
        state.settings.last_mode = ModeKind::CR;
        state.settings.defaults.cr_ohms = 100.0;
        state.sync_after_connect = true;
        state
    }

    #[test]
    fn connecting_to_a_running_device_sends_nothing() {
        let mut state = just_connected();
        assert_eq!(state.sync_mode(&status(Mode::CC, 1.0, true)), ModeSync::Done);
        assert_eq!(state.settings.last_mode, ModeKind::CC);
        assert_eq!(state.setpoint_input, "1.000");
        // The user's CR setting survives.
        assert_eq!(state.settings.defaults.cr_ohms, 100.0);

        // Same mode, other value: the running setpoint stays too.
        let mut state = just_connected();
        assert_eq!(state.sync_mode(&status(Mode::CR, 20.0, true)), ModeSync::Done);
        assert_eq!(state.setpoint_input, "20.0");
    }

    #[test]
    fn a_status_while_connecting_keeps_the_saved_mode() {
        let mut state = just_connected();
        state.sync_after_connect = false;
        state.connecting = true;
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, 1.0, false))));
        assert_eq!(state.settings.last_mode, ModeKind::CR);
    }

    #[test]
    fn connecting_to_an_idle_device_sends_the_setpoint_after_the_mode() {
        let mut state = just_connected();
        let idle = status(Mode::CC, 1.0, false);
        assert_eq!(state.sync_mode(&idle), ModeSync::Switch(ModeKind::CR));
        state.pending_mode_switch = Some((ModeKind::CR, std::time::Instant::now()));
        // Not confirmed yet: the 100 must not reach CC.
        assert_eq!(state.sync_mode(&idle), ModeSync::Done);
        assert_eq!(
            state.sync_mode(&status(Mode::CR, 5.0, false)),
            ModeSync::Send(build_set_setpoint_cmd(Mode::CR, 100.0).unwrap())
        );
        assert!(state.pending_mode_switch.is_none());
    }

    #[test]
    fn a_mode_switch_ends_when_the_load_is_on() {
        for (mode, setpoint, input) in [(Mode::CC, 1.0, "1.000"), (Mode::CR, 5.0, "5.0")] {
            let mut state = just_connected();
            state.sync_after_connect = false;
            state.pending_mode_switch = Some((ModeKind::CR, std::time::Instant::now()));
            assert_eq!(state.sync_mode(&status(mode, setpoint, true)), ModeSync::Done);
            assert!(state.pending_mode_switch.is_none());
            assert_eq!(state.setpoint_input, input);
        }
    }

    #[test]
    fn a_front_panel_mode_change_replaces_the_setpoint_input() {
        let mut state = just_connected();
        state.sync_after_connect = false;
        state.setpoint_input = "100.0".to_string();
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(status(Mode::CC, 1.5, false))));
        assert_eq!(state.settings.last_mode, ModeKind::CC);
        assert_eq!(state.setpoint_input, "1.500");
    }

    #[test]
    fn only_a_reported_mode_counts_as_the_devices_mode() {
        let mut state = test_state();
        assert!(!state.device_in_mode(ModeKind::CC));
        state.last_status = Some(status(Mode::CC, 1.0, false));
        assert!(state.device_in_mode(ModeKind::CC));
        assert!(!state.device_in_mode(ModeKind::CR));
        state.pending_mode_switch = Some((ModeKind::CC, std::time::Instant::now()));
        assert!(!state.device_in_mode(ModeKind::CC));
        // A mode the GUI cannot select, e.g. a running Advanced test.
        state.pending_mode_switch = None;
        state.last_status = Some(status(Mode::List, 1.0, true));
        assert!(!state.device_in_mode(ModeKind::CC));
    }

    #[test]
    fn a_front_panel_test_is_named_and_left_alone_on_connect() {
        for mode in [Mode::List, Mode::Scan, Mode::DynamicTest, Mode::AutoTest, Mode::AutoTestReport] {
            for load_on in [false, true] {
                let mut state = just_connected();
                let st = status(mode, 0.0, load_on);
                assert_eq!(state.sync_mode(&st), ModeSync::Done, "{mode}");
                assert_eq!(state.settings.last_mode, ModeKind::CR);
                assert!(front_panel_screen(&st).is_some());
            }
        }
        for mode in [Mode::CC, Mode::CP, Mode::CAP, Mode::DCR] {
            assert_eq!(front_panel_screen(&status(mode, 0.0, false)), None);
        }
        assert_eq!(mode_label(&Status::default()), "---", "not connected");
    }

    #[test]
    fn opening_the_devices_menu_keeps_mode_and_setpoint() {
        let mut state = just_connected();
        state.sync_after_connect = false;
        state.settings.defaults.cc_amps = 1.5;
        let menu = Status { in_menu: true, ..Default::default() };
        assert!(front_panel_screen(&menu).is_some());
        assert_eq!(state.sync_mode(&menu), ModeSync::Done);
        assert_eq!(state.settings.last_mode, ModeKind::CR);
        assert_eq!(state.settings.defaults.cc_amps, 1.5);
        state.last_status = Some(menu);
        assert!(!state.device_in_mode(ModeKind::CC));

        // A warning names the mode, but carries no setpoint either.
        let trip = Status { setpoint_in_packet: false, ..status(Mode::CC, 0.0, false) };
        assert_eq!(state.sync_mode(&trip), ModeSync::Done);
        assert_eq!(state.settings.last_mode, ModeKind::CC);
        assert_eq!(state.settings.defaults.cc_amps, 1.5);
    }

    #[test]
    fn a_failed_reconnect_is_tried_again() {
        let mut state = test_state();
        state.settings.last_device_id = Some("known".into());
        // The first connection was refused: nothing to go back to.
        state.connecting = true;
        let _ = state.update(Message::ConnectFailed("x".into()));
        assert!(!state.connecting && !state.reconnect_scanning);

        let _ = state.reconnect();
        assert!(state.reconnect_pending && state.reconnect_scanning);
        // Not found, and found but the connection failed: both go on looking.
        let _ = state.update(Message::ReconnectNotFound);
        assert!(state.reconnect_scanning);
        state.reconnect_scanning = false;
        state.connecting = true;
        let _ = state.update(Message::ConnectFailed("x".into()));
        assert!(!state.connecting && state.reconnect_scanning);

        // Until the user disconnects.
        let _ = state.update(Message::Disconnect);
        let _ = state.update(Message::ReconnectNotFound);
        assert!(!state.reconnect_scanning);
    }

    #[test]
    fn a_known_device_that_is_off_is_waited_for() {
        let mut state = test_state();
        let _ = state.update(Message::ScanResult(vec![]));
        assert!(!state.reconnect_pending, "no known device");
        state.settings.last_device_id = Some("known".into());
        state.settings.auto_connect = false;
        let _ = state.update(Message::ScanResult(vec![]));
        assert!(!state.reconnect_pending, "auto-connect is off");
        state.settings.auto_connect = true;
        let _ = state.update(Message::ScanResult(vec![]));
        assert!(state.reconnect_scanning);
    }

    #[test]
    fn closing_an_old_link_does_not_touch_a_new_connection() {
        let mut state = test_state();
        state.connecting = true;
        state.last_status = Some(status(Mode::CC, 1.0, false));
        let _ = state.update(Message::Disconnected);
        let _ = state.update(Message::LinkLost(0));
        assert!(state.connecting && state.last_status.is_some() && !state.reconnect_pending);
    }

    /// Draws every screen in every language to PNG files, to look for text that is cut off or
    /// does not fit. Run it alone, because the language is global:
    /// `EL15_SCREENS=<dir> cargo test -p el15-app render_screens -- --ignored`
    /// `EL15_LANG=ru` draws only one language.
    #[test]
    #[ignore = "writes images for a person to look at"]
    fn render_screens() {
        let dir = std::path::PathBuf::from(std::env::var("EL15_SCREENS").expect("EL15_SCREENS"));
        let min = Size::new(800.0, 600.0);
        let normal = Size::new(900.0, 700.0);
        let reading = |mode, load_on| Status {
            voltage: 12.3456,
            current: 1.23456,
            power: 15.24138,
            temperature: 28.05,
            capacity_ah: 1.2345,
            energy_wh: 12.345,
            dcr_mohm: 173.1,
            dcr_i1: 0.025,
            dcr_i2: 1.0,
            runtime_s: 3725,
            ready: true,
            ..status(mode, 1.0, load_on)
        };
        let in_mode = |mode: ModeKind, load_on| {
            let mut s = test_state();
            s.settings.last_mode = mode;
            s.setpoint_input = format_setpoint(mode, &s.settings.defaults);
            s.last_status = Some(reading(mode.to_proto(), load_on));
            s.firmware_version = Some("HW:2.0 SW:1.7".into());
            s
        };
        let on_screen = |st: Status| {
            let mut s = in_mode(ModeKind::CC, false);
            s.last_status = Some(st);
            s
        };
        let only = std::env::var("EL15_LANG").ok();
        for (lang, ..) in i18n::LANGUAGES.iter().filter(|(l, ..)| only.as_deref().is_none_or(|o| o == *l)) {
            i18n::set_language(lang);
            let mut screens = vec![
                ("cc", normal, in_mode(ModeKind::CC, false)),
                ("cr_min", min, in_mode(ModeKind::CR, true)),
                ("cap_min", min, in_mode(ModeKind::CAP, false)),
                ("dcr_min", min, in_mode(ModeKind::DCR, false)),
                ("list_min", min, on_screen(reading(Mode::List, true))),
                ("report_min", min, on_screen(reading(Mode::AutoTestReport, false))),
                ("menu_min", min, on_screen(Status { in_menu: true, ..Default::default() })),
            ];
            let mut s = in_mode(ModeKind::CC, true);
            s.reconnect_pending = true;
            let now = Local::now();
            s.samples = (0..600_u32)
                .map(|i| {
                    let x = f64::from(i) / 40.0;
                    let when = now - chrono::Duration::milliseconds(i64::from(600 - i) * 100);
                    let (voltage, current) = (12.0 + 0.2 * x.sin() as f32, 1.2 + 0.3 * x.cos() as f32);
                    Sample { voltage, current, power: voltage * current, ..sample_at(when) }
                })
                .collect();
            screens.push(("lost_min", min, s));
            let mut s = in_mode(ModeKind::CC, true);
            s.show_confirm = true;
            screens.push(("confirm_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.show_settings = true;
            screens.push(("settings_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.show_settings = true;
            s.new_version = Some(semver::Version::new(0, 12, 34));
            screens.push(("settings_update_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.show_settings = true;
            s.update_check = UpdateCheck::Failed;
            s.scpi_error = Some("Address already in use (os error 48)".into());
            screens.push(("settings_offline_min", min, s));
            for (name, size, mode) in [
                ("update", normal, Mode::CC),
                ("update_report_min", min, Mode::AutoTestReport),
            ] {
                let mut s = on_screen(reading(mode, true));
                s.new_version = Some(semver::Version::new(0, 12, 34));
                screens.push((name, size, s));
            }
            let mut s = in_mode(ModeKind::CC, false);
            s.show_flash_page = true;
            screens.push(("flash_empty_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.show_flash_page = true;
            s.usb_state = dfu_device(0x14);
            s.flash_file = Some(("atk_el15_v1.7.atk".into(), Ok(firmware())));
            s.flashing = true;
            s.flash_stop_armed = true;
            s.flash_progress = 0.4;
            screens.push(("flash_stop_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.show_flash_page = true;
            s.flashing = true;
            s.flash_close_armed = true;
            screens.push(("flash_close_min", min, s));
            let mut s = in_mode(ModeKind::CC, false);
            s.usb_state = dfu_device(0x14);
            s.flash_file = Some(("atk_el15_v1.7.atk".into(), Ok(firmware())));
            s.flash_confirm = true;
            screens.push(("flash_confirm_min", min, s));

            for (name, size, state) in &mut screens {
                (state.settings.window_width, state.settings.window_height) = (size.width, size.height);
                let settings = iced::Settings {
                    default_font: Font { family: Family::SansSerif, ..Font::DEFAULT },
                    ..Default::default()
                };
                let mut ui = iced_test::Simulator::with_size(settings, *size, state.view());
                let image = ui.snapshot(&Theme::Dark).unwrap();
                image.matches_image(dir.join(format!("{name}-{lang}.png"))).unwrap();
            }
        }
    }

    #[test]
    fn applying_text_that_is_not_a_setpoint_changes_nothing() {
        let mut state = test_state();
        state.settings.last_mode = ModeKind::CR;
        state.settings.defaults.cr_ohms = 100.0;
        for bad in ["abc", "", "0", "9999"] {
            state.setpoint_input = bad.to_string();
            let _ = state.update(Message::ApplySetpoint);
            let _ = state.update(Message::ConfirmApply);
            assert_eq!(state.settings.defaults.cr_ohms, 100.0, "{bad:?}");
        }
    }

    #[test]
    fn cap_current_apply_ignores_unparseable_input() {
        let mut state = test_state();
        state.settings.cap.current_input = "abc".to_string();
        let _ = state.update(Message::ApplyCapCurrent);
        // Left untouched rather than silently coerced to 0 A.
        assert_eq!(state.settings.cap.current_input, "abc");
    }

    /// The device only reports this value when asked; it is never in a status
    /// packet, so the readback has to come from the dedicated event.
    #[test]
    fn cap_current_event_updates_the_readback() {
        let mut state = test_state();
        assert!(state.device_cap_current.is_none());
        let _ = state.update(Message::DeviceEvent(DeviceEvent::CapCurrent(5.000001)));
        assert_eq!(state.device_cap_current, Some(5.000001));
    }

    #[test]
    fn cap_current_follows_the_knob_but_not_over_typed_text() {
        let mut state = test_state();
        state.settings.cap.current_input = "1.000".into();
        let report = |s: &mut AppState, a| drop(s.update(Message::DeviceEvent(DeviceEvent::CapCurrent(a))));

        // The first answer of a connection is what the device is set to.
        report(&mut state, 5.000001);
        assert_eq!(state.settings.cap.current_input, "5.000");
        report(&mut state, 5.1);
        assert_eq!(state.settings.cap.current_input, "5.100");

        let _ = state.update(Message::CapCurrentChanged("2.5".into()));
        report(&mut state, 5.1);
        report(&mut state, 5.2);
        assert_eq!(state.settings.cap.current_input, "2.5");

        // After "Set" an answer from before it does not bring the old value back.
        let _ = state.update(Message::ApplyCapCurrent);
        report(&mut state, 5.2);
        assert_eq!(state.settings.cap.current_input, "2.500");
        report(&mut state, 2.5);
        report(&mut state, 2.6);
        assert_eq!(state.settings.cap.current_input, "2.600");
    }

    #[test]
    fn cap_current_is_read_only_in_cap_mode() {
        let mut state = test_state();
        state.settings.last_mode = ModeKind::CAP;
        state.last_status = Some(status(Mode::CC, 1.0, false));
        assert!(!state.cap_current_due());
        state.last_status = Some(status(Mode::CAP, 0.0, true));
        assert!(state.cap_current_due());
        state.cap_current_asked = Some(std::time::Instant::now());
        assert!(!state.cap_current_due());
    }

    /// Regression guard for the original bug: the cutoff voltage is a local
    /// note only, so changing it must not produce any device traffic.
    #[test]
    fn cap_cutoff_is_local_only() {
        let mut state = test_state();
        let _ = state.update(Message::CapCutoffChanged("2.8".to_string()));
        assert_eq!(state.settings.cap.cutoff_input, "2.8");
        // No device is connected in tests; the point is that no send path
        // exists for it at all — `stored_setpoint` also refuses CAP.
        assert!(stored_setpoint(&state.settings, ModeKind::CAP).is_none());
    }

    /// A burst must stay paused for at least as long as it takes to drain,
    /// otherwise a poll lands in the middle of it and becomes the very
    /// back-to-back write the inter-command gap exists to avoid.
    #[test]
    fn poll_pause_covers_the_whole_burst_but_not_much_more() {
        let mut state = test_state();
        for frames in 1..=4_usize {
            state.pause_polls_for(frames);
            assert!(state.polls_paused());
            let left = state.pause_polls_until.unwrap() - std::time::Instant::now();
            assert!(left >= INTER_COMMAND_GAP * (frames as u32 - 1), "{frames} frames: {left:?}");
            // At any poll rate: the watchdog takes 5 s of silence for a lost link.
            assert!(left < Duration::from_secs(1), "{frames} frames: {left:?}");
        }
    }

    /// Regression guard for the multiple-clicks bug: in CAP mode the load-on
    /// burst used to carry a stale `0x04` setpoint that the device ignores,
    /// which cost the load command its slot in the burst.
    #[test]
    fn cap_load_on_burst_uses_the_cap_opcode_not_the_setpoint() {
        let settings = Settings::default();
        // What the old code would have sent for CAP: a setpoint from the text
        // input. `stored_setpoint` already refuses CAP — the bug was that
        // ToggleLoad bypassed it by parsing `setpoint_input` directly.
        assert!(stored_setpoint(&settings, ModeKind::CAP).is_none());
        assert!(stored_setpoint(&settings, ModeKind::DCR).is_none());

        // The CAP parameter frame must be the 0x05 opcode, not 0x04.
        let cap_frame = build_set_cap_current_cmd(5.0).unwrap();
        assert_eq!(cap_frame[3], 0x05);
        let setpoint_frame = build_set_setpoint_cmd(Mode::CC, 5.0).unwrap();
        assert_eq!(setpoint_frame[3], 0x04);
        assert_ne!(cap_frame, setpoint_frame);
    }

    /// DCR's test currents and timer have no BLE command, so nothing in the
    /// DCR path may send a parameter frame. `stored_setpoint` refusing DCR is
    /// what `ToggleLoad` now relies on; the panel itself is read-only.
    #[test]
    fn dcr_params_are_never_sent() {
        let mut state = test_state();
        let _ = state.update(Message::DcrI1Changed("50".to_string()));
        let _ = state.update(Message::DcrI2Changed("500".to_string()));
        let _ = state.update(Message::DcrTimerChanged("3".to_string()));

        // Retained as local notes...
        assert_eq!(state.settings.dcr.i1_input, "50");
        assert_eq!(state.settings.dcr.i2_input, "500");
        assert_eq!(state.settings.dcr.timer_input, "3");
        // ...but there is no send path for them.
        assert!(stored_setpoint(&state.settings, ModeKind::DCR).is_none());
    }

    #[test]
    fn duration_labels_are_compact() {
        assert_eq!(fmt_duration_short(0), "0s");
        assert_eq!(fmt_duration_short(45), "45s");
        assert_eq!(fmt_duration_short(754), "12m34s");
        assert_eq!(fmt_duration_short(7_500), "2h05m");
    }

    #[test]
    fn graph_layout_cycle() {
        let mut state = test_state();
        let _ = state.update(Message::SetGraphLayout(GraphLayout::SplitVertical));
        assert_eq!(state.settings.graph.layout, GraphLayout::SplitVertical);
        let _ = state.update(Message::SetGraphLayout(GraphLayout::SplitHorizontal));
        assert_eq!(state.settings.graph.layout, GraphLayout::SplitHorizontal);
    }

    #[test]
    fn setpoints_outside_the_range_are_refused() {
        for (mode, input, valid) in [
            (ModeKind::CC, "15.0", false),
            (ModeKind::CC, "12.0", true),
            (ModeKind::CC, "-1.0", false),
            (ModeKind::CC, "0", true),
            (ModeKind::CV, "0.05", false),
            (ModeKind::CV, "0.1", true),
            (ModeKind::CV, "100.0", false),
            (ModeKind::CV, "60.0", true),
        ] {
            assert_eq!(is_setpoint_valid(input, mode), valid, "{mode:?} {input}");
            let v = input.parse().unwrap();
            assert_eq!(setpoint_frame(mode, v).is_some(), valid, "{mode:?} {input}");
        }
    }

    #[test]
    fn pending_mode_switch_blocks_status_override() {
        let mut state = test_state();
        // Simulate user clicking CP while device is in CC.
        let _ = state.update(Message::SetMode(ModeKind::CP));
        assert_eq!(state.settings.last_mode, ModeKind::CP);
        // No device connected, so pending_mode_switch is not set (no BLE send).
        // Simulate with device by manually setting pending.
        state.pending_mode_switch = Some((ModeKind::CP, std::time::Instant::now()));

        // Incoming status packet still reports CC — should be ignored.
        let mut st = Status {
            mode_byte: 0x01, // CC
            ..Default::default()
        };
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(st.clone())));
        // Mode must remain CP (not overridden by status).
        assert_eq!(state.settings.last_mode, ModeKind::CP);
        assert!(state.pending_mode_switch.is_some());

        // Now device confirms CP mode.
        st.mode_byte = 0x19; // CP
        let _ = state.update(Message::DeviceEvent(DeviceEvent::Status(st)));
        // Pending should be cleared.
        assert!(state.pending_mode_switch.is_none());
        assert_eq!(state.settings.last_mode, ModeKind::CP);
    }

    #[test]
    fn pending_mode_switch_timeout_clears() {
        let mut state = test_state();
        // Set pending mode switch with an already-expired timestamp.
        state.pending_mode_switch = Some((
            ModeKind::CP,
            std::time::Instant::now() - Duration::from_secs(11),
        ));
        // Tick should detect the timeout and clear pending.
        let _ = state.update(Message::Tick);
        assert!(state.pending_mode_switch.is_none());
        assert!(!state.last_command_ok);
    }
}

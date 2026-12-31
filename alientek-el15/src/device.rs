//! BLE device discovery + connection layer for the EL15.
//!
//! Filtering: the EL15 advertises a GATT service with UUID
//! `0000fff0-0000-1000-8000-00805f9b34fb` (16-bit short UUID 0xFFF0 in the
//! Bluetooth SIG base). This service contains the writable + notify
//! characteristics used for command/status exchange.
//!
//! On macOS, CoreBluetooth assigns a system-generated peripheral identifier
//! (e.g. `0CC191AC-...`) which is NOT a GATT service UUID. We therefore scan
//! without a service filter on Apple platforms and match by name prefix.
//!
//! Multiple devices on the same bench are distinguished by the
//! `(name, address)` pair surfaced in [`DeviceInfo::display_label`].

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _,
    ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures::StreamExt;
use tokio::sync::{mpsc, Mutex};
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{debug, info};
use uuid::{uuid, Uuid};

use crate::error::{Error, Result};
use crate::protocol::{
    parse_cap_current, parse_status_packet, parse_firmware_version, FirmwareVersion, Status,
    STATUS_HEADER, POLL_PKT, CMD_INIT, CMD_INFO, CMD_GET_VERSION, CMD_GET_CAP_CURRENT, INTER_COMMAND_GAP,
};

const SCAN_DURATION: Duration = Duration::from_secs(5);

/// How long [`Device::connect`] tries before it gives up with [`Error::Timeout`].
///
/// A connection to a device in range takes about a second.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Limit for cancelling a connection attempt that timed out.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Limit for [`Device::disconnect`].
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// GATT service UUID exposed by ALIENTEK EL15 (short UUID 0xFFF0).
/// The writable and notify characteristics live under this service.
pub const SERVICE_UUID: Uuid = uuid!("0000fff0-0000-1000-8000-00805f9b34fb");

/// Friendly name prefixes used as a fallback when advertisement data does not
/// carry the service UUID list (some BT stacks strip 128-bit UUIDs from the
/// passive scan response).
const NAME_PREFIXES: &[&str] = &["EL15", "ATK-PTEL15", "PTEL15", "ALIENTEK"];

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub address: String,
    pub rssi: Option<i16>,
    pub is_el15: bool,
    pub(crate) peripheral: Peripheral,
    /// The adapter that found the device; it reports when the link is lost.
    pub(crate) central: Adapter,
}

impl DeviceInfo {
    /// Display label: `"<name> [<short-id>]"`. Useful when several EL15s are
    /// in range — the suffix disambiguates them in dropdowns and logs.
    pub fn display_label(&self) -> String {
        let short = short_id(&self.id);
        if self.name.is_empty() || self.name == "(unnamed)" {
            format!("EL15 [{short}]")
        } else {
            format!("{} [{short}]", self.name)
        }
    }
}

fn short_id(id: &str) -> String {
    let cleaned: String = id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let suffix: String = cleaned.chars().rev().take(5).collect();
    suffix.chars().rev().collect::<String>().to_uppercase()
}

/// What the notification pump of a connected [`Device`] reports.
#[derive(Debug, Clone)]
pub enum DeviceEvent {
    /// A valid status packet (checked length, header and checksum).
    Status(Status),
    /// The reply to the init handshake.
    FirmwareVersion(FirmwareVersion),
    /// CAP discharge current in Amps, from a `DF 07 03 0A` response.
    ///
    /// Only emitted in reply to [`Device::request_cap_current`]; the device
    /// never reports this value in the periodic status packet.
    CapCurrent(f32),
    /// Every notification, unfiltered, including those that failed to parse.
    RawNotification(Vec<u8>),
    /// The link is gone, whether it was lost or closed. The last event of a connection.
    Disconnected,
}

#[derive(Debug, Clone, Copy)]
pub struct ScanOptions {
    pub duration: Duration,
    /// When true, only devices that match the EL15 service UUID (or a known
    /// EL15 name prefix) are returned.
    pub only_el15: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            duration: SCAN_DURATION,
            only_el15: true,
        }
    }
}

/// Convenience wrapper that always filters to EL15 devices.
pub async fn scan_devices(duration: Option<Duration>) -> Result<Vec<DeviceInfo>> {
    scan_devices_with(ScanOptions {
        duration: duration.unwrap_or(SCAN_DURATION),
        only_el15: true,
    })
    .await
}

/// Scan specifically for a previously-known device by its saved ID string.
///
/// Starts BLE scanning and watches advertisement events. Returns as soon as the
/// target device is seen (early exit), or `None` if the timeout elapses without
/// finding it. This is much faster than a full 5-second scan when the device is
/// nearby.
pub async fn scan_for_device(target_id: &str, timeout: Duration) -> Result<Option<DeviceInfo>> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    let central: Adapter = adapters.into_iter().next().ok_or(Error::NoAdapter)?;

    info!("quick-scan for known device {}", &target_id[..target_id.len().min(12)]);

    let filter = if !cfg!(target_os = "macos") {
        ScanFilter { services: vec![SERVICE_UUID] }
    } else {
        ScanFilter::default()
    };

    let mut events = central.events().await?;
    central.start_scan(filter).await?;

    let target = target_id.to_string();
    let found = tokio::time::timeout(timeout, async {
        while let Some(event) = events.next().await {
            let id = match &event {
                CentralEvent::DeviceDiscovered(id) | CentralEvent::DeviceUpdated(id) => id.clone(),
                _ => continue,
            };
            if id.to_string() != target {
                continue;
            }
            if let Ok(p) = central.peripheral(&id).await {
                let props = p.properties().await.ok().flatten().unwrap_or_default();
                let name = props.local_name.clone().unwrap_or_default();
                let addr = props.address.to_string();
                let _ = central.stop_scan().await;
                return Some(DeviceInfo {
                    id: p.id().to_string(),
                    name: if name.is_empty() { "(unnamed)".into() } else { name },
                    address: addr,
                    rssi: props.rssi,
                    is_el15: true,
                    peripheral: p,
                    central: central.clone(),
                });
            }
        }
        None
    })
    .await;

    // Always stop the scan: whether the device was found, the
    // timeout fired, or the future was cancelled mid-flight.
    let _ = central.stop_scan().await;

    Ok(found.ok().flatten())
}

pub async fn scan_devices_with(opts: ScanOptions) -> Result<Vec<DeviceInfo>> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    let central: Adapter = adapters.into_iter().next().ok_or(Error::NoAdapter)?;

    info!(
        "starting BLE scan ({:?}, only_el15={})",
        opts.duration, opts.only_el15
    );

    let filter = if opts.only_el15 && !cfg!(target_os = "macos") {
        // On macOS/iOS, CoreBluetooth won't discover devices that only expose
        // the service UUID in their GATT table (not in advertisement data).
        // So we always scan unfiltered on Apple platforms and post-filter.
        ScanFilter {
            services: vec![SERVICE_UUID],
        }
    } else {
        ScanFilter::default()
    };
    central.start_scan(filter).await?;

    let result = async {
        tokio::time::sleep(opts.duration).await;
        let mut out = Vec::new();
        for p in central.peripherals().await? {
            let props = p.properties().await?.unwrap_or_default();
            let name = props.local_name.clone().unwrap_or_default();
            let advertises_el15 = props.services.contains(&SERVICE_UUID);
            let name_match = !name.is_empty()
                && NAME_PREFIXES
                    .iter()
                    .any(|pfx| name.to_uppercase().starts_with(&pfx.to_uppercase()));
            let is_el15 = advertises_el15 || name_match;

            if opts.only_el15 && !is_el15 {
                continue;
            }

            let addr = props.address.to_string();
            out.push(DeviceInfo {
                id: p.id().to_string(),
                name: if name.is_empty() {
                    "(unnamed)".into()
                } else {
                    name
                },
                address: addr,
                rssi: props.rssi,
                is_el15,
                peripheral: p,
                central: central.clone(),
            });
        }
        Ok::<_, Error>(out)
    }
    .await;

    let _ = central.stop_scan().await;

    let mut out = result?;
    out.sort_by(|a, b| {
        b.is_el15
            .cmp(&a.is_el15)
            .then_with(|| b.rssi.unwrap_or(i16::MIN).cmp(&a.rssi.unwrap_or(i16::MIN)))
    });
    info!(
        "scan: {} EL15 devices reported",
        out.iter().filter(|d| d.is_el15).count()
    );
    Ok(out)
}

/// The characteristic the device both accepts commands on and notifies from (`FFF1`).
const DATA_CHAR_UUID: Uuid = uuid!("0000fff1-0000-1000-8000-00805f9b34fb");

fn is_writable(c: &Characteristic) -> bool {
    c.properties.contains(CharPropFlags::WRITE)
        || c.properties.contains(CharPropFlags::WRITE_WITHOUT_RESPONSE)
}

fn is_notifying(c: &Characteristic) -> bool {
    c.properties.contains(CharPropFlags::NOTIFY) || c.properties.contains(CharPropFlags::INDICATE)
}

/// Pick the write and notify characteristics, only from the EL15 service.
///
/// The EL15 (HW:2.0 / SW:1.7) exposes `FFF1` (write without response + notify),
/// `FFF2` (read + notify) and `FFF3` (write without response) under `FFF0`. `FFF1`
/// carries both directions and is preferred; another characteristic of the service is
/// used only if `FFF1` lacks the property. A characteristic outside the service is never
/// used: on a peripheral that is not an EL15 that would mean writing EL15 commands to an
/// unrelated characteristic.
fn select_characteristics(
    chars: &std::collections::BTreeSet<Characteristic>,
) -> Result<(Characteristic, Characteristic)> {
    let pick = |wanted: fn(&Characteristic) -> bool| {
        let on_service = || chars.iter().filter(|c| c.service_uuid == SERVICE_UUID && wanted(c));
        on_service()
            .find(|c| c.uuid == DATA_CHAR_UUID)
            .or_else(|| on_service().next())
            .cloned()
    };
    let write = pick(is_writable).ok_or(Error::CharacteristicNotFound("writable on service FFF0"))?;
    let notify = pick(is_notifying).ok_or(Error::CharacteristicNotFound("notify on service FFF0"))?;
    Ok((write, notify))
}

/// Connected EL15 handle.
///
/// Every write goes through [`Device::send`], which keeps [`INTER_COMMAND_GAP`] between
/// consecutive writes, so callers on several tasks can share one `Device` (e.g. in an
/// `Arc`) without their commands being dropped.
pub struct Device {
    peripheral: Peripheral,
    write_char: Characteristic,
    notify_char: Characteristic,
    /// When the last write finished; held across a write so writes never overlap.
    last_write: Mutex<Option<Instant>>,
    poll_gate: PollGate,
}

/// Lets one poll wait at a time.
#[derive(Default)]
struct PollGate(AtomicBool);

/// Reopens the gate when the poll is done, failed or was cancelled.
struct PollGuard<'a>(&'a AtomicBool);

impl PollGate {
    /// `None` when a poll is already waiting.
    fn enter(&self) -> Option<PollGuard<'_>> {
        (!self.0.swap(true, Ordering::AcqRel)).then(|| PollGuard(&self.0))
    }
}

impl Drop for PollGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Run `fut` for at most `limit`, then fail with [`Error::Timeout`] naming `what`.
async fn with_timeout<T>(
    limit: Duration,
    what: &'static str,
    fut: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, fut).await.unwrap_or(Err(Error::Timeout(what)))
}

impl Device {
    /// Connect to an EL15 device.
    ///
    /// On success returns a [`Device`] handle and a stream of [`DeviceEvent`]s.
    /// If any step after `p.connect()` fails, the BLE connection is torn down
    /// before returning the error (best-effort — on cancellation during an
    /// await point the peripheral handle is dropped and the platform layer
    /// typically cleans up).
    ///
    /// Gives up with [`Error::Timeout`] after [`CONNECT_TIMEOUT`]. To reconnect after a
    /// disconnect, scan again: on macOS connecting with the old [`DeviceInfo`] never
    /// completes and ends in that timeout.
    pub async fn connect(info: &DeviceInfo) -> Result<(Self, ReceiverStream<DeviceEvent>)> {
        let p = info.peripheral.clone();
        let mut was_disconnected = true;
        let result = with_timeout(CONNECT_TIMEOUT, "the connection", async {
            was_disconnected = !p.is_connected().await?;
            if was_disconnected {
                p.connect().await?;
            }
            Self::build_device(p.clone(), &info.central).await
        })
        .await;

        if result.is_err() && was_disconnected {
            // Also cancels an attempt still pending in the Bluetooth stack.
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, p.disconnect()).await;
        }
        result
    }

    async fn build_device(
        p: Peripheral,
        central: &Adapter,
    ) -> Result<(Self, ReceiverStream<DeviceEvent>)> {
        // The notification stream does not end when the link is lost, so watch for that
        // separately. If it is lost before this, the next step fails.
        let mut central_events = central.events().await?;
        let id = p.id();
        p.discover_services().await?;

        let (write_char, notify_char) = select_characteristics(&p.characteristics())?;
        debug!(
            "EL15 characteristics: write {}, notify {}",
            write_char.uuid, notify_char.uuid
        );

        p.subscribe(&notify_char).await?;

        // Subscribe to the notification stream *before* spawning the pump task.
        // btleplug uses a broadcast channel internally; subscribing here ensures
        // no notifications (e.g. the DF FF FF init response) are missed due to
        // the race between tokio::spawn scheduling and init_handshake().
        let notif_stream = p.notifications().await?;

        let (tx, rx) = mpsc::channel::<DeviceEvent>(64);
        tokio::spawn(async move {
            let mut stream = notif_stream;
            loop {
                let notif = tokio::select! {
                    notif = stream.next() => notif,
                    event = central_events.next() => match event {
                        Some(CentralEvent::DeviceDisconnected(lost)) if lost == id => None,
                        Some(_) => continue,
                        None => None,
                    },
                };
                let Some(notif) = notif else { break };
                let data = notif.value;
                let _ = tx.send(DeviceEvent::RawNotification(data.clone())).await;
                if data.starts_with(&STATUS_HEADER) {
                    match parse_status_packet(&data) {
                        Ok(status) => {
                            let _ = tx.send(DeviceEvent::Status(status)).await;
                        }
                        // Corrupted or truncated: never report it as a measurement.
                        Err(e) => debug!("dropped status notification: {e}"),
                    }
                } else if let Some(ver) = parse_firmware_version(&data) {
                    let _ = tx.send(DeviceEvent::FirmwareVersion(ver)).await;
                } else if let Some(amps) = parse_cap_current(&data) {
                    let _ = tx.send(DeviceEvent::CapCurrent(amps)).await;
                }
            }
            let _ = tx.send(DeviceEvent::Disconnected).await;
        });

        Ok((
            Self {
                peripheral: p,
                write_char,
                notify_char,
                last_write: Mutex::new(None),
                poll_gate: PollGate::default(),
            },
            ReceiverStream::new(rx),
        ))
    }

    /// Write one command frame.
    ///
    /// Waits until [`INTER_COMMAND_GAP`] has passed since the previous write (from any
    /// task), because the device silently drops frames written closer together.
    pub async fn send(&self, payload: &[u8]) -> Result<()> {
        let mut last_write = self.last_write.lock().await;
        if let Some(at) = *last_write {
            tokio::time::sleep_until(at + INTER_COMMAND_GAP).await;
        }
        let result = self.write_now(payload).await;
        *last_write = Some(Instant::now());
        result
    }

    async fn write_now(&self, payload: &[u8]) -> Result<()> {
        let kind = if self
            .write_char
            .properties
            .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE)
        {
            WriteType::WithoutResponse
        } else {
            WriteType::WithResponse
        };
        self.peripheral
            .write(&self.write_char, payload, kind)
            .await?;
        Ok(())
    }

    /// Send several commands in order, [`INTER_COMMAND_GAP`] apart, stopping at the
    /// first error.
    pub async fn send_sequence(&self, frames: &[Vec<u8>]) -> Result<()> {
        for frame in frames {
            self.send(frame).await?;
        }
        Ok(())
    }

    /// Ask for a status packet; it arrives as [`DeviceEvent::Status`].
    ///
    /// Returns at once if another poll is still waiting to be written, because that
    /// one's reply serves both. Polling faster than [`INTER_COMMAND_GAP`] therefore
    /// never builds a queue that commands such as load off would have to wait behind.
    pub async fn poll(&self) -> Result<()> {
        let Some(_guard) = self.poll_gate.enter() else {
            return Ok(());
        };
        self.send(&POLL_PKT).await
    }

    /// Ask the device for its CAP discharge current.
    ///
    /// The answer arrives asynchronously as [`DeviceEvent::CapCurrent`]. This
    /// is the only way to observe the value — CAP status packets carry the
    /// measured capacity in the field that holds the setpoint in other modes.
    pub async fn request_cap_current(&self) -> Result<()> {
        self.send(&CMD_GET_CAP_CURRENT).await
    }

    /// Send the init handshake, info and version requests to wake up the device's
    /// full status reporting (temperature, setpoint, etc.).
    ///
    /// The three frames go out [`INTER_COMMAND_GAP`] apart, like every write.
    pub async fn init_handshake(&self) -> Result<()> {
        self.send(&CMD_INIT).await?;
        self.send(&CMD_INFO).await?;
        self.send(&CMD_GET_VERSION).await?;
        Ok(())
    }

    pub fn write_char_uuid(&self) -> Uuid {
        self.write_char.uuid
    }

    pub fn notify_char_uuid(&self) -> Uuid {
        self.notify_char.uuid
    }

    /// Close the link. Does nothing if it is already gone.
    ///
    /// Dropping the `Device` does **not** close it: the EL15 then stays connected, does not
    /// advertise, and no scan finds it until the program ends. So call this also after an
    /// error, before scanning again.
    pub async fn disconnect(&self) -> Result<()> {
        with_timeout(DISCONNECT_TIMEOUT, "the disconnect", async {
            let unsubscribe = self.peripheral.unsubscribe(&self.notify_char);
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, unsubscribe).await;
            Ok(self.peripheral.disconnect().await?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn ch(service: u16, uuid: u16, properties: CharPropFlags) -> Characteristic {
        let full = |short: u16| {
            Uuid::from_u128(((short as u128) << 96) | 0x0000_0000_0000_1000_8000_0080_5f9b_34fb)
        };
        Characteristic {
            uuid: full(uuid),
            service_uuid: full(service),
            properties,
            descriptors: BTreeSet::new(),
        }
    }

    /// The layout the real device (HW:2.0 / SW:1.7) reports.
    fn el15_layout() -> BTreeSet<Characteristic> {
        [
            ch(0xFFF0, 0xFFF1, CharPropFlags::WRITE_WITHOUT_RESPONSE | CharPropFlags::NOTIFY),
            ch(0xFFF0, 0xFFF2, CharPropFlags::READ | CharPropFlags::NOTIFY),
            ch(0xFFF0, 0xFFF3, CharPropFlags::WRITE_WITHOUT_RESPONSE),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn only_one_poll_waits_at_a_time() {
        let gate = PollGate::default();
        let first = gate.enter();
        assert!(first.is_some());
        assert!(gate.enter().is_none(), "a second poll must not queue");
        // Done, failed or cancelled: dropping the guard lets the next poll in.
        drop(first);
        assert!(gate.enter().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_never_completes_times_out() {
        let r = with_timeout(CONNECT_TIMEOUT, "the connection", std::future::pending::<Result<()>>()).await;
        assert!(matches!(r, Err(Error::Timeout("the connection"))));
        assert_eq!(with_timeout(CONNECT_TIMEOUT, "x", async { Ok(1) }).await.unwrap(), 1);
    }

    #[test]
    fn uuid_helper_matches_constants() {
        assert_eq!(ch(0xFFF0, 0xFFF1, CharPropFlags::NOTIFY).service_uuid, SERVICE_UUID);
        assert_eq!(ch(0xFFF0, 0xFFF1, CharPropFlags::NOTIFY).uuid, DATA_CHAR_UUID);
    }

    #[test]
    fn real_device_uses_fff1_both_ways() {
        let (w, n) = select_characteristics(&el15_layout()).unwrap();
        assert_eq!(w.uuid, DATA_CHAR_UUID);
        assert_eq!(n.uuid, DATA_CHAR_UUID);
    }

    #[test]
    fn falls_back_within_the_service_only() {
        // FFF1 without notify: notify comes from FFF2, still on FFF0.
        let mut chars = el15_layout();
        chars.retain(|c| c.uuid != DATA_CHAR_UUID);
        chars.insert(ch(0xFFF0, 0xFFF1, CharPropFlags::WRITE_WITHOUT_RESPONSE));
        let (w, n) = select_characteristics(&chars).unwrap();
        assert_eq!(w.uuid, DATA_CHAR_UUID);
        assert_eq!(n.uuid, ch(0xFFF0, 0xFFF2, CharPropFlags::NOTIFY).uuid);
    }

    #[test]
    fn never_uses_another_service() {
        // A peripheral that is not an EL15: writable and notifying, but not on FFF0.
        let chars: BTreeSet<_> = [
            ch(0x180A, 0x2A29, CharPropFlags::READ),
            ch(0xFFE0, 0xFFE1, CharPropFlags::WRITE | CharPropFlags::NOTIFY),
        ]
        .into_iter()
        .collect();
        assert!(matches!(
            select_characteristics(&chars),
            Err(Error::CharacteristicNotFound(_))
        ));
    }
}

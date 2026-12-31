# Changelog

All notable changes to the `alientek-el15` crate. The companion app has its own release notes
on GitHub.

## Unreleased

## 0.1.0

First release under this name. Earlier versions lived in the app repository as `el15-bt`
(up to 0.1.4, following the app's version) and were not published on crates.io.

- Command frames and the checksum: init, info, poll, load on/off, lock, set mode, set setpoint,
  set and read the CAP discharge current.
- Parsers for the status notification, the firmware version and the CAP discharge current.
- Scanning, connecting, and a `Device` handle that sends commands, paced
  `INTER_COMMAND_GAP` apart, and turns notifications into `DeviceEvent`s.

Compared with `el15-bt` 0.1.4:

- Renamed: the crate `el15-bt` is now `alientek-el15` (`use alientek_el15::...`); the tracing
  target is `alientek_el15`.
- It requires only tokio's `macros`, `rt`, `sync` and `time` features; applications bring their own
  runtime (`Device::connect` spawns a task, so it must run inside one).
- Renamed: `EL15Status` is now `Status`, `EL15_SERVICE_UUID` is `SERVICE_UUID`, `HEADER` is
  `STATUS_HEADER`.
- `Status::dcr_mohm` is documented as milliohms. Measured on a cell (173.6 mΩ from the
  voltage drop between the two test currents, 173.15 reported); earlier notes said Ohms.
- `parse_status_packet` returns `Result<Status, ParseError>` and rejects a wrong length,
  header or **checksum**. Before, a corrupted packet came back with `crc_pass: false` but
  `valid: true`, and `Device` emitted it as a measurement. `DeviceEvent::Status` now only
  carries packets that passed; the rest still arrive as `RawNotification`.
- `parse_firmware_version` returns a `FirmwareVersion` (it displays as before,
  `HW:2.0 SW:1.7`) instead of a `String`, and so does `DeviceEvent::FirmwareVersion`.
  It is read with the new `CMD_GET_VERSION` (`0x02`), which `init_handshake` also sends. Before,
  the length and checksum bytes of the init reply were taken for the version, so it always read
  HW 2.0 / SW 1.7.
  It and `parse_cap_current` now check the reply's checksum and exact length.
- `Status` keeps measurements only. Removed: `raw_hex`, `crc_pass`, `valid` (see
  `RawNotification` and `ParseError`), `mode_name`, `setpoint_unit`, `setpoint_decimals` and
  `setpoint_label` (use `Status::mode()`, `Mode::as_str()` / `Display` and
  `Mode::setpoint_info()`). `warning` is an `Option<Warning>` (`Reverse`, `Undervoltage`,
  `Protection(code)`) instead of a `String`; `Display` gives the old `REV` / `UVP` / `PROT x`.
- `runtime_s` is read as an unsigned integer instead of a signed one cast to unsigned.
- Removed: `MODE_NAMES` (its type was not nameable; use `Mode::as_str`) and
  `Device::watch_central_events` (it exposed btleplug's event type).
- `Error` is `#[non_exhaustive]` and keeps only the variants the crate returns:
  `Bluetooth`, `NoAdapter`, `CharacteristicNotFound`, `Timeout`.
- New: `Mode::is_selectable`. The docs of `CMD_LOCK` and `build_mode_cmd` now say that Lock also
  switches the load off, and that a mode change is refused while the load is on.
- New exports: `STATUS_LEN`, `CAP_CURRENT_HEADER`, `FAN_SPEED_MAX`.
- Bluetooth LE is the default feature `ble`; without it the crate needs no Bluetooth stack or
  async runtime and depends only on `thiserror`. `INTER_COMMAND_GAP` moved to `protocol` and
  is available either way.
- `serde` is no longer a default feature.
- Renamed after the device's screens: `Mode::ADV` is `List`, `AdvScan` is `Scan`, `DT` is
  `DynamicTest`, `POWER` is `AutoTest` and `PowerRpt` is `AutoTestReport`. Their labels changed too,
  e.g. from `ADV [L]` to `LIST`.
- The device's menu is no longer reported as CC, CV, CR or CP: `Status::in_menu` is set and
  `Status::mode()` is `None`.
- `setpoint_in_packet` is `false` in the menu, in `Scan` and during a warning, where the packet holds
  zeros. `Scan` used to report a setpoint and temperature of 0.
- New: the opt-in feature `flash` with the module `firmware`, which checks `.atk` files and updates
  the device over USB.
- `Device::send` keeps `INTER_COMMAND_GAP` (120 ms) since the previous write from any task,
  and writes never overlap. Before, only `send_sequence` paced, and `init_handshake` sent its
  two frames back-to-back. Measured on the device: a 3-command burst without pacing lost the
  mode switch 4 times out of 6; paced, 6 out of 6 took effect.
- `Device::poll` returns at once while another poll is waiting to be written, so polling faster
  than `INTER_COMMAND_GAP` cannot delay other commands.
- `Device::connect` fails with `Error::Timeout` after `CONNECT_TIMEOUT` (10 s). Before, it could
  wait forever, e.g. on macOS when reconnecting with the `DeviceInfo` of an earlier connection
  (scan again instead).
- `Device::connect` only uses characteristics of the EL15 service `FFF0`, preferring `FFF1`.
  Before, it fell back to any writable or notifying characteristic of the peripheral.
- `build_set_setpoint_cmd` takes the mode, `build_set_setpoint_cmd(mode, value)`, and refuses
  values outside the new `Mode::setpoint_range()` (CC 0–12 A, CV 0.1–60 V, CR 0.1–7500 Ω,
  CP 0–150 W) and modes without a BLE setpoint. `build_set_cap_current_cmd` refuses values
  outside 0–12 A instead of clamping them. Both return `Result<Vec<u8>, InvalidValue>` and
  refuse NaN and infinity. Before, NaN reached the wire (`clamp` keeps it).
- `DeviceEvent::Disconnected` is now sent when the Bluetooth link is lost, e.g. because the device was
  switched off. Before, it was not sent and only the next command failed.
- `Device::disconnect` takes `&self`, so a `Device` shared in an `Arc` can be closed. Dropping a `Device`
  does not close the link, and a connected EL15 cannot be found by a scan.

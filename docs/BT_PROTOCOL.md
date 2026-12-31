# EL15 Bluetooth LE Protocol

The protocol was reverse-engineered from the Bluetooth traffic of ALIENTEK's official
Android app, **ATK-xTOOL** (HCI captures), and cross-checked against the Python project
[`maj113/DM40GUI`](https://github.com/maj113/DM40GUI). Commands beyond the app's
everyday use (e.g. the CAP discharge current) were found and verified on a real device.

The Rust implementation is the [`alientek-el15`](../alientek-el15/README.md) crate:
[alientek-el15/src/protocol.rs](../alientek-el15/src/protocol.rs).

## Transport

- BLE GATT.
- The EL15 advertises a primary service with UUID (16-bit short `0xFFF0`):

      0000fff0-0000-1000-8000-00805f9b34fb

  This is exported as `alientek_el15::SERVICE_UUID`. On Linux/Windows it is
  used as a BLE scan filter; on macOS CoreBluetooth does not match this UUID
  in passive scan so discovery falls back to device-name prefix matching
  (`EL15`, `ATK-PTEL15`, `ALIENTEK`, etc.).

- The service exposes three characteristics: `FFF1`, `FFF2`, `FFF3`. In
  practice `FFF1` carries both WRITE + NOTIFY properties, so `alientek-el15` uses
  it for bidirectional communication. The DM40GUI Python code takes the same
  approach: discover and use whichever char has WRITE+NOTIFY under the
  `0xFFF0` service.

- **Note on macOS peripheral identifier:** CoreBluetooth assigns each BLE
  peripheral a system-generated UUID (e.g. `0CC191AC-F534-...`) which is NOT
  a GATT service UUID. It is stable per adapter but differs between Macs.

- Status notifications begin with the 4-byte header `0xDF 0x07 0x03 0x08`.

## Checksum

**Every** command and response packet ends with a checksum byte such that:

    sum(all bytes in packet) % 256 == 0

The checksum is computed as `(0 - sum_of_preceding_bytes) & 0xFF`. Without
a valid checksum, the device responds with error code `0x06` in the ACK.

Implementation: `alientek_el15::checksum(data: &[u8]) -> u8`.

## Command pacing (required)

The write characteristic advertises WRITE_WITHOUT_RESPONSE, and `Device::send`
uses it. That has **no flow control**: commands written back-to-back are
silently dropped, with no error reported to the host.

Leave at least **120 ms** between consecutive commands
(`alientek_el15::INTER_COMMAND_GAP`). Since `alientek-el15` 0.1.0, `Device::send`
enforces this itself: it waits until 120 ms have passed since the previous write
from any task, so `send()`, `send_sequence()` and `init_handshake()` are all paced.
A client that writes frames over its own link must do the same.

Measured on HW:2.0 / SW:1.7 — three commands (set mode, set setpoint, set CAP
current) sent with no gap:

```
>> af 07 03 03 01 02 41        set mode CAP
>> af 07 03 04 04 …            set setpoint      (no gap)
>> af 07 03 09 01 04 39        load on           (no gap)
<< df 07 03 03 01 00 13        ACK for the mode command only
<< df 01 04 39 01 02 e0        malformed — contains 04 39 from the outgoing frame
```

The CAP current read back **unchanged 3 times out of 3**; spaced 120 ms apart
the identical sequence took effect 3 times out of 3. Symptomatically this looks
like a UI that needs several button presses before a command "takes".

The poll timer must also be held off for the duration of a burst, otherwise the
periodic poll becomes one more back-to-back write (`AppState::pause_ticks_for`).
With the library pacing every write the poll can no longer be dropped, but it
still delays the burst by one gap.

`Device::poll` skips itself while another poll is still waiting. Without that, a
50 ms poll timer against the 120 ms gap queued 178 polls in 15 s, and the next
command went out 21.7 s late.

Re-measured on HW:2.0 / SW:1.7 (macOS, load off), 6 trials per row:

| Sequence                                     | Gap    | Commands that took effect          | ACKs received |
| -------------------------------------------- | ------ | ---------------------------------- | ------------- |
| set mode CAP, set setpoint, set CAP current  | 0 ms   | mode 2/6, CAP current 6/6          | 9/18          |
|                                              | 30 ms  | mode 5/6, CAP current 6/6          | 12/18         |
|                                              | 60 ms  | mode 6/6, CAP current 6/6          | 13/18         |
|                                              | 120 ms | mode 6/6, CAP current 6/6          | 18/18         |
| same, through the library's paced `send()`   | (≈125 ms) | mode 6/6, CAP current 6/6       | 18/18         |
| set mode CC↔CV, set CAP current              | 0–120 ms | 6/6 at every gap                 | all           |
| poll, read CAP current (read-only)           | 0–120 ms | 20/20 at every gap               | —             |
| init, info (`init_handshake`)                | 0–120 ms | 15/15 at every gap               | —             |

Losses need three writes in a row; read-only queries were never lost. ACKs go
missing even when every command took effect (60 ms row), so a missing ACK proves
nothing — confirm with a readback. Over 300 paced polls every status packet
arrived as one 28-byte notification with a valid checksum.

## Connection Handshake

After BLE connection and characteristic subscription, the host **must** send
the init sequence to wake the device from dormant state:

1. Send **Init** packet: `AF FF FF 00 00 53`
   - Device responds with firmware version bytes.
2. Send **Info** packet: `AF 07 03 07 00 40`
   - Device responds with device name (e.g. "EL15").

Without this handshake the device reports zeros for temperature, setpoint,
and runtime in status packets.

Implementation: `Device::init_handshake()`.

## Frames

| Direction  | Header bytes              | Notes                                  |
| ---------- | ------------------------- | -------------------------------------- |
| Host → Dev | `0xAF 0x07 0x03 ...`     | Commands                               |
| Host → Dev | `0xAF 0xFF 0xFF ...`     | Init command                           |
| Dev → Host | `0xDF 0x07 0x03 0x08 ...`| 28-byte status notifications           |
| Dev → Host | `0xDF 0x07 0x03 <cmd> ...`| Command ACKs                          |

### ACK format

`DF 07 03 <cmd_type> 01 <status> <checksum>` (7 bytes)

| Status | Meaning                                      |
| ------ | -------------------------------------------- |
| 0x00   | Success                                      |
| 0x01   | Refused: mode change while the load is on (measured); a mode that cannot be selected, or a name the Bluetooth module rejected † |
| 0x02   | First byte is not `AF` †                     |
| 0x03   | Not a `07 03` command, or opcode `00`        |
| 0x04   | Wrong payload length                         |
| 0x05   | Unknown opcode (`0B` and above)              |
| 0x06   | Bad checksum                                 |

† Read from the code of firmware 1.7 (see [Firmware analysis](#firmware-analysis)), not observed on
the device.

The reply to `0x09` (load) carries **no** status: its byte is the low byte of the CAP current, `00`
for most round values. †

### Init / Info

| Command | Bytes                    | Response                               |
| ------- | ------------------------ | -------------------------------------- |
| Init    | `AF FF FF 00 00 53`     | 8-byte device type packet              |
| Info    | `AF 07 03 07 00 40`     | 15-byte device name packet             |
| Version | `AF 07 03 02 00 45`     | 9-byte version packet                  |

#### Init response — device type (8 bytes)

`DF FF FF 00 02 07 03 17`: opcode `00`, length `02`, device type `07 03`, checksum `17`.

Earlier versions of this document read the length and the checksum as "HW 2.0" and "SW 1.7". They
only happened to match.

#### Version response (9 bytes)

`DF 07 03 02 03 00 11 14 ED` (read from the device): status `00`, firmware `0x11` = 17 = 1.7,
hardware `0x14` = 20 = 2.0.

Implementation: `alientek_el15::parse_firmware_version(data)`, displayed as `HW:2.0 SW:1.7`.

> **Implementation note:** btleplug uses an internal `broadcast::channel` for notifications. The
> notification stream receiver must be obtained (via `peripheral.notifications().await`) *before*
> `init_handshake()` is called, otherwise the `DF FF FF` response can arrive before any subscriber
> exists and is silently dropped. `Device::connect` handles this correctly by calling
> `peripheral.notifications()` synchronously before returning.

#### Info response — device name (15 bytes)

`DF 07 03 07 <len> <name bytes, null-padded> <checksum>`

Observed (official app's capture): `DF 07 03 07 0A 45 4C 31 35 00 00 00 00 00 00 0F`

The name is whatever was last written with `0x06` (see the command map notes); it is
not necessarily `EL15`.

| Byte   | Value  | Field       | Notes                                               |
| ------ | ------ | ----------- | --------------------------------------------------- |
| 0..4   | `DF 07 03 07` | header | Mirrors CMD_INFO header                        |
| 4      | `0A`   | name_len    | Number of name bytes that follow (10)               |
| 5..15  | `EL15\0...` | name  | ASCII device name, null-padded to `name_len`  |
| 15     | `0F`   | checksum    | Standard checksum byte                              |

### Poll request

`AF 07 03 08 00 3F` (6 bytes, last byte is checksum)

### Load on/off

| Action   | Bytes (7 bytes each)           |
| -------- | ------------------------------ |
| Load ON  | `AF 07 03 09 01 04 39`        |
| Load OFF | `AF 07 03 09 01 00 3D`        |
| Lock     | `AF 07 03 09 01 01 3C`        |

The payload is a set of bits, and every command sets all of them †:

| Bit    | Meaning                                                                   |
| ------ | ------------------------------------------------------------------------- |
| `0x01` | Buttons locked. Clear unlocks                                             |
| `0x02` | Acts on the device's screen, probably "back" (unconfirmed)                |
| `0x04` | Load on. Clear switches it **off**, so the Lock command above does too; `05` locks and keeps it on |

### Set mode

`AF 07 03 03 01 <mode> <checksum>` (7 bytes) where `<mode>` is one of:

| Mode      | Byte | Notes                            |
| --------- | ---- | -------------------------------- |
| CC        | 0x01 | Constant current                 |
| CAP       | 0x02 | Capacity test (Ah/Wh)            |
| DynamicTest | 0x03 | Power > Dynamic Test           |
| List      | 0x04 | Advanced > LIST                  |
| CV        | 0x09 | Constant voltage                 |
| DCR       | 0x0A | DC internal resistance           |
| AutoTest  | 0x0B | Power > Auto Test                |
| Scan      | 0x0C | Advanced > SCAN                  |
| AutoTestReport | 0x0D | Result page of the Auto Test |
| CR        | 0x11 | Constant resistance              |
| CP        | 0x19 | Constant power                   |

Only CC, CV, CR, CP, CAP and DCR can be selected; the other modes are only reported. †

The low three bits are the open screen (1 = basic, 2 = CAP/DCR, 3 = power tests, 4 = Advanced,
5 = report), bits 3–4 the choice within it. **0 in the low three bits is the device's menu**: no mode
is open, and bits 3–4 are left over (`00`, `08`, …). Recorded on HW:2.0 / SW:1.7 while going through
all screens.

A mode change is refused while the load is on. Measured on HW:2.0 / SW:1.7 in CC at 0.1 A: a request
for CR was answered with `DF 07 03 03 01 01 12` and the device stayed in CC.

The device keeps its mode, setpoint and load state across a disconnect. After reconnecting, load off
works right after the handshake; mode and setpoint need not be sent again (measured, same test).

### Set setpoint

`AF 07 03 04 04 <f32 LE> <checksum>` (10 bytes) — IEEE-754 little-endian
4-byte float in the unit appropriate for the active mode (A / V / Ω / W).

The device clamps the value to CC 0–12 A, CV 0.1–60 V, CR 0.1–7500 Ω or CP 0–150 W. †

**The value goes to whatever mode the device is in.** If a mode change was refused or lost, `10`
meant as Ohms becomes 10 A. Send a setpoint for a new mode only after a status packet reports that
mode. The firmware picks the target from bits 3–4 of the mode byte alone, so in CAP a setpoint also
overwrites the stored CC current, and in DCR the stored CV voltage. †

## Status packet (28 bytes)

| Offset | Field      | Type | Notes                                                                    |
| ------ | ---------- | ---- | ------------------------------------------------------------------------ |
| 0..4   | header     | u8×4 | `DF 07 03 08`                                                            |
| 4      | length     | u8   | Payload length (0x16 = 22)                                               |
| 5      | mode/flags | u8   | bits 0-4 = mode (bit2 → warning when bit1+bit2 set), bits 6-7 = fan low2 |
| 6      | flags2     | u8   | bit0 = fan MSB, bit1 = load_on, bit2 = lock_on, upper nibble = warn code |
| 7..11  | voltage    | f32  | Volts                                                                    |
| 11..15 | current    | f32  | Amps (CC/CV/CR/CP)                                                       |
| 15..19 | runtime    | f32  | Seconds (or DCR I1 current in DCR mode)                                  |
| 19..23 | varies     | f32  | Temperature (°C) for CC/CV/CR/CP, energy (Wh×1000) for CAP, DCR I2       |
| 23..27 | varies     | f32  | Setpoint for CC/CV/CR/CP, capacity (Ah×1000) for CAP, DCR resistance (mΩ) |
| 27     | checksum   | u8   | Sum of all 28 bytes ≡ 0 (mod 256)                                        |

### Mode-specific field interpretation

| Mode    | bytes 15..19     | bytes 19..23      | bytes 23..27       |
| ------- | ---------------- | ----------------- | ------------------ |
| CC/CV/CR/CP | runtime (s)  | temperature (°C)  | setpoint (mode unit)|
| CAP     | runtime (s)      | energy (Wh×1000)  | capacity (Ah×1000) |
| DCR     | I1 current (A)   | I2 current (A)    | resistance (mΩ)   |
| all others, the menu, and during a warning | 0 | 0 | 0 |

So for LIST, SCAN and the power tests the device tells which one is open, plus voltage, current, load,
lock and fan. It does **not** send their parameters, step, remaining cycles, run time or temperature.
Recorded with the load off and on; the firmware writes these zeros on purpose. †

### Warning codes (byte6 high nibble when bit1+bit2 of byte5 are set)

| Code | Name | Meaning              |
| ---- | ---- | -------------------- |
| 0x6  | REV  | Reverse polarity     |
| 0x9  | UVP  | Under-voltage        |
| _    | PROT | Other protection trip|

## DeviceEvent variants

The `alientek-el15` library emits these events from the notification stream:

| Variant                      | Trigger                                               |
| ---------------------------- | ----------------------------------------------------- |
| `Status(Status)`             | 28-byte notification with header `DF 07 03 08` and a valid checksum; `parse_status_packet` returns a `ParseError` otherwise and the packet only appears as `RawNotification` |
| `FirmwareVersion(FirmwareVersion)` | Version response (`DF 07 03 02`); parsed by `parse_firmware_version` |
| `CapCurrent(f32)`            | CAP discharge-current reply `DF 07 03 0A 04 <f32>`, in Amps |
| `RawNotification(Vec<u8>)`   | Every notification, unfiltered (for debugging)        |
| `Disconnected`               | GATT notification stream ends                         |

### CAP discharge current (cmd `0x05` write / `0x0A` read)

The capacity-test discharge current has its **own opcode** — the ordinary
`set setpoint` (`0x04`) does not reach it.

| Direction | Bytes                                    |
| --------- | ---------------------------------------- |
| Write     | `AF 07 03 05 04 <f32 LE amps> <csum>`   |
| Read      | `AF 07 03 0A 00 3D`                     |
| Response  | `DF 07 03 0A 04 <f32 LE amps> <csum>`   |

Verified end-to-end on HW:2.0 / SW:1.7:

```
>> af 07 03 0a 00 3d                       read
<< df 07 03 0a 04 00 00 a0 40 29           5.0 A  (device showed 5000 mA)
>> af 07 03 05 04 00 00 00 40 fe           write 2.0 A
<< df 07 03 05 01 00 11                    ACK, status 00
>> af 07 03 0a 00 3d                       read
<< df 07 03 0a 04 04 00 00 40 c5           2.0 A  (device showed 2000 mA)
```

Range is `0 – 12000 mA` (manual §3.4.1). The value is in **Amps**, not
milliamps. The device stores milliamps internally, so a value written as `5.0`
reads back as `5.0000010` — never compare the readback for exact equality.

The current is **not** carried in the status packet: in CAP mode bytes 23..27
hold the measured capacity. `0x0A` is the only way to observe it. The register
is global — it reads the same in CC, CAP and DCR mode.

### Command map

Every opcode in `AF 07 03 <cmd> <len> …` was probed on real hardware. `len = 0`
means *read*, `len > 0` means *write*.

| cmd    | Read (`len=0`)          | Write            | Meaning                          |
| ------ | ----------------------- | ---------------- | -------------------------------- |
| `0x00` | code `03`               | code `03`        | invalid                          |
| `0x01` | code `00`               | —                | accepted, no observed effect     |
| `0x02` | 3 bytes `00 11 14`      | —                | firmware and hardware version ×10: `0x11` = 17 = 1.7, `0x14` = 20 = 2.0 |
| `0x03` | —                       | `len=1` mode     | set mode                         |
| `0x04` | —                       | `len=4` f32      | set setpoint (CC/CV/CR/CP only)  |
| `0x05` | code `04`               | `len=4` f32 A    | **set CAP discharge current**    |
| `0x06` | code `04`               | **only `len=10`** | **set device name** (see notes) |
| `0x07` | device name             | —                | info                             |
| `0x08` | 28-byte status          | —                | poll                             |
| `0x09` | —                       | `len=1`          | load on / off / lock             |
| `0x0A` | 4 bytes f32 A           | code `04`        | **read CAP discharge current**   |
| `0x0B`+| code `05`               | —                | unknown                          |

Acknowledgement status byte (`DF 07 03 <cmd> 01 <status>`):

| Status | Meaning                                  |
| ------ | ---------------------------------------- |
| `0x00` | accepted                                 |
| `0x01` | refused                                  |
| `0x03` | invalid command                          |
| `0x04` | command exists, wrong payload length     |
| `0x05` | unknown command                          |
| `0x06` | bad checksum                             |

## Operational notes

- **DCR test currents and timer are not available over BLE.** Verified on
  HW:2.0 / SW:1.7: with the device at its factory 20 mA / 1000 mA, neither
  `0x04` (setpoint) nor `0x05` (CAP current) moves them — both are acknowledged
  with status `00` and the status packet keeps reporting 20 mA / 1000 mA. Like
  the CAP cutoff these are front-panel settings (manual §3.4.2 "DCR Params").
  They **are** readable: in DCR mode status bytes 15..19 and 19..23 carry I1 and
  I2 in Amps, so the app displays them read-only.
- **`0x06` sets the device name** — the 10-byte field that `0x07` (info) reads
  back. A length sweep had found that `0x06` rejects every payload length (code
  `04`) except 10. Three 10-byte layouts tried as DCR parameters (`f32 A + f32 A +
  u16`, `f32 mA + f32 mA + u16`, `u16 mA + u16 mA + u16 + pad`) changed nothing
  visible, but afterwards `0x07` returned `0A 14 00 00 00 00 00 00 00 00` — the
  `u16 20 mA` probe stored as the name. Writing
  `AF 07 03 06 0A 45 4C 31 35 00 00 00 00 00 00 40` ("EL15", NUL-padded) was
  acknowledged with `DF 07 03 06 01 00 10`, and `0x07` then returned
  `DF 07 03 07 0A 45 4C 31 35 00 00 00 00 00 00 0F`, byte-identical to the official
  app's capture. Verified on HW:2.0 / SW:1.7. The name the BLE module **advertises**
  (`_BLE` on the test unit) did not change on reconnect; whether it follows after a
  power cycle is not known. The library has no builder for this command: probing it
  with arbitrary payloads overwrites the name.
- **CAP cutoff voltage and timer are not available over BLE.** Every opcode was
  probed; none reads or writes them. They are front-panel settings (manual
  §3.4.2 "CAP Params") and the protocol has no equivalent. The app must not
  present them as device controls — see `docs/GUI_DESIGN.md`.
- **`set setpoint` is silently ignored in CAP and DCR.** Sending
  `AF 07 03 04 04 <f32>` while in CAP mode is acknowledged with
  `DF 07 03 04 01 00 12` — status `00`, identical to the CC-mode
  acknowledgement — but changes neither the discharge current nor the cutoff.
  Use `0x05` for the CAP discharge current.
- **An ACK is not proof of effect.** The status byte reports that the frame was
  well-formed, not that it altered anything. Confirm against a readback
  (`0x0A`) or the device display before concluding a command works.
- **Reference capture caveat.** `logs/series_1/btsnoop_hci.log` contains only
  six command types, because its CAP step was recorded with factory defaults
  (`logs/series_1/protocol.md`, step 9: "Send CAP. Default values."). Absence
  from that capture does not mean a command does not exist — `0x05` and `0x0A`
  are both absent from it and both work.
- **Grepping the capture:** filter on the write handle, not the payload prefix.
  Commands go to handle `0x0009`, notifications arrive on `0x0006`. A 28-byte
  status notification fragments as 20+8 on Android, and the 8-byte tail can
  begin with `AF` by coincidence, which looks exactly like a command.
- **Characteristics:** the device exposes, under service `FFF0`, `FFF1`
  (write without response + notify), `FFF2` (read + notify) and `FFF3` (write
  without response). The official Android app writes to `FFF3` and subscribes to
  `FFF2`. This client uses `FFF1` for both, which the device also accepts.
  `Device::connect` prefers `FFF1`, falls back to another characteristic of the
  `FFF0` service with the needed property, and never uses a characteristic of
  another service (it fails with `CharacteristicNotFound`). No command has been
  found that works on one characteristic but not the other.
- **DCR mode** auto-stops after measurement completes. The `dcr_mohm` field
  (bytes 23..27, f32) reports resistance in **milliohms**. Measured on a Li-ion
  cell with I1 = 25 mA and I2 = 1000 mA: 4.1693 V at 0.0248 A and 3.9998 V at
  1.0013 A give ΔV/ΔI = 0.1736 Ω = 173.6 mΩ; the device reported `173.15`.
  The field keeps the previous result until a test completes.
- **Android BLE MTU:** On Android, 28-byte status notifications may arrive
  fragmented as 20+8 byte chunks. On macOS, they arrive as a single 28-byte
  notification.

## USB HID DFU Protocol

In DFU mode the device exposes a USB HID interface (VID=`0x2e3c`, PID=`0x5745`, Usage Page `0xFF00`)
used for firmware updates. It does NOT enumerate as a standard STM32 DFU device (`0x0483:0xDF11`).

Implementation: `alientek-el15/src/firmware.rs` (Cargo feature `flash`).

How this was established:

- The packets come from a USB capture of ALIENTEK's updater writing firmware 1.7. Replaying the
  captured replies to our implementation makes it send the same 6777 packets, byte for byte (the
  updater repeats the first query; we send it once). Our implementation has also written firmware 1.7
  to a real HW 2.0 device, which works afterwards.
- The file format and the memory layout come from the 1.7 file itself.
- The device side (the bootloader) is not part of the `.atk` file, so its checks are unknown.
- The application in the 1.7 file contains no USB HID descriptor, so the HID interface probably
  exists in DFU mode only. Not confirmed on the device.

### Entering DFU mode

Two methods:
1. **From device menu**: Settings > Others > DFU on the device screen.
2. **Hardware shortcut**: Hold the ⚙️ (settings) button while connecting the USB cable.

### HID reports

- **64-byte** IN/OUT reports, padded with zeros, no report ID. HID libraries such as hidapi expect
  an extra leading `00` (= no report ID) when writing, so they are given 65 bytes.
- 1-byte Feature report (unused).

### Packet format

Same framing as BLE but with different command IDs:

```
AF <cmd> <sub> <len> [<data[len]>] <csum>
```

Checksum: `csum = (256 - (sum_of_all_preceding_bytes % 256)) % 256`

Replies have the same form with `DF` instead of `AF`, and repeat `<cmd>` and `<sub>`.

### Command sequence

An image has **two segments**. Each is sent as AF11 (header) → AF12 (erase) → AF13 (data) →
AF14 (commit). A final AF15 starts the new firmware.

| Step | Packet | Reply | Description |
|------|--------|-------|-------------|
| Query | `AF 10 00 00 41` | `DF 10 00 <len> <hw[4]> <2 unknown> <serial[12]> …` | Hardware ID and ASCII serial number. Changes nothing. |
| Header | `AF 11 00 0D <13-byte header> <csum>` | `DF 11 00 01 <status> …` | The segment's header from the file. |
| Erase | `AF 12 00 00 3F` | `DF 12 00 01 <status> …` | Takes about 2 s for segment 1, 5 s for segment 2. The old firmware is gone from here on. |
| Data | `AF 13 <n> <len> <data…> <csum>` | `DF 13 <n> 01 <status> …` | 56-byte chunks, the last one shorter. `n` counts chunks modulo 256, from 0 in each segment. |
| Commit | `AF 14 00 00 3D` | `DF 14 00 01 <status> …` | |
| Start | `AF 15 00 01 A0 9B` | `DF 15 00 01 <status> …` | After both segments. The device restarts. The meaning of the status is unknown, see below. |

Status `00` means OK for all steps but the last.

The final status does not tell whether the update worked: the same device answered `90` to
ALIENTEK's updater and `45` to ours, for the same file and the same packets, and worked after both.

After our update the device restarted and answered over BLE, but its status packets were all zeros
until it was turned off and on. It sends the same packet when its menu is open, so it was probably
showing the menu.

### ATK file format

The file is a plain sequence of segments, each a 13-byte header followed by its data, with nothing
in between or after:

| Offset | Size | Meaning |
|--------|------|---------|
| 0 | 4 | Hardware ID, the same as in the query reply: device type `07 03`, hardware version ×10 (`14` = 2.0), `01` |
| 4 | 1 | Segment: `A0` = first, `A1` = second |
| 5 | 1 | Chunk size, 56 |
| 6 | 4 | Data size, little-endian u32 |
| 10 | 3 | Build date: year − 2000, month, day |

The 1.7 file holds **two complete images** (`A0 A1 A0 A1`) with the same hardware ID. ALIENTEK's
updater sent the second one to an HW 2.0 device in our capture, and we do the same. What the first
is for is unknown.

The data is obfuscated and is sent as it is; the bootloader decodes it. Segment 1 goes to
`0x08001000` and segment 2 to `0x08020000`.

The file has **no checksum**.

### Checks before erasing

`Firmware::parse` and `Flasher::flash` refuse, before anything is erased:

- a file that is empty, cut off, or not made of whole `A0`/`A1` pairs of the same hardware ID and date;
- a segment larger than its flash area;
- an image that does not begin with a valid Cortex-M vector table (stack in RAM, start address inside
  the image);
- a hardware ID that differs from the connected device's;
- a device that does not answer the query as in DFU mode.

They cannot detect changed bytes further inside the data, or a two-image file cut off exactly
after its first image.

### CLI usage

```bash
# Check a file, and the device if it is connected in DFU mode. Writes nothing.
el15 --flash-check firmware/atk_el15_v1.7.atk

# Update: shows the file and the device, then asks
el15 --flash firmware/atk_el15_v1.7.atk

# Interactive HID probe shell. Sends what you type, unchecked.
el15 --dfu-probe
```

## Firmware analysis

Facts marked † come from reading the command handler of firmware 1.7 (`atk_el15_v1.7.atk`), to check
this protocol for gaps. They agree with everything measured on the device, but were not tried on it
themselves. Other firmware versions may differ.

- The handler accepts opcodes `00`–`0A` only, so the command map above is complete for this version.
- There is no command for Dynamic, Advanced, Scan or Power mode, for the CAP cutoff and timer, or
  for the DCR currents and timer.
- `0x06` also renames the Bluetooth module, to `<name>_BLE`.

## Reference

- DM40GUI source: <https://github.com/maj113/DM40GUI/tree/master/el15>
- ALIENTEK EL15 product page: <http://www.alientek.com/>
- HCI log analysis: `logs/series_1/btsnoop_hci.log` (decoded with tshark)

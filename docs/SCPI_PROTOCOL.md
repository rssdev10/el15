# SCPI / DL3000 Emulation

`el15-scpi` exposes a TCP raw-socket SCPI server (default port **5555**, the
same port Rigol's LXI raw service uses). The implementation is in
[el15-scpi/src/handlers.rs](../el15-scpi/src/handlers.rs) and is informed by
the *RIGOL DL3000 Series Programmable DC Electronic Load Programming Manual*
(`docs/DL3000_ProgrammingManual_EN.pdf`, not redistributed).

## Framing

- Plain TCP, line-oriented (`\n` or `\r\n`).
- Multiple commands per line allowed when separated by `;`.
- Queries (`...?`) reply on a single line.

## Implemented command surface

| SCPI                              | Direction | EL15 mapping                                   |
| --------------------------------- | --------- | ---------------------------------------------- |
| `*IDN?`                           | Q         | `RIGOL TECHNOLOGIES,DL3021A,EL15-BRIDGE,01.00` |
| `*RST`, `*OPC?`                   | W/Q       | NOP / `1`                                      |
| `*CLS`                            | W         | Clears the error queue                         |
| `SYST:ERR?`                       | Q         | Oldest queued error, removed when read; `0,"No error"` when empty |
| `SYST:VERS?`                      | Q         | `1999.0`                                       |
| `SOUR:FUNC {CURR\|VOLT\|RES\|POW}`| W         | `AF 07 03 03 01 <mode>`                        |
| `SOUR:FUNC?`                      | Q         | Last known mode                                 |
| `SOUR:CURR <A>` / `SOUR:CURR?`    | W/Q       | CC mode + setpoint                             |
| `SOUR:VOLT <V>` / `SOUR:VOLT?`    | W/Q       | CV mode + setpoint                             |
| `SOUR:RES  <Ω>` / `SOUR:RES?`     | W/Q       | CR mode + setpoint                             |
| `SOUR:POW  <W>` / `SOUR:POW?`     | W/Q       | CP mode + setpoint                             |
| `INP {ON\|OFF\|1\|0}` / `INP?`    | W/Q       | `AF 07 03 09 01 04 / 00`                       |
| `MEAS:VOLT?`                      | Q         | Latest status `voltage`                        |
| `MEAS:CURR?`                      | Q         | Latest status `current`                        |
| `MEAS:POW?`                       | Q         | Latest `voltage * current`                     |
| `MEAS:RES?`                       | Q         | `voltage / current`                            |
| `MEAS:DCR?`                       | Q         | Last DCR result in **Ohms** (device reports mΩ) |
| `SYST:TEMP?` / `SYST:FAN?`        | Q         | Status temperature / fan speed                 |

Unknown queries return `-113,"Undefined header"` (SCPI standard).
Unknown writes are silent NOPs (matching DL3000 behaviour).

## Refused settings

A refused setting leaves the device in its previous mode with its previous setpoint. It is
queued for `SYST:ERR?` (up to 16 errors, shared by all clients), and `INP ON` is refused until
it is corrected.

| Error                            | Cause                                                          |
| -------------------------------- | -------------------------------------------------------------- |
| `-104,"Data type error"`         | Setpoint missing or not a number                               |
| `-222,"Data out of range"`       | Setpoint outside CC 0–12 A, CV 0.1–60 V, CR 0.1–7500 Ω, CP 0–150 W |
| `-224,"Illegal parameter value"` | Unknown mode in `SOUR:FUNC`                                    |
| `-221,"Settings conflict"`       | The device did not change mode, or `INP ON` after a refused setting |
| `-240,"Hardware error"`          | Writing the setpoint to the device failed                      |
| `-350,"Queue overflow"`          | More errors than the queue holds                               |

The device refuses a mode change while the load is on, but would apply the setpoint to its
current mode: `SOUR:RES 10` during a CC test would draw 10 A. The server therefore sends a
setpoint only after the device reports the matching mode. To change mode, send `INP OFF` first.
The setpoint of the active mode can be changed with the load on.

A valid setpoint or `SOUR:FUNC` with another mode allows `INP ON` again; `*CLS` only clears the
queue. `INP OFF` always passes.

## Logging

When `--log <file>` is passed (or `Settings → Log SCPI to file` in GUI), every
request and reply is written with a local-timezone timestamp:

```
[2026-04-29 12:34:56.123 +03:00] 192.168.1.10:54321 <-- Q   MEAS:VOLT                reply=0.000000
[2026-04-29 12:34:56.124 +03:00] 192.168.1.10:54321 --> Q   MEAS:VOLT                reply=0.000000
```

## Test

```bash
# Terminal 1
cargo run --release -p el15-app -- --no-gui --port 5555 -v

# Terminal 2
cargo run --release -p scpi-test -- --port 5555
```

`scripts/scpi-test` walks through the typical command sequence used to drive a
DL3000 from a remote test harness.

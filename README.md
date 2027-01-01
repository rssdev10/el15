# EL15 Controller — desktop app for the ALIENTEK EL15 electronic load

Control the **ALIENTEK EL15 programmable DC electronic load** from your computer over
**Bluetooth**: live graphs, battery capacity and internal resistance tests, CSV export, firmware
updates and an SCPI server for automation. It is a free, open-source desktop alternative to the
ATK-xTOOL phone app, for **Windows, macOS and Linux**.

![EL15 Controller window: voltage, current and power readings, mode buttons, and a graph of a battery under a stepped constant-current load](docs/el15_gui.png)

*The main window, shown with sample readings.*

## Download

The app is ready to run, nothing has to be compiled. Get the file for your computer from the
[latest release](https://github.com/rssdev10/el15/releases/latest):

| Computer                        | File                                 |
| ------------------------------- | ------------------------------------ |
| Windows 10 or 11                | `el15-<version>-windows-x86_64.zip`  |
| Mac with Apple Silicon (M1 and later) | `el15-<version>-macos-arm64.dmg` |
| Mac with an Intel processor     | `el15-<version>-macos-x86_64.dmg`    |
| Linux, x86-64                   | `el15-<version>-linux-x86_64.zip`    |

- **Windows:** extract the archive and open `el15.exe`. If Windows warns about an unknown
  publisher, click *More info*, then *Run anyway*.
- **macOS 11 or newer:** open the `.dmg` and drag EL15 to Applications. macOS blocks the first
  launch, because the app is not registered with Apple: follow
  [these steps](packaging/macos/README-unsigned.txt) once.
- **Linux:** extract the archive and run `./el15`. See the
  [Linux notes](packaging/linux/README.txt) for Bluetooth and USB access.

## First steps

1. Turn on the EL15 and close the phone app: the device accepts only one Bluetooth connection at
   a time.
2. Open EL15 on the computer and allow Bluetooth if the system asks.
3. The app finds the EL15 and connects to it by itself. If it does not, click **Scan**, choose
   your device and click **Connect**.
4. Choose a mode, enter the value and click **Set**.
5. Check the wiring and the value, then click **Enable Load**.

The EL15 can draw up to 150 W. A wrong mode or value can over-discharge a battery or overload a
power supply, so do not leave a test unattended.

## Features

- **Live readings:** voltage, current, power, temperature and run time, with graphs you can
  combine or split.
- **All basic modes:** constant current (CC), voltage (CV), resistance (CR) and power (CP).
- **Battery tests:** capacity in Ah and Wh (CAP) and DC internal resistance (DCR).
- **CSV export** of everything recorded, up to 24 hours by default.
- **Reconnects by itself** when the Bluetooth link is lost.
- **Firmware update over USB** from ALIENTEK's `.atk` files.
- **Command line and SCPI server** for scripts and test benches.
- **Five languages:** English, Русский, 中文, Español, हिन्दी.

### Good to know

- Tested on an EL15 with hardware 2.0 and firmware 1.7. Other versions may behave differently.
- The cutoff voltage and timer of the capacity test, and the currents of the resistance test, can
  only be set on the device itself: it has no Bluetooth command for them.
- The app checks GitHub for a new version when it starts. You can turn this off in
  *Settings → About*.

## Firmware update

1. On the EL15, open *Settings → Others → DFU* and connect it to the computer with a USB cable.
2. In the app, open *Settings → Open Firmware Update* and choose the `.atk` file from ALIENTEK.

The app checks the file and the device before it erases anything. Do not disconnect the cable
during the update. Afterwards, turn the device off and on.

## Command line

The same program works without a window:

```bash
el15 --no-gui --scan                 # Find EL15 devices nearby
el15 --no-gui                        # Connect to the first one and start the SCPI server
el15 --no-gui --device <name or id>  # Connect to a particular device
el15 --flash-check firmware.atk      # Check a firmware file, write nothing
el15 --flash firmware.atk            # Update the firmware over USB
```

On macOS the program is `/Applications/EL15.app/Contents/MacOS/el15`. All options are in the
[command-line reference](docs/CLI.md).

## SCPI automation

The app can act as a network instrument: it accepts SCPI commands over TCP (port 5555) and passes
them to the EL15 over Bluetooth. It answers like a RIGOL DL3000 electronic load and supports its
basic commands, so existing scripts may work with few changes.

Turn the server on in *Settings*, or run `el15 --no-gui`. Then, for example in Python:

```python
import socket

with socket.create_connection(("localhost", 5555)) as load:
    load.sendall(b"MEAS:VOLT?\n")
    print(load.recv(100).decode())
```

The server has no password: anyone on your network can control the load through it. See the
[SCPI commands](docs/SCPI_PROTOCOL.md), [how to start it at login](docs/BACKGROUND_SERVICE.md) and
the [security notes](docs/SECURITY.md).

## Documentation

- [Command-line reference](docs/CLI.md)
- [SCPI commands and RIGOL DL3000 compatibility](docs/SCPI_PROTOCOL.md)
- [Starting the SCPI server at login](docs/BACKGROUND_SERVICE.md)
- [Permissions, unsigned downloads and network security](docs/SECURITY.md)
- [EL15 Bluetooth protocol](docs/BT_PROTOCOL.md)

## For developers

### Rust library

The Bluetooth protocol is a separate crate, [`alientek-el15`](alientek-el15/README.md), published
on crates.io with its own version. Use it to control an EL15 from your own Rust program.

The protocol was reverse-engineered from the Bluetooth traffic of ALIENTEK's official Android app,
ATK-xTOOL, and cross-checked against the Python project
[DM40GUI](https://github.com/maj113/DM40GUI).

### Build from source

You need Rust 1.92 or newer, and:

- **macOS:** the Xcode Command Line Tools;
- **Windows:** libusb: `vcpkg install libusb:x64-windows-static-md`;
- **Linux:** the packages listed in the [Linux notes](packaging/linux/README.txt).

```bash
git clone https://github.com/rssdev10/el15.git
cd el15
cargo build --release
./target/release/el15
```

To build the macOS app and disk image, see [packaging](packaging/README.md).

### Source layout

| Folder              | Contents                                                     |
| ------------------- | ------------------------------------------------------------ |
| `alientek-el15`     | Bluetooth protocol library                                   |
| `el15-scpi`         | SCPI server                                                  |
| `el15-app`          | The `el15` program: GUI (built with iced), command line, firmware update |
| `scripts/scpi-test` | Test client for the SCPI server                              |

## License

[MIT](LICENSE)

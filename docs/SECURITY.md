# Security notes

## macOS

- The app has only an ad-hoc signature and is **not notarized** by Apple, so Gatekeeper blocks
  the first launch. To allow it:
  - macOS 15 or newer: try to open the app once, then System Settings → Privacy & Security →
    Open Anyway;
  - macOS 14 or older: Control-click `EL15.app` → Open → Open;
  - any version: `xattr -dr com.apple.quarantine /Applications/EL15.app`.
- Bluetooth permission: macOS asks for it on the first launch. Without it the app cannot find the
  EL15. After an update it may be necessary to allow it again (System Settings → Privacy &
  Security → Bluetooth).
- The firmware update uses the USB HID interface and needs no driver or permission.

## Linux

- BLE: BlueZ ≥ 5.50. If connecting is refused, add the user to the `bluetooth` group.
- USB: for a firmware update without `sudo`, install the udev rule from
  `packaging/linux/99-el15.rules` (it is also in the release archive):

  ```bash
  sudo install -m 0644 packaging/linux/99-el15.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules && sudo udevadm trigger
  ```

  The rule gives every local user access to:
  - `2e3c:5745` — EL15 in DFU mode (USB and `hidraw`)
  - `0483:df11` — STM32 DFU bootloader

## Windows

- The firmware update uses the USB HID interface and needs no extra driver.
- SmartScreen warnings on the unsigned binary: `More info` → `Run anyway`.

## Network exposure (SCPI server)

- The SCPI server binds to `0.0.0.0:<port>` by default. There is **no
  authentication**; treat it the way you would treat a Rigol instrument on
  your bench network.
- For local-only use, run with a firewall rule that restricts the port to
  loopback, or modify the bind address in `el15-scpi/src/server.rs`.

## Update check

- The GUI asks `api.github.com` for the list of releases at the start and when Settings is opened. It sends nothing about
  the user or the device, but GitHub sees the IP address, as with any request.
- Turn it off in Settings → About. `--no-gui` never does it.
- It only shows that a new version exists; downloading and installing are up to you.

# `el15` CLI reference

```
el15 [OPTIONS]

OPTIONS (global):
  --no-gui              Disable the GUI; run as a pure CLI / SCPI server
  -v, --verbose...      Verbose logging; repeat for more (-vv, -vvv)
      --log <FILE>      Mirror SCPI log + tracing output to FILE

CLI-only OPTIONS:
      --port <PORT>            TCP port for the SCPI server [default: 5555]
      --no-scpi                Skip starting the SCPI server
      --scan                   BLE scan and print results
      --device <NAME_OR_ID>    Connect to this BLE device (id or name)
      --list-usb               Enumerate USB devices and highlight EL15
      --flash <FIRMWARE.atk>   Update the firmware over USB: check the file and the device, ask, write
      --yes                    Do not ask before --flash
      --flash-check <FIRMWARE.atk>  Check a firmware file, and the device if connected; writes nothing
      --dfu-probe              Interactive USB shell for a device in DFU mode; sends packets unchecked
      --verbose-flash          Show all DFU packet exchanges during flash

  -h, --help            Print help
  -V, --version         Print version
```

## Examples

```bash
# GUI (default)
el15

# Pure CLI: connect to first EL15, start SCPI server on port 5556
el15 --no-gui --port 5556

# Scan only
el15 --no-gui --scan

# Connect to a specific BLE device
el15 --no-gui --device 78:DB:2F:11:22:33
# If the connection is lost, el15 keeps looking for the device and reconnects by itself

# USB inventory
el15 --list-usb

# Check a firmware file without writing anything
el15 --flash-check ./firmware/atk_el15_v1.7.atk

# Flash firmware (device must be in DFU mode)
el15 --flash ./firmware/atk_el15_v1.7.atk

# Flash with verbose packet logging
el15 --flash ./firmware/atk_el15_v1.7.atk --verbose-flash
```

## Firmware update

`--flash` refuses a damaged file or one for other hardware before anything is erased. Ctrl-C stops
at once until erasing begins; after that the old firmware is gone, so it takes a second Ctrl-C.
If an update is interrupted, enter DFU mode again and repeat it.

After the update, turn the device off and on and check that it shows readings.

## SCPI logging line format

`[YYYY-MM-DD HH:MM:SS.mmm ±zz:zz] <peer> <-- | --> <Q|W|Q+W> <HEAD> reply=...`

- `<--` request from client, `-->` reply from server
- `<Q>` query, `<W>` write/command
- `<HEAD>` upper-cased SCPI header (without trailing `?`)

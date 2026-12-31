# EL15 Background Service

The `el15` binary can run as a headless TCP SCPI server (no GUI required) so
remote tools can talk to the load over the network. Each platform ships an
installer that starts it at login.

| Platform | Manager                | Install                                     | Uninstall                                     |
|----------|------------------------|---------------------------------------------|-----------------------------------------------|
| macOS    | launchd (user agent)   | `bash packaging/macos/install-service.sh`   | `bash packaging/macos/uninstall-service.sh`   |
| Linux    | systemd `--user`       | `bash packaging/linux/install-service.sh`   | `bash packaging/linux/uninstall-service.sh`   |
| Windows  | Task Scheduler         | `packaging\windows\install-service.bat [el15.exe] [port]` (as administrator) | `packaging\windows\uninstall-service.bat` (as administrator) |

The scripts are in the source code and in the release archives (`.zip`). Close the application
first: only one program can use the device at a time.

Settings, given as environment variables on macOS and Linux and as arguments on Windows:

- `PORT`     — TCP port of the SCPI server (default `5555`).
- `EL15_BIN` — path of the `el15` executable. By default:
  - macOS: `EL15.app` in `/Applications` or `~/Applications`, then `el15` in `PATH`;
  - Linux: `el15` in `PATH`, then the one in the extracted archive;
  - Windows: `el15.exe` in the extracted archive.

The server runs `el15 --no-gui --port <PORT>` and is restarted if it fails.

## Why it runs as the logged-in user

Bluetooth on desktop systems belongs to the user's session, and a system-wide service usually
cannot use it. So on every platform the server starts at login.

- **macOS**: use the app in Applications and open it once first, to allow Bluetooth. macOS may
  refuse Bluetooth to a program outside an app bundle.
- **Linux**: to keep it running without a login, use `loginctl enable-linger`.
- **Windows**: `el15.exe` cannot run as a Windows service. Scripts up to version 0.1.4 tried to
  create one; the new scripts remove it.

## Logs

- macOS: `~/Library/Logs/EL15/`.
- Linux: `journalctl --user -u el15.service -f`.
- Windows: none by default. For a log file, add `--log C:\path\to\el15.log` to the arguments of the
  `EL15` task in Task Scheduler.

## Security

The SCPI server binds to `0.0.0.0:<port>` with no authentication. See
[SECURITY.md](SECURITY.md) for hardening recommendations (firewall rules, bind
to `127.0.0.1`, SSH tunnel for remote access).

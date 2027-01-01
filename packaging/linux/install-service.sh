#!/usr/bin/env bash
# Start the EL15 SCPI server at login, as a systemd unit of the current user.
# Options: PORT=5556  EL15_BIN=/path/to/el15
set -euo pipefail

PORT="${PORT:-5555}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Without EL15_BIN: an installed el15, or the one in the extracted release archive.
BIN="${EL15_BIN:-$(command -v el15 || realpath -m "$HERE/../../el15")}"
UNIT_DIR="$HOME/.config/systemd/user"
UNIT="$UNIT_DIR/el15.service"
TEMPLATE="$HERE/el15.service.template"

if [[ "$(id -u)" -eq 0 ]]; then
    echo "error: run this without sudo: the server belongs to your user" >&2
    exit 1
fi
if ! [[ "$PORT" =~ ^[1-9][0-9]{0,4}$ ]] || (( PORT > 65535 )); then
    echo "error: PORT must be 1-65535, not '$PORT'" >&2
    exit 1
fi
if [[ ! -f "$BIN" || ! -x "$BIN" ]]; then
    echo "error: el15 binary not found at $BIN" >&2
    echo "       set EL15_BIN=/path/to/el15 and run this again." >&2
    exit 1
fi
BIN="$(realpath "$BIN")"

mkdir -p "$UNIT_DIR"
unit="$(<"$TEMPLATE")"
unit="${unit//@EL15_BIN@/"$BIN"}"
printf '%s\n' "${unit//@PORT@/"$PORT"}" > "$UNIT"

systemctl --user daemon-reload
systemctl --user enable el15.service
# restart, not start: a running copy must take the new settings.
systemctl --user restart el15.service

echo "Installed and started el15.service"
echo "  status : systemctl --user status el15.service"
echo "  logs   : journalctl --user -u el15.service -f"
echo "  remove : bash $HERE/uninstall-service.sh"
echo "It runs while you are logged in. To keep it running without a login: loginctl enable-linger"

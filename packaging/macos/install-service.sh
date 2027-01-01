#!/usr/bin/env bash
# Start the EL15 SCPI server at login, as a launchd agent of the current user.
# Options: PORT=5556  EL15_BIN=/path/to/EL15.app/Contents/MacOS/el15
set -euo pipefail

fail() { echo "error: $*" >&2; exit 1; }

LABEL="com.el15.daemon"
DOMAIN="gui/$(id -u)"
PORT="${PORT:-5555}"
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
LOG_DIR="$HOME/Library/Logs/EL15"
TEMPLATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$LABEL.plist.template"

[[ "$(id -u)" -ne 0 ]] || fail "run this without sudo: the server belongs to your user"
if ! [[ "$PORT" =~ ^[1-9][0-9]{0,4}$ ]] || (( PORT > 65535 )); then fail "PORT must be 1-65535, not '$PORT'"; fi

BIN="${EL15_BIN:-}"
if [[ -z "$BIN" ]]; then
    for candidate in "/Applications/EL15.app/Contents/MacOS/el15" \
                     "$HOME/Applications/EL15.app/Contents/MacOS/el15" \
                     "$(command -v el15 || true)"; do
        if [[ -x "$candidate" ]]; then BIN="$candidate"; break; fi
    done
fi
[[ -n "$BIN" ]] || fail "EL15 is not in Applications. Drag it there first, or set EL15_BIN."
[[ -f "$BIN" && -x "$BIN" ]] || fail "not a program: $BIN"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
if [[ "$BIN" != *.app/Contents/MacOS/* ]]; then
    echo "warning: $BIN is outside EL15.app; macOS may refuse it Bluetooth in the background." >&2
fi

mkdir -p "$(dirname "$PLIST")" "$LOG_DIR"
cp "$TEMPLATE" "$PLIST"
plutil -insert ProgramArguments.0 -string "$BIN" "$PLIST"
plutil -insert ProgramArguments.3 -string "$PORT" "$PLIST"
plutil -insert StandardOutPath -string "$LOG_DIR/el15.out.log" "$PLIST"
plutil -insert StandardErrorPath -string "$LOG_DIR/el15.err.log" "$PLIST"

# Replace a running copy. It leaves asynchronously, so wait for it.
if launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null; then
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 || break
        sleep 1
    done
fi
launchctl bootstrap "$DOMAIN" "$PLIST"

sleep 2
if ! launchctl print "$DOMAIN/$LABEL" | grep -q "state = running"; then
    echo "The server was installed but is not running. Its last messages:" >&2
    tail -n 5 "$LOG_DIR/el15.err.log" "$LOG_DIR/el15.out.log" >&2 || true
    exit 1
fi

echo "The EL15 SCPI server is running and will start at each login."
echo "  program : $BIN"
echo "  port    : $PORT"
echo "  logs    : $LOG_DIR"
echo "  remove  : bash $(dirname "$TEMPLATE")/uninstall-service.sh"

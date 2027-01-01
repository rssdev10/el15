#!/usr/bin/env bash
# Stop the EL15 SCPI server and do not start it at login any more.
set -euo pipefail
LABEL="com.el15.daemon"
launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/$LABEL.plist"
echo "Removed the EL15 SCPI server. The logs stay in $HOME/Library/Logs/EL15"

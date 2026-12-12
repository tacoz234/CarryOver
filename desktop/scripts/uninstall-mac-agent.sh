#!/bin/sh
# Stops carryover and removes the login item. Keeps the group so a reinstall
# stays paired with your other devices.
set -eu
label=com.coledeterman.copyblip
launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
rm -f "$HOME/Library/LaunchAgents/$label.plist" "$HOME/Library/Application Support/CopyBlip/carryover" "$HOME/Library/Application Support/CopyBlip/copyblip"
echo "Carryover stopped and removed from login items."

#!/bin/sh
# Compatibility entry point; the app asks for confirmation and stops syncing.
set -eu
: "${HOME:?HOME is required}"
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
case "$data" in /*) ;; *) data="$HOME/.local/share" ;; esac
# Copies installed by 0.4.1 or earlier are named copyblip.
program="$data/Carryover/carryover"
[ -x "$program" ] || program="$data/Carryover/copyblip"
exec "$program" uninstall "$@"

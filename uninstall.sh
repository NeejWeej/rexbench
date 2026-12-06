#!/bin/sh
# Uninstall Rexbench's Rex loader and binary.
# Pass --purge to also remove ~/.local/state/rexbench.
set -eu

BIN_DIR=${REXBENCH_BIN_DIR:-$HOME/.local/bin}
CONFIG_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/rex
INIT=$CONFIG_DIR/init.lua
LOADER=$CONFIG_DIR/rexbench.lua
PLUGIN=$CONFIG_DIR/rexbench-plugin.lua
STATE=${XDG_STATE_HOME:-$HOME/.local/state}/rexbench
PURGE=0

for arg in "$@"; do
    [ "$arg" = "--purge" ] && PURGE=1
done

say() { printf 'rexbench: %s\n' "$*"; }

rm -f "$LOADER" "$PLUGIN"
if [ -f "$INIT" ]; then
    awk '/^-- >>> rexbench/{skip=1; next} /^-- <<< rexbench/{skip=0; next} !skip' "$INIT" > "$INIT.tmp"
    mv "$INIT.tmp" "$INIT"
    say "removed rexbench block from $INIT"
fi

rm -f "$BIN_DIR/rexbench"
say "removed $BIN_DIR/rexbench"

if [ "$PURGE" = 1 ]; then
    rm -rf "$STATE"
    say "removed state directory $STATE"
fi

if command -v rex >/dev/null 2>&1; then
    rex config reload >/dev/null 2>&1 || true
fi
say "uninstalled."

#!/bin/sh
# Install or update Rexbench (single-binary Rust workbench + native Rex Lua plugin).
#
#   ./install.sh            # build release binary, link ~/.local/bin/rexbench, wire Rex init.lua
#   ./install.sh --clean    # also clean Cargo target/ after installing binary to save disk space
set -eu

HERE=$(cd "$(dirname "$0")" && pwd)
BIN_DIR=${REXBENCH_BIN_DIR:-$HOME/.local/bin}
CONFIG_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/rex
INIT=$CONFIG_DIR/init.lua
LOADER=$CONFIG_DIR/rexbench.lua
CLEAN=0

for arg in "$@"; do
    [ "$arg" = "--clean" ] && CLEAN=1
done

say() { printf 'rexbench: %s\n' "$*"; }
die() { printf 'rexbench: %s\n' "$*" >&2; exit 1; }

command -v cargo >/dev/null 2>&1 || die "cargo (Rust toolchain) is needed to build rexbench"
command -v git >/dev/null 2>&1 || die "git is needed"

say "building release binary..."
(cd "$HERE" && cargo build --release)

mkdir -p "$BIN_DIR"
cp "$HERE/target/release/rexbench" "$BIN_DIR/rexbench.tmp"
chmod +x "$BIN_DIR/rexbench.tmp"
mv -f "$BIN_DIR/rexbench.tmp" "$BIN_DIR/rexbench"
say "installed $BIN_DIR/rexbench ($(du -h "$BIN_DIR/rexbench" | awk '{print $1}'))"

if [ "$CLEAN" = 1 ]; then
    (cd "$HERE" && cargo clean)
    say "cleaned target/ to reclaim disk space"
fi

# Clean up obsolete v1 rexbench-keys.lua if present
if [ -f "$CONFIG_DIR/rexbench-keys.lua" ]; then
    rm -f "$CONFIG_DIR/rexbench-keys.lua"
    say "removed obsolete v1 rexbench-keys.lua"
fi
if [ -f "$INIT" ] && grep -q 'rexbench-keys' "$INIT"; then
    grep -v 'rexbench-keys' "$INIT" > "$INIT.tmp" && mv "$INIT.tmp" "$INIT"
fi

# Install native Rex Lua loader
mkdir -p "$CONFIG_DIR"
lua_root=$(printf '%s' "$HERE" | sed 's/\\/\\\\/g; s/"/\\"/g')
lua_bin=$(printf '%s' "$BIN_DIR/rexbench" | sed 's/\\/\\\\/g; s/"/\\"/g')
cat > "$LOADER" <<EOF
-- installed by rexbench; install.sh rewrites it
local rb = dofile("$lua_root/lua/rexbench.lua")
rb.bin = "$lua_bin"
return rb
EOF

if [ -f "$INIT" ] && grep -q 'require("rexbench")' "$INIT"; then
    say "$INIT already loads rexbench"
else
    [ -f "$INIT" ] && cp "$INIT" "$INIT.bak-rexbench"
    cat >> "$INIT" <<'EOF'

-- >>> rexbench: project tree, editor & workbench (Cmd+Shift+E / Cmd+Shift+F)
pcall(function() require("rexbench").setup{} end)
-- <<< rexbench
EOF
    say "added rexbench to $INIT"
fi

if command -v rex >/dev/null 2>&1 && rex config reload >/dev/null 2>&1; then
    say "Rex config reloaded"
else
    say "run 'rex config reload' (or restart Rex) to activate shortcuts"
fi
say "done! Press Cmd+Shift+E in any Rex tab, or run 'rexbench [DIR]'."

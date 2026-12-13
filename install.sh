#!/bin/sh
# Install or update Rexbench (single-binary Rust workbench + native Rex Lua plugin).
#
#   curl -fsSL https://raw.githubusercontent.com/NeejWeej/rexbench/main/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/NeejWeej/rexbench/main/install.sh | sh -s -- --nightly
#   ./install.sh                  # download prebuilt binary (falls back to cargo build)
#   ./install.sh --nightly        # install the latest rolling build off main (pre-release)
#   ./install.sh --from-source    # build locally from source with cargo
#   ./install.sh --version v2.3.0 # install a specific release tag
#   ./install.sh --clean          # run `cargo clean` after a source build
set -eu

REPO=${REXBENCH_REPO:-NeejWeej/rexbench}
BIN_DIR=${REXBENCH_BIN_DIR:-$HOME/.local/bin}
CONFIG_DIR=${XDG_CONFIG_HOME:-$HOME/.config}/rex
INIT=$CONFIG_DIR/init.lua
LOADER=$CONFIG_DIR/rexbench.lua
PLUGIN=$CONFIG_DIR/rexbench-plugin.lua

HERE=""
if [ -n "${0:-}" ] && [ -f "$0" ]; then
    HERE=$(cd "$(dirname "$0")" && pwd)
elif [ -f "./Cargo.toml" ] && [ -f "./lua/rexbench.lua" ]; then
    HERE=$(pwd)
fi

FROM_SOURCE=0
CLEAN=0
NIGHTLY=0
VERSION=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --from-source) FROM_SOURCE=1 ;;
        --clean) CLEAN=1 ;;
        --nightly) NIGHTLY=1 ;;
        --version)
            shift
            [ "$#" -gt 0 ] || { printf 'rexbench: --version requires a value\n' >&2; exit 1; }
            VERSION=$1
            ;;
        --version=*) VERSION=${1#--version=} ;;
        -h|--help)
            cat <<'EOF'
Usage: install.sh [OPTIONS]

Options:
  --nightly           Install the latest rolling build from main (GitHub pre-release)
  --from-source       Build locally from source with cargo instead of downloading a release
  --version TAG       Install a specific GitHub release tag (e.g. v2.3.0 or nightly)
  --clean             Run `cargo clean` after building from source
  -h, --help          Show this help message
EOF
            exit 0
            ;;
        *)
            printf 'rexbench: unknown option: %s\n' "$1" >&2
            exit 1
            ;;
    esac
    shift
done

if [ "$NIGHTLY" = 1 ]; then
    if [ -n "$VERSION" ] && [ "$VERSION" != "nightly" ]; then
        printf 'rexbench: cannot combine --nightly with --version %s\n' "$VERSION" >&2
        exit 1
    fi
    VERSION="nightly"
fi

say() { printf 'rexbench: %s\n' "$*"; }
die() { printf 'rexbench: %s\n' "$*" >&2; exit 1; }

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os:$arch" in
        Darwin:arm64|Darwin:aarch64) printf 'aarch64-apple-darwin' ;;
        Darwin:x86_64) printf 'x86_64-apple-darwin' ;;
        Linux:x86_64|Linux:amd64) printf 'x86_64-unknown-linux-gnu' ;;
        Linux:aarch64|Linux:arm64) printf 'aarch64-unknown-linux-gnu' ;;
        *) printf '' ;;
    esac
}

download() {
    url=$1
    dest=$2
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        return 1
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        printf ''
    fi
}

detect_rex() {
    if command -v rex >/dev/null 2>&1; then
        command -v rex
        return 0
    fi
    for cand in \
        "$HOME/Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS/rex" \
        "/Applications/Rex.app/Contents/MacOS/rex" \
        "/Applications/Rex.app/Contents/Resources/bin/rex" \
        "$HOME/.local/bin/rex" \
        "/opt/homebrew/bin/rex" \
        "/usr/local/bin/rex"
    do
        if [ -x "$cand" ]; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    printf ''
}

install_prebuilt() {
    target=$(detect_target)
    if [ -z "$target" ]; then
        say "no prebuilt target for $(uname -s)/$(uname -m)"
        return 1
    fi
    if ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
        say "curl/wget not found; skipping prebuilt download"
        return 1
    fi
    command -v tar >/dev/null 2>&1 || return 1

    if [ -n "$VERSION" ]; then
        base="https://github.com/$REPO/releases/download/$VERSION"
        release_label="$VERSION"
    else
        base="https://github.com/$REPO/releases/latest/download"
        release_label="latest"
    fi
    tarball="rexbench-$target.tar.gz"

    tmpdir=$(mktemp -d "${TMPDIR:-/tmp}/rexbench-install.XXXXXX")
    trap 'rm -rf "$tmpdir"' EXIT

    say "downloading prebuilt $tarball ($release_label)..."
    if ! download "$base/$tarball" "$tmpdir/$tarball" 2>/dev/null; then
        rm -rf "$tmpdir"
        trap - EXIT
        return 1
    fi

    # Verify SHA256 checksum if SHA256SUMS.txt is published for this release
    if download "$base/SHA256SUMS.txt" "$tmpdir/SHA256SUMS.txt" 2>/dev/null; then
        expected=$(awk -v f="$tarball" '$2 == f || $2 == ("*" f) { print $1; exit }' "$tmpdir/SHA256SUMS.txt")
        actual=$(sha256_file "$tmpdir/$tarball")
        if [ -n "$expected" ] && [ -n "$actual" ]; then
            if [ "$expected" != "$actual" ]; then
                rm -rf "$tmpdir"
                trap - EXIT
                die "SHA256 mismatch for $tarball (expected $expected, got $actual)"
            fi
            say "verified SHA256 checksum"
        fi
    fi

    tar -xzf "$tmpdir/$tarball" -C "$tmpdir"
    [ -f "$tmpdir/rexbench" ] || { rm -rf "$tmpdir"; trap - EXIT; return 1; }

    mkdir -p "$BIN_DIR" "$CONFIG_DIR"
    cp "$tmpdir/rexbench" "$BIN_DIR/rexbench.tmp"
    chmod +x "$BIN_DIR/rexbench.tmp"
    mv -f "$BIN_DIR/rexbench.tmp" "$BIN_DIR/rexbench"

    if [ -f "$tmpdir/lua/rexbench.lua" ]; then
        cp "$tmpdir/lua/rexbench.lua" "$PLUGIN.tmp"
        mv -f "$PLUGIN.tmp" "$PLUGIN"
    fi

    rm -rf "$tmpdir"
    trap - EXIT
    installed_ver=$("$BIN_DIR/rexbench" --version 2>/dev/null || true)
    if [ -n "$installed_ver" ]; then
        say "installed prebuilt $BIN_DIR/rexbench ($installed_ver, $(du -h "$BIN_DIR/rexbench" | awk '{print $1}'))"
    else
        say "installed prebuilt $BIN_DIR/rexbench ($(du -h "$BIN_DIR/rexbench" | awk '{print $1}'))"
    fi
    return 0
}

install_from_source() {
    [ -n "$HERE" ] && [ -f "$HERE/Cargo.toml" ] || die "source checkout not found; clone https://github.com/$REPO and run ./install.sh --from-source"
    command -v cargo >/dev/null 2>&1 || die "cargo (Rust toolchain) is needed to build from source"

    say "building release binary from source..."
    (cd "$HERE" && cargo build --release)

    mkdir -p "$BIN_DIR" "$CONFIG_DIR"
    cp "$HERE/target/release/rexbench" "$BIN_DIR/rexbench.tmp"
    chmod +x "$BIN_DIR/rexbench.tmp"
    mv -f "$BIN_DIR/rexbench.tmp" "$BIN_DIR/rexbench"
    say "installed $BIN_DIR/rexbench ($(du -h "$BIN_DIR/rexbench" | awk '{print $1}'))"

    if [ -f "$HERE/lua/rexbench.lua" ]; then
        cp "$HERE/lua/rexbench.lua" "$PLUGIN.tmp"
        mv -f "$PLUGIN.tmp" "$PLUGIN"
    fi

    if [ "$CLEAN" = 1 ]; then
        (cd "$HERE" && cargo clean)
        say "cleaned target/ to reclaim disk space"
    fi
}

OLD_PLUGIN_HASH=""
if [ -f "$PLUGIN" ]; then
    OLD_PLUGIN_HASH=$(sha256_file "$PLUGIN")
fi

command -v git >/dev/null 2>&1 || say "note: git not found on PATH (recommended for sidebar git features)"

if [ "$FROM_SOURCE" = 1 ]; then
    install_from_source
else
    if ! install_prebuilt; then
        if [ -z "$VERSION" ] && [ -n "$HERE" ] && [ -f "$HERE/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
            say "prebuilt release unavailable; falling back to local source build..."
            install_from_source
        elif [ -n "$VERSION" ]; then
            die "could not download prebuilt release '$VERSION' for $(uname -s)/$(uname -m). Check https://github.com/$REPO/releases or wait for CI to finish."
        else
            die "could not download a prebuilt release for $(uname -s)/$(uname -m). Clone https://github.com/$REPO and run ./install.sh --from-source"
        fi
    fi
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
[ -f "$PLUGIN" ] || die "missing Rex Lua plugin at $PLUGIN"
mkdir -p "$CONFIG_DIR"
lua_plugin=$(printf '%s' "$PLUGIN" | sed 's/\\/\\\\/g; s/"/\\"/g')
lua_bin=$(printf '%s' "$BIN_DIR/rexbench" | sed 's/\\/\\\\/g; s/"/\\"/g')
rex_path=$(detect_rex)
lua_rex=$(printf '%s' "$rex_path" | sed 's/\\/\\\\/g; s/"/\\"/g')
cat > "$LOADER" <<EOF
-- installed by rexbench; install.sh rewrites it
local rb = dofile("$lua_plugin")
rb.bin = "$lua_bin"
EOF
if [ -n "$rex_path" ]; then
    printf 'rb.rex_bin = "%s"\n' "$lua_rex" >> "$LOADER"
fi
printf 'return rb\n' >> "$LOADER"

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

if [ -n "$rex_path" ] && "$rex_path" config reload >/dev/null 2>&1; then
    say "Rex config reloaded"
else
    say "run 'rex config reload' (or restart Rex) to activate shortcuts"
fi
NEW_PLUGIN_HASH=$(sha256_file "$PLUGIN")
if [ -n "$OLD_PLUGIN_HASH" ] && [ -n "$NEW_PLUGIN_HASH" ] && [ "$OLD_PLUGIN_HASH" != "$NEW_PLUGIN_HASH" ]; then
    say "note: Rex Lua plugin changed — if shortcuts updated on macOS, restart Rex (Cmd+Q) to refresh menu bindings."
fi
case ":${PATH:-}:" in
    *":$BIN_DIR:"*) ;;
    *) say "note: add $BIN_DIR to your PATH to run 'rexbench' directly" ;;
esac
say "done! Press Cmd+Shift+E in any Rex tab, or run 'rexbench [DIR]'."

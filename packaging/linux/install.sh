#!/usr/bin/env bash
# Install Rust Browser desktop integration on Linux.
#
# Default (system) install, usually needs root:
#   sudo packaging/linux/install.sh
#
# Per-user install, no root required:
#   packaging/linux/install.sh --user
#
# Options:
#   --user              install under $HOME/.local (and $XDG_DATA_HOME)
#   --prefix <dir>      install prefix for the binary (default: /usr/local)
#   --binary <path>     rust-browser binary (default: target/release/rust-browser)
#   --no-binary         install only the desktop entry and icons
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PREFIX="/usr/local"
DATA_HOME=""
BINARY="$ROOT/target/release/rust-browser"
INSTALL_BINARY=1

while [[ $# -gt 0 ]]; do
    case "$1" in
        --user)
            PREFIX="$HOME/.local"
            DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
            shift
            ;;
        --prefix)
            PREFIX="$2"
            shift 2
            ;;
        --binary)
            BINARY="$2"
            shift 2
            ;;
        --no-binary)
            INSTALL_BINARY=0
            shift
            ;;
        -h|--help)
            sed -n '2,17p' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

SHARE_DIR="${DATA_HOME:-$PREFIX/share}"
BIN_DIR="$PREFIX/bin"
ICON_ROOT="$SHARE_DIR/icons/hicolor"

if [[ "$INSTALL_BINARY" == "1" ]]; then
    if [[ ! -x "$BINARY" ]]; then
        echo "missing executable: $BINARY" >&2
        echo "build it first with: cargo build --release -p browser-app" >&2
        exit 1
    fi
    mkdir -p "$BIN_DIR"
    install -m 755 "$BINARY" "$BIN_DIR/rust-browser"
fi

mkdir -p "$SHARE_DIR/applications"
install -m 644 "$ROOT/packaging/linux/rust-browser.desktop" \
    "$SHARE_DIR/applications/rust-browser.desktop"

for size in 16 24 32 48 64 128 256 512; do
    src="$ROOT/assets/icons/linux/${size}x${size}/app.png"
    if [[ ! -f "$src" ]]; then
        echo "missing icon: $src" >&2
        exit 1
    fi
    dest_dir="$ICON_ROOT/${size}x${size}/apps"
    mkdir -p "$dest_dir"
    install -m 644 "$src" "$dest_dir/rust-browser.png"
done

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$SHARE_DIR/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$ICON_ROOT" >/dev/null 2>&1 || true
fi

echo "installed desktop entry: $SHARE_DIR/applications/rust-browser.desktop"
echo "installed icons:         $ICON_ROOT/*/apps/rust-browser.png"
if [[ "$INSTALL_BINARY" == "1" ]]; then
    echo "installed binary:        $BIN_DIR/rust-browser"
fi

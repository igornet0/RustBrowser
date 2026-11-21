#!/usr/bin/env bash
# Build a macOS .app bundle containing the ICNS icon referenced by Info.plist.
#
# Usage:
#   packaging/macos/package.sh [--debug] [--out <dir>]
#
# Environment:
#   PROFILE   release (default) or debug; --debug is shorthand for PROFILE=debug
#   BINARY    prebuilt rust-browser binary (defaults to target/<profile>/rust-browser)
#   OUT_DIR   output directory (defaults to <repo>/dist)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PROFILE="${PROFILE:-release}"
OUT_DIR="${OUT_DIR:-$ROOT/dist}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug)
            PROFILE=debug
            shift
            ;;
        --release)
            PROFILE=release
            shift
            ;;
        --out)
            OUT_DIR="$2"
            shift 2
            ;;
        -h|--help)
            sed -n '2,14p' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

BINARY="${BINARY:-$ROOT/target/$PROFILE/rust-browser}"
APP_NAME="Rust Browser"
APP_DIR="$OUT_DIR/$APP_NAME.app"
VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"

if [[ -z "$VERSION" ]]; then
    echo "could not read workspace version from Cargo.toml" >&2
    exit 1
fi

if [[ ! -x "$BINARY" ]]; then
    echo "building rust-browser ($PROFILE)…"
    if [[ "$PROFILE" == "release" ]]; then
        cargo build --release -p browser-app --manifest-path "$ROOT/Cargo.toml"
    else
        cargo build -p browser-app --manifest-path "$ROOT/Cargo.toml"
    fi
fi

if [[ ! -f "$ROOT/assets/icons/macos/AppIcon.icns" ]]; then
    echo "missing assets/icons/macos/AppIcon.icns" >&2
    exit 1
fi

rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

install -m 755 "$BINARY" "$APP_DIR/Contents/MacOS/rust-browser"
install -m 644 "$ROOT/assets/icons/macos/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"
install -m 644 "$ROOT/packaging/macos/Info.plist" "$APP_DIR/Contents/Info.plist"
install -m 644 "$ROOT/packaging/macos/PkgInfo" "$APP_DIR/Contents/PkgInfo"

plutil -replace CFBundleShortVersionString -string "$VERSION" "$APP_DIR/Contents/Info.plist"
plutil -replace CFBundleVersion -string "$VERSION" "$APP_DIR/Contents/Info.plist"
plutil -lint "$APP_DIR/Contents/Info.plist" >/dev/null

echo "bundled: $APP_DIR"
echo "launch:  open \"$APP_DIR\""

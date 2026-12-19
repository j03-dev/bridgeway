#!/usr/bin/env bash
set -Eeuo pipefail

readonly ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
readonly BIN_DIR="$HOME/.local/bin"
readonly EXTENSION_UUID="bridgeway@bridgeway.local"
readonly DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
readonly EXTENSION_DIR="$DATA_HOME/gnome-shell/extensions/$EXTENSION_UUID"

fail() {
    printf 'install.sh: %s\n' "$1" >&2
    exit 1
}

if [[ "${1:-}" == "--help" || "${1:-}" == "-h" ]]; then
    printf 'Usage: %s\n\n' "${BASH_SOURCE[0]}"
    printf 'Build and install Bridgeway for the current GNOME user. Run it from a GNOME session on each PC.\n'
    exit 0
fi

[[ $# -eq 0 ]] || fail "unknown argument: $1 (use --help)"
[[ "$EUID" -ne 0 ]] || fail "run as your regular user, without sudo"

for command in cargo install pkg-config; do
    command -v "$command" >/dev/null 2>&1 || fail "required command not found: $command"
done

[[ -f "$ROOT_DIR/Cargo.toml" ]] || fail "run this script from a Bridgeway checkout"
[[ -f "$ROOT_DIR/gnome-extension/extension.js" ]] || fail "GNOME extension files are missing"

if ! pkg-config --exists gtk4 graphene-gobject-1.0; then
    fail "GTK4/Graphene development files are missing; install your distribution's GTK4 and Graphene development packages, then retry"
fi

printf 'Building Bridgeway daemon, CLI, and GTK viewer...\n'
cargo build --release \
    --manifest-path "$ROOT_DIR/Cargo.toml" \
    -p bridgeway-daemon \
    -p bridgeway-viewer \
    --features bridgeway-viewer/gtk-ui

for binary in bridgewayd bridgewayctl bridgeway-viewer; do
    [[ -x "$ROOT_DIR/target/release/$binary" ]] || fail "build did not produce target/release/$binary"
done

install -d "$BIN_DIR" "$EXTENSION_DIR"
install -m 0755 \
    "$ROOT_DIR/target/release/bridgewayd" \
    "$ROOT_DIR/target/release/bridgewayctl" \
    "$ROOT_DIR/target/release/bridgeway-viewer" \
    "$BIN_DIR/"
install -m 0644 \
    "$ROOT_DIR/gnome-extension/metadata.json" \
    "$ROOT_DIR/gnome-extension/extension.js" \
    "$EXTENSION_DIR/"

printf '\nBridgeway is installed for this user. Repeat on the other GNOME PC.\n'
printf 'CLI:            %s/bridgewayctl\n' "$BIN_DIR"
printf 'Start daemon:   %s/bridgewayd\n' "$BIN_DIR"
printf 'Enable the extension yourself in GNOME Extensions, or run: gnome-extensions enable %s\n' "$EXTENSION_UUID"
printf 'If the menu does not appear after enabling, log out and back in to GNOME.\n'

if ! command -v gst-launch-1.0 >/dev/null 2>&1 || ! command -v gst-inspect-1.0 >/dev/null 2>&1; then
    printf 'Warning: GStreamer tools are missing; window capture/playback requires GStreamer and its PipeWire/H.264 plugins.\n' >&2
fi
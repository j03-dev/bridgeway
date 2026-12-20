#!/usr/bin/env bash
set -Eeuo pipefail

readonly ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
readonly BIN_DIR="$HOME/.local/bin"
readonly EXTENSION_UUID="bridgeway@bridgeway.local"
readonly DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
readonly CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
readonly EXTENSION_DIR="$DATA_HOME/gnome-shell/extensions/$EXTENSION_UUID"
readonly SERVICE_DIR="$CONFIG_HOME/systemd/user"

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
[[ -f "$ROOT_DIR/gnome-extension/icons/cast-symbolic.svg" ]] || fail "GNOME extension icon is missing"
[[ -f "$ROOT_DIR/packaging/bridgeway.service" ]] || fail "systemd service file is missing"

if ! pkg-config --exists gtk4 graphene-gobject-1.0; then
    fail "missing GTK4/Graphene dev packages (Fedora: gtk4-devel graphene-devel; Ubuntu/Debian: libgtk-4-dev libgraphene-1.0-dev; Arch: gtk4 graphene)"
fi

printf 'Building Bridgeway...\n'
cargo build --release \
    --manifest-path "$ROOT_DIR/Cargo.toml" \
    -p bridgeway-daemon \
    -p bridgeway-viewer \
    --features bridgeway-viewer/gtk-ui

for binary in bridgewayd bridgewayctl bridgeway-viewer; do
    [[ -x "$ROOT_DIR/target/release/$binary" ]] || fail "build did not produce target/release/$binary"
done

install -d "$BIN_DIR" "$EXTENSION_DIR/icons" "$SERVICE_DIR"
install -m 0755 \
    "$ROOT_DIR/target/release/bridgewayd" \
    "$ROOT_DIR/target/release/bridgewayctl" \
    "$ROOT_DIR/target/release/bridgeway-viewer" \
    "$BIN_DIR/"
install -m 0644 \
    "$ROOT_DIR/gnome-extension/metadata.json" \
    "$ROOT_DIR/gnome-extension/extension.js" \
    "$EXTENSION_DIR/"
install -m 0644 \
    "$ROOT_DIR/gnome-extension/icons/cast-symbolic.svg" \
    "$EXTENSION_DIR/icons/"
install -m 0644 \
    "$ROOT_DIR/packaging/bridgeway.service" \
    "$SERVICE_DIR/"

service_status="installed"
if command -v systemctl >/dev/null 2>&1 \
    && systemctl --user daemon-reload >/dev/null 2>&1 \
    && systemctl --user enable bridgeway.service >/dev/null 2>&1 \
    && systemctl --user restart bridgeway.service >/dev/null 2>&1; then
    service_status="enabled and running"
fi

printf '\nBridgeway installed (%s/bridgewayd, bridgeway.service %s).\n' "$BIN_DIR" "$service_status"
printf 'Log out and back in to enable the GNOME extension.\n'

if ! command -v gst-launch-1.0 >/dev/null 2>&1 || ! command -v gst-inspect-1.0 >/dev/null 2>&1; then
    printf 'Warning: GStreamer tools missing; install GStreamer, PipeWire, and H.264 plugins for window casting (see README.md).\n' >&2
fi
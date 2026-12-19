# Bridgeway GNOME Shell extension

Build the daemon and the GTK-enabled viewer from the workspace root:

```bash
cargo build --release -p bridgeway-daemon -p bridgeway-viewer --features bridgeway-viewer/gtk-ui
```

The viewer requires GTK4 development libraries at build time and `gst-launch-1.0`,
`gst-inspect-1.0`, PipeWire/GStreamer elements, and an H.264 decoder at runtime.
The source PC also needs either the GStreamer `vah264enc` or `x264enc` encoder.
The daemon looks for `bridgeway-viewer` beside itself; set
`BRIDGEWAY_VIEWER_PATH` to override that location.

Install the extension files in the standard per-user extension directory, then
enable it:

```bash
install -d "$HOME/.local/share/gnome-shell/extensions/bridgeway@bridgeway.local"
cp gnome-extension/metadata.json gnome-extension/extension.js "$HOME/.local/share/gnome-shell/extensions/bridgeway@bridgeway.local/"
gnome-extensions enable bridgeway@bridgeway.local
```

Focus the source window, open **Bridgeway → Share a Window…**, and choose an
online trusted PC. The ScreenCast portal opens on the source PC; choose that
same focused window so its title and hide/restore behavior match the capture.
The source is minimized only after the receiver accepts, and is restored when
the cast stops, is rejected, or fails. The receiver can also stop the session
by closing its viewer.

`bridgewayctl cast` and `bridgewayctl stop <session-id>` remain available as
optional troubleshooting controls.
# Bridgeway GNOME Shell extension

From a logged-in GNOME session, run the installer from the workspace root on
both PCs:

```bash
./install.sh
```

The installer builds the daemon, CLI, and GTK viewer; installs them under
`~/.local/bin`; and copies the GNOME Shell extension into your user extension
directory. It does not enable the extension; enable it yourself in the GNOME
Extensions app, or run `gnome-extensions enable bridgeway@bridgeway.local`. It
does not install or start a daemon service, install operating-system packages,
or require `sudo`. Start Bridgeway manually in a terminal on both PCs with
`~/.local/bin/bridgewayd` and leave it running while casting. The build requires
Cargo, GTK4 and Graphene development libraries, and `pkg-config`.

Window and screen casting need `gst-launch-1.0`, `gst-inspect-1.0`,
PipeWire/GStreamer elements, and an H.264 decoder at runtime. The source PC
needs either the GStreamer `vah264enc` or `x264enc` encoder. Screen casting also
requires the active ScreenCast portal to advertise virtual-monitor support; the
extension reports an actionable error when it is unavailable. If the extension
menu does not appear after enabling it, log out and back in to GNOME.

Focus the source window, open **Bridgeway → Share a Window…**, and choose an
online trusted PC. The ScreenCast portal opens on the source PC; choose that
same focused window so its title and hide/restore behavior match the capture.
The source is minimized only after the receiver accepts, and is restored when
the cast stops, is rejected, or fails. The receiver can also stop the session
by closing its viewer.

For an extended desktop, open **Bridgeway → Use as a Second Screen…** and choose
the receiving PC. Accept the request in its viewer. Once connected, open
**Settings → Displays** on the source PC and position the Bridgeway virtual
monitor to the left or right; Bridgeway does not change the layout automatically.
The receiver displays that monitor fullscreen and sends pointer and keyboard
input back to the source PC. Close the receiver viewer or choose **Stop second
screen** in the Bridgeway menu to end the session.

`bridgewayctl cast` and `bridgewayctl stop <session-id>` remain available as
optional troubleshooting controls.
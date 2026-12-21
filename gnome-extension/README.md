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

Window casting needs `gst-launch-1.0`, `gst-inspect-1.0`,
PipeWire/GStreamer elements, and an H.264 decoder at runtime. The source PC
needs either the GStreamer `vah264enc` or `x264enc` encoder. If the extension
menu does not appear after enabling it, log out and back in to GNOME.

Focus the source window, open **Bridgeway → Share a Window…**, and choose an
online trusted PC. The ScreenCast portal opens on the source PC; choose that
same focused window so its title and hide/restore behavior match the capture.
The source is minimized only after the receiver accepts, and is restored when
the cast stops, is rejected, or fails. The receiver can also stop the session
from **Bridgeway → Incoming Casts… → Accept/Decline**, then close the viewer or
choose **Stop viewing** in its Bridgeway menu. The viewer has no visible menu,
buttons, text, or window border; the capture is cropped at the source to the
focused window's visible content (the top panel, Dash to Dock and any
client-side window shadow are not part of the image), its initial size matches
that window, and it goes fullscreen when the source covers the whole monitor.
Video fills the available viewer area, including fullscreen. Keyboard and
pointer input is relayed to the source PC. The encoded stream keeps its
initial crop and resolution if the source window is resized during a cast.

For Universal Control, assign reciprocal screen edges with `bridgewayctl uc
edge` on both PCs, then choose **Bridgeway → Enable Universal Control** on each
PC. The menu action changes to **Disable Universal Control** while enabled.
If a peer disconnects or GNOME's orange privacy indicator stops input sharing,
Bridgeway disables Universal Control; click **Enable Universal Control** again
after the peer returns or the portal session is stopped. This avoids needing a
terminal command or restarting the daemon.

`bridgewayctl cast` and `bridgewayctl stop <session-id>` remain available as
optional troubleshooting controls.
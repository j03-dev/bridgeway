# Bridgeway

Bridgeway is a native Linux/GNOME continuity layer. PCs signed into the same
GNOME Online Account automatically form a zero-touch LAN peer-to-peer mesh,
with the goal of Handoff/AirDrop-like behavior:

- Universal clipboard
- File and image drop
- Live window casting
- Cross-screen cursor and keyboard (Universal Control)

**Status: Phase 1 + Phase 1.5 + Phase 2, plus GNOME window casting and a
Universal Control MVP.** Identity, discovery, TOFU trust, the QUIC mesh, cloud
sync of `trusted-devices.json`, file/image transfer, clipboard sync, and
interactive window casting work. Universal Control relays relative pointer,
button, scroll and keyboard input across assigned screen edges, with automatic
return through a reciprocal edge; absolute cursor mapping is not implemented.
Screen/second-screen casting is not part of this milestone. See
[Roadmap](#roadmap).

## Current status

| Area | Status |
| --- | --- |
| GNOME Online Accounts discovery + account fingerprint | ✅ Implemented |
| Self-signed Ed25519 device certificate | ✅ Implemented |
| Private key in GNOME Keyring, `0600` file fallback | ✅ Implemented |
| TOFU trust store (`trusted-devices.json`) | ✅ Implemented |
| Rotating HMAC beacon advertised over mDNS | ✅ Implemented |
| QUIC/mTLS mesh with certificate fingerprint check | ✅ Implemented |
| Local D-Bus API (`org.bridgeway.Daemon1`) | ✅ Phase 1 methods + `SendFile` + clipboard + cast + Universal Control |
| `bridgewayctl` CLI | ✅ `status`, `devices`, `revoke`, `sync`, `send`, `clipboard`, `uc enable` / `uc disable` (+ `cast`, `stop`) |
| Cloud sync of `trusted-devices.json` | ✅ Google Drive (when GOA grants Drive scope) / Nextcloud/ownCloud/WebDAV |
| File/image drop over QUIC (`SendFile`, zstd/raw chunks, auto-open) | ✅ Implemented |
| Universal Clipboard (portal lazy fetch, xclip/`wl-clipboard`/file fallback, file-list copy) | ✅ Implemented |
| GNOME Shell Universal Control toggle | ✅ Implemented |
| GNOME Shell Quick Settings, edge drop zones, Nautilus menu | ⏳ Phase 3 |
| Window cast, GTK4 viewer | ✅ Implemented |
| Universal Control / libei | ✅ MVP (relative motion, buttons, scroll, keys, reciprocal-edge return; no absolute cursor mapping) |

## How it works

- **Account**: Bridgeway reads accounts from `org.gnome.OnlineAccounts` over
  the session D-Bus and selects the active primary account (`AttentionNeeded`
  false; provider priority `google`, `nextcloud`, `owncloud`, `ms_graph`). No
  custom auth server, password or PIN is used.
- **Account fingerprint**: `SHA256("bridgeway-v1:" + provider_type + ":" +
  identity)`, where `identity` is the immutable provider user ID.
- **Device identity**: on first start a self-signed Ed25519 X.509 certificate
  is generated with `rcgen`. The key material goes to GNOME Keyring via `oo7`
  when available, and otherwise to
  `~/.local/share/bridgeway/device_identity.json` with mode `0600` (for
  example on niri where no keyring daemon may be running).
- **Discovery**: peers advertise `_bridgeway._udp.local.` over mDNS with TXT
  records `device_id`, `hostname` and `beacon_token`. The beacon is
  `HMAC-SHA256(account_fingerprint, unix_minute)` and rotates every 60 seconds.
  Only peers with a valid beacon from the same account fingerprint are dialed.
- **Transport**: one QUIC connection per pair (`quinn` + `rustls`, ALPN
  `bridgeway/1`, mutual TLS with the device certificate). The peer with the
  lexicographically smaller `device_id` dials, so the pair never opens two
  connections.
- **Trust**: after the handshake, the peer certificate is pinned by its
  SHA-256 fingerprint. On first contact (TOFU) the device is added to
  `trusted-devices.json`; later changes of certificate for a known device ID
  are rejected. Revocation removes the local trust entry and records a
  tombstone so the deletion propagates, blocks re-trust and cannot be undone
  by stale entries.
- **Cloud trust sync**: the daemon merges `trusted-devices.json` with the
  account's cloud copy at startup, after peer/revocation changes, then every
  300 seconds (`BRIDGEWAY_SYNC_INTERVAL_SECS`), and on demand via
  `bridgewayctl sync` / `SyncAccountDevices`. Cloud backends:
  - **Google Drive** private `appDataFolder` using GOA's OAuth2 token. This
    requires GOA built with `google_files` and a token carrying Drive scope;
    upstream GOA defaults `google_files=false`, so on such systems sync
    reports a clear warning and falls back to local-only trust.
  - **Nextcloud / ownCloud / WebDAV** account from GOA at
    `<webdav-root>/Bridgeway/trusted-devices.json` using the account password.
  - Any WebDAV server via `BRIDGEWAY_SYNC_URL` (plus
    `BRIDGEWAY_SYNC_USER`, `BRIDGEWAY_SYNC_PASSWORD`, optional
    `BRIDGEWAY_SYNC_INSECURE=true`), useful for tests or as a fallback when
    GOA lacks Google Drive scope.
  Merge rules: revocations/tombstones always win; devices are keyed by
  `device_id`; a certificate-fingerprint conflict keeps the local pinned
  entry and logs a warning; same-fingerprint entries keep the highest
  `last_seen`.
- **File/image drop**: `SendFile(device_id, file_uri, auto_open)` opens a
  unidirectional QUIC stream carrying `FileStreamHeader` followed by
  length-prefixed chunks. PNG/JPEG/MP4 (and other already-compressed formats)
  are sent raw; other files are chunk-compressed with zstd. The receiver
  writes to a temporary `.part` file, verifies the declared size, atomically
  renames into `~/Downloads/Bridgeway/` (override with
  `BRIDGEWAY_DOWNLOAD_DIR`; collisions get a ` (1)` suffix; filenames are
  sanitized against path traversal) and emits `IncomingFileReceived`. With
  `--show`/`auto_open=true`, video opens with **mpv** and images with
  **Loupe**, falling back to **Totem** when the preferred viewer is missing.
- **Universal Clipboard**: the daemon watches the local clipboard through one
  of four backends (`BRIDGEWAY_CLIPBOARD_BACKEND=auto|xclip|wl|portal|file`):
  - **xclip** (`xclip` over X11/XWayland, preferred when `DISPLAY` is set):
    avoids the transient 1×1 `xdg_toplevel` window that `wl-paste` creates on
    GNOME, which otherwise shows up as a blinking `wl-clipboard` app in the
    dock. Polls every 750 ms via `xclip -target TARGETS`.
  - **wl-clipboard** (`wl-paste`/`wl-copy`, fallback when `DISPLAY`/`xclip`
    is unavailable): works on GNOME and niri Wayland without a portal dialog.
    It uses `wl-paste --watch` when the compositor supports the data-control
    protocol (niri, sway) and falls back to polling otherwise (GNOME/Mutter).
  - **portal** (`org.freedesktop.portal.Clipboard` on a RemoteDesktop
    session): lazy model. A remote offer is claimed locally with
    `SetSelection`; the payload is requested from the peer only when a local
    app pastes (`SelectionTransfer` → `SelectionWrite` →
    `SelectionWriteDone`). Local copies are read with `SelectionRead`. The
    portal may show a permission dialog on first use.
  - **file** (`~/.local/share/bridgeway/clipboard/`, override with
    `BRIDGEWAY_CLIPBOARD_DIR`): last-resort fallback for headless or minimal
    sessions with no Wayland clipboard tools.

  Local changes are announced with `ClipboardOffer { offer_id, mime_types,
  byte_size, sha256 }` (canonical types `text/plain;charset=utf-8`,
  `text/html`, `image/png`, `image/jpeg`, `text/uri-list` with
  `x-special/gnome-copied-files` as an alias; preference order is
  `image/png`, `image/jpeg`, `text/plain`, `text/html`, `text/uri-list`, so
  copying an image from a browser sends the image itself rather than its
  HTML/text fallback and size/hash cover the primary payload). The receiver
  asks for a payload with
  `ClipboardRequest { offer_id, mime_type }`; the owner opens a
  unidirectional QUIC stream with a tagged `DataStreamHeader::Clipboard
  (ClipboardPayloadHeader { offer_id, mime_type, total_bytes })` followed by
  raw length-prefixed chunks (16 MiB limit). The receiver verifies the
  primary payload size/hash, applies it locally and suppresses the resulting
  clipboard echo. Non-portal backends are eager: they fetch the primary type
  when a remote offer arrives; the portal backend keeps the lazy paste-time
  fetch. Copied file lists (`text/uri-list` / `x-special/gnome-copied-files`
  pointing at existing local files) are published as a separate metadata-only
  `ClipboardFilesOffer` and transferred as one `ClipboardFile` unidirectional
  stream per file, then assembled on the receiver into a local `text/uri-list`
  pointing at the downloaded copies (echo suppressed); the latest offer is
  replayed to peers that connect later. When the receiving backend exposes lazy
  `SelectionTransfer` requests (the portal), file bytes are requested only on
  paste. `xclip`, `wl-clipboard`, and the file-store fallback do not expose
  paste requests, so they fetch file bytes eagerly when the offer arrives. To
  require paste-time file transfer, use `BRIDGEWAY_CLIPBOARD_BACKEND=portal` on
  the receiving PC; the portal may ask for RemoteDesktop/Clipboard permission
  on first use.
- **Universal Control**: each local edge assignment (`SetDeviceEdge` /
  `bridgewayctl uc edge`) is persisted in `edges.json`, stored in the mesh and
  propagated to the peer as `EdgeAssignment` (replayed on reconnect). The
  user must enable Universal Control from **Bridgeway → Enable Universal
  Control** in GNOME Shell before the daemon creates InputCapture barriers for
  edges assigned to online peers (one barrier per screen region and edge). On
  niri or headless sessions, the D-Bus API and CLI remain available.
  When the pointer reaches a barrier, the capturing PC offers an `InputHandoff`; the receiving
  PC starts a RemoteDesktop injector session (the portal may prompt for
  permission on first use) and accepts only if the sender previously assigned
  that edge to it. Relative pointer motion, buttons, scroll steps and evdev
  keycodes are then relayed as `PointerMotion` / `PointerButton` /
  `PointerAxis` / `KeyboardKey` frames, gated on an accepted, active session
  in both directions. Capture uses `org.freedesktop.portal.InputCapture` + EIS
  through `reis` on a dedicated thread; injection uses
  `NotifyPointerMotion` / buttons / axis and `NotifyKeyboardKeycode` (not
  keysym). Releasing capture or ending the session (`Super+Alt+Left` on the
  source PC, `bridgewayctl uc release`, the source capture ending, or peer
  disconnect) sends `InputRelease` and releases pressed keys/buttons on the
  receiver. The shortcut restores the source cursor just inside its assigned
  edge. To return by moving the pointer back across a screen edge, assign an
  edge on PC B to PC A as well (for example, A's `right` edge to B and B's
  `left` edge to A). When the injected pointer reaches that reciprocal edge,
  B ends the input session and A restores its cursor. Both PCs need working
  InputCapture and RemoteDesktop portal permissions for two-way control. The
  pointer is hidden on A while its capture is active; cursor positions are not
  mapped between displays, so the source cursor returns to where it entered
  the handoff. `GetInputControlStatus`
  and `InputControlChanged` expose state
  (`disabled | idle | starting | waiting | active | incoming | unavailable`),
  peer, edge, session and detail. If an assigned peer disconnects or GNOME
  invalidates RemoteDesktop (for example, through its orange privacy
  indicator), Bridgeway releases the handoff and disables Universal Control.
  Click **Enable Universal Control** again after the peer returns or the portal
  sharing is stopped; it does not silently re-arm or request a new portal
  session in the background. Absolute cursor mapping, edge/status UI and live
  two-PC portal validation remain follow-ups.
  QUIC connections are retried automatically by the deterministic dialer with
  bounded backoff while a peer remains discovered; mDNS removal stops retries,
  and rediscovery starts them again. Edge assignments stay persisted while a
  peer is offline, but its capture barrier stays off until Universal Control
  is explicitly enabled again. If an outgoing handoff loses its peer, Bridgeway
  releases local capture before best-effort network cleanup; portal release and
  shutdown waits are bounded.
  An unresponsive GNOME portal can still prevent recovery and is reported as
  `unavailable` rather than treated as a successful release.
- **Wire protocol**: length-prefixed `postcard`-serialized frames on a single
  bidirectional control stream (`bridgeway-proto`); unidirectional data
  streams start with a tagged `DataStreamHeader` (`File(FileStreamHeader)` or
  `Clipboard(ClipboardPayloadHeader)` or `ClipboardFile(ClipboardFileHeader)`)
  followed by raw 64 KiB chunks (little-endian `u32` length prefix) or
  zstd-compressed chunks. Clipboard file metadata is exchanged on the control
  stream first; `ClipboardFilesRequest` starts the file streams.

## Requirements

- Linux with a running session D-Bus. The primary target is **GNOME Shell on
  Wayland** (Fedora, Mutter, portals); **niri** and other Wayland/desktop
  sessions are supported as a secondary target through the CLI and D-Bus, with
  no Shell integration.
- Rust 1.85+ (edition 2024; tested with Rust 1.100) and `pkg-config`.
- **GTK4 & Graphene development packages** (required to build `bridgeway-viewer`):
  `gtk4`, `graphene`.
- **GStreamer + PipeWire + H.264 plugins** (required for window casting):
  `gst-launch-1.0`, `gst-inspect-1.0`, `pipewiresrc`, an H.264 encoder
  (`vah264enc` or `x264enc`), and an H.264 decoder (`avdec_h264` or
  `openh264dec`).
- **GNOME Online Accounts** (`goa-daemon`) with an active account (or set
  `BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT` for local dev testing).
- **Portals for Universal Control**: `org.freedesktop.portal.InputCapture`
  (with EIS support) on the capturing PC and
  `org.freedesktop.portal.RemoteDesktop` on the receiving PC. For two-way
  control with automatic return, both PCs need both portal permissions. On
  GNOME these are provided by `xdg-desktop-portal-gnome`; compositors without
  the InputCapture portal report `input control: unavailable`.
- **Clipboard & media auto-open (optional/recommended)**: `xclip`,
  `wl-clipboard`, `mpv` (video), `loupe` (images; `totem` fallback).
- LAN multicast DNS reachable; allow inbound UDP on the daemon's advertised
  port and mDNS UDP `5353` through the firewall.

### System packages by distro

- **Fedora**:
  ```bash
  sudo dnf install pkgconf-pkg-config gtk4-devel graphene-devel \
    gstreamer1 gstreamer1-plugins-base gstreamer1-plugins-good \
    gstreamer1-plugins-ugly gstreamer1-vaapi gstreamer1-plugin-libav \
    pipewire-gstreamer xclip wl-clipboard mpv loupe
  ```
- **Ubuntu / Debian**:
  ```bash
  sudo apt install pkg-config libgtk-4-dev libgraphene-1.0-dev \
    gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-ugly gstreamer1.0-vaapi gstreamer1.0-libav \
    gstreamer1.0-pipewire xclip wl-clipboard mpv loupe
  ```
- **Arch Linux**:
  ```bash
  sudo pacman -S pkgconf gtk4 graphene gstreamer gst-plugins-base \
    gst-plugins-good gst-plugins-ugly gst-vaapi gst-libav \
    gst-plugin-pipewire xclip wl-clipboard mpv loupe
  ```

## Install (GNOME user service + extension)

```bash
./install.sh
```

This builds `bridgewayd`, `bridgewayctl`, and `bridgeway-viewer`, installs them
into `~/.local/bin`, installs the GNOME Shell extension, and installs/enables
`~/.config/systemd/user/bridgeway.service`. Log out and back in to enable the
extension.

## Build

```bash
cargo build --release -p bridgeway-daemon
```

This produces:

- `target/release/bridgewayd` — the daemon
- `target/release/bridgewayctl` — the CLI

## Run

Start the daemon inside your graphical session:

```bash
./target/release/bridgewayd
```

Useful log levels:

```bash
RUST_LOG=bridgeway=debug ./target/release/bridgewayd
```

On startup the daemon logs the device ID, hostname, certificate fingerprint,
mesh address and active account fingerprint. If GOA is configured it selects
the account automatically. Otherwise set a shared development fingerprint:

```bash
export BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT=$(printf 'ab%.0s' {1..32})
./target/release/bridgewayd
```

Use the **same** `BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT` on every PC you want to
test together. This fallback is for development only and is not production
authentication.

Clipboard backend selection is automatic (`xclip` when `DISPLAY` and `xclip`
are available, then `wl`, then portal, then file) and can be forced for
debugging:

```bash
BRIDGEWAY_CLIPBOARD_BACKEND=xclip ./target/release/bridgewayd
BRIDGEWAY_CLIPBOARD_BACKEND=wl ./target/release/bridgewayd
BRIDGEWAY_CLIPBOARD_BACKEND=portal ./target/release/bridgewayd
BRIDGEWAY_CLIPBOARD_BACKEND=file BRIDGEWAY_CLIPBOARD_DIR=/tmp/bw-clip ./target/release/bridgewayd
```

## CLI usage

In another terminal:

```bash
./target/release/bridgewayctl status
./target/release/bridgewayctl devices
./target/release/bridgewayctl revoke <device_id>
./target/release/bridgewayctl sync
./target/release/bridgewayctl clipboard
# Send a file; --show requests auto-open on the receiver
./target/release/bridgewayctl send --to "<device_id or hostname>" ./screenshot.png
./target/release/bridgewayctl send --show --to "<device_id or hostname>" ./video.mp4
# Universal Control: configure reciprocal edges and enable it in the GNOME Shell menu
./target/release/bridgewayctl uc status
./target/release/bridgewayctl uc enable
./target/release/bridgewayctl uc disable
# On PC A, assign its right edge to PC B
./target/release/bridgewayctl uc edge "<device_id or hostname>" right
# On PC B, assign its left edge to PC A
./target/release/bridgewayctl uc edge "<device_id or hostname>" left
./target/release/bridgewayctl uc release
./target/release/bridgewayctl devices
./target/release/bridgewayctl uc status
# Follow daemon diagnostics if a peer or capture barrier does not recover
journalctl --user -u bridgeway.service -f
```

Example `status` output once two PCs are connected:

```text
account: google
fingerprint: 0123...cdef
<device_id>  <hostname>  online=true  nearby=true  edge=none
clipboard: wl-clipboard
input control: idle
```

Local data files (under `${XDG_DATA_HOME:-~/.local/share}/bridgeway/`):

- `device_identity.json` — certificate and key when keyring is unavailable
  (mode `0600`)
- `trusted-devices.json` — TOFU trust cache document:
  `{ version, devices: [{ device_id, hostname, sha256_cert_fingerprint, last_seen }], revoked: [{ device_id, revoked_at }] }`.
  The legacy plain-array device format is still accepted on load.
- `clipboard/` — file-store clipboard fallback (`selection.json` + payload
  files), used only when `BRIDGEWAY_CLIPBOARD_BACKEND=file` or as a fallback.
- `edges.json` — local screen-edge assignments keyed by peer `device_id`
  (`left | right | top | bottom`); override with `BRIDGEWAY_EDGES_FILE`.

## Local D-Bus API

- Service: `org.bridgeway.Daemon1`
- Object path: `/org/bridgeway/Daemon`
- Interface: `org.bridgeway.Daemon1`

Inspect it with:

```bash
busctl --user introspect org.bridgeway.Daemon1 /org/bridgeway/Daemon
```

### Methods

| Method | Signature | Notes |
| --- | --- | --- |
| `GetActiveAccount` | `() -> (bss)` | `(available, provider_type, account_fingerprint)` |
| `SyncAccountDevices` | `() -> u` | Fetch/merge/push cloud trust cache; returns trusted device count. Returns a D-Bus error when cloud sync fails (e.g. GOA token lacks Google Drive scope). Without a cloud backend, returns local count |
| `GetAccountDevices` | `() -> a(ssbbs)` | `(device_id, name, is_online, is_nearby, assigned_edge)` |
| `SetDeviceEdge` | `(ss)` | `device_id`, one of `left`, `right`, `top`, `bottom`, `none`; persisted in `edges.json` and propagated to the peer |
| `RevokeDevice` | `(s) -> b` | Remove a device from local trust store |
| `SendFile` | `(ssb) -> s` | `(device_id, file_uri_or_path, auto_open)`; returns `transfer_id` and streams over QUIC in the background |
| `GetClipboardStatus` | `() -> (ssss)` | `(backend, local_offer_id, remote_offer_id, last_mime_type)` for the Universal Clipboard |
| `CastWindow` | `(ss) -> s` | Starts a window cast to a trusted online device |
| `CastWindowWithSize` | `(ssuu) -> s` | Starts a cast using the focused GNOME window's width and height |
| `CastWindowWithCrop` | `(ssuuuuuu) -> s` | Starts a cast cropped to the focused window's visible content (removes CSD shadow/margins) |
| `GetPendingCastOffers` | `() -> a(sssuu)` | Pending `(session_id, from_device, title, width, height)` requests |
| `AcceptCast` | `(s)` | Accepts a pending incoming window cast |
| `RejectCast` | `(s)` | Rejects a pending incoming window cast |
| `StopSession` | `(s)` | Stops an active cast session |
| `GetInputControlEnabled` | `() -> b` | Whether Universal Control was explicitly enabled on this PC |
| `SetInputControlEnabled` | `(b) -> b` | Enable or disable Universal Control; disabling releases sessions and stops capture |
| `GetInputControlStatus` | `() -> (sssss)` | `(state, peer_device, edge, session_id, detail)` for Universal Control; state is `disabled`, `idle`, `starting`, `waiting`, `active`, `incoming` or `unavailable` |
| `ReleaseInputSession` | `(s) -> b` | Releases the active Universal Control session (empty `session_id` releases whichever is active); returns whether a session was released |

### Signals

- `DeviceStatusChanged(device_id, name, is_online, is_nearby)`
- `IncomingFileReceived(from_device, local_path, mime_type, auto_opened)`
  (emitted after a received file is saved; `auto_opened` reflects whether a
  viewer process was actually launched)
- `IncomingCastOffered(session_id, from_device, title, width, height)`
  (emitted when the receiver has a pending window-cast request)
- `IncomingCastStarted(session_id, from_device, title, kind)`
  (emitted after the receiver accepts and its viewer starts)
- `CastSessionChanged(session_id, peer_id, state)`
  (`active`, `stopped`, or `rejected`)
- `InputControlChanged(state, peer_device, edge, session_id, detail)`
  (emitted when the Universal Control state changes)

## Workspace layout

| Crate | Purpose |
| --- | --- |
| `bridgeway-proto` | Wire frames and length-prefixed `postcard` codec |
| `bridgeway-goa` | GOA account discovery and fingerprint over session D-Bus |
| `bridgeway-identity` | Ed25519 identity, key storage, beacon HMAC, TOFU trust store |
| `bridgeway-net` | mDNS discovery and QUIC/mTLS mesh |
| `bridgeway-sync` | Cloud `trusted-devices.json` sync (Google Drive, WebDAV/Nextcloud) and merge rules |
| `bridgeway-clipboard` | Local clipboard backends: portal (lazy), `xclip`, `wl-clipboard` and file store |
| `bridgeway-daemon` | `bridgewayd` daemon, clipboard and Universal Control coordinators, D-Bus interface and `bridgewayctl` CLI |
| `bridgeway-media` | Screen/window capture, GStreamer encode, RemoteDesktop input injection and InputCapture/EIS barriers |
| `bridgeway-viewer` | GTK4 viewer for incoming casts |

GNOME Shell integration is provided by `gnome-extension`.

## Testing

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

The end-to-end local mesh test (two in-process peers discover each other over
mDNS, complete the QUIC/mTLS handshake, TOFU-trust each other, transfer a file,
exchange a clipboard offer/request/payload, negotiate Universal Control
edge/handoff/input relay/release and exercise casts) is ignored by default
because it needs multicast DNS:

```bash
cargo test -p bridgeway-net --test mesh -- --ignored --nocapture
```

File-transfer and clipboard stream unit tests (zstd/raw chunk round-trip,
filename sanitization, truncation cleanup, collision naming, tagged data
stream headers, clipboard payload size limits) plus the file-store clipboard
tests run as part of `cargo test --workspace` and can be run alone with:

```bash
cargo test -p bridgeway-net --lib
cargo test -p bridgeway-clipboard
```

The cloud sync crate runs its own mock WebDAV test (merge, push, revocation
propagation, MKCOL/PUT):

```bash
cargo test -p bridgeway-sync
```

A quick D-Bus smoke test in an isolated session (with the development
fingerprint):

```bash
dbus-run-session -- bash -lc '
  export BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT=$(printf "ab%.0s" {1..32})
  ./target/debug/bridgewayd &
  sleep 3
  ./target/debug/bridgewayctl status
  kill %1
'
```

## Testing the mesh between two PCs

1. Put both PCs on the same LAN.
2. Configure the same GNOME Online Account on both, or export the same
   `BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT` on both.
3. Start `bridgewayd` on both.
4. Allow UDP multicast (mDNS) and the daemon's advertised UDP port through the
   firewall. The port is random and shown in the daemon log
   (`mesh listening on 0.0.0.0:<port>`).
5. After a few seconds, `bridgewayctl status` on each PC should list the other
   with `online=true nearby=true`. `trusted-devices.json` gains the peer on
   first contact.
6. `bridgewayctl send --to "<device or hostname>" <file>` transfers the file to
   `~/Downloads/Bridgeway/` on the peer; add `--show` to auto-open images/videos.
7. Copy text, HTML or an image on one PC; on the other PC, `bridgewayctl
   clipboard` should show the remote offer and pasting (Ctrl+V) should fetch
   the payload only at that moment with the portal backend.
8. Universal Control: on PC A assign its right edge to PC B and on PC B
   assign its left edge to PC A:
   `bridgewayctl uc edge "<PC B>" right` on A and
   `bridgewayctl uc edge "<PC A>" left` on B. Then on **both PCs**, open the
   GNOME Shell **Bridgeway** menu and click **Enable Universal Control**.
   Move the pointer into the assigned edge and accept the InputCapture /
   RemoteDesktop portal prompts if shown on first use.
   `bridgewayctl uc status` shows `waiting`/`active` on the
   capturing PC and `incoming` on the receiver; `bridgewayctl uc release` ends
   the session. Compositors without the InputCapture portal report
   `unavailable`.
   If a peer disconnects or GNOME's orange privacy indicator stops input
   sharing, Bridgeway releases the handoff and disables Universal Control.
   After the peer returns or sharing is stopped, click **Enable Universal
   Control** again on the affected PC; this explicitly retries portal setup.
   In niri or a headless session, use `bridgewayctl uc enable` on the affected
   PC instead. No daemon restart should be needed. If GNOME cancels the portal
   request, check `bridgewayctl uc status` and click the button to retry.
   A discovered peer is retried automatically after a QUIC disconnect with
   bounded backoff; persisted edges remain configured but capture stays off
   until the user enables Universal Control again. If a handoff's peer
   disappears, Bridgeway prioritizes releasing local capture before best-effort network cleanup; a
   portal that does not respond is reported as unavailable. Diagnose recovery
   with `bridgewayctl devices`, `bridgewayctl uc status`, and
   `journalctl --user -u bridgeway.service --since "10 minutes ago" --no-pager`.
9. `bridgewayctl revoke <device_id>` removes local trust and triggers a cloud
   sync when a backend is available, so other PCs receive the revocation
   tombstone on their next sync. Without cloud sync, revocation stays local.

Running two `bridgewayd` instances on the same PC is not useful: they derive
the same `device_id` from `/etc/machine-id` and ignore each other.

## Roadmap

1. **Phase 1** — GOA identity + zero-touch QUIC mesh, working first on GNOME
   through the daemon + D-Bus API, with `bridgewayctl` as the headless
   fallback. **Current state.**
2. **Phase 1.5** — Cloud sync of `trusted-devices.json` (Google Drive
   `appDataFolder`, Nextcloud `/Bridgeway/trusted-devices.json`, WebDAV
   override), revocation tombstones and conflict handling. **Implemented;**
   Google Drive requires a GOA build with `google_files` enabled.
3. **Phase 2** — File/image drop with auto-open and Universal Clipboard
   (**done**: QUIC data streams, zstd/raw chunks, `SendFile`, `bridgewayctl
   send`, mpv/Loupe/Totem auto-open; clipboard offers/requests/payload streams,
   portal lazy `SetSelection`/`SelectionTransfer`/`SelectionRead`/
   `SelectionWrite`, `xclip`, `wl-clipboard` and file-store fallbacks).
4. **Phase 3** — GNOME Shell Quick Settings, edge drag/drop zones, Nautilus
   menu (primary UI); niri fallback through CLI/keybindings.
5. **Phase 4** — Window capture with ScreenCast + GStreamer encode, GTK4 viewer
   and basic input return (**implemented**). Screen/second-screen casting is
   out of scope.
6. **Phase 5** — Universal Control barriers and libei (`reis`) handoff
   (**MVP implemented**: InputCapture barriers + EIS capture, QUIC
   handoff/relay/release, RemoteDesktop injection, persistent edges, D-Bus/CLI
   status and release, plus explicit GNOME Shell activation and automatic return
   through a reciprocal edge when configured on both PCs). Absolute cursor
   mapping, multi-monitor mapping and edge UI remain; live two-PC portal behavior
   is still unvalidated.

## Known limitations

- This is a foundation, not yet an AirDrop/Handoff replacement: Universal
  Control is MVP-only and broader desktop integration is still missing. File
  transfer has no progress/UI notification yet (CLI + D-Bus signal only);
  auto-open requires `mpv`, `loupe` or `totem` to be installed.
- Clipboard payloads are limited to 16 MiB. The portal backend follows the
  lazy paste-time fetch but may prompt for a RemoteDesktop/Clipboard session
  permission on first start (GNOME); the `wl-clipboard` backend is eager for
  non-portal receivers (it fetches the primary MIME type on offer and applies
  it with `wl-copy`, so secondary HTML/image types are fetched lazily only by
  portal receivers), and `wl-paste --watch` falls back to 750 ms polling on
  compositors without the data-control protocol (GNOME/Mutter). On GNOME,
  `wl-paste`/`wl-copy` create a transient 1×1 `xdg_toplevel` window that
  appears as a blinking `wl-clipboard` dock icon; auto selection therefore
  prefers `xclip` via XWayland when `DISPLAY` is set.
- Cloud `trusted-devices.json` is a central trust cache, not an authentication
  authority. Google Drive sync depends on GOA being built with `google_files`
  (disabled by default upstream; e.g. Fedora's GOA 3.58 lacks Drive scope). In
  that case sync reports the missing scope and the daemon continues with
  local-only trust; use a Nextcloud/WebDAV account or `BRIDGEWAY_SYNC_URL` as
  the backend instead. Offline concurrent pushes converge through merge on the
  next sync, using last-writer `last_seen` and sticky revocation tombstones.
- The GNOME Shell extension provides window-cast actions and the Universal
  Control toggle; Quick Settings, edge zones and Nautilus integration are not
  implemented. Window
  casts crop the monitor-sized ScreenCast canvas to the focused window's
  visible content at start (including removing client-side shadows/margins),
  so panels/docks are not included in the image and the viewer opens at the
  source window size (fullscreen when the source covers the monitor).
  `bridgewayctl cast` does not pass window dimensions and still captures the
  full monitor canvas; resizing the source window during a cast does not
  update the crop/resolution until the cast is restarted.
- Universal Control is an MVP: it relays relative motion, buttons, scroll and
  keycodes only, with no absolute cursor mapping. Automatic return requires a
  reciprocal edge assignment on the receiver; otherwise use
  `bridgewayctl uc release` or end the source capture. Live two-PC portal
  behavior is still unvalidated. It requires `org.freedesktop.portal.InputCapture` on the
  capturing PC and `org.freedesktop.portal.RemoteDesktop` on the receiver;
  missing portals yield `input control: unavailable`, and a portal permission
  prompt can appear on first use or after you explicitly re-enable Universal
  Control from the GNOME Shell menu. A peer disconnect or invalid portal
  session disables capture until the user clicks the extension button again;
  GNOME may require renewed consent. Edges are assigned explicitly per device
  and barriers are active only while Universal Control is enabled and the
  assigned peer is online; GNOME Shell edge visualization is not implemented.
- The first run may wait up to a couple of seconds for GNOME Keyring service
  activation before falling back to the local `0600` file.
- If a firewall blocks mDNS or inbound UDP on the advertised QUIC port, peers
  will not connect.

For agent/design context, API gotchas and open questions, see
[`AGENTS.md`](AGENTS.md).

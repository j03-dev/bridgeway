# Bridgeway

Bridgeway is a native Linux/GNOME continuity layer. PCs signed into the same
GNOME Online Account automatically form a zero-touch LAN peer-to-peer mesh,
with the goal of Handoff/AirDrop-like behavior:

- Universal clipboard
- File and image drop
- Live window casting
- Screen mirroring / extended display
- Cross-screen cursor and keyboard (Universal Control)

**Status: Phase 1 + Phase 1.5 cloud trust sync.** Identity, discovery, TOFU
trust, the QUIC mesh and cloud sync of `trusted-devices.json` work (with
backend caveats below). Clipboard, file transfer, casting and desktop UI are
not implemented yet. See [Roadmap](#roadmap).

## Current status

| Area | Status |
| --- | --- |
| GNOME Online Accounts discovery + account fingerprint | ✅ Implemented |
| Self-signed Ed25519 device certificate | ✅ Implemented |
| Private key in GNOME Keyring, `0600` file fallback | ✅ Implemented |
| TOFU trust store (`trusted-devices.json`) | ✅ Implemented |
| Rotating HMAC beacon advertised over mDNS | ✅ Implemented |
| QUIC/mTLS mesh with certificate fingerprint check | ✅ Implemented |
| Local D-Bus API (`org.bridgeway.Daemon1`) | ✅ Phase 1 methods |
| `bridgewayctl` CLI | ✅ `status`, `devices`, `revoke`, `sync` |
| Cloud sync of `trusted-devices.json` | ✅ Google Drive (when GOA grants Drive scope) / Nextcloud/ownCloud/WebDAV |
| Clipboard, file/image transfer | ⏳ Phase 2 |
| GNOME Shell Quick Settings, edge drop zones, Nautilus menu | ⏳ Phase 3 |
| Window/screen cast, GTK4 viewer | ⏳ Phase 4 |
| Universal Control / libei | ⏳ Phase 5 |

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
- **Wire protocol**: length-prefixed `postcard`-serialized frames on a single
  bidirectional control stream (`bridgeway-proto`).

## Requirements

- Linux with a running session D-Bus (niri, GNOME, or another Wayland/desktop
  session).
- Rust 1.85+ (edition 2024; tested with Rust 1.100).
- For real accounts: GNOME Online Accounts (`goa-daemon`) with an active
  account. Without GOA, the development fallback below can be used.
- LAN multicast DNS should be reachable; for a two-PC test, allow inbound UDP
  on the daemon's advertised port (and mDNS UDP 5353) through the firewall.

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

## CLI usage

In another terminal:

```bash
./target/release/bridgewayctl status
./target/release/bridgewayctl devices
./target/release/bridgewayctl revoke <device_id>
./target/release/bridgewayctl sync
```

Example `status` output once two PCs are connected:

```text
account: google
fingerprint: 0123...cdef
<device_id>  <hostname>  online=true  nearby=true  edge=none
```

Local data files (under `${XDG_DATA_HOME:-~/.local/share}/bridgeway/`):

- `device_identity.json` — certificate and key when keyring is unavailable
  (mode `0600`)
- `trusted-devices.json` — TOFU trust cache document:
  `{ version, devices: [{ device_id, hostname, sha256_cert_fingerprint, last_seen }], revoked: [{ device_id, revoked_at }] }`.
  The legacy plain-array device format is still accepted on load.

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
| `SetDeviceEdge` | `(ss)` | `device_id`, one of `left`, `right`, `top`, `bottom`, `none` |
| `RevokeDevice` | `(s) -> b` | Remove a device from local trust store |
| `SendFile` | `(ssb) -> s` | Returns `NotSupported` until Phase 2 |
| `CastWindow` | `(ss) -> s` | Returns `NotSupported` until Phase 4 |
| `CastScreen` | `(sb) -> s` | Returns `NotSupported` until Phase 4 |
| `StopSession` | `(s)` | Returns `NotSupported` until Phase 4 |

### Signals

- `DeviceStatusChanged(device_id, name, is_online, is_nearby)`
- `IncomingFileReceived(from_device, local_path, mime_type, auto_opened)`
  (declared for Phase 2, not emitted yet)
- `IncomingCastStarted(session_id, from_device, title, kind)`
  (declared for Phase 4, not emitted yet)

## Workspace layout

| Crate | Purpose |
| --- | --- |
| `bridgeway-proto` | Wire frames and length-prefixed `postcard` codec |
| `bridgeway-goa` | GOA account discovery and fingerprint over session D-Bus |
| `bridgeway-identity` | Ed25519 identity, key storage, beacon HMAC, TOFU trust store |
| `bridgeway-net` | mDNS discovery and QUIC/mTLS mesh |
| `bridgeway-sync` | Cloud `trusted-devices.json` sync (Google Drive, WebDAV/Nextcloud) and merge rules |
| `bridgeway-daemon` | `bridgewayd` daemon, D-Bus interface and `bridgewayctl` CLI |

Planned crates for later phases: `bridgeway-clipboard`, `bridgeway-media`,
`bridgeway-viewer`, plus GNOME Shell/Nautilus integrations.

## Testing

```bash
cargo check --workspace --all-targets
cargo test --workspace
```

The end-to-end local mesh test (two in-process peers discover each other over
mDNS, complete the QUIC/mTLS handshake and TOFU-trust each other) is ignored
by default because it needs multicast DNS:

```bash
cargo test -p bridgeway-net --test mesh -- --ignored --nocapture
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
6. `bridgewayctl revoke <device_id>` removes local trust and triggers a cloud
   sync when a backend is available, so other PCs receive the revocation
   tombstone on their next sync. Without cloud sync, revocation stays local.

Running two `bridgewayd` instances on the same PC is not useful: they derive
the same `device_id` from `/etc/machine-id` and ignore each other.

## Roadmap

1. **Phase 1** — GOA identity + zero-touch QUIC mesh, niri-first via D-Bus +
   CLI. **Current state.**
2. **Phase 1.5** — Cloud sync of `trusted-devices.json` (Google Drive
   `appDataFolder`, Nextcloud `/Bridgeway/trusted-devices.json`, WebDAV
   override), revocation tombstones and conflict handling. **Implemented;**
   Google Drive requires a GOA build with `google_files` enabled.
3. **Phase 2** — Universal Clipboard (portal offers, lazy payload fetch) and
   file/image drop with auto-open: **mpv preferred for video**, Loupe for
   images, Totem fallback.
4. **Phase 3** — GNOME Shell Quick Settings, edge drag/drop zones, Nautilus
   menu; niri equivalents through CLI/keybindings.
5. **Phase 4** — Window/screen capture with ScreenCast + GStreamer encode,
   GTK4 viewer, basic input return; extended display remains experimental.
6. **Phase 5** — Universal Control barriers and libei (`reis`) handoff
   (spike-level).

## Known limitations

- This is a foundation, not yet an AirDrop/Handoff replacement: no clipboard,
  file transfer, casting, or desktop UI.
- Cloud `trusted-devices.json` is a central trust cache, not an authentication
  authority. Google Drive sync depends on GOA being built with `google_files`
  (disabled by default upstream; e.g. Fedora's GOA 3.58 lacks Drive scope). In
  that case sync reports the missing scope and the daemon continues with
  local-only trust; use a Nextcloud/WebDAV account or `BRIDGEWAY_SYNC_URL` as
  the backend instead. Offline concurrent pushes converge through merge on the
  next sync, using last-writer `last_seen` and sticky revocation tombstones.
- GNOME Shell extensions and Quick Settings are not implemented; the primary
  target is niri via D-Bus + CLI.
- The first run may wait up to a couple of seconds for GNOME Keyring service
  activation before falling back to the local `0600` file.
- If a firewall blocks mDNS or inbound UDP on the advertised QUIC port, peers
  will not connect.

For agent/design context, API gotchas and open questions, see
[`AGENTS.md`](AGENTS.md).

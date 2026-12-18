# Bridgeway

Bridgeway is a native Linux/GNOME continuity layer. PCs signed into the same
GNOME Online Account automatically form a zero-touch LAN peer-to-peer mesh,
with the goal of Handoff/AirDrop-like behavior:

- Universal clipboard
- File and image drop
- Live window casting
- Screen mirroring / extended display
- Cross-screen cursor and keyboard (Universal Control)

**Status: early Phase 1.** Identity, discovery, TOFU trust and the QUIC mesh
work. Clipboard, file transfer, casting and desktop UI are not implemented
yet. See [Roadmap](#roadmap).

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
| `bridgewayctl` CLI | ✅ `status`, `devices`, `revoke` |
| Cloud sync of `trusted-devices.json` | ⏳ Phase 1.5 (stubbed) |
| Clipboard, file/image transfer | ⏳ Phase 2 |
| GNOME Shell Quick Settings, edge drop zones, Nautilus menu | ⏳ Phase 3 |
| Window/screen cast, GTK4 viewer | ⏳ Phase 4 |
| Universal Control / libei | ⏳ Phase 5 |

## How it works

- **Account**: Bridgeway reads accounts from `org.gnome.OnlineAccounts` over
  the session D-Bus and selects the active primary account (`AttentionNeeded`
  false; provider priority `google`, `nextcloud`, `ms_graph`). No custom auth
  server, password or PIN is used.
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
  are rejected. Revocation removes the local trust entry.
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
- `trusted-devices.json` — TOFU trust cache with entries
  `{ device_id, hostname, sha256_cert_fingerprint, last_seen }`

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
| `SyncAccountDevices` | `() -> u` | Phase 1: returns local trust count; cloud sync in Phase 1.5 |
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
6. `bridgewayctl revoke <device_id>` removes local trust. Cloud propagation of
   revocations is not implemented yet (Phase 1.5).

Running two `bridgewayd` instances on the same PC is not useful: they derive
the same `device_id` from `/etc/machine-id` and ignore each other.

## Roadmap

1. **Phase 1** — GOA identity + zero-touch QUIC mesh, niri-first via D-Bus +
   CLI. **Current state.**
2. **Phase 1.5** — Cloud sync of `trusted-devices.json` using the GOA OAuth2
   token (Google Drive `appDataFolder` or Nextcloud
   `/Bridgeway/trusted-devices.json`), revocation propagation, conflict
   handling.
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
- Cloud `trusted-devices.json` is a central trust cache; it is not synced yet,
  and revocation is currently local only.
- GNOME Shell extensions and Quick Settings are not implemented; the primary
  target is niri via D-Bus + CLI.
- The first run may wait up to a couple of seconds for GNOME Keyring service
  activation before falling back to the local `0600` file.
- If a firewall blocks mDNS or inbound UDP on the advertised QUIC port, peers
  will not connect.

For agent/design context, API gotchas and open questions, see
[`AGENTS.md`](AGENTS.md).

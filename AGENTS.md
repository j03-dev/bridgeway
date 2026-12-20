# AGENTS.md

## Workspace state and boundaries
- This is the Bridgeway workspace at `/home/manohy/Projects/bridgeway`. It is a Rust workspace with `bridgeway-proto`, `bridgeway-goa`, `bridgeway-identity`, `bridgeway-net`, `bridgeway-sync`, `bridgeway-clipboard`, `bridgeway-daemon` (`bridgewayd` + `bridgewayctl`).
- Verified commands from this workspace: `cargo check --workspace --all-targets`, `cargo test --workspace`, and the mDNS/QUIC integration test `cargo test -p bridgeway-net --test mesh -- --ignored`.
- `bridgewayd` uses `BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT` as a dev-only fallback when GOA is unavailable; do not treat it as production auth.
- Keep all changes inside this directory. Do not scaffold into sibling project directories or the parent workspace.
- Do not invent build/test/lint commands. Verify against files added here before claiming one.
- User writes mostly in French; respond in French unless they switch language.

## Product vision
- Bridgeway is a native Linux/GNOME continuity layer: PCs signed into the same GNOME Online Account automatically form a zero-touch LAN P2P mesh.
- Goal is Handoff/AirDrop-like behavior: clipboard, file/image drop, window cast, screen mirror/extend, and cross-screen cursor/keyboard.
- Trust anchor is the account already configured in GNOME Settings → Online Accounts. No custom auth server, new password, or PIN.
- Non-goal: OS theme or dotfile sync. Stay focused on real-time sharing/casting/continuity.
- User-provided spec is the source of truth until code/config exists; once code exists, trust executable sources over prose.

## Target environment (resolved)
- Primary target is the user's current machine: **niri** (Wayland compositor). GNOME Shell extensions are unavailable there, so Phase 1–2 must work through session D-Bus + CLI with no Shell integration.
- GNOME is also used and stays a secondary target. The user can switch to GNOME ("on peut basculer sur gnome si tu veux"), but this is optional, not required for the first working version.
- No strict GNOME/portal version floor yet: prefer graceful degradation. If a portal is missing, log clearly and fall back to CLI/file-based behavior instead of failing silently. Define exact versions later.
- GNOME Keyring may not be running under niri: identity code must fall back to a restricted local key file (`~/.local/share/bridgeway/device_key.der`, mode `0600`) when `oo7`/`org.freedesktop.secrets` is unavailable.
- Quick Settings panel, glowing edge zones and drag/drop are GNOME-Shell-specific (Phase 3). On niri, use D-Bus + CLI status and keyboard/file-manager actions instead.

## Identity and trust
- Read accounts over session D-Bus: `org.gnome.OnlineAccounts`, `GetManagedObjects()` on the ObjectManager root `/org/gnome/OnlineAccounts` (not `/Accounts`; the latter only contains account child objects).
- Select active primary account: `AttentionNeeded == false`, prioritize `google`, `nextcloud`, `ms_graph`.
- Fingerprint: `SHA256("bridgeway-v1:" + provider_type + ":" + identity)`, where `identity` is the immutable provider user ID.
- Generate a self-signed Ed25519 X.509 cert on first start (`rcgen`); store private key in GNOME Keyring via `oo7`/`org.freedesktop.secrets`, with the restricted-file fallback described above.
- Use `org.gnome.OnlineAccounts.OAuth2Based.GetAccessToken()` (signature `si`: token + expires_in) for Google Drive `appDataFolder`, and `PasswordBased.GetPassword()` + `Files.Uri` for Nextcloud/ownCloud/WebDAV `/Bridgeway/trusted-devices.json`.
- Upstream GOA `google_files` meson option defaults to false; Fedora GOA 3.58 exposes no Drive scope/Files interface, so Google Drive sync returns a clear `InsufficientScope` warning and local-only trust continues. Use a Nextcloud/WebDAV account or the `BRIDGEWAY_SYNC_URL` WebDAV override for working cloud sync.
- Entry shape: `{ device_id, hostname, sha256_cert_fingerprint, last_seen }`. Cache locally in `~/.local/share/bridgeway/` for offline LAN discovery. The persisted/synced document is `{ version, devices, revoked: [{ device_id, revoked_at }] }`; legacy plain-array JSON is still accepted on load.
- Trust policy (resolved): **TOFU + explicit revocation**. A brand-new device is trusted on first contact and recorded in `trusted-devices.json`; revocation removes the device, writes a tombstone, blocks re-trust and propagates through sync. The cloud file is a trust cache, not a central authentication authority. Merge rules: tombstones always win, devices keyed by `device_id`, fingerprint conflict keeps local pin, max `last_seen` wins. On GNOME Shell, surface a visible indicator; on niri, use logs + `bridgewayctl status`.

## Discovery and transport
- Beacon: `HMAC-SHA256(account_fingerprint, unix_minute)`, rotated every 60s.
- Advertise `_bridgeway._udp.local.` via mDNS with TXT records `device_id`, `hostname`, `beacon_token`. Optional BLE advertisement via BlueZ with truncated token; proximity gate RSSI > -65 dBm.
- On valid beacon match, open QUIC/mTLS with `quinn` + `rustls`, verify peer cert fingerprint against `trusted-devices.json`. No "Accept connection?" prompt for already-trusted devices.
- Single QUIC connection; length-prefixed postcard/serde frames. To avoid duplicate links, the peer with the lexicographically smaller `device_id` dials the other.

## Functional modules
- A — Universal Clipboard: clipboard backends expose `text/plain;charset=utf-8`, `text/html`, `image/png`, `image/jpeg`, and `text/uri-list` (alias `x-special/gnome-copied-files`), primary preference order `image/png`, `image/jpeg`, `text/plain`, `text/html`, `text/uri-list`. Send `ClipboardOffer { offer_id, mime_types, byte_size, sha256 }`; receiver claims ownership and lazily requests payload only on paste (portal) or eagerly for non-portal backends. Copied files use a metadata-only `ClipboardFilesOffer`; selected files stream as `ClipboardFile` streams and are assembled into a local `text/uri-list` pointing at the received copies.
- B — File/Image Drop: drag from Nautilus/browser to screen edge, Nautilus right-click `Send to [PC B Name]` / `Show Image on [PC B Name]`, or `bridgeway send --show --to "Laptop-B" screenshot.png`. Receiver streams to `~/Downloads/Bridgeway/`, optionally auto-opens in Loupe/Totem or notifies with an Open button. Compress with zstd for compressible files, raw for PNG/JPG/MP4.
- C — Live Window Cast: app keeps executing on PC A. Trigger via `Meta.GrabOp.MOVING` past assigned edge or "Cast Window to [PC B Name]". Capture via ScreenCast window session; encode `pipewiresrc ! videoconvert ! vaapih264enc low-latency=true bitrate=12000 ! h264parse ! rtph264pay`; GNOME Shell hides source window on PC A; GTK4 borderless viewer on PC B matches title/aspect ratio; return normalized `[0.0,1.0]` mouse/keyboard via RemoteDesktop/libei. Closing viewer or "Recall Window" restores source.
- D — Screen Sharing: mirror full monitor to fullscreen viewer. Extended Display creates a virtual monitor on PC A and streams it fullscreen to PC B.
- E — Universal Control: InputCapture portal traps pointer at shared screen edge; relay relative deltas, scroll, and keycodes via libei (`reis`) over QUIC to PC B's RemoteDesktop portal.

## Local D-Bus API (`org.bridgeway.Daemon1`)
- Methods: `GetActiveAccount() -> (bss)`, `SyncAccountDevices() -> u`, `GetAccountDevices() -> a(ssbbs)`, `SetDeviceEdge(s device_id, s edge)`, `SendFile(s device_id, s file_uri, b auto_open) -> s transfer_id`, `GetClipboardStatus() -> (ssss)`, `CastWindow(s device_id, s window_title) -> s session_id`, `CastScreen(s device_id, b extend_virtual) -> s session_id`, `StopSession(s session_id)`.
- `GetClipboardStatus` returns `(backend, local_offer_id, remote_offer_id, last_mime_type)`; backend is `starting | xclip | wl-clipboard | portal | file-store | unavailable`.
- Edge values: `left | right | top | bottom | none`. Device tuples are `(device_id, name, is_online, is_nearby, assigned_edge)`.
- Signals: `DeviceStatusChanged(s device_id, s name, b is_online, b is_nearby)`, `IncomingFileReceived(s from_device, s local_path, s mime_type, b auto_opened)`, `IncomingCastStarted(s session_id, s from_device, s title, s kind)` where kind is `window | screen`.
- Consumers: CLI/headless first (niri), then GNOME Shell extension and Nautilus extension when running under GNOME.

## Wire protocol (bridgeway-proto)
- Stream 0, bidirectional control: `Hello { device_id, beacon_token, capabilities }`, `ClipboardOffer`, `ClipboardRequest { offer_id, mime_type }`, `ClipboardFilesOffer { offer_id, files }`, `ClipboardFilesRequest { offer_id }`, `CastOffer { session_id, kind, title, width, height, codec }`, `CastAck { session_id, accepted }`, `InputEvent { session_id, event_type, x_norm, y_norm, button_or_key, state }`.
- Unidirectional data streams start with a tagged `DataStreamHeader` enum: `File(FileStreamHeader { transfer_id, filename, mime_type, total_bytes, auto_open, compression })`, `Clipboard(ClipboardPayloadHeader { offer_id, mime_type, total_bytes })`, `ClipboardFile(ClipboardFileHeader { offer_id, file_index, file_count, filename, mime_type, total_bytes, compression })`, or `Media(MediaStreamHeader)`; followed by length-prefixed raw/zstd chunks or RTP/NAL packets. Clipboard payloads are raw length-prefixed chunks capped at `MAX_CLIPBOARD_BYTES` (16 MiB); clipboard file lists are capped at `MAX_CLIPBOARD_FILES` (32) files, one unidirectional stream per file.

## Planned workspace layout and stack
- Rust crates: `bridgeway-proto`, `bridgeway-goa`, `bridgeway-identity`, `bridgeway-net`, `bridgeway-sync`, `bridgeway-clipboard`, `bridgeway-daemon`, `bridgeway-media`, `bridgeway-viewer`. Currently contains the first seven plus the `bridgewayctl` CLI binary; `bridgeway-media`/`bridgeway-viewer` are later phases.
- Desktop integrations: GJS GNOME Shell extension, Nautilus extension, CLI.
- Key deps: `tokio`, `quinn`, `rustls`, `rcgen`, `mdns-sd`, `reqwest`, `zbus`, `oo7`, `hmac`, `sha2`, `zstd`, `ashpd`, `reis`, `pipewire`, `gstreamer`, `gstreamer-app`, `gtk4`.
- Shell UI must show active GOA account, online/nearby PCs, and edge assignments with glowing drop zones; this is optional on niri, where the CLI must expose the same state.

## Phased plan
1. Phase 1 — GOA identity + zero-touch QUIC mesh, working first on niri via D-Bus + CLI. Success: two PCs show the same fingerprint and online/nearby state with no manual config.
2. Phase 1.5 — Persistent trust: local + cloud `trusted-devices.json`, TOFU/revocation UI, cloud sync.
3. Phase 2 — Lazy clipboard and `SendFile` with auto-open (mpv for video, Loupe for images, Totem fallback).
4. Phase 3 — GNOME Shell Quick Settings, edge drag/drop zones, Nautilus menu; niri equivalent via CLI/keybindings.
5. Phase 4 — Window/screen capture, GStreamer encode, GTK4 viewer, basic return input.
6. Phase 5 — Universal Control barriers + EIS/libei handoff.

## Already-reviewed API gotchas
- Clipboard portal is not standalone: `org.freedesktop.portal.Clipboard` extends a RemoteDesktop or InputCapture session. Wire `SelectionOwnerChanged` → offer → request → `SelectionRead`/`SelectionWrite` + `SelectionWriteDone`; a RemoteDesktop permission dialog can appear on first `Start`. Fallbacks implemented: `xclip` over X11/XWayland (preferred when `DISPLAY` is set; avoids the transient 1×1 `xdg_toplevel` window that `wl-paste` creates on GNOME and that GNOME Shell shows as a blinking `wl-clipboard` dock icon), `wl-clipboard` (`wl-paste`/`wl-copy`, watch via data-control on niri or 750 ms polling on GNOME) and file store under `~/.local/share/bridgeway/clipboard/`.
- ScreenCast does not target an arbitrary PipeWire node ID directly. Use `select_sources` with a WINDOW source and a session/restore token; GNOME Shell maps the specific window. Hiding the source window is Shell-specific.
- Extended Display is not provided by the portal: it captures, it does not create a virtual monitor. Treat DRM/KMS, virtio, or evdi output as experimental.
- `reis` is incomplete and subject to change; Phase 5 is a spike, not simple plumbing.
- Cloud registry is still a central trust store even without a custom auth server; do not claim "zero central dependency" unqualified.
- GNOME Keyring is not guaranteed under niri; always provide the local 0600 key-file fallback so GOA identity still works.

## Resolved decisions
- Trust: TOFU + explicit revocation; cloud `trusted-devices.json` is a cache, not an approval server.
- Media auto-open: **mpv preferred for video**, Loupe for images, Totem as fallback (user: "ok une mpv ça serait bien ... bien sur").
- Environment: niri first, GNOME optional/basculable; no hard portal version floor yet, degrade gracefully.
- Phase 1 scaffold is in place: GOA fingerprint, Ed25519 identity + keyring/file fallback, TOFU trust store, mDNS beacon, QUIC/mTLS mesh, `org.bridgeway.Daemon1` D-Bus API and `bridgewayctl` (`status`, `devices`, `revoke`, `sync`). The ignored local mesh integration test passes (`cargo test -p bridgeway-net --test mesh -- --ignored`).
- Phase 1.5 cloud sync implemented in `bridgeway-sync`: Google Drive `appDataFolder` client, Nextcloud/ownCloud/WebDAV backend, `BRIDGEWAY_SYNC_URL` override, tombstones/merge rules, daemon periodic/after-change sync (`BRIDGEWAY_SYNC_INTERVAL_SECS`, default 300), `SyncAccountDevices` D-Bus method and `bridgewayctl sync`. Mock WebDAV test passes (`cargo test -p bridgeway-sync`); live override sync verified on this machine.
- Phase 2 file/image drop implemented: QUIC unidirectional streams with `FileStreamHeader { transfer_id, filename, mime_type, total_bytes, auto_open, compression }` + 64 KiB length-prefixed chunks (`Compression::None` raw for PNG/JPEG/MP4 and other compressed formats, `Compression::Zstd` chunked zstd otherwise); receiver validates size, sanitizes filename, writes `.part` then renames to `~/Downloads/Bridgeway/` (`BRIDGEWAY_DOWNLOAD_DIR` override, collision suffix), emits `IncomingFileReceived`; daemon auto-opens video with mpv and images with Loupe, Totem fallback; `SendFile` D-Bus method + `bridgewayctl send --to <id|hostname> [--show] <file>`. Unit tests + ignored mesh file-transfer test pass.
- Phase 2 Universal Clipboard implemented: `bridgeway-clipboard` with portal (ashpd RemoteDesktop+Clipboard, lazy `SetSelection` then `SelectionTransfer`→`SelectionWrite`/`SelectionWriteDone`; `SelectionOwnerChanged`→`SelectionRead`), `xclip` (X11/XWayland, preferred when `DISPLAY` is set to avoid `wl-paste`'s transient toplevel appearing as a dock icon loop on GNOME), `wl-clipboard` (`wl-paste --watch` or polling, `wl-copy`), and file-store backends; auto order `xclip → wl → portal → file`, override `BRIDGEWAY_CLIPBOARD_BACKEND=auto|xclip|wl|portal|file`, `BRIDGEWAY_CLIPBOARD_DIR`. Canonical MIME types (`text/plain;charset=utf-8`, `text/html`, `image/png`, `image/jpeg`, `text/uri-list` with `x-special/gnome-copied-files` alias), primary preference order `image/png|image/jpeg|text/plain|text/html|text/uri-list` so copied images beat HTML/text fallbacks; 16 MiB cap, offer `byte_size`/`sha256` cover the primary payload. Tagged `DataStreamHeader::{File,Clipboard,ClipboardFile,Media}` distinguishes uni streams (wire format broke earlier headers; both peers must run same version). Daemon coordinator publishes local snapshots, claims/requests remote offers (lazy on portal, eager on xclip/wl/file), verifies size/hash, suppresses echo, exposes `GetClipboardStatus` + `bridgewayctl clipboard` (+ backend in `status`). Copied local file lists (`text/uri-list`/`x-special/gnome-copied-files`, existing files only) are detected from snapshots and published as metadata-only `ClipboardFilesOffer` frames rather than text paths; each file streams via its own `ClipboardFile` uni stream with filename sanitization and unique destination naming under the download dir. The receiver assembles all files into a `text/uri-list` and writes it locally (portal `complete_transfer` or direct `write_local`), suppressing the echo; the latest file offer is replayed to late-connecting peers. Non-portal receivers fetch file bytes eagerly when the offer arrives (no paste callback); the portal receiver defers file-byte requests until paste (`SelectionTransfer`). Unit tests, ignored mesh clipboard/file exchange, and local file-store file-list daemon smoke pass.

## Remaining open questions
- Phase 2 portal clipboard path was compiled and reviewed but not exercised end-to-end with the interactive RemoteDesktop/Clipboard permission dialog; niri/GNOME `wl-clipboard`, `xclip`, file-store, and file-list publishing paths were smoke-tested locally. Live two-PC clipboard/file-list validation is still pending.
- Phase 3: GNOME Shell Open-button/notification, edge drop zones and Nautilus integration.
- Live Google Drive sync validation requires a GOA build with `google_files` enabled and Drive OAuth scope (unavailable on Fedora GOA 3.58). Offline concurrent pushes converge via merge/tombstones but there is no server-side CAS on WebDAV/Drive uploads.
- Exact GNOME/portal versions and a strict fallback matrix once niri works.
- Virtual monitor approach (DRM/KMS, virtio, evdi) and whether extended display stays experimental.
- GNOME Shell extension timeline and the exact niri equivalent for edge zones/keybindings.

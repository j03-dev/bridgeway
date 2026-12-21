//! Local D-Bus API (`org.bridgeway.Daemon1`) for Bridgeway.

pub mod cast;
pub mod edges;
pub mod input_control;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use bridgeway_identity::TrustStore;
use bridgeway_media::CaptureCrop;
use bridgeway_net::{Mesh, PeerInfo};
use bridgeway_sync::SyncClient;
use cast::{CastError, CastManager};
use input_control::InputControlManager;
use tokio::sync::{Mutex, Notify, RwLock};
use zbus::interface;

pub const BUS_NAME: &str = "org.bridgeway.Daemon1";
pub const OBJECT_PATH: &str = "/org/bridgeway/Daemon";
pub const INTERFACE: &str = "org.bridgeway.Daemon1";

const VALID_EDGES: [&str; 5] = ["left", "right", "top", "bottom", "none"];

/// Snapshot of the Universal Control state exposed over D-Bus.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InputControlStatus {
    /// `disabled`, `idle`, `starting`, `waiting`, `active`, `incoming`, `unavailable`.
    pub state: String,
    /// Peer currently controlling or being controlled.
    pub peer: String,
    /// Edge involved in the handoff.
    pub edge: String,
    /// Active handoff session ID.
    pub session_id: String,
    /// Human-readable detail (permission prompt, portal error, ...).
    pub detail: String,
}

impl InputControlStatus {
    pub fn idle() -> Self {
        Self {
            state: "idle".to_string(),
            ..Self::default()
        }
    }
}

/// Snapshot of the Universal Clipboard state exposed over D-Bus.
#[derive(Debug, Clone)]
pub struct ClipboardStatus {
    /// Active backend (`starting`, `xclip`, `wl-clipboard`, `portal`,
    /// `file-store`, `unavailable`).
    pub backend: String,
    /// Last local clipboard offer published to peers.
    pub local_offer: String,
    /// Last remote clipboard offer received from a peer.
    pub remote_offer: String,
    /// Last MIME type published or applied.
    pub last_mime: String,
}

impl Default for ClipboardStatus {
    fn default() -> Self {
        Self {
            backend: "starting".to_string(),
            local_offer: String::new(),
            remote_offer: String::new(),
            last_mime: String::new(),
        }
    }
}

/// State served over D-Bus. Shared across the mesh event task and the object
/// server.
#[derive(Clone)]
pub struct Daemon {
    pub account_available: bool,
    pub account_provider: String,
    pub account_identity: String,
    pub account_label: String,
    pub account_fingerprint: String,
    pub device_id: String,
    pub peers: Arc<RwLock<HashMap<String, PeerInfo>>>,
    pub edges: Arc<Mutex<HashMap<String, String>>>,
    pub trust: Arc<Mutex<TrustStore>>,
    pub sync: Option<Arc<SyncClient>>,
    pub sync_notify: Arc<Notify>,
    pub mesh: Arc<Mesh>,
    pub casts: CastManager,
    pub clipboard: Arc<RwLock<ClipboardStatus>>,
    pub input_control: InputControlManager,
}

#[interface(name = "org.bridgeway.Daemon1")]
impl Daemon {
    /// Returns `(available, provider_type, account_fingerprint)`.
    async fn get_active_account(&self) -> (bool, String, String) {
        (
            self.account_available,
            self.account_provider.clone(),
            self.account_fingerprint.clone(),
        )
    }

    /// Fetch, merge and push `trusted-devices.json` in the account's cloud
    /// folder, then return the number of trusted devices. Without a cloud
    /// backend (development account), returns the local trust count.
    async fn sync_account_devices(&self) -> zbus::fdo::Result<u32> {
        if let Some(sync) = &self.sync {
            let report = sync
                .sync(&self.trust)
                .await
                .map_err(|err| zbus::fdo::Error::Failed(format!("cloud sync failed: {err}")))?;
            tracing::info!(
                backend = sync.backend_name(),
                devices = report.device_count,
                added = report.added,
                updated = report.updated,
                revoked = report.revoked,
                conflicts = report.conflicts,
                local_changed = report.local_changed,
                pushed = report.pushed,
                "cloud sync completed"
            );
            Ok(report.device_count as u32)
        } else {
            Ok(self.trust.lock().await.devices().len() as u32)
        }
    }

    /// Returns `(device_id, name, is_online, is_nearby, assigned_edge)` rows.
    async fn get_account_devices(&self) -> Vec<(String, String, bool, bool, String)> {
        let trust = self.trust.lock().await;
        let peers = self.peers.read().await;
        let edges = self.edges.lock().await;

        let mut ids: HashSet<String> = trust
            .devices()
            .iter()
            .map(|device| device.device_id.clone())
            .collect();
        ids.extend(peers.keys().cloned());
        ids.remove(&self.device_id);

        let mut rows: Vec<(String, String, bool, bool, String)> = ids
            .into_iter()
            .map(|device_id| {
                let peer = peers.get(&device_id);
                let name = peer
                    .map(|p| p.hostname.clone())
                    .or_else(|| {
                        trust
                            .devices()
                            .iter()
                            .find(|d| d.device_id == device_id)
                            .map(|d| d.hostname.clone())
                    })
                    .unwrap_or_default();
                let name = device_label(&name);
                let online = peer.map(|p| p.online).unwrap_or(false);
                let nearby = peer.map(|p| p.nearby).unwrap_or(false);
                let edge = edges
                    .get(&device_id)
                    .cloned()
                    .unwrap_or_else(|| "none".to_string());
                (device_id, name, online, nearby, edge)
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    async fn set_device_edge(&self, device_id: String, edge: String) -> zbus::fdo::Result<()> {
        if !VALID_EDGES.contains(&edge.as_str()) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid edge {edge:?}; expected one of {VALID_EDGES:?}"
            )));
        }
        if device_id.trim().is_empty() || device_id == self.device_id {
            return Err(zbus::fdo::Error::InvalidArgs(
                "invalid edge target device".to_string(),
            ));
        }
        crate::edges::update_edge_assignment(&self.edges, &device_id, &edge)
            .await
            .map_err(zbus::fdo::Error::Failed)?;
        if let Err(err) = self.mesh.set_edge(&device_id, &edge).await {
            tracing::warn!("failed to propagate edge assignment to {device_id}: {err}");
        }
        self.input_control.edges_changed().await;
        tracing::info!("assigned local screen edge {edge} to device {device_id}");
        Ok(())
    }

    /// Returns `(state, peer_device, edge, session_id, detail)`.
    async fn get_input_control_status(&self) -> (String, String, String, String, String) {
        let status = self.input_control.status().await;
        (
            status.state,
            status.peer,
            status.edge,
            status.session_id,
            status.detail,
        )
    }

    async fn get_input_control_enabled(&self) -> bool {
        self.input_control.is_enabled()
    }

    async fn set_input_control_enabled(&self, enabled: bool) -> zbus::fdo::Result<bool> {
        Ok(self.input_control.set_enabled(enabled).await)
    }

    /// Release the active Universal Control session (or a specific one).
    /// An empty `session_id` releases whichever session is active.
    async fn release_input_session(&self, session_id: String) -> zbus::fdo::Result<bool> {
        Ok(self.input_control.release_session(&session_id).await)
    }

    async fn revoke_device(&self, device_id: String) -> zbus::fdo::Result<bool> {
        let mut trust = self.trust.lock().await;
        let removed = trust.revoke(&device_id);
        if removed {
            trust
                .save()
                .await
                .map_err(|e| zbus::fdo::Error::Failed(format!("cannot save trust store: {e}")))?;
            drop(trust);
            self.sync_notify.notify_one();
        }
        Ok(removed)
    }

    async fn send_file(
        &self,
        device_id: String,
        file_uri: String,
        auto_open: bool,
    ) -> zbus::fdo::Result<String> {
        if device_id == self.device_id {
            return Err(zbus::fdo::Error::InvalidArgs(
                "cannot send a file to this device".to_string(),
            ));
        }
        let path = resolve_file_uri(&file_uri)?;
        let metadata = tokio::fs::metadata(&path).await.map_err(|err| {
            zbus::fdo::Error::Failed(format!("cannot read {}: {err}", path.display()))
        })?;
        if !metadata.is_file() {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
        let transfer_id = self
            .mesh
            .send_file(&device_id, &path, auto_open)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))?;
        tracing::info!(
            "queued file {} -> {device_id} as transfer {transfer_id} (auto_open={auto_open}, {} bytes)",
            path.display(),
            metadata.len()
        );
        Ok(transfer_id)
    }

    /// Returns `(backend, local_offer_id, remote_offer_id, last_mime_type)`.
    async fn get_clipboard_status(&self) -> (String, String, String, String) {
        let status = self.clipboard.read().await;
        (
            status.backend.clone(),
            status.local_offer.clone(),
            status.remote_offer.clone(),
            status.last_mime.clone(),
        )
    }

    async fn cast_window(
        &self,
        device_id: String,
        window_title: String,
    ) -> zbus::fdo::Result<String> {
        validate_cast_window_args(&device_id, &window_title)?;
        self.casts
            .start_window_cast(&device_id, window_title)
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn cast_window_with_size(
        &self,
        device_id: String,
        window_title: String,
        width: u32,
        height: u32,
    ) -> zbus::fdo::Result<String> {
        validate_cast_window_args(&device_id, &window_title)?;
        validate_cast_window_dimensions(width, height)?;
        self.casts
            .start_window_cast_with_dimensions(&device_id, window_title, (width, height))
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn cast_window_with_crop(
        &self,
        device_id: String,
        window_title: String,
        width: u32,
        height: u32,
        crop_left: u32,
        crop_top: u32,
        crop_right: u32,
        crop_bottom: u32,
    ) -> zbus::fdo::Result<String> {
        validate_cast_window_args(&device_id, &window_title)?;
        validate_cast_window_dimensions(width, height)?;
        validate_cast_window_crop(crop_left, crop_top, crop_right, crop_bottom)?;
        self.casts
            .start_window_cast_with_crop(
                &device_id,
                window_title,
                (width, height),
                CaptureCrop {
                    left: crop_left,
                    top: crop_top,
                    right: crop_right,
                    bottom: crop_bottom,
                },
            )
            .await
            .map_err(|err| zbus::fdo::Error::Failed(err.to_string()))
    }

    async fn get_pending_cast_offers(&self) -> Vec<(String, String, String, u32, u32)> {
        self.casts.pending_offers().await
    }

    async fn accept_cast(&self, session_id: String) -> zbus::fdo::Result<()> {
        self.casts
            .accept_incoming_cast(&session_id)
            .await
            .map_err(cast_error_to_dbus)
    }

    async fn reject_cast(&self, session_id: String) -> zbus::fdo::Result<()> {
        self.casts
            .reject_incoming_cast(&session_id)
            .await
            .map_err(cast_error_to_dbus)
    }

    async fn stop_session(&self, session_id: String) -> zbus::fdo::Result<()> {
        self.casts
            .stop_session(&session_id)
            .await
            .map_err(cast_error_to_dbus)
    }

    #[zbus(signal)]
    async fn device_status_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        device_id: String,
        name: String,
        is_online: bool,
        is_nearby: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn incoming_file_received(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        from_device: String,
        local_path: String,
        mime_type: String,
        auto_opened: bool,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn incoming_cast_started(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_id: String,
        from_device: String,
        title: String,
        kind: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn incoming_cast_offered(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_id: String,
        from_device: String,
        title: String,
        width: u32,
        height: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn cast_session_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_id: String,
        device_id: String,
        state: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn cast_input_status(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        session_id: String,
        device_id: String,
        keyboard_available: bool,
        pointer_available: bool,
        detail: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn input_control_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        state: String,
        peer_device: String,
        edge: String,
        session_id: String,
        detail: String,
    ) -> zbus::Result<()>;
}

fn cast_error_to_dbus(err: CastError) -> zbus::fdo::Error {
    match &err {
        CastError::UnknownSession(_) | CastError::InvalidDecision(_) => {
            zbus::fdo::Error::InvalidArgs(err.to_string())
        }
        _ => zbus::fdo::Error::Failed(err.to_string()),
    }
}

fn validate_cast_window_args(device_id: &str, window_title: &str) -> zbus::fdo::Result<()> {
    if device_id.trim().is_empty() || window_title.len() > 1024 {
        return Err(zbus::fdo::Error::InvalidArgs(
            "invalid target device or window title".to_string(),
        ));
    }
    Ok(())
}

fn validate_cast_window_dimensions(width: u32, height: u32) -> zbus::fdo::Result<()> {
    if width == 0
        || height == 0
        || width > 16_384
        || height > 16_384
        || u64::from(width) * u64::from(height) > 16_777_216
    {
        return Err(zbus::fdo::Error::InvalidArgs(
            "window dimensions are outside the supported range".to_string(),
        ));
    }
    Ok(())
}

fn validate_cast_window_crop(
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
) -> zbus::fdo::Result<()> {
    if left > 16_384 || top > 16_384 || right > 16_384 || bottom > 16_384 {
        return Err(zbus::fdo::Error::InvalidArgs(
            "window crop is outside the supported range".to_string(),
        ));
    }
    Ok(())
}

fn device_label(hostname: &str) -> String {
    if hostname.trim().is_empty() {
        "Bridgeway PC"
    } else {
        hostname.trim()
    }
    .to_string()
}

fn resolve_file_uri(input: &str) -> zbus::fdo::Result<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(zbus::fdo::Error::InvalidArgs("empty file URI".to_string()));
    }
    if let Ok(url) = url::Url::parse(trimmed) {
        if url.scheme() == "file" {
            return url.to_file_path().map_err(|_| {
                zbus::fdo::Error::InvalidArgs(format!("invalid file URI: {trimmed}"))
            });
        }
        if trimmed.contains("://") {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unsupported URI scheme: {}",
                url.scheme()
            )));
        }
    }
    Ok(PathBuf::from(trimmed))
}

#[cfg(test)]
mod tests {
    use super::{
        device_label, resolve_file_uri, validate_cast_window_args, validate_cast_window_crop,
        validate_cast_window_dimensions,
    };

    #[test]
    fn device_labels_show_the_hostname_without_a_device_id_suffix() {
        assert_eq!(device_label("customer.isp.example"), "customer.isp.example");
        assert_eq!(device_label(""), "Bridgeway PC");
    }

    #[test]
    fn resolves_file_uris_and_plain_paths() {
        assert_eq!(
            resolve_file_uri("file:///tmp/my%20file.txt").unwrap(),
            std::path::PathBuf::from("/tmp/my file.txt")
        );
        assert_eq!(
            resolve_file_uri("/tmp/plain.txt").unwrap(),
            std::path::PathBuf::from("/tmp/plain.txt")
        );
        assert!(resolve_file_uri("").is_err());
        assert!(resolve_file_uri("https://example.com/file").is_err());
    }

    #[test]
    fn validates_cast_window_dbus_arguments() {
        assert!(validate_cast_window_args("device-1", "Editor").is_ok());
        assert!(validate_cast_window_args("", "Editor").is_err());
        assert!(validate_cast_window_args("device-1", &"x".repeat(1025)).is_err());
    }

    #[test]
    fn validates_cast_window_dimensions() {
        assert!(validate_cast_window_dimensions(800, 600).is_ok());
        assert!(validate_cast_window_dimensions(0, 600).is_err());
        assert!(validate_cast_window_dimensions(16_384, 16_384).is_err());
    }

    #[test]
    fn validates_cast_window_crop() {
        assert!(validate_cast_window_crop(16, 14, 16, 16).is_ok());
        assert!(validate_cast_window_crop(0, 0, 0, 0).is_ok());
        assert!(validate_cast_window_crop(16_385, 0, 0, 0).is_err());
        assert!(validate_cast_window_crop(0, 0, 0, 16_385).is_err());
    }
}

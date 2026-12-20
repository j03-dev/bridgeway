//! Bridgeway daemon: GOA identity + zero-touch QUIC mesh + local D-Bus API.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

mod clipboard;

use bridgeway_daemon::cast::CastManager;
use bridgeway_daemon::input_control::{InputControlManager, UcMeshEvent};
use bridgeway_daemon::{BUS_NAME, ClipboardStatus, Daemon, INTERFACE, OBJECT_PATH};
use bridgeway_goa::{Account, active_account};
use bridgeway_identity::{TrustStore, load_or_create_identity};
use bridgeway_net::{Mesh, MeshConfig, MeshEvent};
use bridgeway_sync::SyncClient;
use tokio::sync::{Mutex, Notify, RwLock, mpsc};
use tracing_subscriber::EnvFilter;

const DEFAULT_SYNC_INTERVAL_SECS: u64 = 300;

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("bridgewayd: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("bridgeway=info,info")),
        )
        .init();

    let bus = zbus::Connection::session().await?;
    let account = resolve_account(&bus).await?;

    let identity = load_or_create_identity().await?;
    let trust = Arc::new(Mutex::new(TrustStore::load().await?));
    let sync = SyncClient::for_account(bus.clone(), &account)?.map(Arc::new);
    if let Some(sync) = &sync {
        tracing::info!("cloud trust sync enabled ({})", sync.backend_name());
    }
    let sync_notify = Arc::new(Notify::new());

    tracing::info!(
        "local device_id={} hostname={} cert_fingerprint={}",
        identity.device_id,
        identity.hostname,
        identity.cert_fingerprint
    );

    let config = MeshConfig {
        account_fingerprint: account.fingerprint.clone(),
        identity: identity.clone(),
        trust: trust.clone(),
        download_dir: None,
    };
    let (mesh, event_rx) = Mesh::start(config).await?;
    let mesh = Arc::new(mesh);
    tracing::info!(
        "mesh listening on {} (mDNS {})",
        mesh.local_addr(),
        bridgeway_net::SERVICE_TYPE
    );

    let peers = Arc::new(RwLock::new(HashMap::new()));
    let loaded_edges = bridgeway_daemon::edges::load_edges().await;
    let edges = Arc::new(Mutex::new(loaded_edges.clone()));
    for (device_id, edge) in &loaded_edges {
        if device_id == &identity.device_id {
            continue;
        }
        if let Err(err) = mesh.set_edge(device_id, edge).await {
            tracing::warn!("cannot restore edge assignment for {device_id}: {err}");
        }
    }
    let clipboard_status = Arc::new(RwLock::new(ClipboardStatus::default()));
    let casts = CastManager::new(mesh.clone());
    let bus_slot = Arc::new(std::sync::OnceLock::new());
    let input_control = InputControlManager::start(mesh.clone(), edges.clone(), bus_slot.clone());
    if let Some(sync) = sync.clone() {
        spawn_sync_loop(sync, trust.clone(), sync_notify.clone());
    }
    let daemon = Daemon {
        account_available: true,
        account_provider: account.provider_type.clone(),
        account_identity: account.identity.clone(),
        account_label: account.label.clone(),
        account_fingerprint: account.fingerprint.clone(),
        device_id: identity.device_id.clone(),
        peers: peers.clone(),
        edges: edges.clone(),
        trust,
        sync,
        sync_notify: sync_notify.clone(),
        mesh: mesh.clone(),
        casts: casts.clone(),
        clipboard: clipboard_status.clone(),
        input_control: input_control.clone(),
    };

    let conn = zbus::connection::Builder::session()
        .name(BUS_NAME)
        .serve_at(OBJECT_PATH, daemon)
        .build()
        .await?;
    let _ = bus_slot.set(conn.clone());
    casts.set_bus_connection(conn.clone());
    input_control.edges_changed().await;

    let (clipboard_mesh_tx, clipboard_mesh_rx) = mpsc::channel(128);
    spawn_mesh_events(
        event_rx,
        conn.clone(),
        peers,
        sync_notify,
        clipboard_mesh_tx,
        casts.clone(),
        input_control,
    );
    clipboard::spawn(mesh.clone(), clipboard_mesh_rx, clipboard_status.clone());

    tracing::info!("serving {INTERFACE} on {OBJECT_PATH} as {BUS_NAME}");
    tracing::info!(
        "active account: {} ({}) fingerprint {}",
        account.label,
        account.provider_type,
        account.fingerprint
    );

    tokio::signal::ctrl_c().await?;
    tracing::info!("shutting down");
    casts.shutdown().await;
    mesh.shutdown();
    Ok(())
}

async fn resolve_account(bus: &zbus::Connection) -> Result<Account, Box<dyn std::error::Error>> {
    match active_account(bus).await {
        Ok(Some(account)) => Ok(account),
        Ok(None) => dev_account("no active GNOME Online Account"),
        Err(err) => dev_account(&format!("GOA unavailable: {err}")),
    }
}

/// Development fallback so the mesh can be exercised without GOA configured.
fn dev_account(reason: &str) -> Result<Account, Box<dyn std::error::Error>> {
    if let Ok(fingerprint) = std::env::var("BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT") {
        tracing::warn!("{reason}; using BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT");
        return Ok(Account {
            object_path: String::new(),
            provider_type: "dev".to_string(),
            identity: "dev".to_string(),
            label: "Development account".to_string(),
            attention_needed: false,
            fingerprint,
            files_uri: None,
            files_enabled: false,
            accept_ssl_errors: false,
            has_password: false,
            has_oauth2: false,
        });
    }
    Err(format!(
        "{reason}; configure GNOME Online Accounts or set BRIDGEWAY_DEV_ACCOUNT_FINGERPRINT"
    )
    .into())
}

fn spawn_mesh_events(
    mut event_rx: mpsc::Receiver<MeshEvent>,
    conn: zbus::Connection,
    peers: Arc<RwLock<HashMap<String, bridgeway_net::PeerInfo>>>,
    sync_notify: Arc<Notify>,
    clipboard_tx: mpsc::Sender<clipboard::ClipboardMeshEvent>,
    casts: CastManager,
    input_control: InputControlManager,
) {
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            match event {
                MeshEvent::PeerStatus(peer) => {
                    peers
                        .write()
                        .await
                        .insert(peer.device_id.clone(), peer.clone());
                    tracing::info!(
                        "remote peer device_id={} hostname={} online={} nearby={}",
                        peer.device_id,
                        peer.hostname,
                        peer.online,
                        peer.nearby
                    );
                    if peer.online {
                        sync_notify.notify_one();
                    }
                    if let Err(err) = conn
                        .emit_signal(
                            None::<&str>,
                            OBJECT_PATH,
                            INTERFACE,
                            "DeviceStatusChanged",
                            &(
                                peer.device_id.clone(),
                                peer.hostname.clone(),
                                peer.online,
                                peer.nearby,
                            ),
                        )
                        .await
                    {
                        tracing::warn!("failed to emit DeviceStatusChanged: {err}");
                    }
                    // Only keep Universal Control barriers for edges whose
                    // assigned peer is currently online.
                    input_control.peers_changed().await;
                }
                MeshEvent::IncomingFile(file) => {
                    let local_path = file.local_path.to_string_lossy().to_string();
                    let auto_opened = if file.auto_open {
                        auto_open_received(&file.local_path, &file.mime_type)
                    } else {
                        false
                    };
                    tracing::info!(
                        "incoming file from {} saved to {} ({}, {} bytes, auto_opened={auto_opened})",
                        file.from_device,
                        local_path,
                        file.mime_type,
                        file.total_bytes
                    );
                    if let Err(err) = conn
                        .emit_signal(
                            None::<&str>,
                            OBJECT_PATH,
                            INTERFACE,
                            "IncomingFileReceived",
                            &(file.from_device, local_path, file.mime_type, auto_opened),
                        )
                        .await
                    {
                        tracing::warn!("failed to emit IncomingFileReceived: {err}");
                    }
                }
                MeshEvent::ClipboardOffer(offer) => {
                    if let Err(err) =
                        clipboard_tx.try_send(clipboard::ClipboardMeshEvent::Offer(offer))
                    {
                        tracing::warn!("dropping clipboard offer event: {err}");
                    }
                }
                MeshEvent::ClipboardFilesOffer(offer) => {
                    if let Err(err) =
                        clipboard_tx.try_send(clipboard::ClipboardMeshEvent::FilesOffer(offer))
                    {
                        tracing::warn!("dropping clipboard file offer event: {err}");
                    }
                }
                MeshEvent::ClipboardPayload(payload) => {
                    if let Err(err) =
                        clipboard_tx.try_send(clipboard::ClipboardMeshEvent::Payload(payload))
                    {
                        tracing::warn!("dropping clipboard payload event: {err}");
                    }
                }
                MeshEvent::IncomingClipboardFile(file) => {
                    if let Err(err) =
                        clipboard_tx.try_send(clipboard::ClipboardMeshEvent::File(file))
                    {
                        tracing::warn!("dropping clipboard file event: {err}");
                    }
                }
                MeshEvent::IncomingCastOffer(offer) => casts.handle_incoming_offer(offer).await,
                MeshEvent::CastAnswer(answer) => casts.handle_cast_answer(answer).await,
                MeshEvent::CastStopped(stopped) => casts.handle_peer_stop(stopped).await,
                MeshEvent::MediaChunk(chunk) => casts.handle_media_chunk(chunk).await,
                MeshEvent::MediaStreamEnded(ended) => casts.handle_media_ended(ended).await,
                MeshEvent::CastInputEvent(event) => casts.handle_input_event(event).await,
                MeshEvent::EdgeAssignment(event) => {
                    input_control
                        .forward_mesh_event(UcMeshEvent::EdgeAssignment(event))
                        .await
                }
                MeshEvent::InputHandoff(event) => {
                    input_control
                        .forward_mesh_event(UcMeshEvent::Handoff(event))
                        .await
                }
                MeshEvent::InputHandoffAnswer(event) => {
                    input_control
                        .forward_mesh_event(UcMeshEvent::Answer(event))
                        .await
                }
                MeshEvent::InputReleased(event) => {
                    input_control
                        .forward_mesh_event(UcMeshEvent::Released(event))
                        .await
                }
                MeshEvent::InputRelay(event) => {
                    input_control
                        .forward_mesh_event(UcMeshEvent::Relay(event))
                        .await
                }
            }
        }
    });
}

/// Launch a viewer for a received file: mpv for video, Loupe for images,
/// Totem as fallback. Returns whether a process was spawned.
fn auto_open_received(path: &Path, mime_type: &str) -> bool {
    let programs: &[&str] = if mime_type.starts_with("video/") {
        &["mpv", "totem"]
    } else if mime_type.starts_with("image/") {
        &["loupe", "totem"]
    } else {
        return false;
    };
    for program in programs {
        match Command::new(program)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                tracing::info!(
                    "auto-opened {} with {program} (pid {})",
                    path.display(),
                    child.id()
                );
                return true;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("auto-open helper {program} not found");
            }
            Err(err) => {
                tracing::warn!("failed to launch {program} for {}: {err}", path.display());
            }
        }
    }
    false
}

fn spawn_sync_loop(sync: Arc<SyncClient>, trust: Arc<Mutex<TrustStore>>, sync_notify: Arc<Notify>) {
    tokio::spawn(async move {
        let interval_secs = std::env::var("BRIDGEWAY_SYNC_INTERVAL_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_SYNC_INTERVAL_SECS)
            .max(1);
        let interval = Duration::from_secs(interval_secs);
        loop {
            match sync.sync(&trust).await {
                Ok(report) => tracing::info!(
                    backend = sync.backend_name(),
                    devices = report.device_count,
                    added = report.added,
                    updated = report.updated,
                    revoked = report.revoked,
                    conflicts = report.conflicts,
                    pushed = report.pushed,
                    "cloud sync completed"
                ),
                Err(err) if err.is_permanent() => {
                    tracing::warn!("cloud sync disabled: {err}");
                    break;
                }
                Err(err) => tracing::warn!("cloud sync failed: {err}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                _ = sync_notify.notified() => {}
            }
        }
    });
}

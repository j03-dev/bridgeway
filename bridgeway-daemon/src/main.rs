//! Bridgeway daemon: GOA identity + zero-touch QUIC mesh + local D-Bus API.

use std::collections::HashMap;
use std::sync::Arc;

use bridgeway_daemon::{BUS_NAME, Daemon, INTERFACE, OBJECT_PATH};
use bridgeway_goa::{Account, active_account};
use bridgeway_identity::{TrustStore, load_or_create_identity};
use bridgeway_net::{Mesh, MeshConfig, MeshEvent};
use tokio::sync::{Mutex, RwLock, mpsc};
use tracing_subscriber::EnvFilter;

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

    tracing::info!(
        "device {} ({}) cert fingerprint {}",
        identity.device_id,
        identity.hostname,
        identity.cert_fingerprint
    );

    let config = MeshConfig {
        account_fingerprint: account.fingerprint.clone(),
        identity: identity.clone(),
        trust: trust.clone(),
    };
    let (mesh, event_rx) = Mesh::start(config).await?;
    tracing::info!(
        "mesh listening on {} (mDNS {})",
        mesh.local_addr(),
        bridgeway_net::SERVICE_TYPE
    );

    let peers = Arc::new(RwLock::new(HashMap::new()));
    let edges = Arc::new(Mutex::new(HashMap::new()));
    let daemon = Daemon {
        account_available: true,
        account_provider: account.provider_type.clone(),
        account_identity: account.identity.clone(),
        account_label: account.label.clone(),
        account_fingerprint: account.fingerprint.clone(),
        peers: peers.clone(),
        edges: edges.clone(),
        trust,
    };

    let conn = zbus::connection::Builder::session()
        .name(BUS_NAME)
        .serve_at(OBJECT_PATH, daemon)
        .build()
        .await?;

    spawn_mesh_events(event_rx, conn.clone(), peers);

    tracing::info!("serving {INTERFACE} on {OBJECT_PATH} as {BUS_NAME}");
    tracing::info!(
        "active account: {} ({}) fingerprint {}",
        account.label,
        account.provider_type,
        account.fingerprint
    );

    tokio::signal::ctrl_c().await?;
    tracing::info!("shutting down");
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
                        "peer {} ({}) online={} nearby={}",
                        peer.device_id,
                        peer.hostname,
                        peer.online,
                        peer.nearby
                    );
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
                }
            }
        }
    });
}

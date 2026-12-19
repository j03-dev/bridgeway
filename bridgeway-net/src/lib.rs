//! Zero-touch LAN mesh: mDNS discovery + QUIC/mTLS transport.
//!
//! Both peers advertise a rotating HMAC beacon over `_bridgeway._udp.local.`.
//! On a valid beacon the lexicographically smaller `device_id` dials the peer,
//! so a pair never opens two connections. Certificates are pinned by SHA-256
//! fingerprint and TOFU-trusted on first contact.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub mod transfer;

use bridgeway_identity::{
    DeviceIdentity, TrustOutcome, TrustStore, beacon_is_valid, beacon_token, cert_fingerprint,
    unix_minute,
};
use bridgeway_proto::{Frame, capabilities, read_frame, write_frame};
use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::sync::{Mutex, RwLock, mpsc};

pub const SERVICE_TYPE: &str = "_bridgeway._udp.local.";
const ALPN: &[u8] = b"bridgeway/1";
const SERVER_NAME: &str = "bridgeway.local";

/// Local peer state exposed to the daemon / CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub device_id: String,
    pub hostname: String,
    pub cert_fingerprint: String,
    pub online: bool,
    pub nearby: bool,
}

#[derive(Debug, Clone)]
pub enum MeshEvent {
    PeerStatus(PeerInfo),
    IncomingFile(IncomingFile),
}

/// A file received from a trusted peer and saved locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingFile {
    pub from_device: String,
    pub transfer_id: String,
    pub local_path: PathBuf,
    pub mime_type: String,
    pub auto_open: bool,
    pub total_bytes: u64,
}

#[derive(Clone)]
pub struct MeshConfig {
    /// Account fingerprint derived from the GOA account.
    pub account_fingerprint: String,
    pub identity: DeviceIdentity,
    pub trust: Arc<Mutex<TrustStore>>,
    /// Exact directory for incoming files; defaults to `~/Downloads/Bridgeway`.
    pub download_dir: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("mDNS error: {0}")]
    Mdns(#[from] mdns_sd::Error),
    #[error("QUIC connection error: {0}")]
    Quinn(#[from] quinn::ConnectionError),
    #[error("QUIC connect error: {0}")]
    Connect(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] bridgeway_proto::ProtocolError),
    #[error("identity error: {0}")]
    Identity(#[from] bridgeway_identity::IdentityError),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("file transfer error: {0}")]
    Transfer(String),
}

#[derive(Default)]
struct MeshState {
    peers: HashMap<String, PeerInfo>,
    connected: HashSet<String>,
    connecting: HashSet<String>,
    connections: HashMap<String, quinn::Connection>,
}

/// Running mesh: owns the QUIC endpoint and the mDNS daemon.
pub struct Mesh {
    mdns: ServiceDaemon,
    endpoint: quinn::Endpoint,
    state: Arc<RwLock<MeshState>>,
    local_addr: SocketAddr,
}

impl Mesh {
    /// Start mDNS advertisement/browse and the QUIC listener.
    pub async fn start(config: MeshConfig) -> Result<(Self, mpsc::Receiver<MeshEvent>), NetError> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let server_config = make_server_config(&config.identity)?;
        let client_config = make_client_config(&config.identity)?;
        let bind: SocketAddr = "0.0.0.0:0"
            .parse()
            .map_err(|e| NetError::Config(format!("invalid bind address: {e}")))?;
        let mut endpoint = quinn::Endpoint::server(server_config, bind)?;
        endpoint.set_default_client_config(client_config);
        let local_addr = endpoint.local_addr()?;

        let mdns = ServiceDaemon::new()?;
        mdns.register(service_info(&config, local_addr.port())?)?;
        let browse_rx = mdns.browse(SERVICE_TYPE)?;

        let state = Arc::new(RwLock::new(MeshState::default()));
        let (tx, rx) = mpsc::channel(64);

        spawn_accept_loop(endpoint.clone(), config.clone(), state.clone(), tx.clone());
        spawn_browse_loop(
            browse_rx,
            endpoint.clone(),
            config.clone(),
            state.clone(),
            tx.clone(),
        );
        spawn_beacon_refresh(mdns.clone(), config.clone(), local_addr.port());

        Ok((
            Self {
                mdns,
                endpoint,
                state,
                local_addr,
            },
            rx,
        ))
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn peers(&self) -> Vec<PeerInfo> {
        let state = self.state.read().await;
        let mut peers: Vec<_> = state.peers.values().cloned().collect();
        peers.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        peers
    }

    /// Start sending `path` to a connected trusted peer. Returns the transfer
    /// ID immediately; the transfer continues in the background.
    pub async fn send_file(
        &self,
        device_id: &str,
        path: &Path,
        auto_open: bool,
    ) -> Result<String, NetError> {
        let metadata = tokio::fs::metadata(path).await?;
        if !metadata.is_file() {
            return Err(NetError::Transfer(format!(
                "not a regular file: {}",
                path.display()
            )));
        }
        let conn = {
            let state = self.state.read().await;
            state.connections.get(device_id).cloned()
        }
        .ok_or_else(|| NetError::Transfer(format!("device {device_id} is not online")))?;

        let transfer_id = transfer::new_transfer_id();
        let path = path.to_path_buf();
        let task_transfer_id = transfer_id.clone();
        tokio::spawn(async move {
            let outcome = async {
                let mut send = conn
                    .open_uni()
                    .await
                    .map_err(|err| NetError::Transfer(format!("open data stream: {err}")))?;
                transfer::write_file_stream(&mut send, &path, &task_transfer_id, auto_open).await?;
                send.finish()
                    .map_err(|err| NetError::Transfer(format!("finish data stream: {err}")))?;
                Ok::<(), NetError>(())
            }
            .await;
            if let Err(err) = outcome {
                tracing::warn!("file transfer {task_transfer_id} failed: {err}");
            }
        });
        Ok(transfer_id)
    }

    pub fn shutdown(&self) {
        let _ = self.mdns.shutdown();
        self.endpoint.close(quinn::VarInt::from_u32(0), b"shutdown");
    }
}

fn is_link_local(v6: &std::net::Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn service_info(config: &MeshConfig, port: u16) -> Result<ServiceInfo, NetError> {
    let token = beacon_token(&config.account_fingerprint, unix_minute());
    let props: HashMap<String, String> = HashMap::from([
        ("device_id".to_string(), config.identity.device_id.clone()),
        ("hostname".to_string(), config.identity.hostname.clone()),
        ("beacon_token".to_string(), token),
    ]);
    let short_host = config
        .identity
        .hostname
        .split('.')
        .next()
        .filter(|label| !label.is_empty())
        .unwrap_or("bridgeway");
    let host = format!("{short_host}.local.");
    ServiceInfo::new(
        SERVICE_TYPE,
        &config.identity.device_id,
        &host,
        (),
        port,
        props,
    )
    .map(|info| info.enable_addr_auto())
    .map_err(|e| NetError::Config(format!("invalid mDNS service info: {e}")))
}

fn spawn_beacon_refresh(mdns: ServiceDaemon, config: MeshConfig, port: u16) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(45));
        interval.tick().await; // skip the immediate tick
        loop {
            interval.tick().await;
            match service_info(&config, port) {
                Ok(info) => {
                    if let Err(err) = mdns.register(info) {
                        tracing::warn!("failed to refresh mDNS beacon: {err}");
                    }
                }
                Err(err) => tracing::warn!("failed to build mDNS beacon: {err}"),
            }
        }
    });
}

fn spawn_accept_loop(
    endpoint: quinn::Endpoint,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
) {
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let config = config.clone();
            let state = state.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                match incoming.await {
                    Ok(conn) => {
                        tracing::debug!("accepted connection from {}", conn.remote_address());
                        if let Err(err) =
                            handle_connection(conn, None, false, config, state, tx.clone()).await
                        {
                            tracing::debug!("inbound peer connection ended: {err}");
                        }
                    }
                    Err(err) => tracing::debug!("inbound QUIC handshake failed: {err}"),
                }
            });
        }
    });
}

fn spawn_browse_loop(
    browse_rx: Receiver<ServiceEvent>,
    endpoint: quinn::Endpoint,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
) {
    tokio::spawn(async move {
        while let Ok(event) = browse_rx.recv_async().await {
            match event {
                ServiceEvent::ServiceResolved(resolved) => {
                    tracing::debug!(
                        "resolved {} at {:?} port {} txt {}",
                        resolved.fullname,
                        resolved.addresses,
                        resolved.port,
                        resolved.txt_properties
                    );
                    let Some(device_id) = resolved
                        .txt_properties
                        .get_property_val_str("device_id")
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    if device_id == config.identity.device_id {
                        continue;
                    }
                    let Some(token) = resolved.txt_properties.get_property_val_str("beacon_token")
                    else {
                        continue;
                    };
                    if !beacon_is_valid(token, &config.account_fingerprint) {
                        tracing::debug!("ignoring invalid beacon from {device_id}");
                        continue;
                    }
                    let Some(hostname) = resolved
                        .txt_properties
                        .get_property_val_str("hostname")
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    if resolved.addresses.is_empty() {
                        tracing::debug!("service {device_id} resolved without addresses");
                        continue;
                    }
                    let mut candidates: Vec<std::net::IpAddr> = resolved
                        .addresses
                        .iter()
                        .map(|ip| ip.to_ip_addr())
                        .collect();
                    // Prefer routable IPv4 over loopback and IPv6 link-local, whose
                    // scope id is lost when converted to a plain SocketAddr.
                    candidates.sort_by_key(|ip| match ip {
                        std::net::IpAddr::V4(v4) if !v4.is_loopback() => 0,
                        std::net::IpAddr::V4(_) => 1,
                        std::net::IpAddr::V6(v6) if !v6.is_loopback() && !is_link_local(v6) => 2,
                        std::net::IpAddr::V6(v6) if !v6.is_loopback() => 3,
                        std::net::IpAddr::V6(_) => 4,
                    });
                    let addr = SocketAddr::new(candidates[0], resolved.port);

                    {
                        let mut state = state.write().await;
                        let entry =
                            state
                                .peers
                                .entry(device_id.clone())
                                .or_insert_with(|| PeerInfo {
                                    device_id: device_id.clone(),
                                    hostname: hostname.clone(),
                                    cert_fingerprint: String::new(),
                                    online: false,
                                    nearby: true,
                                });
                        entry.hostname = hostname.clone();
                        entry.nearby = true;
                    }
                    emit_peer(&state, &tx, &device_id).await;

                    // Deterministic dial direction: only the smaller ID dials.
                    if config.identity.device_id >= device_id {
                        continue;
                    }
                    {
                        let mut state = state.write().await;
                        if state.connected.contains(&device_id)
                            || state.connecting.contains(&device_id)
                        {
                            continue;
                        }
                        state.connecting.insert(device_id.clone());
                    }
                    let endpoint = endpoint.clone();
                    let config = config.clone();
                    let state = state.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let outcome = dial_and_handle(
                            &endpoint,
                            addr,
                            device_id.clone(),
                            config,
                            state.clone(),
                            tx,
                        )
                        .await;
                        if let Err(err) = outcome {
                            tracing::debug!("dial to {device_id} failed: {err}");
                        }
                        state.write().await.connecting.remove(&device_id);
                    });
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    let device_id = fullname.split('.').next().unwrap_or_default().to_string();
                    let changed = {
                        let mut state = state.write().await;
                        if let Some(peer) = state.peers.get_mut(&device_id) {
                            peer.nearby = false;
                            peer.online = false;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        emit_peer(&state, &tx, &device_id).await;
                    }
                }
                _ => {}
            }
        }
    });
}

async fn dial_and_handle(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    expected_device_id: String,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
) -> Result<(), NetError> {
    tracing::debug!("dialing {expected_device_id} at {addr}");
    let connecting = endpoint
        .connect(addr, SERVER_NAME)
        .map_err(|e| NetError::Connect(e.to_string()))?;
    let conn = connecting.await?;
    tracing::debug!("connected to {expected_device_id} at {addr}");
    handle_connection(conn, Some(expected_device_id), true, config, state, tx).await
}

async fn handle_connection(
    conn: quinn::Connection,
    expected_device_id: Option<String>,
    dialer: bool,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
) -> Result<(), NetError> {
    let peer_fp = peer_fingerprint(&conn)
        .ok_or_else(|| NetError::Config("peer presented no certificate".to_string()))?;

    tracing::debug!("peer certificate fingerprint {peer_fp}");
    let (mut send, mut recv) = if dialer {
        conn.open_bi().await?
    } else {
        conn.accept_bi().await?
    };
    tracing::debug!("control stream opened");
    let hello = Frame::Hello {
        device_id: config.identity.device_id.clone(),
        hostname: config.identity.hostname.clone(),
        beacon_token: beacon_token(&config.account_fingerprint, unix_minute()),
        capabilities: capabilities::CLIPBOARD
            | capabilities::FILE_TRANSFER
            | capabilities::WINDOW_CAST
            | capabilities::SCREEN_CAST
            | capabilities::INPUT_RELAY,
        cert_fingerprint: config.identity.cert_fingerprint.clone(),
    };
    write_frame(&mut send, &hello).await?;
    tracing::debug!("sent hello, waiting for peer hello");

    let frame: Frame = read_frame(&mut recv).await?;
    tracing::debug!("received peer hello");
    let Frame::Hello {
        device_id,
        hostname,
        beacon_token: peer_token,
        cert_fingerprint: declared_fp,
        ..
    } = frame
    else {
        conn.close(quinn::VarInt::from_u32(1), b"expected hello");
        return Err(NetError::Config("first frame was not Hello".to_string()));
    };

    if device_id == config.identity.device_id {
        conn.close(quinn::VarInt::from_u32(1), b"self connection");
        return Err(NetError::Config("connected to ourselves".to_string()));
    }
    if !beacon_is_valid(&peer_token, &config.account_fingerprint) {
        conn.close(quinn::VarInt::from_u32(1), b"invalid beacon");
        return Err(NetError::Config(format!(
            "invalid beacon token from {device_id}"
        )));
    }
    if declared_fp != peer_fp {
        conn.close(quinn::VarInt::from_u32(1), b"certificate mismatch");
        return Err(NetError::Config(format!(
            "declared certificate fingerprint does not match TLS peer for {device_id}"
        )));
    }
    if let Some(expected) = expected_device_id.as_deref() {
        if expected != device_id {
            conn.close(quinn::VarInt::from_u32(1), b"unexpected peer");
            return Err(NetError::Config(format!(
                "expected {expected}, got {device_id}"
            )));
        }
    }

    {
        let mut trust = config.trust.lock().await;
        if trust.is_revoked(&device_id) {
            conn.close(quinn::VarInt::from_u32(1), b"device revoked");
            return Err(NetError::Config(format!(
                "device {device_id} is explicitly revoked"
            )));
        }
        let conflicting = trust
            .devices()
            .iter()
            .any(|entry| entry.device_id == device_id && entry.sha256_cert_fingerprint != peer_fp);
        if conflicting {
            conn.close(quinn::VarInt::from_u32(1), b"key changed");
            return Err(NetError::Config(format!(
                "certificate changed for already-trusted device {device_id}"
            )));
        }
        match trust.trust(&device_id, &hostname, &peer_fp)? {
            TrustOutcome::Added => {
                tracing::info!("TOFU: trusting new device {device_id} ({hostname})");
            }
            TrustOutcome::Updated => {}
            TrustOutcome::RejectedRevoked => {
                conn.close(quinn::VarInt::from_u32(1), b"device revoked");
                return Err(NetError::Config(format!(
                    "device {device_id} is explicitly revoked"
                )));
            }
        }
        trust.save().await?;
    }

    {
        let mut state = state.write().await;
        state.connected.insert(device_id.clone());
        state.connections.insert(device_id.clone(), conn.clone());
    }
    upsert_online_peer(
        &state,
        &tx,
        PeerInfo {
            device_id: device_id.clone(),
            hostname: hostname.clone(),
            cert_fingerprint: peer_fp,
            online: true,
            nearby: true,
        },
    )
    .await;

    let download_dir = transfer::resolve_download_dir(config.download_dir.as_deref());
    spawn_uni_accept_loop(conn.clone(), device_id.clone(), download_dir, tx.clone());

    let status = Frame::PeerStatus {
        device_id: config.identity.device_id.clone(),
        hostname: config.identity.hostname.clone(),
        online: true,
        nearby: true,
    };
    write_frame(&mut send, &status).await?;

    loop {
        match read_frame::<_, Frame>(&mut recv).await {
            Ok(Frame::PeerStatus {
                device_id: peer_id,
                hostname: peer_host,
                online,
                nearby,
            }) => {
                if peer_id == device_id {
                    upsert_online_peer(
                        &state,
                        &tx,
                        PeerInfo {
                            device_id: peer_id,
                            hostname: peer_host,
                            cert_fingerprint: String::new(),
                            online,
                            nearby,
                        },
                    )
                    .await;
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!("peer {device_id} stream ended: {err}");
                break;
            }
        }
    }

    let changed = {
        let mut state = state.write().await;
        state.connected.remove(&device_id);
        if state
            .connections
            .get(&device_id)
            .map(|connection| connection.stable_id())
            == Some(conn.stable_id())
        {
            state.connections.remove(&device_id);
        }
        if let Some(peer) = state.peers.get_mut(&device_id) {
            peer.online = false;
            true
        } else {
            false
        }
    };
    if changed {
        emit_peer(&state, &tx, &device_id).await;
    }
    conn.close(quinn::VarInt::from_u32(0), b"bye");
    Ok(())
}

fn spawn_uni_accept_loop(
    conn: quinn::Connection,
    from_device: String,
    download_dir: PathBuf,
    tx: mpsc::Sender<MeshEvent>,
) {
    tokio::spawn(async move {
        loop {
            let mut recv = match conn.accept_uni().await {
                Ok(recv) => recv,
                Err(err) => {
                    tracing::debug!("unidirectional stream accept from {from_device} ended: {err}");
                    break;
                }
            };
            let from_device = from_device.clone();
            let download_dir = download_dir.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                match transfer::read_file_stream(&mut recv, &download_dir).await {
                    Ok(received) => {
                        tracing::info!(
                            "received file {} ({} bytes) from {from_device}",
                            received.local_path.display(),
                            received.total_bytes
                        );
                        let _ = tx
                            .send(MeshEvent::IncomingFile(IncomingFile {
                                from_device,
                                transfer_id: received.transfer_id,
                                local_path: received.local_path,
                                mime_type: received.mime_type,
                                auto_open: received.auto_open,
                                total_bytes: received.total_bytes,
                            }))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!("file transfer from {from_device} failed: {err}");
                    }
                }
            });
        }
    });
}

async fn upsert_online_peer(
    state: &Arc<RwLock<MeshState>>,
    tx: &mpsc::Sender<MeshEvent>,
    mut peer: PeerInfo,
) {
    let device_id = peer.device_id.clone();
    let mut state = state.write().await;
    if let Some(existing) = state.peers.get(&device_id) {
        if peer.cert_fingerprint.is_empty() {
            peer.cert_fingerprint = existing.cert_fingerprint.clone();
        }
        if peer.hostname.is_empty() {
            peer.hostname = existing.hostname.clone();
        }
    }
    state.peers.insert(device_id, peer.clone());
    drop(state);
    let _ = tx.send(MeshEvent::PeerStatus(peer)).await;
}

async fn emit_peer(state: &Arc<RwLock<MeshState>>, tx: &mpsc::Sender<MeshEvent>, device_id: &str) {
    let peer = state.read().await.peers.get(device_id).cloned();
    if let Some(peer) = peer {
        let _ = tx.send(MeshEvent::PeerStatus(peer)).await;
    }
}

fn peer_fingerprint(conn: &quinn::Connection) -> Option<String> {
    let identity = conn.peer_identity()?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    let cert = certs.first()?;
    Some(cert_fingerprint(cert.as_ref()))
}

fn make_client_config(identity: &DeviceIdentity) -> Result<quinn::ClientConfig, NetError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));

    let mut crypto = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Config(format!("TLS versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| NetError::Config(format!("TLS client cert: {e}")))?;
    crypto.alpn_protocols = vec![ALPN.to_vec()];

    let quic = QuicClientConfig::try_from(crypto)
        .map_err(|e| NetError::Config(format!("QUIC client config: {e}")))?;
    Ok(quinn::ClientConfig::new(Arc::new(quic)))
}

fn make_server_config(identity: &DeviceIdentity) -> Result<quinn::ServerConfig, NetError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));

    let mut crypto = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| NetError::Config(format!("TLS versions: {e}")))?
        .with_client_cert_verifier(Arc::new(AcceptAnyClientCert))
        .with_single_cert(vec![cert], key)
        .map_err(|e| NetError::Config(format!("TLS server cert: {e}")))?;
    crypto.alpn_protocols = vec![ALPN.to_vec()];

    let quic = QuicServerConfig::try_from(crypto)
        .map_err(|e| NetError::Config(format!("QUIC server config: {e}")))?;
    Ok(quinn::ServerConfig::with_crypto(Arc::new(quic)))
}

fn signature_algorithms() -> rustls::crypto::WebPkiSupportedAlgorithms {
    rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms
}

/// Handshake-time verifier. Identity is pinned *after* the handshake by
/// [`peer_fingerprint`] + the TOFU trust store, before any application frame is
/// accepted.
#[derive(Debug)]
struct AcceptAnyCert;

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &signature_algorithms())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &signature_algorithms())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        signature_algorithms().supported_schemes()
    }
}

#[derive(Debug)]
struct AcceptAnyClientCert;

impl ClientCertVerifier for AcceptAnyClientCert {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &signature_algorithms())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &signature_algorithms())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        signature_algorithms().supported_schemes()
    }
}

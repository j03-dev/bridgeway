//! Zero-touch LAN mesh: mDNS discovery + QUIC/mTLS transport.
//!
//! Both peers advertise a rotating HMAC beacon over `_bridgeway._udp.local.`.
//! On a valid beacon the lexicographically smaller `device_id` dials the peer,
//! so a pair never opens two connections. Certificates are pinned by SHA-256
//! fingerprint and TOFU-trusted on first contact.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod clipboard;
pub mod transfer;

use bridgeway_identity::{
    DeviceIdentity, TrustOutcome, TrustStore, beacon_is_valid, beacon_token, cert_fingerprint,
    unix_minute,
};
use bridgeway_proto::{
    CastKind, ClipboardFileHeader, ClipboardFileInfo, DataStreamHeader, Frame, InputEventType,
    MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_FILES, MediaStreamHeader, PointerAxis, capabilities,
    read_chunk, read_frame, write_chunk, write_frame,
};
use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent, ServiceInfo};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::sync::{Mutex, RwLock, mpsc, watch};

pub const SERVICE_TYPE: &str = "_bridgeway._udp.local.";
const ALPN: &[u8] = b"bridgeway/1";
const SERVER_NAME: &str = "bridgeway.local";
const INPUT_RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
const RECONNECT_INITIAL_DELAY: Duration = Duration::from_millis(500);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);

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
    ClipboardOffer(IncomingClipboardOffer),
    ClipboardFilesOffer(IncomingClipboardFilesOffer),
    ClipboardPayload(IncomingClipboardPayload),
    IncomingClipboardFile(IncomingClipboardFile),
    IncomingCastOffer(IncomingCastOffer),
    CastAnswer(IncomingCastAnswer),
    CastStopped(IncomingCastStop),
    CastInputEvent(IncomingCastInputEvent),
    MediaChunk(IncomingMediaChunk),
    MediaStreamEnded(IncomingMediaStreamEnded),
    EdgeAssignment(IncomingEdgeAssignment),
    InputHandoff(IncomingInputHandoff),
    InputHandoffAnswer(IncomingInputHandoffAnswer),
    InputReleased(IncomingInputRelease),
    InputRelay(IncomingInputRelay),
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

/// A clipboard announcement received from a trusted peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingClipboardOffer {
    pub from_device: String,
    pub offer_id: String,
    pub mime_types: Vec<String>,
    pub byte_size: u64,
    pub sha256: String,
}

/// A clipboard payload received for a previously requested offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingClipboardPayload {
    pub from_device: String,
    pub offer_id: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub data: Vec<u8>,
}

/// Metadata for files on a peer's clipboard; the files are fetched only after
/// a local application requests the URI list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingClipboardFilesOffer {
    pub from_device: String,
    pub offer_id: String,
    pub files: Vec<ClipboardFileInfo>,
}

/// One file received as part of a clipboard file copy offer. The daemon
/// assembles all `file_count` files and exposes them as `text/uri-list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingClipboardFile {
    pub from_device: String,
    pub offer_id: String,
    pub file_index: u32,
    pub file_count: u32,
    pub filename: String,
    pub local_path: PathBuf,
    pub mime_type: String,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingCastOffer {
    pub from_device: String,
    pub session_id: String,
    pub kind: CastKind,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub codec: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingCastAnswer {
    pub from_device: String,
    pub session_id: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingCastStop {
    pub from_device: String,
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingCastInputEvent {
    pub from_device: String,
    pub session_id: String,
    pub event_type: InputEventType,
    pub x_norm: f32,
    pub y_norm: f32,
    pub button_or_key: u32,
    pub state: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMediaChunk {
    pub from_device: String,
    pub session_id: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMediaStreamEnded {
    pub from_device: String,
    pub session_id: String,
}

/// Universal Control: a peer announced that `edge` on its own screens is
/// assigned to this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingEdgeAssignment {
    pub from_device: String,
    pub edge: String,
}

/// Universal Control: a peer captured its pointer at `edge` and wants to
/// drive this device's pointer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingInputHandoff {
    pub from_device: String,
    pub session_id: String,
    pub edge: String,
    pub width: u32,
    pub height: u32,
}

/// Universal Control: the receiver accepted or rejected an input handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingInputHandoffAnswer {
    pub from_device: String,
    pub session_id: String,
    pub accepted: bool,
}

/// Universal Control: an input session was ended by the peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingInputRelease {
    pub from_device: String,
    pub session_id: String,
}

/// Universal Control: one relayed input event.
#[derive(Debug, Clone, PartialEq)]
pub enum InputRelayEvent {
    Motion { dx: f32, dy: f32 },
    Button { button: u32, pressed: bool },
    Axis { axis: PointerAxis, steps: i32 },
    Key { keycode: u32, pressed: bool },
}

/// Universal Control: an input event relayed by the capturing peer.
#[derive(Debug, Clone, PartialEq)]
pub struct IncomingInputRelay {
    pub from_device: String,
    pub session_id: String,
    pub event: InputRelayEvent,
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
    #[error("peer rejected: {0}")]
    PeerRejected(String),
    #[error("file transfer error: {0}")]
    Transfer(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("cast error: {0}")]
    Cast(String),
    #[error("input control error: {0}")]
    Input(String),
}

#[derive(Clone)]
struct PeerConnection {
    conn: quinn::Connection,
    control_tx: mpsc::Sender<Frame>,
    close_tx: watch::Sender<()>,
}

#[derive(Default)]
struct ClipboardCache {
    offers: HashMap<String, Arc<clipboard::LocalClipboardOffer>>,
    order: VecDeque<String>,
}

impl ClipboardCache {
    const MAX_OFFERS: usize = 8;

    fn insert(&mut self, offer: clipboard::LocalClipboardOffer) {
        let offer_id = offer.offer_id.clone();
        if self
            .offers
            .insert(offer_id.clone(), Arc::new(offer))
            .is_none()
        {
            self.order.push_back(offer_id);
        }
        while self.order.len() > Self::MAX_OFFERS {
            if let Some(oldest) = self.order.pop_front() {
                self.offers.remove(&oldest);
            }
        }
    }

    fn get(&self, offer_id: &str) -> Option<Arc<clipboard::LocalClipboardOffer>> {
        self.offers.get(offer_id).cloned()
    }
}

#[derive(Clone)]
struct LocalClipboardFiles {
    offer_id: String,
    paths: Vec<PathBuf>,
    files: Vec<ClipboardFileInfo>,
}

#[derive(Default)]
struct MeshState {
    peers: HashMap<String, PeerInfo>,
    connected: HashSet<String>,
    connecting: HashSet<String>,
    connections: HashMap<String, PeerConnection>,
    local_clipboards: ClipboardCache,
    local_clipboard_frame: Option<Frame>,
    local_clipboard_files: Option<LocalClipboardFiles>,
    cast_sessions: HashMap<(String, String), CastSession>,
    /// Edges assigned on this device's screens to peers (`device_id -> edge`).
    local_edges: HashMap<String, String>,
    /// Edges a peer assigned on its screens to this device (`device_id -> edge`).
    remote_edges: HashMap<String, String>,
    input_sessions: HashMap<(String, String), InputSession>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputSessionStatus {
    /// We offered a handoff and are waiting for the receiver's answer.
    OutgoingPending,
    /// The receiver accepted: we may stream input events for this session.
    OutgoingActive,
    /// A peer offered a handoff and we have not answered yet.
    IncomingPending,
    /// We accepted the handoff and may inject input for this session.
    IncomingActive,
}

struct InputSession {
    status: InputSessionStatus,
    connection_id: usize,
    control_tx: mpsc::Sender<Frame>,
    close_tx: watch::Sender<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CastSessionStatus {
    OutgoingPending,
    OutgoingActive,
    IncomingPending,
    IncomingActive,
}

struct CastSession {
    status: CastSessionStatus,
    codec: String,
    media_stream_started: bool,
    cancel_tx: watch::Sender<bool>,
}

impl CastSession {
    fn new(status: CastSessionStatus, codec: String) -> Self {
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        Self {
            status,
            codec,
            media_stream_started: false,
            cancel_tx,
        }
    }

    fn cancel(&self) {
        self.cancel_tx.send_replace(true);
    }
}

async fn enqueue_input_release(session: InputSession, session_id: &str) -> Result<(), NetError> {
    let send = session.control_tx.send(Frame::InputRelease {
        session_id: session_id.to_string(),
    });
    match tokio::time::timeout(INPUT_RELEASE_TIMEOUT, send).await {
        Ok(Ok(())) => Ok(()),
        result => {
            // The writer observes this even while blocked writing another frame.
            session.close_tx.send_replace(());
            let reason = if result.is_err() {
                "control queue timed out"
            } else {
                "control stream is closed"
            };
            Err(NetError::Input(format!(
                "could not send release for {session_id}: {reason}"
            )))
        }
    }
}

/// A session-bound sender for encoded media chunks.
pub struct MediaStreamSender {
    send: quinn::SendStream,
    cancel_rx: watch::Receiver<bool>,
}

impl MediaStreamSender {
    pub async fn write_chunk(&mut self, data: &[u8]) -> Result<(), NetError> {
        if *self.cancel_rx.borrow() {
            return Err(NetError::Cast("cast session was stopped".to_string()));
        }
        tokio::select! {
            biased;
            _ = self.cancel_rx.changed() => {
                Err(NetError::Cast("cast session was stopped".to_string()))
            }
            result = write_chunk(&mut self.send, data) => {
                result.map_err(|err| NetError::Cast(err.to_string()))
            }
        }
    }

    pub fn finish(mut self) -> Result<(), NetError> {
        if *self.cancel_rx.borrow() {
            return Err(NetError::Cast("cast session was stopped".to_string()));
        }
        self.send
            .finish()
            .map_err(|err| NetError::Cast(err.to_string()))
    }
}

/// Running mesh: owns the QUIC endpoint and the mDNS daemon.
pub struct Mesh {
    mdns: ServiceDaemon,
    endpoint: quinn::Endpoint,
    state: Arc<RwLock<MeshState>>,
    local_addr: SocketAddr,
    device_id: String,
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
                device_id: config.identity.device_id.clone(),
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

    /// Offer a cast session to a connected trusted peer.
    pub async fn offer_cast(
        &self,
        device_id: &str,
        session_id: String,
        kind: CastKind,
        title: String,
        width: u32,
        height: u32,
        codec: String,
    ) -> Result<(), NetError> {
        if !valid_cast_offer(&session_id, &title, width, height, &codec) {
            return Err(NetError::Cast("invalid cast offer metadata".to_string()));
        }
        let key = (device_id.to_string(), session_id.clone());
        let tx = {
            let mut state = self.state.write().await;
            let tx = state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
                .ok_or_else(|| NetError::Cast(format!("device {device_id} is not online")))?;
            if state.cast_sessions.contains_key(&key) {
                return Err(NetError::Cast(format!(
                    "cast session {session_id} already exists for {device_id}"
                )));
            }
            state.cast_sessions.insert(
                key.clone(),
                CastSession::new(CastSessionStatus::OutgoingPending, codec.clone()),
            );
            tx
        };
        let frame = Frame::CastOffer {
            session_id: session_id.clone(),
            kind,
            title,
            width,
            height,
            codec,
        };
        if tx.send(frame).await.is_err() {
            remove_cast_session(&self.state, &key).await;
            return Err(NetError::Cast(format!(
                "control stream to {device_id} is closed"
            )));
        }
        Ok(())
    }

    /// Accept or reject an incoming cast offer.
    pub async fn answer_cast(
        &self,
        device_id: &str,
        session_id: &str,
        accepted: bool,
    ) -> Result<(), NetError> {
        let key = (device_id.to_string(), session_id.to_string());
        let (tx, rejected_session) = {
            let mut state = self.state.write().await;
            let tx = state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
                .ok_or_else(|| NetError::Cast(format!("device {device_id} is not online")))?;
            let session = state
                .cast_sessions
                .get_mut(&key)
                .filter(|session| session.status == CastSessionStatus::IncomingPending)
                .ok_or_else(|| NetError::Cast(format!("unknown incoming cast {session_id}")))?;
            if accepted {
                session.status = CastSessionStatus::IncomingActive;
                (tx, None)
            } else {
                (tx, state.cast_sessions.remove(&key))
            }
        };
        if let Some(session) = rejected_session {
            session.cancel();
        }
        if tx
            .send(Frame::CastAck {
                session_id: session_id.to_string(),
                accepted,
            })
            .await
            .is_err()
        {
            remove_cast_session(&self.state, &key).await;
            return Err(NetError::Cast(format!(
                "control stream to {device_id} is closed"
            )));
        }
        Ok(())
    }

    /// Stop a pending or active cast session on the peer.
    pub async fn stop_cast(&self, device_id: &str, session_id: &str) -> Result<(), NetError> {
        let key = (device_id.to_string(), session_id.to_string());
        let (tx, session) = {
            let mut state = self.state.write().await;
            let tx = state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
                .ok_or_else(|| NetError::Cast(format!("device {device_id} is not online")))?;
            let session = state
                .cast_sessions
                .remove(&key)
                .ok_or_else(|| NetError::Cast(format!("unknown cast session {session_id}")))?;
            (tx, session)
        };
        session.cancel();
        tx.send(Frame::CastStop {
            session_id: session_id.to_string(),
        })
        .await
        .map_err(|_| NetError::Cast(format!("control stream to {device_id} is closed")))
    }

    /// Send normalized input only while the matching cast is active.
    pub async fn send_cast_input(
        &self,
        device_id: &str,
        session_id: &str,
        event_type: InputEventType,
        x_norm: f32,
        y_norm: f32,
        button_or_key: u32,
        state_value: u8,
    ) -> Result<(), NetError> {
        if !valid_normalized_coords(x_norm, y_norm) {
            return Err(NetError::Cast(
                "invalid normalized input coordinates".to_string(),
            ));
        }
        if !valid_input_event(event_type, x_norm, y_norm, button_or_key, state_value) {
            return Err(NetError::Cast(format!(
                "invalid {event_type:?} input parameters (button_or_key={button_or_key}, state={state_value})"
            )));
        }
        let state = self.state.read().await;
        let key = (device_id.to_string(), session_id.to_string());
        if !state
            .cast_sessions
            .get(&key)
            .is_some_and(|session| session.status == CastSessionStatus::IncomingActive)
        {
            return Err(NetError::Cast(format!(
                "cast session {session_id} is not active"
            )));
        }
        let tx = state
            .connections
            .get(device_id)
            .map(|connection| connection.control_tx.clone())
            .ok_or_else(|| NetError::Cast(format!("device {device_id} is not online")))?;
        drop(state);
        tx.send(Frame::InputEvent {
            session_id: session_id.to_string(),
            event_type,
            x_norm,
            y_norm,
            button_or_key,
            state: state_value,
        })
        .await
        .map_err(|_| NetError::Cast(format!("control stream to {device_id} is closed")))
    }

    /// Assign an edge of this device's screens to `device_id` (`"none"`
    /// clears it) and propagate the assignment to the peer. The assignment
    /// drives Universal Control: capturing the pointer at that edge is then
    /// offered to `device_id`.
    pub async fn set_edge(&self, device_id: &str, edge: &str) -> Result<(), NetError> {
        if !valid_edge(edge) {
            return Err(NetError::Input(format!("invalid edge {edge:?}")));
        }
        if device_id.trim().is_empty() || device_id == self.device_id {
            return Err(NetError::Input("invalid edge target".to_string()));
        }
        let tx = {
            let mut state = self.state.write().await;
            if edge == "none" {
                state.local_edges.remove(device_id);
            } else {
                state
                    .local_edges
                    .insert(device_id.to_string(), edge.to_string());
            }
            state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
        };
        if let Some(tx) = tx
            && tx
                .send(Frame::EdgeAssignment {
                    device_id: self.device_id.clone(),
                    edge: edge.to_string(),
                })
                .await
                .is_err()
        {
            return Err(NetError::Input(format!(
                "control stream to {device_id} is closed"
            )));
        }
        Ok(())
    }

    /// Offer a Universal Control input handoff to `device_id`, which must have
    /// assigned `edge` on its screens to this device.
    pub async fn offer_input_handoff(
        &self,
        device_id: &str,
        session_id: String,
        edge: &str,
        width: u32,
        height: u32,
    ) -> Result<(), NetError> {
        if !valid_edge(edge)
            || edge == "none"
            || session_id.trim().is_empty()
            || session_id.len() > 128
            || width == 0
            || height == 0
            || width > 16_384
            || height > 16_384
        {
            return Err(NetError::Input("invalid input handoff".to_string()));
        }
        let key = (device_id.to_string(), session_id.clone());
        let (tx, connection_id) = {
            let mut state = self.state.write().await;
            let connection = state
                .connections
                .get(device_id)
                .cloned()
                .ok_or_else(|| NetError::Input(format!("device {device_id} is not online")))?;
            if state.input_sessions.contains_key(&key) {
                return Err(NetError::Input(format!(
                    "input session {session_id} already exists"
                )));
            }
            if state.local_edges.get(device_id).map(String::as_str) != Some(edge) {
                return Err(NetError::Input(format!(
                    "no {edge} edge is assigned to {device_id}"
                )));
            }
            state.input_sessions.insert(
                key.clone(),
                InputSession {
                    status: InputSessionStatus::OutgoingPending,
                    connection_id: connection.conn.stable_id(),
                    control_tx: connection.control_tx.clone(),
                    close_tx: connection.close_tx,
                },
            );
            (connection.control_tx, connection.conn.stable_id())
        };
        if tx
            .send(Frame::InputHandoff {
                session_id: session_id.clone(),
                edge: edge.to_string(),
                width,
                height,
            })
            .await
            .is_err()
        {
            remove_input_session_for_connection(
                &mut self.state.write().await.input_sessions,
                &key,
                connection_id,
            );
            return Err(NetError::Input(format!(
                "control stream to {device_id} is closed"
            )));
        }
        Ok(())
    }

    /// Accept or reject an incoming Universal Control input handoff.
    pub async fn answer_input_handoff(
        &self,
        device_id: &str,
        session_id: &str,
        accepted: bool,
    ) -> Result<(), NetError> {
        let key = (device_id.to_string(), session_id.to_string());
        let (tx, connection_id) = {
            let mut state = self.state.write().await;
            let session = state
                .input_sessions
                .get_mut(&key)
                .filter(|session| session.status == InputSessionStatus::IncomingPending)
                .ok_or_else(|| {
                    NetError::Input(format!("unknown pending input handoff {session_id}"))
                })?;
            let connection_id = session.connection_id;
            let tx = session.control_tx.clone();
            if accepted {
                session.status = InputSessionStatus::IncomingActive;
            } else {
                state.input_sessions.remove(&key);
            }
            (tx, connection_id)
        };
        if tx
            .send(Frame::InputHandoffAck {
                session_id: session_id.to_string(),
                accepted,
            })
            .await
            .is_err()
        {
            remove_input_session_for_connection(
                &mut self.state.write().await.input_sessions,
                &key,
                connection_id,
            );
            return Err(NetError::Input(format!(
                "control stream to {device_id} is closed"
            )));
        }
        Ok(())
    }

    /// End input locally and notify the peer, closing the session's connection
    /// if its control queue cannot accept the release.
    pub async fn send_input_release(
        &self,
        device_id: &str,
        session_id: &str,
    ) -> Result<(), NetError> {
        let key = (device_id.to_string(), session_id.to_string());
        let session = self.state.write().await.input_sessions.remove(&key);
        let session = session
            .ok_or_else(|| NetError::Input(format!("unknown input session {session_id}")))?;
        enqueue_input_release(session, session_id).await
    }

    /// Relay one Universal Control input event on an active outgoing session.
    pub async fn send_input_relay(
        &self,
        device_id: &str,
        session_id: &str,
        event: InputRelayEvent,
    ) -> Result<(), NetError> {
        let frame = input_relay_frame(session_id, &event)?;
        let key = (device_id.to_string(), session_id.to_string());
        let tx = self
            .state
            .read()
            .await
            .input_sessions
            .get(&key)
            .filter(|session| session.status == InputSessionStatus::OutgoingActive)
            .map(|session| session.control_tx.clone())
            .ok_or_else(|| NetError::Input(format!("input session {session_id} is not active")))?;
        tx.send(frame)
            .await
            .map_err(|_| NetError::Input(format!("control stream to {device_id} is closed")))
    }

    /// Open the single media stream for an accepted outgoing cast.
    pub async fn open_media_stream(
        &self,
        device_id: &str,
        session_id: &str,
    ) -> Result<MediaStreamSender, NetError> {
        let key = (device_id.to_string(), session_id.to_string());
        let (conn, codec, mut cancel_rx) = {
            let mut state = self.state.write().await;
            let conn = state
                .connections
                .get(device_id)
                .map(|connection| connection.conn.clone())
                .ok_or_else(|| NetError::Cast(format!("device {device_id} is not online")))?;
            let session = state
                .cast_sessions
                .get_mut(&key)
                .filter(|session| session.status == CastSessionStatus::OutgoingActive)
                .ok_or_else(|| {
                    NetError::Cast(format!("cast session {session_id} is not active"))
                })?;
            if session.media_stream_started {
                return Err(NetError::Cast(format!(
                    "media stream already opened for cast {session_id}"
                )));
            }
            session.media_stream_started = true;
            (conn, session.codec.clone(), session.cancel_tx.subscribe())
        };
        let mut send = match conn.open_uni().await {
            Ok(send) => send,
            Err(err) => {
                reset_media_stream_started(&self.state, &key).await;
                return Err(NetError::Cast(format!("open media stream: {err}")));
            }
        };
        if *cancel_rx.borrow() {
            reset_media_stream_started(&self.state, &key).await;
            return Err(NetError::Cast("cast session was stopped".to_string()));
        }
        let header = DataStreamHeader::Media(MediaStreamHeader {
            session_id: session_id.to_string(),
            codec,
        });
        let write_result = tokio::select! {
            biased;
            _ = cancel_rx.changed() => Err(NetError::Cast("cast session was stopped".to_string())),
            result = write_frame(&mut send, &header) => {
                result.map_err(|err| NetError::Cast(err.to_string()))
            }
        };
        if let Err(err) = write_result {
            reset_media_stream_started(&self.state, &key).await;
            return Err(err);
        }
        Ok(MediaStreamSender { send, cancel_rx })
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
            state
                .connections
                .get(device_id)
                .map(|connection| connection.conn.clone())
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

    /// Announce a local clipboard snapshot to every connected peer. The
    /// payloads stay cached locally so remote peers can lazily fetch one MIME
    /// type with [`Mesh::request_clipboard`]. Returns how many peers the offer
    /// was queued for.
    pub async fn publish_clipboard_offer(
        &self,
        offer_id: String,
        mime_types: Vec<String>,
        payloads: HashMap<String, Vec<u8>>,
        byte_size: u64,
        sha256: String,
    ) -> Result<usize, NetError> {
        if offer_id.trim().is_empty() || offer_id.len() > 128 {
            return Err(NetError::Clipboard(
                "clipboard offer_id must be 1..=128 bytes".to_string(),
            ));
        }
        if mime_types.is_empty()
            || mime_types.len() > 16
            || mime_types
                .iter()
                .any(|mime| mime.trim().is_empty() || mime.len() > 128)
            || payloads.is_empty()
        {
            return Err(NetError::Clipboard(
                "clipboard offer needs 1..=16 valid MIME types and payloads".to_string(),
            ));
        }
        if !payloads
            .values()
            .all(|data| data.len() <= MAX_CLIPBOARD_BYTES)
        {
            return Err(NetError::Clipboard(format!(
                "clipboard payload exceeds limit of {MAX_CLIPBOARD_BYTES}"
            )));
        }
        let Some(primary) = mime_types.first().and_then(|mime| payloads.get(mime)) else {
            return Err(NetError::Clipboard(
                "clipboard offer primary MIME type has no payload".to_string(),
            ));
        };
        if byte_size != primary.len() as u64 {
            return Err(NetError::Clipboard(
                "clipboard offer byte_size does not match the primary payload".to_string(),
            ));
        }
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(NetError::Clipboard(
                "clipboard offer sha256 must be 64 hex characters".to_string(),
            ));
        }
        let frame = Frame::ClipboardOffer {
            offer_id: offer_id.clone(),
            mime_types: mime_types.clone(),
            byte_size,
            sha256: sha256.clone(),
        };
        let senders: Vec<mpsc::Sender<Frame>> = {
            let mut state = self.state.write().await;
            state
                .local_clipboards
                .insert(clipboard::LocalClipboardOffer {
                    offer_id,
                    mime_types,
                    payloads,
                });
            state.local_clipboard_frame = Some(frame.clone());
            state.local_clipboard_files = None;
            state
                .connections
                .values()
                .map(|connection| connection.control_tx.clone())
                .collect()
        };
        let mut delivered = 0;
        for tx in senders {
            if tx.try_send(frame.clone()).is_ok() {
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Announce a local clipboard file list (copy in a file manager). Only
    /// file metadata is sent now; contents are streamed when a peer requests
    /// this offer for a paste. The offer is replayed to peers that connect
    /// later. Returns how many connected peers were queued.
    pub async fn publish_clipboard_files(
        &self,
        offer_id: String,
        paths: Vec<PathBuf>,
    ) -> Result<usize, NetError> {
        if offer_id.trim().is_empty() || offer_id.len() > 128 {
            return Err(NetError::Clipboard(
                "clipboard file offer_id must be 1..=128 bytes".to_string(),
            ));
        }
        if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES {
            return Err(NetError::Clipboard(format!(
                "clipboard file offer needs 1..={MAX_CLIPBOARD_FILES} files"
            )));
        }
        let mut files = Vec::with_capacity(paths.len());
        for path in &paths {
            let metadata = tokio::fs::metadata(path).await.map_err(|err| {
                NetError::Clipboard(format!("cannot read {}: {err}", path.display()))
            })?;
            if !metadata.is_file() {
                return Err(NetError::Clipboard(format!(
                    "clipboard file is not a regular file: {}",
                    path.display()
                )));
            }
            let filename = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| "file".to_string());
            let mime_type = transfer::mime_type_for_path(path);
            files.push(ClipboardFileInfo {
                filename,
                mime_type,
                total_bytes: metadata.len(),
            });
        }
        let frame = Frame::ClipboardFilesOffer {
            offer_id: offer_id.clone(),
            files: files.clone(),
        };
        let conns: Vec<mpsc::Sender<Frame>> = {
            let mut state = self.state.write().await;
            state.local_clipboard_frame = None;
            state.local_clipboard_files = Some(LocalClipboardFiles {
                offer_id,
                paths,
                files,
            });
            state
                .connections
                .values()
                .map(|connection| connection.control_tx.clone())
                .collect()
        };
        let mut delivered = 0;
        for tx in conns {
            if tx.try_send(frame.clone()).is_ok() {
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Request the content of a previously announced clipboard file list.
    pub async fn request_clipboard_files(
        &self,
        device_id: &str,
        offer_id: &str,
    ) -> Result<(), NetError> {
        let tx = {
            let state = self.state.read().await;
            state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
        }
        .ok_or_else(|| NetError::Clipboard(format!("device {device_id} is not online")))?;
        tx.send(Frame::ClipboardFilesRequest {
            offer_id: offer_id.to_string(),
        })
        .await
        .map_err(|_| NetError::Clipboard(format!("control stream to {device_id} is closed")))
    }

    /// Ask a peer for the payload of a previously offered clipboard item.
    /// The answer arrives asynchronously as [`MeshEvent::ClipboardPayload`].
    pub async fn request_clipboard(
        &self,
        device_id: &str,
        offer_id: &str,
        mime_type: &str,
    ) -> Result<(), NetError> {
        let tx = {
            let state = self.state.read().await;
            state
                .connections
                .get(device_id)
                .map(|connection| connection.control_tx.clone())
        }
        .ok_or_else(|| NetError::Clipboard(format!("device {device_id} is not online")))?;
        tx.send(Frame::ClipboardRequest {
            offer_id: offer_id.to_string(),
            mime_type: mime_type.to_string(),
        })
        .await
        .map_err(|_| NetError::Clipboard(format!("control stream to {device_id} is closed")))
    }

    pub fn shutdown(&self) {
        let _ = self.mdns.shutdown();
        self.endpoint.close(quinn::VarInt::from_u32(0), b"shutdown");
    }
}

fn valid_edge(edge: &str) -> bool {
    matches!(edge, "left" | "right" | "top" | "bottom" | "none")
}

fn valid_input_delta(delta: f32) -> bool {
    delta.is_finite() && delta.abs() <= 20_000.0
}

fn input_relay_frame(session_id: &str, event: &InputRelayEvent) -> Result<Frame, NetError> {
    if session_id.trim().is_empty() || session_id.len() > 128 {
        return Err(NetError::Input("invalid input session_id".to_string()));
    }
    match event {
        InputRelayEvent::Motion { dx, dy } => {
            if !valid_input_delta(*dx) || !valid_input_delta(*dy) {
                return Err(NetError::Input("invalid pointer motion delta".to_string()));
            }
            Ok(Frame::PointerMotion {
                session_id: session_id.to_string(),
                dx: *dx,
                dy: *dy,
            })
        }
        InputRelayEvent::Button { button, pressed } => {
            if !(1..=0x2ff).contains(button) {
                return Err(NetError::Input("invalid pointer button".to_string()));
            }
            Ok(Frame::PointerButton {
                session_id: session_id.to_string(),
                button: *button,
                pressed: *pressed,
            })
        }
        InputRelayEvent::Axis { axis, steps } => {
            if !(-64..=64).contains(steps) || *steps == 0 {
                return Err(NetError::Input("invalid pointer axis steps".to_string()));
            }
            Ok(Frame::PointerAxis {
                session_id: session_id.to_string(),
                axis: *axis,
                steps: *steps,
            })
        }
        InputRelayEvent::Key { keycode, pressed } => {
            if !(1..=0x2ff).contains(keycode) {
                return Err(NetError::Input("invalid keyboard keycode".to_string()));
            }
            Ok(Frame::KeyboardKey {
                session_id: session_id.to_string(),
                keycode: *keycode,
                pressed: *pressed,
            })
        }
    }
}

async fn relay_input_event(
    state: &Arc<RwLock<MeshState>>,
    tx: &mpsc::Sender<MeshEvent>,
    device_id: &str,
    session_id: &str,
    connection_id: usize,
    event: InputRelayEvent,
) {
    let key = (device_id.to_string(), session_id.to_string());
    let active = state
        .read()
        .await
        .input_sessions
        .get(&key)
        .is_some_and(|session| {
            session.connection_id == connection_id
                && session.status == InputSessionStatus::IncomingActive
        });
    if !active {
        tracing::warn!("ignoring input relay for inactive session {session_id} from {device_id}");
        return;
    }
    let _ = tx
        .send(MeshEvent::InputRelay(IncomingInputRelay {
            from_device: device_id.to_string(),
            session_id: session_id.to_string(),
            event,
        }))
        .await;
}

fn remove_input_session_for_connection(
    sessions: &mut HashMap<(String, String), InputSession>,
    key: &(String, String),
    connection_id: usize,
) -> bool {
    if sessions
        .get(key)
        .is_some_and(|session| session.connection_id == connection_id)
    {
        sessions.remove(key);
        true
    } else {
        false
    }
}

fn remove_input_sessions_for_connection(
    sessions: &mut HashMap<(String, String), InputSession>,
    device_id: &str,
    connection_id: usize,
) -> Vec<String> {
    let keys: Vec<_> = sessions
        .iter()
        .filter(|((peer_id, _), session)| {
            peer_id == device_id && session.connection_id == connection_id
        })
        .map(|(key, _)| key.clone())
        .collect();
    keys.into_iter()
        .filter_map(|key| sessions.remove(&key).map(|_| key.1))
        .collect()
}

fn valid_cast_offer(session_id: &str, title: &str, width: u32, height: u32, codec: &str) -> bool {
    !session_id.trim().is_empty()
        && session_id.len() <= 128
        && title.len() <= 1024
        && width > 0
        && width <= 16_384
        && height > 0
        && height <= 16_384
        && !codec.trim().is_empty()
        && codec.len() <= 128
}

fn valid_normalized_coords(x_norm: f32, y_norm: f32) -> bool {
    x_norm.is_finite()
        && y_norm.is_finite()
        && (0.0..=1.0).contains(&x_norm)
        && (0.0..=1.0).contains(&y_norm)
}

fn valid_input_event(
    event_type: InputEventType,
    x_norm: f32,
    y_norm: f32,
    button_or_key: u32,
    state: u8,
) -> bool {
    valid_normalized_coords(x_norm, y_norm)
        && match event_type {
            InputEventType::Motion => button_or_key == 0 && state == 0,
            InputEventType::Button => (1..=0x2ff).contains(&button_or_key) && state <= 1,
            InputEventType::Scroll => {
                let steps = button_or_key as i32;
                (-20..=20).contains(&steps) && steps != 0 && state <= 1
            }
            // X11/GDK keysyms are 29-bit values (including Unicode 0x0100_0000..=0x0110_ffff and XF86 keys).
            InputEventType::Key => (1..=0x1fff_ffff).contains(&button_or_key) && state <= 1,
        }
}

async fn remove_cast_session(state: &Arc<RwLock<MeshState>>, key: &(String, String)) {
    if let Some(session) = state.write().await.cast_sessions.remove(key) {
        session.cancel();
    }
}

async fn reset_media_stream_started(state: &Arc<RwLock<MeshState>>, key: &(String, String)) {
    if let Some(session) = state.write().await.cast_sessions.get_mut(key) {
        session.media_stream_started = false;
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
                            handle_connection(conn, None, false, config, state, tx.clone(), None)
                                .await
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
        let mut supervisors = HashMap::<String, watch::Sender<Option<SocketAddr>>>::new();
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
                    if let Some(target_rx) =
                        update_peer_supervisor(&mut supervisors, &device_id, addr)
                    {
                        let endpoint = endpoint.clone();
                        let config = config.clone();
                        let state = state.clone();
                        let tx = tx.clone();
                        tokio::spawn(async move {
                            run_peer_retry_loop(
                                device_id.clone(),
                                target_rx,
                                RECONNECT_INITIAL_DELAY,
                                RECONNECT_MAX_DELAY,
                                move |addr, dial_target_rx| {
                                    let endpoint = endpoint.clone();
                                    let config = config.clone();
                                    let state = state.clone();
                                    let tx = tx.clone();
                                    let device_id = device_id.clone();
                                    async move {
                                        if !begin_peer_dial(&state, &device_id).await {
                                            return None;
                                        }
                                        tracing::debug!("dialing {device_id} at {addr}");
                                        let outcome = dial_and_handle(
                                            &endpoint,
                                            addr,
                                            device_id.clone(),
                                            config,
                                            state.clone(),
                                            tx,
                                            dial_target_rx,
                                        )
                                        .await
                                        .map_err(classify_retry_error);
                                        state.write().await.connecting.remove(&device_id);
                                        Some(outcome)
                                    }
                                },
                            )
                            .await;
                        });
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    let device_id = fullname.split('.').next().unwrap_or_default().to_string();
                    cancel_peer_supervisor(&mut supervisors, &device_id);
                    let changed = {
                        let mut state = state.write().await;
                        let connected = state.connected.contains(&device_id);
                        if let Some(peer) = state.peers.get_mut(&device_id) {
                            peer.nearby = false;
                            peer.online = connected;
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

fn update_peer_supervisor(
    supervisors: &mut HashMap<String, watch::Sender<Option<SocketAddr>>>,
    device_id: &str,
    addr: SocketAddr,
) -> Option<watch::Receiver<Option<SocketAddr>>> {
    if let Some(target) = supervisors.get(device_id) {
        if *target.borrow() != Some(addr) {
            target.send_replace(Some(addr));
        }
        return None;
    }

    let (target_tx, target_rx) = watch::channel(Some(addr));
    supervisors.insert(device_id.to_string(), target_tx);
    Some(target_rx)
}

fn cancel_peer_supervisor(
    supervisors: &mut HashMap<String, watch::Sender<Option<SocketAddr>>>,
    device_id: &str,
) {
    if let Some(target) = supervisors.remove(device_id) {
        target.send_replace(None);
    }
}

async fn begin_peer_dial(state: &Arc<RwLock<MeshState>>, device_id: &str) -> bool {
    let mut state = state.write().await;
    if state.connected.contains(device_id) || state.connecting.contains(device_id) {
        return false;
    }
    state.connecting.insert(device_id.to_string());
    true
}

async fn run_peer_retry_loop<F, Fut>(
    device_id: String,
    mut target_rx: watch::Receiver<Option<SocketAddr>>,
    base_delay: Duration,
    max_delay: Duration,
    mut dial: F,
) where
    F: FnMut(SocketAddr, watch::Receiver<Option<SocketAddr>>) -> Fut,
    Fut: Future<Output = Option<Result<(), RetryError>>>,
{
    let mut attempt = 0u32;
    loop {
        let Some(addr) = *target_rx.borrow_and_update() else {
            return;
        };

        match dial(addr, target_rx.clone()).await {
            Some(Ok(())) => {
                attempt = 0;
                tracing::debug!("connection to {device_id} ended; scheduling reconnect");
            }
            Some(Err(RetryError::Transient(err))) => {
                tracing::warn!("connection to {device_id} at {addr} failed: {err}");
            }
            Some(Err(RetryError::Permanent(err))) => {
                tracing::warn!(
                    "connection to {device_id} at {addr} was rejected permanently: {err}; waiting for a changed mDNS target"
                );
                if !wait_for_changed_peer_target(&mut target_rx, addr).await {
                    return;
                }
                attempt = 0;
                continue;
            }
            None => {
                tracing::debug!("skipping dial to {device_id}; a connection is already active");
            }
        }

        match *target_rx.borrow_and_update() {
            None => return,
            Some(current) if current != addr => {
                attempt = 0;
                continue;
            }
            Some(_) => {}
        }

        let entropy = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let delay = reconnect_delay(attempt, entropy, base_delay, max_delay);
        attempt = attempt.saturating_add(1);
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                changed = target_rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    match *target_rx.borrow_and_update() {
                        None => return,
                        Some(current) if current != addr => {
                            attempt = 0;
                            break;
                        }
                        Some(_) => {}
                    }
                }
            }
        }
    }
}

fn classify_retry_error(error: NetError) -> RetryError {
    match error {
        NetError::PeerRejected(message) => RetryError::Permanent(message),
        error => RetryError::Transient(error.to_string()),
    }
}

#[derive(Debug)]
enum RetryError {
    Transient(String),
    Permanent(String),
}

impl From<String> for RetryError {
    fn from(message: String) -> Self {
        Self::Transient(message)
    }
}

impl From<&str> for RetryError {
    fn from(message: &str) -> Self {
        Self::Transient(message.to_string())
    }
}

async fn wait_for_changed_peer_target(
    target_rx: &mut watch::Receiver<Option<SocketAddr>>,
    previous: SocketAddr,
) -> bool {
    loop {
        if target_rx.changed().await.is_err() {
            return false;
        }
        match *target_rx.borrow_and_update() {
            None => return false,
            Some(current) if current != previous => return true,
            Some(_) => {}
        }
    }
}

fn reconnect_delay(
    attempt: u32,
    entropy: u64,
    base_delay: Duration,
    max_delay: Duration,
) -> Duration {
    let multiplier = 1u32.checked_shl(attempt.min(31)).unwrap_or(u32::MAX);
    let ceiling = base_delay
        .checked_mul(multiplier)
        .unwrap_or(max_delay)
        .min(max_delay);
    let ceiling_ms = ceiling.as_millis().min(u128::from(u64::MAX)) as u64;
    let jitter_ms = ceiling_ms / 5;
    let jitter_span = jitter_ms.saturating_mul(2).saturating_add(1);
    let jitter = i128::from(entropy % jitter_span) - i128::from(jitter_ms);
    let max_ms = max_delay.as_millis().min(u128::from(u64::MAX)) as i128;
    let delay_ms = (i128::from(ceiling_ms) + jitter).clamp(1, max_ms.max(1));
    Duration::from_millis(delay_ms as u64)
}

async fn dial_and_handle(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    expected_device_id: String,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
    mut target_rx: watch::Receiver<Option<SocketAddr>>,
) -> Result<(), NetError> {
    tracing::debug!("dialing {expected_device_id} at {addr}");
    let connecting = endpoint
        .connect(addr, SERVER_NAME)
        .map_err(|e| NetError::Connect(e.to_string()))?;
    let Some(conn) = connect_or_target_change(connecting, &mut target_rx, addr).await? else {
        tracing::debug!("cancelled stale dial to {expected_device_id} at {addr}");
        return Ok(());
    };
    tracing::debug!("connected to {expected_device_id} at {addr}");
    handle_connection(
        conn,
        Some(expected_device_id),
        true,
        config,
        state,
        tx,
        Some((target_rx, addr)),
    )
    .await
}

async fn connect_or_target_change<T, E, F>(
    connecting: F,
    target_rx: &mut watch::Receiver<Option<SocketAddr>>,
    addr: SocketAddr,
) -> Result<Option<T>, E>
where
    F: Future<Output = Result<T, E>>,
{
    tokio::pin!(connecting);
    tokio::select! {
        biased;
        _ = wait_for_peer_target_change(target_rx, addr) => Ok(None),
        result = &mut connecting => result.map(Some),
    }
}

async fn wait_for_peer_target_change(
    target_rx: &mut watch::Receiver<Option<SocketAddr>>,
    addr: SocketAddr,
) {
    loop {
        if *target_rx.borrow_and_update() != Some(addr) || target_rx.changed().await.is_err() {
            return;
        }
    }
}

async fn handle_connection(
    conn: quinn::Connection,
    expected_device_id: Option<String>,
    dialer: bool,
    config: MeshConfig,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
    dial_target: Option<(watch::Receiver<Option<SocketAddr>>, SocketAddr)>,
) -> Result<(), NetError> {
    let connection_id = conn.stable_id();
    let peer_fp = peer_fingerprint(&conn)
        .ok_or_else(|| NetError::PeerRejected("peer presented no certificate".to_string()))?;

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
            | capabilities::INPUT_RELAY
            | capabilities::INPUT_CONTROL,
        cert_fingerprint: config.identity.cert_fingerprint.clone(),
    };
    write_frame(&mut send, &hello).await?;
    tracing::debug!("sent hello, waiting for peer hello");

    let frame: Frame = if let Some((mut target_rx, addr)) = dial_target {
        match connect_or_target_change(read_frame(&mut recv), &mut target_rx, addr).await? {
            Some(frame) => frame,
            None => {
                conn.close(quinn::VarInt::from_u32(0), b"peer target changed");
                return Ok(());
            }
        }
    } else {
        read_frame(&mut recv).await?
    };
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
        return Err(NetError::PeerRejected(
            "first frame was not Hello".to_string(),
        ));
    };

    if device_id == config.identity.device_id {
        conn.close(quinn::VarInt::from_u32(1), b"self connection");
        return Err(NetError::PeerRejected("connected to ourselves".to_string()));
    }
    if !beacon_is_valid(&peer_token, &config.account_fingerprint) {
        conn.close(quinn::VarInt::from_u32(1), b"invalid beacon");
        return Err(NetError::Config(format!(
            "invalid beacon token from {device_id}"
        )));
    }
    if declared_fp != peer_fp {
        conn.close(quinn::VarInt::from_u32(1), b"certificate mismatch");
        return Err(NetError::PeerRejected(format!(
            "declared certificate fingerprint does not match TLS peer for {device_id}"
        )));
    }
    if let Some(expected) = expected_device_id.as_deref() {
        if expected != device_id {
            conn.close(quinn::VarInt::from_u32(1), b"unexpected peer");
            return Err(NetError::PeerRejected(format!(
                "expected {expected}, got {device_id}"
            )));
        }
    }

    {
        let mut trust = config.trust.lock().await;
        if trust.is_revoked(&device_id) {
            conn.close(quinn::VarInt::from_u32(1), b"device revoked");
            return Err(NetError::PeerRejected(format!(
                "device {device_id} is explicitly revoked"
            )));
        }
        let conflicting = trust
            .devices()
            .iter()
            .any(|entry| entry.device_id == device_id && entry.sha256_cert_fingerprint != peer_fp);
        if conflicting {
            conn.close(quinn::VarInt::from_u32(1), b"key changed");
            return Err(NetError::PeerRejected(format!(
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
                return Err(NetError::PeerRejected(format!(
                    "device {device_id} is explicitly revoked"
                )));
            }
        }
        trust.save().await?;
    }

    let (control_tx, mut control_rx) = mpsc::channel::<Frame>(64);
    let (close_tx, mut close_rx) = watch::channel(());
    {
        let mut state = state.write().await;
        state.connected.insert(device_id.clone());
        state.connections.insert(
            device_id.clone(),
            PeerConnection {
                conn: conn.clone(),
                control_tx: control_tx.clone(),
                close_tx: close_tx.clone(),
            },
        );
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
    spawn_uni_accept_loop(
        conn.clone(),
        device_id.clone(),
        download_dir,
        state.clone(),
        tx.clone(),
    );

    let status = Frame::PeerStatus {
        device_id: config.identity.device_id.clone(),
        hostname: config.identity.hostname.clone(),
        online: true,
        nearby: true,
    };
    let writer_conn = conn.clone();
    let writer_handle = tokio::spawn(async move {
        let write = async {
            let mut next = Some(status);
            while let Some(frame) = next {
                if let Err(err) = write_frame(&mut send, &frame).await {
                    tracing::debug!("control stream write ended: {err}");
                    writer_conn.close(quinn::VarInt::from_u32(0), b"control write failed");
                    break;
                }
                next = control_rx.recv().await;
            }
        };
        tokio::select! {
            biased;
            _ = close_rx.changed() => {
                writer_conn.close(quinn::VarInt::from_u32(0), b"input release blocked");
            }
            _ = write => {}
        }
    });

    // Bring the newly connected peer up to date with the latest local
    // clipboard, so copies made before it came online still sync.
    let (initial_clipboard, initial_files) = {
        let state = state.read().await;
        (
            state.local_clipboard_frame.clone(),
            state.local_clipboard_files.clone(),
        )
    };
    if let Some(frame) = initial_clipboard {
        let _ = control_tx.try_send(frame);
    }
    if let Some(files) = initial_files {
        let _ = control_tx.try_send(Frame::ClipboardFilesOffer {
            offer_id: files.offer_id,
            files: files.files,
        });
    }

    // Replay our edge assignments so a peer that connects later still knows
    // which of our screen edges is assigned to it for Universal Control.
    let assigned_edge = {
        let state = state.read().await;
        state.local_edges.get(&device_id).cloned()
    };
    if let Some(edge) = assigned_edge {
        let _ = control_tx.try_send(Frame::EdgeAssignment {
            device_id: config.identity.device_id.clone(),
            edge,
        });
    }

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
            Ok(Frame::ClipboardOffer {
                offer_id,
                mime_types,
                byte_size,
                sha256,
            }) => {
                if !valid_clipboard_offer(&offer_id, &mime_types, byte_size, &sha256) {
                    tracing::warn!("ignoring invalid clipboard offer from {device_id}");
                    continue;
                }
                let _ = tx
                    .send(MeshEvent::ClipboardOffer(IncomingClipboardOffer {
                        from_device: device_id.clone(),
                        offer_id,
                        mime_types,
                        byte_size,
                        sha256,
                    }))
                    .await;
            }
            Ok(Frame::ClipboardFilesOffer { offer_id, files }) => {
                if !valid_clipboard_files_offer(&offer_id, &files) {
                    tracing::warn!("ignoring invalid clipboard file offer from {device_id}");
                    continue;
                }
                let _ = tx
                    .send(MeshEvent::ClipboardFilesOffer(
                        IncomingClipboardFilesOffer {
                            from_device: device_id.clone(),
                            offer_id,
                            files,
                        },
                    ))
                    .await;
            }
            Ok(Frame::ClipboardRequest {
                offer_id,
                mime_type,
            }) => {
                let offer = { state.read().await.local_clipboards.get(&offer_id) };
                match offer {
                    Some(offer) => {
                        let conn = conn.clone();
                        let peer_id = device_id.clone();
                        tokio::spawn(async move {
                            if let Err(err) = clipboard::serve_clipboard_request(
                                &conn, &offer, &offer_id, &mime_type,
                            )
                            .await
                            {
                                tracing::warn!(
                                    "serving clipboard request from {peer_id} failed: {err}"
                                );
                            }
                        });
                    }
                    None => {
                        tracing::debug!(
                            "clipboard request from {device_id} for unknown offer {offer_id}"
                        );
                    }
                }
            }
            Ok(Frame::ClipboardFilesRequest { offer_id }) => {
                let offer = {
                    state
                        .read()
                        .await
                        .local_clipboard_files
                        .clone()
                        .filter(|files| files.offer_id == offer_id)
                };
                match offer {
                    Some(offer) => {
                        let conn = conn.clone();
                        let peer_id = device_id.clone();
                        tokio::spawn(async move {
                            if let Err(err) = send_clipboard_files(&conn, &offer).await {
                                tracing::warn!(
                                    "serving clipboard file request from {peer_id} failed: {err}"
                                );
                            }
                        });
                    }
                    None => tracing::debug!(
                        "clipboard file request from {device_id} for unknown offer {offer_id}"
                    ),
                }
            }
            Ok(Frame::CastOffer {
                session_id,
                kind,
                title,
                width,
                height,
                codec,
            }) => {
                if !valid_cast_offer(&session_id, &title, width, height, &codec) {
                    tracing::warn!("ignoring invalid cast offer from {device_id}");
                    let _ = control_tx.try_send(Frame::CastAck {
                        session_id,
                        accepted: false,
                    });
                    continue;
                }
                let key = (device_id.clone(), session_id.clone());
                let accepted_for_review = {
                    let mut state = state.write().await;
                    if state.cast_sessions.contains_key(&key) {
                        false
                    } else {
                        state.cast_sessions.insert(
                            key,
                            CastSession::new(CastSessionStatus::IncomingPending, codec.clone()),
                        );
                        true
                    }
                };
                if accepted_for_review {
                    let _ = tx
                        .send(MeshEvent::IncomingCastOffer(IncomingCastOffer {
                            from_device: device_id.clone(),
                            session_id,
                            kind,
                            title,
                            width,
                            height,
                            codec,
                        }))
                        .await;
                } else {
                    let _ = control_tx.try_send(Frame::CastAck {
                        session_id,
                        accepted: false,
                    });
                }
            }
            Ok(Frame::CastAck {
                session_id,
                accepted,
            }) => {
                let key = (device_id.clone(), session_id.clone());
                let answer = {
                    let mut state = state.write().await;
                    let is_pending = state.cast_sessions.get(&key).is_some_and(|session| {
                        session.status == CastSessionStatus::OutgoingPending
                    });
                    if !is_pending {
                        None
                    } else if accepted {
                        if let Some(session) = state.cast_sessions.get_mut(&key) {
                            session.status = CastSessionStatus::OutgoingActive;
                        }
                        Some(IncomingCastAnswer {
                            from_device: device_id.clone(),
                            session_id,
                            accepted,
                        })
                    } else {
                        if let Some(session) = state.cast_sessions.remove(&key) {
                            session.cancel();
                        }
                        Some(IncomingCastAnswer {
                            from_device: device_id.clone(),
                            session_id,
                            accepted,
                        })
                    }
                };
                if let Some(answer) = answer {
                    let _ = tx.send(MeshEvent::CastAnswer(answer)).await;
                }
            }
            Ok(Frame::CastStop { session_id }) => {
                let key = (device_id.clone(), session_id.clone());
                let session = state.write().await.cast_sessions.remove(&key);
                if let Some(session) = session {
                    session.cancel();
                    let _ = tx
                        .send(MeshEvent::CastStopped(IncomingCastStop {
                            from_device: device_id.clone(),
                            session_id,
                        }))
                        .await;
                }
            }
            Ok(Frame::EdgeAssignment {
                device_id: claimed,
                edge,
            }) => {
                if claimed != device_id || !valid_edge(&edge) {
                    tracing::warn!("ignoring invalid edge assignment from {device_id}");
                    continue;
                }
                if edge == "none" {
                    state.write().await.remote_edges.remove(&device_id);
                } else {
                    state
                        .write()
                        .await
                        .remote_edges
                        .insert(device_id.clone(), edge.clone());
                }
                let _ = tx
                    .send(MeshEvent::EdgeAssignment(IncomingEdgeAssignment {
                        from_device: device_id.clone(),
                        edge,
                    }))
                    .await;
            }
            Ok(Frame::InputHandoff {
                session_id,
                edge,
                width,
                height,
            }) => {
                let valid = !session_id.trim().is_empty()
                    && session_id.len() <= 128
                    && valid_edge(&edge)
                    && edge != "none"
                    && width > 0
                    && height > 0
                    && width <= 16_384
                    && height <= 16_384;
                if !valid {
                    tracing::warn!("ignoring invalid input handoff from {device_id}");
                    let _ = control_tx.try_send(Frame::InputHandoffAck {
                        session_id,
                        accepted: false,
                    });
                    continue;
                }
                let key = (device_id.clone(), session_id.clone());
                let accepted_for_review = {
                    let mut state = state.write().await;
                    let edge_matches = state.remote_edges.get(&device_id).map(String::as_str)
                        == Some(edge.as_str());
                    if !edge_matches || state.input_sessions.contains_key(&key) {
                        false
                    } else {
                        state.input_sessions.insert(
                            key,
                            InputSession {
                                status: InputSessionStatus::IncomingPending,
                                connection_id,
                                control_tx: control_tx.clone(),
                                close_tx: close_tx.clone(),
                            },
                        );
                        true
                    }
                };
                if accepted_for_review {
                    let _ = tx
                        .send(MeshEvent::InputHandoff(IncomingInputHandoff {
                            from_device: device_id.clone(),
                            session_id,
                            edge,
                            width,
                            height,
                        }))
                        .await;
                } else {
                    let _ = control_tx.try_send(Frame::InputHandoffAck {
                        session_id,
                        accepted: false,
                    });
                }
            }
            Ok(Frame::InputHandoffAck {
                session_id,
                accepted,
            }) => {
                let key = (device_id.clone(), session_id.clone());
                let answer = {
                    let mut state = state.write().await;
                    let pending = state.input_sessions.get(&key).is_some_and(|session| {
                        session.connection_id == connection_id
                            && session.status == InputSessionStatus::OutgoingPending
                    });
                    if !pending {
                        None
                    } else if accepted {
                        if let Some(session) = state.input_sessions.get_mut(&key) {
                            session.status = InputSessionStatus::OutgoingActive;
                        }
                        Some(IncomingInputHandoffAnswer {
                            from_device: device_id.clone(),
                            session_id,
                            accepted: true,
                        })
                    } else {
                        remove_input_session_for_connection(
                            &mut state.input_sessions,
                            &key,
                            connection_id,
                        );
                        Some(IncomingInputHandoffAnswer {
                            from_device: device_id.clone(),
                            session_id,
                            accepted: false,
                        })
                    }
                };
                if let Some(answer) = answer {
                    let _ = tx.send(MeshEvent::InputHandoffAnswer(answer)).await;
                }
            }
            Ok(Frame::InputRelease { session_id }) => {
                let key = (device_id.clone(), session_id.clone());
                if remove_input_session_for_connection(
                    &mut state.write().await.input_sessions,
                    &key,
                    connection_id,
                ) {
                    let _ = tx
                        .send(MeshEvent::InputReleased(IncomingInputRelease {
                            from_device: device_id.clone(),
                            session_id,
                        }))
                        .await;
                }
            }
            Ok(Frame::PointerMotion { session_id, dx, dy }) => {
                if !valid_input_delta(dx) || !valid_input_delta(dy) {
                    tracing::warn!("ignoring invalid pointer motion from {device_id}");
                    continue;
                }
                relay_input_event(
                    &state,
                    &tx,
                    &device_id,
                    &session_id,
                    connection_id,
                    InputRelayEvent::Motion { dx, dy },
                )
                .await;
            }
            Ok(Frame::PointerButton {
                session_id,
                button,
                pressed,
            }) => {
                if !(1..=0x2ff).contains(&button) {
                    tracing::warn!("ignoring invalid pointer button from {device_id}");
                    continue;
                }
                relay_input_event(
                    &state,
                    &tx,
                    &device_id,
                    &session_id,
                    connection_id,
                    InputRelayEvent::Button { button, pressed },
                )
                .await;
            }
            Ok(Frame::PointerAxis {
                session_id,
                axis,
                steps,
            }) => {
                if !(-64..=64).contains(&steps) || steps == 0 {
                    tracing::warn!("ignoring invalid pointer axis from {device_id}");
                    continue;
                }
                relay_input_event(
                    &state,
                    &tx,
                    &device_id,
                    &session_id,
                    connection_id,
                    InputRelayEvent::Axis { axis, steps },
                )
                .await;
            }
            Ok(Frame::KeyboardKey {
                session_id,
                keycode,
                pressed,
            }) => {
                if !(1..=0x2ff).contains(&keycode) {
                    tracing::warn!("ignoring invalid keyboard key from {device_id}");
                    continue;
                }
                relay_input_event(
                    &state,
                    &tx,
                    &device_id,
                    &session_id,
                    connection_id,
                    InputRelayEvent::Key { keycode, pressed },
                )
                .await;
            }
            Ok(Frame::InputEvent {
                session_id,
                event_type,
                x_norm,
                y_norm,
                button_or_key,
                state: input_state,
            }) => {
                if !valid_input_event(event_type, x_norm, y_norm, button_or_key, input_state) {
                    tracing::warn!("ignoring invalid cast input event from {device_id}");
                    continue;
                }
                let key = (device_id.clone(), session_id.clone());
                let active = state
                    .read()
                    .await
                    .cast_sessions
                    .get(&key)
                    .is_some_and(|session| session.status == CastSessionStatus::OutgoingActive);
                if active {
                    let _ = tx
                        .send(MeshEvent::CastInputEvent(IncomingCastInputEvent {
                            from_device: device_id.clone(),
                            session_id,
                            event_type,
                            x_norm,
                            y_norm,
                            button_or_key,
                            state: input_state,
                        }))
                        .await;
                } else {
                    tracing::warn!("ignoring input event for inactive cast from {device_id}");
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    peer = %device_id,
                    error = %err,
                    close_reason = ?conn.close_reason(),
                    "peer QUIC control stream ended"
                );
                break;
            }
        }
    }

    writer_handle.abort();
    let (changed, stopped_casts, stopped_inputs) = {
        let mut state = state.write().await;
        let same_connection = state
            .connections
            .get(&device_id)
            .map(|connection| connection.conn.stable_id())
            == Some(connection_id);
        let mut stopped_casts = Vec::new();
        let stopped_inputs = remove_input_sessions_for_connection(
            &mut state.input_sessions,
            &device_id,
            connection_id,
        );
        if same_connection {
            state.connections.remove(&device_id);
            state.connected.remove(&device_id);
            let cast_keys: Vec<_> = state
                .cast_sessions
                .keys()
                .filter(|(peer_id, _)| peer_id == &device_id)
                .cloned()
                .collect();
            for key in cast_keys {
                if let Some(session) = state.cast_sessions.remove(&key) {
                    session.cancel();
                    stopped_casts.push(key.1);
                }
            }
            state.remote_edges.remove(&device_id);
        }
        let changed = if let Some(peer) = state.peers.get_mut(&device_id) {
            if same_connection {
                peer.online = false;
                true
            } else {
                false
            }
        } else {
            false
        };
        (changed, stopped_casts, stopped_inputs)
    };
    for session_id in stopped_casts {
        let _ = tx
            .send(MeshEvent::CastStopped(IncomingCastStop {
                from_device: device_id.clone(),
                session_id,
            }))
            .await;
    }
    for session_id in stopped_inputs {
        let _ = tx
            .send(MeshEvent::InputReleased(IncomingInputRelease {
                from_device: device_id.clone(),
                session_id,
            }))
            .await;
    }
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
    state: Arc<RwLock<MeshState>>,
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
            let state = state.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                let header = match clipboard::read_data_stream_header(&mut recv).await {
                    Ok(header) => header,
                    Err(err) => {
                        tracing::warn!("invalid data stream header from {from_device}: {err}");
                        return;
                    }
                };
                match header {
                    DataStreamHeader::File(header) => match transfer::read_file_stream_with_header(
                        &mut recv,
                        header,
                        &download_dir,
                    )
                    .await
                    {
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
                    },
                    DataStreamHeader::Clipboard(header) => {
                        match clipboard::read_clipboard_payload(&mut recv, &header).await {
                            Ok(data) => {
                                tracing::debug!(
                                    "received clipboard payload {} for {} ({} bytes) from {from_device}",
                                    header.mime_type,
                                    header.offer_id,
                                    data.len()
                                );
                                let _ = tx
                                    .send(MeshEvent::ClipboardPayload(IncomingClipboardPayload {
                                        from_device,
                                        offer_id: header.offer_id,
                                        mime_type: header.mime_type,
                                        total_bytes: header.total_bytes,
                                        data,
                                    }))
                                    .await;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "clipboard transfer from {from_device} failed: {err}"
                                );
                            }
                        }
                    }
                    DataStreamHeader::ClipboardFile(header) => {
                        match clipboard::read_clipboard_file(&mut recv, &header, &download_dir)
                            .await
                        {
                            Ok(local_path) => {
                                tracing::info!(
                                    "received clipboard file {} ({}/{}, {} bytes) from {from_device}",
                                    local_path.display(),
                                    header.file_index + 1,
                                    header.file_count,
                                    header.total_bytes
                                );
                                let _ = tx
                                    .send(MeshEvent::IncomingClipboardFile(IncomingClipboardFile {
                                        from_device,
                                        offer_id: header.offer_id,
                                        file_index: header.file_index,
                                        file_count: header.file_count,
                                        filename: header.filename,
                                        local_path,
                                        mime_type: header.mime_type,
                                        total_bytes: header.total_bytes,
                                    }))
                                    .await;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "clipboard file transfer from {from_device} failed: {err}"
                                );
                            }
                        }
                    }
                    DataStreamHeader::Media(header) => {
                        receive_media_stream(recv, from_device, header, state, tx).await;
                    }
                }
            });
        }
    });
}

async fn receive_media_stream(
    mut recv: quinn::RecvStream,
    from_device: String,
    header: MediaStreamHeader,
    state: Arc<RwLock<MeshState>>,
    tx: mpsc::Sender<MeshEvent>,
) {
    let key = (from_device.clone(), header.session_id.clone());
    let mut cancel_rx = {
        let mut state = state.write().await;
        match state.cast_sessions.get_mut(&key) {
            Some(session)
                if session.status == CastSessionStatus::IncomingActive
                    && session.codec == header.codec
                    && !session.media_stream_started =>
            {
                session.media_stream_started = true;
                Some(session.cancel_tx.subscribe())
            }
            _ => None,
        }
    };
    let Some(mut cancel_rx) = cancel_rx.take() else {
        tracing::warn!(
            "ignoring media stream for inactive, mismatched, or duplicate cast {} from {from_device}",
            header.session_id
        );
        return;
    };

    let mut reached_end = false;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel_rx.changed() => break,
            result = read_chunk(&mut recv) => result,
        };
        match chunk {
            Ok(Some(data)) => {
                let event = MeshEvent::MediaChunk(IncomingMediaChunk {
                    from_device: from_device.clone(),
                    session_id: header.session_id.clone(),
                    data,
                });
                tokio::select! {
                    biased;
                    _ = cancel_rx.changed() => break,
                    result = tx.send(event) => {
                        if result.is_err() {
                            break;
                        }
                    }
                }
            }
            Ok(None) => {
                reached_end = true;
                break;
            }
            Err(err) => {
                tracing::warn!(
                    "media stream for cast {} from {from_device} failed: {err}",
                    header.session_id
                );
                break;
            }
        }
    }

    if reached_end && !*cancel_rx.borrow() {
        let _ = tx
            .send(MeshEvent::MediaStreamEnded(IncomingMediaStreamEnded {
                from_device,
                session_id: header.session_id,
            }))
            .await;
    }
    reset_media_stream_started(&state, &key).await;
}

async fn send_clipboard_files(
    conn: &quinn::Connection,
    offer: &LocalClipboardFiles,
) -> Result<(), NetError> {
    let file_count = u32::try_from(offer.paths.len())
        .map_err(|_| NetError::Clipboard("too many clipboard files".to_string()))?;
    for (index, (path, info)) in offer.paths.iter().zip(&offer.files).enumerate() {
        let metadata = tokio::fs::metadata(path).await?;
        if !metadata.is_file() || metadata.len() != info.total_bytes {
            return Err(NetError::Clipboard(format!(
                "clipboard file changed or is not a regular file: {}",
                path.display()
            )));
        }
        let compression = transfer::compression_for_mime(&info.mime_type);
        let header = ClipboardFileHeader {
            offer_id: offer.offer_id.clone(),
            file_index: index as u32,
            file_count,
            filename: info.filename.clone(),
            mime_type: info.mime_type.clone(),
            total_bytes: info.total_bytes,
            compression,
        };
        let mut send = conn
            .open_uni()
            .await
            .map_err(|err| NetError::Clipboard(format!("open clipboard file stream: {err}")))?;
        clipboard::write_clipboard_file_stream(&mut send, &header, path).await?;
        send.finish()
            .map_err(|err| NetError::Clipboard(format!("finish clipboard file stream: {err}")))?;
    }
    Ok(())
}

fn valid_clipboard_offer(
    offer_id: &str,
    mime_types: &[String],
    byte_size: u64,
    sha256: &str,
) -> bool {
    let offer_id = offer_id.trim();
    !offer_id.is_empty()
        && offer_id.len() <= 128
        && !mime_types.is_empty()
        && mime_types.len() <= 16
        && mime_types
            .iter()
            .all(|mime| !mime.trim().is_empty() && mime.len() <= 128)
        && byte_size <= MAX_CLIPBOARD_BYTES as u64
        && sha256.len() == 64
        && sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_clipboard_files_offer(offer_id: &str, files: &[ClipboardFileInfo]) -> bool {
    !offer_id.trim().is_empty()
        && offer_id.len() <= 128
        && !files.is_empty()
        && files.len() <= MAX_CLIPBOARD_FILES
        && files.iter().all(|file| {
            !file.filename.trim().is_empty()
                && file.filename.len() <= 255
                && !file.mime_type.trim().is_empty()
                && file.mime_type.len() <= 128
        })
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
    let mut client = quinn::ClientConfig::new(Arc::new(quic));
    client.transport_config(make_transport_config());
    Ok(client)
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
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(quic));
    server.transport_config(make_transport_config());
    Ok(server)
}

fn make_transport_config() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(Duration::from_secs(10)))
        .max_idle_timeout(Some(quinn::VarInt::from_u32(90_000).into()));
    Arc::new(transport)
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

#[cfg(test)]
mod cast_tests {
    use super::{
        InputRelayEvent, InputSession, InputSessionStatus, input_relay_frame,
        remove_input_sessions_for_connection, valid_cast_offer, valid_edge, valid_input_event,
    };
    use bridgeway_proto::{Frame, InputEventType, PointerAxis};
    use std::collections::HashMap;

    #[test]
    fn validates_cast_metadata_and_normalized_input() {
        assert!(valid_cast_offer(
            "cast-1",
            "Editor",
            1920,
            1080,
            "video/x-h264"
        ));
        assert!(!valid_cast_offer("", "Editor", 1920, 1080, "video/x-h264"));
        assert!(!valid_cast_offer(
            "cast-1",
            "Editor",
            0,
            1080,
            "video/x-h264"
        ));
        assert!(valid_input_event(InputEventType::Motion, 0.0, 1.0, 0, 0));
        assert!(!valid_input_event(InputEventType::Motion, -0.1, 0.5, 0, 0));
        assert!(!valid_input_event(
            InputEventType::Button,
            0.5,
            0.5,
            0x110,
            2
        ));
        assert!(!valid_input_event(
            InputEventType::Key,
            0.5,
            f32::NAN,
            0x61,
            1
        ));
        assert!(valid_input_event(
            InputEventType::Key,
            0.5,
            0.5,
            0x1008_ff11,
            1
        ));
        assert!(valid_input_event(
            InputEventType::Key,
            0.5,
            0.5,
            0x0100_00e9,
            0
        ));
        assert!(!valid_input_event(InputEventType::Key, 0.5, 0.5, 0, 1));
    }

    #[tokio::test]
    async fn delivers_relay_only_for_the_matching_active_incoming_session() {
        use super::{InputSession, InputSessionStatus, MeshEvent, MeshState, relay_input_event};
        use std::sync::Arc;
        use tokio::sync::{RwLock, mpsc};

        let state = Arc::new(RwLock::new(MeshState::default()));
        let (tx, mut rx) = mpsc::channel(8);
        let (control_tx, _control_rx) = mpsc::channel(1);
        let event = InputRelayEvent::Key {
            keycode: 30,
            pressed: false,
        };

        for (device, session, status) in [
            (
                "controller",
                "shared-id",
                InputSessionStatus::IncomingActive,
            ),
            (
                "other-peer",
                "shared-id",
                InputSessionStatus::IncomingPending,
            ),
            ("controller", "outgoing", InputSessionStatus::OutgoingActive),
            ("controller", "waiting", InputSessionStatus::OutgoingPending),
        ] {
            state.write().await.input_sessions.insert(
                (device.into(), session.into()),
                InputSession {
                    status,
                    connection_id: 7,
                    control_tx: control_tx.clone(),
                    close_tx: tokio::sync::watch::channel(()).0,
                },
            );
        }

        for (device, session) in [
            ("other-peer", "shared-id"),
            ("controller", "outgoing"),
            ("controller", "waiting"),
            ("controller", "unknown"),
        ] {
            relay_input_event(&state, &tx, device, session, 7, event.clone()).await;
            assert!(
                matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
                "unexpected relay from {device} for {session}"
            );
        }

        relay_input_event(&state, &tx, "controller", "shared-id", 8, event.clone()).await;
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        relay_input_event(&state, &tx, "controller", "shared-id", 7, event.clone()).await;
        let MeshEvent::InputRelay(relay) = rx.try_recv().expect("active relay missing") else {
            panic!("expected an input relay");
        };
        assert_eq!(relay.from_device, "controller");
        assert_eq!(relay.session_id, "shared-id");
        assert_eq!(relay.event, event);
    }

    #[test]
    fn validates_input_relay_limits_on_both_axes() {
        let motion = InputRelayEvent::Motion {
            dx: -20_000.0,
            dy: 20_000.0,
        };
        let longest_id = "a".repeat(128);
        assert_eq!(
            input_relay_frame(&longest_id, &motion).unwrap(),
            Frame::PointerMotion {
                session_id: longest_id.clone(),
                dx: -20_000.0,
                dy: 20_000.0,
            }
        );
        let oversized_id = "a".repeat(129);
        for id in [" \t", oversized_id.as_str()] {
            assert!(input_relay_frame(id, &motion).is_err(), "accepted {id:?}");
        }
        for dy in [-20_001.0, 20_001.0, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(input_relay_frame("uc-1", &InputRelayEvent::Motion { dx: 0.0, dy }).is_err());
        }
        for (steps, valid) in [(-65, false), (-64, true), (64, true), (65, false)] {
            let frame = input_relay_frame(
                "uc-1",
                &InputRelayEvent::Axis {
                    axis: PointerAxis::Horizontal,
                    steps,
                },
            );
            if valid {
                assert_eq!(
                    frame.unwrap(),
                    Frame::PointerAxis {
                        session_id: "uc-1".into(),
                        axis: PointerAxis::Horizontal,
                        steps,
                    }
                );
            } else {
                assert!(frame.is_err(), "accepted {steps} scroll steps");
            }
        }
    }

    #[test]
    fn validates_input_relay_frames() {
        assert!(valid_edge("left"));
        assert!(valid_edge("right"));
        assert!(valid_edge("none"));
        assert!(!valid_edge("center"));

        assert!(matches!(
            input_relay_frame("uc-1", &InputRelayEvent::Motion { dx: 1.5, dy: -2.0 }),
            Ok(Frame::PointerMotion { .. })
        ));
        assert!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Motion {
                    dx: f32::NAN,
                    dy: 0.0
                }
            )
            .is_err()
        );
        assert!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Motion {
                    dx: 50_000.0,
                    dy: 0.0
                }
            )
            .is_err()
        );
        assert!(matches!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Button {
                    button: 0x110,
                    pressed: true
                }
            ),
            Ok(Frame::PointerButton { .. })
        ));
        assert!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Button {
                    button: 0,
                    pressed: true
                }
            )
            .is_err()
        );
        assert!(matches!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Axis {
                    axis: PointerAxis::Vertical,
                    steps: -3
                }
            ),
            Ok(Frame::PointerAxis { .. })
        ));
        assert!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Axis {
                    axis: PointerAxis::Vertical,
                    steps: 0
                }
            )
            .is_err()
        );
        assert!(matches!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Key {
                    keycode: 30,
                    pressed: true
                }
            ),
            Ok(Frame::KeyboardKey { .. })
        ));
        assert!(
            input_relay_frame(
                "uc-1",
                &InputRelayEvent::Key {
                    keycode: 0,
                    pressed: true
                }
            )
            .is_err()
        );
        assert!(input_relay_frame("", &InputRelayEvent::Motion { dx: 1.0, dy: 1.0 }).is_err());
    }

    #[tokio::test]
    async fn input_release_requests_disconnect_when_the_control_queue_stays_full() {
        use std::time::Duration;

        let (control_tx, _control_rx) = tokio::sync::mpsc::channel(1);
        let (close_tx, mut close_rx) = tokio::sync::watch::channel(());
        control_tx
            .try_send(Frame::InputRelease {
                session_id: "earlier".into(),
            })
            .unwrap();
        let session = InputSession {
            status: InputSessionStatus::IncomingActive,
            connection_id: 1,
            control_tx,
            close_tx,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            super::enqueue_input_release(session, "blocked"),
        )
        .await
        .expect("release should remain bounded");
        assert!(result.is_err());
        close_rx
            .changed()
            .await
            .expect("connection should be told to close");
    }

    #[tokio::test]
    async fn replacing_a_peer_connection_only_cleans_its_input_sessions() {
        let (old_tx, _old_rx) = tokio::sync::mpsc::channel::<Frame>(1);
        let (new_tx, _new_rx) = tokio::sync::mpsc::channel::<Frame>(1);
        let mut sessions = HashMap::from([
            (
                ("peer".to_string(), "old-session".to_string()),
                InputSession {
                    status: InputSessionStatus::IncomingActive,
                    connection_id: 1,
                    control_tx: old_tx,
                    close_tx: tokio::sync::watch::channel(()).0,
                },
            ),
            (
                ("peer".to_string(), "new-session".to_string()),
                InputSession {
                    status: InputSessionStatus::IncomingPending,
                    connection_id: 2,
                    control_tx: new_tx,
                    close_tx: tokio::sync::watch::channel(()).0,
                },
            ),
        ]);

        assert_eq!(
            remove_input_sessions_for_connection(&mut sessions, "peer", 1),
            vec!["old-session"]
        );
        assert!(!sessions.contains_key(&("peer".to_string(), "old-session".to_string())));
        assert_eq!(
            sessions
                .get(&("peer".to_string(), "new-session".to_string()))
                .map(|session| session.connection_id),
            Some(2)
        );
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::{
        MeshState, NetError, RetryError, begin_peer_dial, cancel_peer_supervisor,
        classify_retry_error, connect_or_target_change, reconnect_delay, run_peer_retry_loop,
        update_peer_supervisor,
    };
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::{RwLock, mpsc, oneshot};
    use tokio::time::timeout;

    fn address(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn reconnect_delay_grows_with_jitter_and_stays_bounded() {
        let base = Duration::from_millis(10);
        let max = Duration::from_millis(40);
        let first_low = reconnect_delay(0, 0, base, max);
        let first_high = reconnect_delay(0, u64::MAX, base, max);
        let second_low = reconnect_delay(1, 0, base, max);
        let second_high = reconnect_delay(1, u64::MAX, base, max);
        let capped = reconnect_delay(20, u64::MAX, base, max);

        assert!(first_low >= Duration::from_millis(8));
        assert!(first_high <= Duration::from_millis(12));
        assert!(second_low > first_high);
        assert!(second_high <= Duration::from_millis(24));
        assert!(capped <= max);
        assert!(capped >= Duration::from_millis(32));
    }

    #[test]
    fn retry_classifier_only_pauses_permanent_peer_rejections() {
        assert!(matches!(
            classify_retry_error(NetError::PeerRejected("device is revoked".to_string())),
            RetryError::Permanent(_)
        ));
        assert!(matches!(
            classify_retry_error(NetError::Config("invalid beacon token".to_string())),
            RetryError::Transient(_)
        ));
    }

    #[tokio::test]
    async fn retry_loop_returns_to_base_delay_after_a_healthy_connection() {
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(address(2500)));
        let (attempt_tx, mut attempt_rx) = mpsc::channel(4);
        let mut outcomes = [
            Err("connection refused".into()),
            Err("connection refused".into()),
            Ok(()),
        ]
        .into_iter();
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_millis(50),
            Duration::from_secs(1),
            move |addr, _target_rx| {
                let outcome = outcomes.next();
                attempt_tx.try_send(addr).unwrap();
                std::future::ready(outcome)
            },
        ));

        for _ in 0..3 {
            assert_eq!(
                timeout(Duration::from_secs(1), attempt_rx.recv())
                    .await
                    .unwrap(),
                Some(address(2500))
            );
        }
        // The base interval is at most 60 ms with jitter; the old interval
        // after two failures would be at least 160 ms.
        assert_eq!(
            timeout(Duration::from_millis(125), attempt_rx.recv())
                .await
                .unwrap(),
            Some(address(2500))
        );
        target_tx.send_replace(None);
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn discovery_refreshes_cancels_and_recreates_the_peer_target() {
        let mut supervisors = HashMap::new();
        let mut target_rx = update_peer_supervisor(&mut supervisors, "peer", address(1001))
            .expect("first discovery should create a supervisor");

        assert!(update_peer_supervisor(&mut supervisors, "peer", address(1001)).is_none());
        assert!(update_peer_supervisor(&mut supervisors, "peer", address(1002)).is_none());
        assert_eq!(*target_rx.borrow_and_update(), Some(address(1002)));

        cancel_peer_supervisor(&mut supervisors, "peer");
        assert_eq!(*target_rx.borrow_and_update(), None);

        let rediscovered = update_peer_supervisor(&mut supervisors, "peer", address(1003))
            .expect("rediscovery should create a fresh supervisor");
        assert_eq!(*rediscovered.borrow(), Some(address(1003)));

        let (attempt_tx, mut attempt_rx) = mpsc::channel(1);
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            rediscovered,
            Duration::from_secs(5),
            Duration::from_secs(10),
            move |addr, _target_rx| {
                let attempt_tx = attempt_tx.clone();
                async move {
                    let _ = attempt_tx.send(addr).await;
                    Some(Err("connection failed".into()))
                }
            },
        ));
        assert_eq!(
            timeout(Duration::from_secs(1), attempt_rx.recv())
                .await
                .expect("rediscovered peer was not dialed")
                .expect("retry channel closed"),
            address(1003)
        );
        cancel_peer_supervisor(&mut supervisors, "peer");
        timeout(Duration::from_secs(1), task)
            .await
            .expect("rediscovered supervisor did not stop")
            .unwrap();
    }

    #[tokio::test]
    async fn retry_loop_retries_until_the_service_is_removed() {
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(address(2001)));
        let (attempt_tx, mut attempt_rx) = mpsc::channel(4);
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_millis(2),
            Duration::from_millis(8),
            move |addr, _target_rx| {
                let attempt_tx = attempt_tx.clone();
                async move {
                    let _ = attempt_tx.send(addr).await;
                    Some(Err("connection refused".into()))
                }
            },
        ));

        for _ in 0..3 {
            assert_eq!(
                timeout(Duration::from_secs(1), attempt_rx.recv())
                    .await
                    .expect("retry did not run")
                    .expect("retry channel closed"),
                address(2001)
            );
        }
        target_tx.send_replace(None);
        timeout(Duration::from_secs(1), task)
            .await
            .expect("removed peer supervisor did not stop")
            .unwrap();
    }

    #[tokio::test]
    async fn permanent_rejection_waits_for_a_new_target_instead_of_retrying() {
        let old = address(2051);
        let new = address(2052);
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(old));
        let (attempt_tx, mut attempt_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_millis(2),
            Duration::from_millis(8),
            move |addr, _| {
                attempt_tx.send(addr).unwrap();
                std::future::ready(Some(Err(RetryError::Permanent(
                    "device is explicitly revoked".to_string(),
                ))))
            },
        ));

        assert_eq!(attempt_rx.recv().await, Some(old));
        assert!(
            timeout(Duration::from_millis(20), attempt_rx.recv())
                .await
                .is_err()
        );

        target_tx.send_replace(Some(new));
        assert_eq!(
            timeout(Duration::from_secs(1), attempt_rx.recv())
                .await
                .unwrap(),
            Some(new)
        );
        target_tx.send_replace(None);
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn retry_loop_dials_again_after_a_skipped_dial_and_a_closed_connection() {
        let addr = address(2101);
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(addr));
        let mut attempts = 0;

        timeout(
            Duration::from_secs(1),
            run_peer_retry_loop(
                "peer".to_string(),
                target_rx,
                Duration::from_millis(2),
                Duration::from_millis(8),
                |target, _| {
                    assert_eq!(target, addr);
                    attempts += 1;
                    std::future::ready(match attempts {
                        1 => None,         // Another connection owns the dial guard.
                        2 => Some(Ok(())), // The established connection ended cleanly.
                        3 => {
                            target_tx.send_replace(None);
                            Some(Ok(()))
                        }
                        _ => panic!("dialed again after discovery was removed"),
                    })
                },
            ),
        )
        .await
        .expect("retry loop did not stop after the third attempt");
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn address_change_interrupts_backoff_and_retries_the_new_target() {
        let old = address(2201);
        let new = address(2202);
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(old));
        let (attempt_tx, mut attempt_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_secs(5),
            Duration::from_secs(10),
            move |addr, _| {
                attempt_tx.send(addr).unwrap();
                std::future::ready(Some(Err("connection refused".into())))
            },
        ));

        // The fake dial returns without yielding, so the retry is sleeping by
        // the time this current-thread test receives the first attempt.
        assert_eq!(
            timeout(Duration::from_secs(1), attempt_rx.recv())
                .await
                .unwrap(),
            Some(old)
        );
        target_tx.send_replace(Some(new));
        assert_eq!(
            timeout(Duration::from_secs(1), attempt_rx.recv())
                .await
                .expect("the new target waited for the old backoff"),
            Some(new)
        );
        target_tx.send_replace(None);
        timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            attempt_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        );
    }

    #[tokio::test]
    async fn address_change_cancels_a_pending_peer_hello_read() {
        let old = address(2251);
        let new = address(2252);
        let (target_tx, mut target_rx) = tokio::sync::watch::channel(Some(old));
        let hello_read = std::future::pending::<Result<(), std::io::Error>>();
        let pending_hello = connect_or_target_change(hello_read, &mut target_rx, old);
        tokio::pin!(pending_hello);

        target_tx.send_replace(Some(new));
        assert_eq!(
            timeout(Duration::from_secs(1), &mut pending_hello)
                .await
                .unwrap()
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn unchanged_target_preserves_the_connection_result() {
        for result in [Ok("connected"), Err("handshake failed")] {
            let addr = address(2301);
            let (target_tx, mut target_rx) = tokio::sync::watch::channel(Some(addr));
            let (complete, connection) = oneshot::channel();
            let attempt = connect_or_target_change(
                async {
                    connection
                        .await
                        .expect("connection result sender was dropped")
                },
                &mut target_rx,
                addr,
            );
            tokio::pin!(attempt);

            target_tx.send_replace(Some(addr));
            tokio::select! {
                biased;
                _ = &mut attempt => panic!("an unchanged address canceled the dial"),
                _ = std::future::ready(()) => {}
            }

            complete.send(result).unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), attempt).await.unwrap(),
                result.map(Some)
            );
        }
    }

    #[tokio::test]
    async fn address_change_or_removal_cancels_pending_connection_establishment() {
        for updated_target in [Some(address(4002)), None] {
            let original_target = address(4001);
            let (target_tx, mut target_rx) = tokio::sync::watch::channel(Some(original_target));
            let connecting = std::future::pending::<Result<(), ()>>();
            let attempt = connect_or_target_change(connecting, &mut target_rx, original_target);
            tokio::pin!(attempt);
            target_tx.send_replace(updated_target);

            assert_eq!(
                timeout(Duration::from_millis(100), attempt)
                    .await
                    .expect("stale connection attempt was not canceled")
                    .unwrap(),
                None
            );
        }
    }

    #[tokio::test]
    async fn service_removal_interrupts_a_pending_backoff() {
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(address(2501)));
        let (attempt_tx, mut attempt_rx) = mpsc::channel(1);
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_secs(5),
            Duration::from_secs(10),
            move |addr, _target_rx| {
                let attempt_tx = attempt_tx.clone();
                async move {
                    let _ = attempt_tx.send(addr).await;
                    Some(Err("connection refused".into()))
                }
            },
        ));

        assert_eq!(attempt_rx.recv().await, Some(address(2501)));
        tokio::time::sleep(Duration::from_millis(10)).await;
        target_tx.send_replace(None);
        timeout(Duration::from_millis(250), task)
            .await
            .expect("removal did not interrupt the retry backoff")
            .unwrap();
    }

    #[tokio::test]
    async fn address_change_during_a_dial_uses_the_new_target_immediately() {
        let old_address = address(3001);
        let new_address = address(3002);
        let (target_tx, target_rx) = tokio::sync::watch::channel(Some(old_address));
        let (attempt_tx, mut attempt_rx) = mpsc::channel(4);
        let (finish_first_tx, finish_first_rx) = oneshot::channel();
        let finish_first_rx = Arc::new(Mutex::new(Some(finish_first_rx)));
        let task = tokio::spawn(run_peer_retry_loop(
            "peer".to_string(),
            target_rx,
            Duration::from_secs(5),
            Duration::from_secs(10),
            move |addr, _target_rx| {
                let attempt_tx = attempt_tx.clone();
                let finish_first_rx = finish_first_rx.clone();
                async move {
                    let _ = attempt_tx.send(addr).await;
                    if addr == old_address {
                        let wait = finish_first_rx.lock().unwrap().take();
                        if let Some(wait) = wait {
                            let _ = wait.await;
                        }
                    }
                    Some(Err("connection failed".into()))
                }
            },
        ));

        assert_eq!(attempt_rx.recv().await, Some(old_address));
        target_tx.send_replace(Some(new_address));
        finish_first_tx.send(()).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), attempt_rx.recv())
                .await
                .expect("updated target was not retried")
                .expect("retry channel closed"),
            new_address
        );
        target_tx.send_replace(None);
        timeout(Duration::from_secs(1), task)
            .await
            .expect("removed peer supervisor did not stop")
            .unwrap();
    }

    #[tokio::test]
    async fn dial_guard_prevents_duplicate_or_connected_peer_dials() {
        let state = Arc::new(RwLock::new(MeshState::default()));
        assert!(begin_peer_dial(&state, "peer").await);
        assert!(!begin_peer_dial(&state, "peer").await);

        {
            let mut state = state.write().await;
            state.connecting.remove("peer");
            state.connected.insert("peer".to_string());
        }
        assert!(!begin_peer_dial(&state, "peer").await);
    }
}

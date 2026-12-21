//! Daemon-side Universal Control coordinator.
//!
//! Local InputCapture barriers detect when the pointer hits a screen edge
//! assigned to a trusted peer. Capture input is relayed over the QUIC mesh
//! and injected on the peer through its RemoteDesktop portal.

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bridgeway_media::{
    CaptureInput, CaptureSignal, InputCaptureSource, MediaError, RemoteInputSession,
};
use bridgeway_net::{
    IncomingEdgeAssignment, IncomingInputHandoff, IncomingInputHandoffAnswer, IncomingInputRelay,
    IncomingInputRelease, InputRelayEvent, Mesh,
};
use bridgeway_proto::PointerAxis;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::edges::assigned_edges_for;
use crate::{INTERFACE, InputControlStatus, OBJECT_PATH};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

const KEY_LEFT_ALT: u32 = 56;
const KEY_RIGHT_ALT: u32 = 100;
const KEY_LEFT_ARROW: u32 = 105;
const KEY_LEFT_META: u32 = 125;
const KEY_RIGHT_META: u32 = 126;
const HANDOFF_ACCEPT_TIMEOUT: Duration = Duration::from_secs(15);
const FIRST_INPUT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDOFF_OFFER_TIMEOUT: Duration = Duration::from_secs(1);
const LOCAL_RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
const SOURCE_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const REMOTE_INPUT_RELEASE_TIMEOUT: Duration = Duration::from_secs(1);

fn new_session_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("uc-{now:016x}{seq:08x}")
}

/// Universal Control-related mesh events forwarded from the network task.
#[derive(Debug, Clone, PartialEq)]
pub enum UcMeshEvent {
    EdgeAssignment(IncomingEdgeAssignment),
    Handoff(IncomingInputHandoff),
    Answer(IncomingInputHandoffAnswer),
    Released(IncomingInputRelease),
    Relay(IncomingInputRelay),
}

enum UcCommand {
    EdgesChanged {
        retry: bool,
    },
    PeersChanged,
    Release {
        session_id: String,
        reply: oneshot::Sender<bool>,
    },
    SetEnabled {
        enabled: bool,
        reply: oneshot::Sender<bool>,
    },
    HandoffTimeout {
        session_id: String,
        phase: HandoffTimeoutPhase,
    },
    Mesh(UcMeshEvent),
    SourceStarted {
        generation: u64,
        edges: Vec<String>,
        result: Result<InputCaptureSource, MediaError>,
    },
    SourceSignal {
        generation: u64,
        signal: CaptureSignal,
    },
    SourceDisconnected {
        generation: u64,
    },
    InjectorStarted {
        request: u64,
        result: Result<RemoteInputSession, MediaError>,
    },
}

#[derive(Clone, Copy)]
enum HandoffTimeoutPhase {
    Acceptance,
    FirstInput,
}

enum SourceCommand {
    Release {
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
        reply: oneshot::Sender<Result<(), MediaError>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

struct SourceHandle {
    commands: mpsc::Sender<SourceCommand>,
}

impl SourceHandle {
    async fn release(
        &self,
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
    ) -> Result<(), MediaError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        tokio::time::timeout(LOCAL_RELEASE_TIMEOUT, async {
            self.commands
                .send(SourceCommand::Release {
                    activation_id,
                    cursor_position,
                    reply: reply_tx,
                })
                .await
                .map_err(|_| {
                    MediaError::InputUnavailable("InputCapture task is not running".to_string())
                })?;
            reply_rx.await.map_err(|_| {
                MediaError::InputUnavailable(
                    "InputCapture task stopped before releasing".to_string(),
                )
            })?
        })
        .await
        .map_err(|_| {
            MediaError::InputUnavailable(format!(
                "InputCapture release did not complete within {LOCAL_RELEASE_TIMEOUT:?}"
            ))
        })?
    }

    async fn stop(self) -> Result<(), MediaError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        tokio::time::timeout(SOURCE_STOP_TIMEOUT, async {
            self.commands
                .send(SourceCommand::Stop { reply: reply_tx })
                .await
                .map_err(|_| {
                    MediaError::InputUnavailable("InputCapture task is not running".to_string())
                })?;
            reply_rx.await.map_err(|_| {
                MediaError::InputUnavailable(
                    "InputCapture task stopped before shutting down".to_string(),
                )
            })?;
            Ok(())
        })
        .await
        .map_err(|_| {
            MediaError::InputUnavailable(format!(
                "InputCapture shutdown did not complete within {SOURCE_STOP_TIMEOUT:?}"
            ))
        })?
    }
}

async fn cleanup_disconnected_outgoing<L, R, LE>(
    outgoing: &OutgoingSession,
    local_release: L,
    remote_release: R,
    local_timeout: Duration,
) -> bool
where
    L: Future<Output = Result<(), LE>>,
    R: Future<Output = ()>,
    LE: Display,
{
    let local_released = match tokio::time::timeout(local_timeout, local_release).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!(
                "Universal Control: failed to release local capture for {}: {err}",
                outgoing.session_id
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                "Universal Control: local capture release timed out for {}",
                outgoing.session_id
            );
            false
        }
    };

    remote_release.await;
    local_released
}

async fn send_input_release_bounded(mesh: &Mesh, peer_id: &str, session_id: &str) {
    if let Err(err) = mesh.send_input_release(peer_id, session_id).await {
        tracing::warn!(
            "Universal Control: remote release failed for {session_id} on {peer_id}: {err}"
        );
    }
}

async fn answer_handoff_bounded(
    mesh: &Mesh,
    peer_id: &str,
    session_id: &str,
    accepted: bool,
) -> Result<(), String> {
    tokio::time::timeout(
        HANDOFF_OFFER_TIMEOUT,
        mesh.answer_input_handoff(peer_id, session_id, accepted),
    )
    .await
    .map_err(|_| "timed out sending handoff answer".to_string())?
    .map_err(|err| err.to_string())
}

fn is_invalid_remote_session_error(error: &MediaError) -> bool {
    error
        .to_string()
        .to_ascii_lowercase()
        .contains("invalid session")
}

fn disable_detail(reason: Option<&str>, cleanup_error: Option<&str>) -> Option<String> {
    match (reason, cleanup_error) {
        (Some(reason), Some(error)) => Some(format!("{reason}; cleanup also failed: {error}")),
        (Some(reason), None) => Some(reason.to_string()),
        (None, Some(error)) => Some(error.to_string()),
        (None, None) => None,
    }
}

fn should_retry_unavailable(
    enabled: bool,
    retry_unavailable: bool,
    has_source_error: bool,
) -> bool {
    enabled && retry_unavailable && has_source_error
}

async fn bounded_input_release<F>(timeout: Duration, release: F) -> bool
where
    F: Future<Output = ()>,
{
    tokio::time::timeout(timeout, release).await.is_ok()
}

fn assigned_peer_disconnected(
    assignments: &HashMap<String, String>,
    previously_online: &HashSet<String>,
    online: &HashSet<String>,
) -> bool {
    previously_online.iter().any(|peer_id| {
        assignments.get(peer_id).is_some_and(|edge| edge != "none") && !online.contains(peer_id)
    })
}

struct OutgoingSession {
    session_id: String,
    peer_id: String,
    edge: String,
    activation_id: Option<u32>,
    /// Cursor position passed to the portal when releasing capture (just
    /// inside the local screen edge).
    release_cursor: Option<(f64, f64)>,
    accepted: bool,
    first_input_seen: bool,
}

struct IncomingSession {
    session_id: String,
    peer_id: String,
    edge: String,
    buttons_pressed: HashSet<u32>,
    keys_pressed: HashSet<u32>,
}

struct PendingIncoming {
    from_device: String,
    session_id: String,
    edge: String,
}

/// Shared handle for D-Bus methods and the daemon mesh-event task.
#[derive(Clone)]
pub struct InputControlManager {
    commands: mpsc::Sender<UcCommand>,
    status: Arc<RwLock<InputControlStatus>>,
    enabled: Arc<AtomicBool>,
}

impl InputControlManager {
    pub fn start(
        mesh: Arc<Mesh>,
        edges: Arc<Mutex<HashMap<String, String>>>,
        bus: Arc<OnceLock<zbus::Connection>>,
    ) -> Self {
        let (commands, commands_rx) = mpsc::channel(256);
        let status = Arc::new(RwLock::new(InputControlStatus::idle()));
        let enabled = Arc::new(AtomicBool::new(false));
        let coordinator = Coordinator {
            mesh,
            edges,
            bus,
            status: status.clone(),
            enabled: enabled.clone(),
            commands_tx: commands.clone(),
            commands_rx,
            generation: 0,
            injector_request: 0,
            source: None,
            configured_edges: Vec::new(),
            source_starting: false,
            source_unavailable: None,
            source_release_error: None,
            source_dims: (0, 0),
            outgoing: None,
            source_keys_pressed: HashSet::new(),
            incoming: None,
            pending_incoming: None,
            injector: None,
            injector_starting: false,
            previously_online: HashSet::new(),
        };
        tokio::spawn(coordinator.run());
        Self {
            commands,
            status,
            enabled,
        }
    }

    pub async fn status(&self) -> InputControlStatus {
        self.status.read().await.clone()
    }

    pub async fn edges_changed(&self) {
        let _ = self
            .commands
            .send(UcCommand::EdgesChanged { retry: true })
            .await;
    }

    pub async fn peers_changed(&self) {
        let _ = self.commands.send(UcCommand::PeersChanged).await;
    }

    pub async fn forward_mesh_event(&self, event: UcMeshEvent) {
        let _ = self.commands.send(UcCommand::Mesh(event)).await;
    }

    pub async fn release_session(&self, session_id: &str) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(UcCommand::Release {
                session_id: session_id.to_string(),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    pub async fn set_enabled(&self, enabled: bool) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(UcCommand::SetEnabled {
                enabled,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }
}

struct Coordinator {
    mesh: Arc<Mesh>,
    edges: Arc<Mutex<HashMap<String, String>>>,
    bus: Arc<OnceLock<zbus::Connection>>,
    status: Arc<RwLock<InputControlStatus>>,
    enabled: Arc<AtomicBool>,
    commands_tx: mpsc::Sender<UcCommand>,
    commands_rx: mpsc::Receiver<UcCommand>,
    generation: u64,
    /// Identifies the in-flight injector start. Unlike `generation`, it is not
    /// bumped when capture edges are reconfigured, so a peer reconnect during an
    /// injector start does not orphan the result and leave `injector_starting` set.
    injector_request: u64,
    source: Option<SourceHandle>,
    configured_edges: Vec<String>,
    source_starting: bool,
    source_unavailable: Option<String>,
    source_release_error: Option<String>,
    source_dims: (u32, u32),
    outgoing: Option<OutgoingSession>,
    source_keys_pressed: HashSet<u32>,
    incoming: Option<IncomingSession>,
    pending_incoming: Option<PendingIncoming>,
    injector: Option<RemoteInputSession>,
    injector_starting: bool,
    previously_online: HashSet<String>,
}

impl Coordinator {
    async fn run(mut self) {
        self.sync_status().await;
        while let Some(command) = self.commands_rx.recv().await {
            match command {
                UcCommand::EdgesChanged { retry } => self.refresh_edges(retry).await,
                UcCommand::PeersChanged => self.refresh_edges(false).await,
                UcCommand::Release { session_id, reply } => {
                    let released = self.release_session(&session_id).await;
                    let _ = reply.send(released);
                }
                UcCommand::SetEnabled { enabled, reply } => {
                    let enabled = self.set_enabled(enabled).await;
                    let _ = reply.send(enabled);
                }
                UcCommand::HandoffTimeout { session_id, phase } => {
                    self.handle_handoff_timeout(&session_id, phase).await;
                }
                UcCommand::Mesh(event) => self.handle_mesh_event(event).await,
                UcCommand::SourceStarted {
                    generation,
                    edges,
                    result,
                } => self.handle_source_started(generation, edges, result).await,
                UcCommand::SourceSignal { generation, signal } => {
                    self.handle_source_signal(generation, signal).await
                }
                UcCommand::SourceDisconnected { generation } => {
                    if generation == self.generation {
                        self.handle_source_disconnected().await;
                    }
                }
                UcCommand::InjectorStarted { request, result } => {
                    self.handle_injector_started(request, result).await
                }
            }
        }
        if let Some(source) = self.source.take() {
            if let Err(err) = source.stop().await {
                tracing::warn!("Universal Control: capture shutdown during exit failed: {err}");
            }
        }
        if let Some(injector) = self.injector.take() {
            let _ = injector.stop().await;
        }
    }

    fn derive_status(&self) -> InputControlStatus {
        if let Some(incoming) = &self.incoming {
            return InputControlStatus {
                state: "incoming".to_string(),
                peer: incoming.peer_id.clone(),
                edge: incoming.edge.clone(),
                session_id: incoming.session_id.clone(),
                detail: "receiving remote input".to_string(),
            };
        }
        if let Some(pending) = &self.pending_incoming {
            return InputControlStatus {
                state: "incoming".to_string(),
                peer: pending.from_device.clone(),
                edge: pending.edge.clone(),
                session_id: pending.session_id.clone(),
                detail: if self.injector_starting {
                    "requesting input injection permission".to_string()
                } else {
                    "preparing input injection".to_string()
                },
            };
        }
        if let Some(outgoing) = &self.outgoing {
            return InputControlStatus {
                state: if outgoing.accepted {
                    "active".to_string()
                } else {
                    "waiting".to_string()
                },
                peer: outgoing.peer_id.clone(),
                edge: outgoing.edge.clone(),
                session_id: outgoing.session_id.clone(),
                detail: if outgoing.accepted {
                    "relaying input; cross the reciprocal edge to return, or press Super+Alt+Left"
                        .to_string()
                } else {
                    "waiting for peer to accept input handoff; press Super+Alt+Left to cancel"
                        .to_string()
                },
            };
        }
        if let Some(err) = self.source_error() {
            return InputControlStatus {
                state: "unavailable".to_string(),
                peer: String::new(),
                edge: self.configured_edges.join(","),
                session_id: String::new(),
                detail: err.to_string(),
            };
        }
        if !self.enabled.load(Ordering::Acquire) {
            return InputControlStatus {
                state: "disabled".to_string(),
                detail: "Universal Control is disabled; enable it from GNOME Shell".to_string(),
                ..InputControlStatus::default()
            };
        }
        if self.source_starting {
            return InputControlStatus {
                state: "starting".to_string(),
                peer: String::new(),
                edge: self.configured_edges.join(","),
                session_id: String::new(),
                detail: "setting up input capture".to_string(),
            };
        }
        InputControlStatus::idle()
    }

    fn source_error(&self) -> Option<&str> {
        self.source_unavailable
            .as_deref()
            .or(self.source_release_error.as_deref())
    }

    async fn sync_status(&self) {
        let next = self.derive_status();
        {
            let current = self.status.read().await;
            if *current == next {
                return;
            }
        }
        *self.status.write().await = next.clone();
        if let Some(bus) = self.bus.get() {
            if let Err(err) = bus
                .emit_signal(
                    None::<&str>,
                    OBJECT_PATH,
                    INTERFACE,
                    "InputControlChanged",
                    &(
                        next.state.clone(),
                        next.peer.clone(),
                        next.edge.clone(),
                        next.session_id.clone(),
                        next.detail.clone(),
                    ),
                )
                .await
            {
                tracing::warn!("failed to emit InputControlChanged: {err}");
            }
        }
    }

    async fn cleanup_outgoing(&mut self, outgoing: OutgoingSession) -> bool {
        let local_release = async {
            if let Some(source) = &self.source {
                source
                    .release(outgoing.activation_id, outgoing.release_cursor)
                    .await
            } else {
                Err(MediaError::InputUnavailable(
                    "InputCapture source is unavailable during disconnect".to_string(),
                ))
            }
        };
        let remote_release =
            send_input_release_bounded(&self.mesh, &outgoing.peer_id, &outgoing.session_id);
        let local_released = cleanup_disconnected_outgoing(
            &outgoing,
            local_release,
            remote_release,
            LOCAL_RELEASE_TIMEOUT,
        )
        .await;
        if local_released {
            self.source_release_error = None;
        } else {
            self.source_unavailable = Some(
                "local InputCapture release failed during outgoing session cleanup".to_string(),
            );
            self.source_starting = false;
            self.configured_edges.clear();
            self.generation = self.generation.wrapping_add(1);
            if let Some(source) = self.source.take()
                && let Err(err) = source.stop().await
            {
                tracing::warn!("Universal Control: capture shutdown after release failure: {err}");
                self.source_unavailable = Some(format!("capture shutdown failed: {err}"));
            }
        }
        local_released
    }

    async fn refresh_edges(&mut self, retry_unavailable: bool) {
        let online_peers: HashSet<String> = self
            .mesh
            .peers()
            .await
            .into_iter()
            .filter(|peer| peer.online)
            .map(|peer| peer.device_id)
            .collect();
        let assignments = self.edges.lock().await.clone();
        if self.enabled.load(Ordering::Acquire)
            && assigned_peer_disconnected(&assignments, &self.previously_online, &online_peers)
        {
            self.previously_online = online_peers;
            self.disable_universal_control(Some(
                "an assigned peer disconnected; enable Universal Control again from GNOME Shell"
                    .to_string(),
            ))
            .await;
            return;
        }
        self.previously_online = online_peers.clone();
        let desired = if self.enabled.load(Ordering::Acquire) {
            assigned_edges_for(&assignments, &online_peers)
        } else {
            Vec::new()
        };
        let needs_reconfigure = desired != self.configured_edges
            || should_retry_unavailable(
                self.enabled.load(Ordering::Acquire),
                retry_unavailable,
                self.source_error().is_some(),
            );
        let outgoing_peer_offline = self
            .outgoing
            .as_ref()
            .is_some_and(|outgoing| !online_peers.contains(&outgoing.peer_id));
        if !needs_reconfigure && !outgoing_peer_offline {
            return;
        }
        if needs_reconfigure {
            self.configured_edges = desired.clone();
            self.generation = self.generation.wrapping_add(1);
            self.source_starting = false;
            if self.enabled.load(Ordering::Acquire) {
                self.source_unavailable = None;
                self.source_release_error = None;
            }
        }
        if let Some(outgoing) = self.outgoing.take() {
            self.cleanup_outgoing(outgoing).await;
        }
        if !needs_reconfigure && self.source_error().is_none() {
            self.sync_status().await;
            return;
        }
        let mut cleanup_failed = self.source_error().is_some();
        if let Some(source) = self.source.take() {
            if let Err(err) = source.stop().await {
                tracing::warn!("Universal Control: capture shutdown failed: {err}");
                self.source_unavailable = Some(format!("capture shutdown failed: {err}"));
                cleanup_failed = true;
            }
        }
        if cleanup_failed {
            self.configured_edges.clear();
            self.source_starting = false;
            self.sync_status().await;
            return;
        }
        if !needs_reconfigure {
            self.sync_status().await;
            return;
        }
        if desired.is_empty() {
            tracing::info!("Universal Control: no screen edges assigned; capture stopped");
            self.sync_status().await;
            return;
        }
        let generation = self.generation;
        self.source_starting = true;
        self.sync_status().await;
        let commands_tx = self.commands_tx.clone();
        let task_edges = desired.clone();
        tokio::spawn(async move {
            let result = InputCaptureSource::start(&task_edges).await;
            let _ = commands_tx
                .send(UcCommand::SourceStarted {
                    generation,
                    edges: task_edges,
                    result,
                })
                .await;
        });
    }

    async fn set_enabled(&mut self, enabled: bool) -> bool {
        if enabled {
            if !self.enabled.swap(true, Ordering::AcqRel) {
                self.source_unavailable = None;
                self.source_release_error = None;
                tracing::info!("Universal Control: enabled from GNOME Shell");
                self.refresh_edges(true).await;
                self.sync_status().await;
            }
        } else if self.enabled.load(Ordering::Acquire)
            || self.source.is_some()
            || self.outgoing.is_some()
            || self.incoming.is_some()
            || self.pending_incoming.is_some()
        {
            self.disable_universal_control(None).await;
            tracing::info!("Universal Control: disabled from GNOME Shell");
        }
        self.enabled.load(Ordering::Acquire)
    }

    async fn disable_universal_control(&mut self, reason: Option<String>) {
        self.enabled.store(false, Ordering::Release);
        self.generation = self.generation.wrapping_add(1);
        self.source_starting = false;
        self.injector_starting = false;
        self.injector_request = self.injector_request.wrapping_add(1);
        self.configured_edges.clear();
        self.source_keys_pressed.clear();

        let mut cleanup_error = None;
        if let Some(outgoing) = self.outgoing.take()
            && !self.cleanup_outgoing(outgoing).await
        {
            cleanup_error = Some("local input capture release failed".to_string());
        }
        if let Some(pending) = self.pending_incoming.take()
            && let Err(err) =
                answer_handoff_bounded(&self.mesh, &pending.from_device, &pending.session_id, false)
                    .await
        {
            tracing::warn!(
                "Universal Control: failed to reject pending handoff {} from {} while disabling: {err}",
                pending.session_id,
                pending.from_device
            );
        }
        if let Some(incoming) = self.incoming.take() {
            let peer_id = incoming.peer_id.clone();
            let session_id = incoming.session_id.clone();
            self.release_pressed_input(incoming).await;
            send_input_release_bounded(&self.mesh, &peer_id, &session_id).await;
        }
        if let Some(source) = self.source.take()
            && let Err(err) = source.stop().await
        {
            tracing::warn!("Universal Control: capture shutdown while disabling failed: {err}");
            cleanup_error = Some(format!("capture shutdown failed: {err}"));
        }
        if let Some(injector) = self.injector.take() {
            tokio::spawn(async move {
                match tokio::time::timeout(SOURCE_STOP_TIMEOUT, injector.stop()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => tracing::debug!(
                        "Universal Control: RemoteDesktop shutdown while disabling failed: {err}"
                    ),
                    Err(_) => tracing::warn!(
                        "Universal Control: RemoteDesktop shutdown while disabling timed out"
                    ),
                }
            });
        }
        self.source_release_error = None;
        self.source_unavailable = disable_detail(reason.as_deref(), cleanup_error.as_deref());
        self.sync_status().await;
    }

    async fn handle_source_started(
        &mut self,
        generation: u64,
        edges: Vec<String>,
        result: Result<InputCaptureSource, MediaError>,
    ) {
        if generation != self.generation {
            if let Ok(source) = result {
                source.stop().await;
            }
            return;
        }
        self.source_starting = false;
        match result {
            Ok(source) => {
                let (width, height) = source.dimensions();
                self.source_dims = (width, height);
                self.source = Some(spawn_source(source, generation, self.commands_tx.clone()));
                self.source_unavailable = None;
                self.source_release_error = None;
                tracing::info!(
                    "Universal Control input capture ready on edges {edges:?} ({width}x{height})"
                );
            }
            Err(err) => {
                tracing::warn!(
                    "Universal Control input capture unavailable on edges {edges:?}: {err}"
                );
                self.disable_universal_control(Some(err.to_string())).await;
            }
        }
        self.sync_status().await;
    }

    async fn handle_source_signal(&mut self, generation: u64, signal: CaptureSignal) {
        if generation != self.generation {
            return;
        }
        match signal {
            CaptureSignal::Activated {
                activation_id,
                barrier_id,
                edge,
                cursor_position,
            } => {
                self.source_keys_pressed.clear();
                let Some(edge) = edge else {
                    tracing::warn!(
                        "Universal Control: capture activated on unknown barrier {barrier_id:?}"
                    );
                    self.release_source(
                        activation_id,
                        release_cursor_position(cursor_position, None),
                    )
                    .await;
                    return;
                };
                if self.outgoing.is_some() || self.pending_incoming.is_some() {
                    tracing::warn!(
                        "Universal Control: ignoring capture activation on {edge} while another handoff is active or pending"
                    );
                    self.release_source(
                        activation_id,
                        release_cursor_position(cursor_position, Some(edge.as_str())),
                    )
                    .await;
                    return;
                }
                let return_session = {
                    let edges = self.edges.lock().await;
                    self.incoming.as_ref().and_then(|incoming| {
                        is_return_edge(Some(&incoming.peer_id), &edges, &edge)
                            .then(|| (incoming.peer_id.clone(), incoming.session_id.clone()))
                    })
                };
                if let Some((peer_id, session_id)) = return_session {
                    let incoming = self.incoming.take().expect("return session was checked");
                    self.release_source(
                        activation_id,
                        release_cursor_position(cursor_position, Some(edge.as_str())),
                    )
                    .await;
                    self.release_pressed_input(incoming).await;
                    send_input_release_bounded(&self.mesh, &peer_id, &session_id).await;
                    tracing::info!(
                        "Universal Control: pointer crossed reciprocal {edge} edge; returned control to {peer_id}"
                    );
                    self.sync_status().await;
                    return;
                }
                if self.incoming.is_some() {
                    tracing::warn!(
                        "Universal Control: ignoring capture on {edge} during an incoming session; assign this edge back to the controlling peer to return control"
                    );
                    self.release_source(
                        activation_id,
                        release_cursor_position(cursor_position, Some(edge.as_str())),
                    )
                    .await;
                    return;
                }
                let online_peers: HashSet<String> = self
                    .mesh
                    .peers()
                    .await
                    .into_iter()
                    .filter(|peer| peer.online)
                    .map(|peer| peer.device_id)
                    .collect();
                let peer = {
                    let edges = self.edges.lock().await;
                    let mut peers: Vec<String> = edges
                        .iter()
                        .filter(|(device_id, assigned)| {
                            assigned.as_str() == edge.as_str() && online_peers.contains(*device_id)
                        })
                        .map(|(device_id, _)| device_id.clone())
                        .collect();
                    peers.sort();
                    peers.into_iter().next()
                };
                let release_cursor = release_cursor_position(cursor_position, Some(edge.as_str()));
                let Some(peer) = peer else {
                    tracing::warn!(
                        "Universal Control: capture activated on {edge} but no peer is assigned there"
                    );
                    self.release_source(activation_id, release_cursor).await;
                    return;
                };
                let session_id = new_session_id();
                let (width, height) = self.source_dims;
                let offer_result = tokio::time::timeout(
                    HANDOFF_OFFER_TIMEOUT,
                    self.mesh
                        .offer_input_handoff(&peer, session_id.clone(), &edge, width, height),
                )
                .await;
                match offer_result {
                    Ok(Ok(())) => {
                        tracing::info!(
                            "Universal Control: captured {edge} edge; offered handoff {session_id} to {peer}"
                        );
                        self.outgoing = Some(OutgoingSession {
                            session_id: session_id.clone(),
                            peer_id: peer,
                            edge,
                            activation_id,
                            release_cursor,
                            accepted: false,
                            first_input_seen: false,
                        });
                        let commands_tx = self.commands_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(HANDOFF_ACCEPT_TIMEOUT).await;
                            let _ = commands_tx
                                .send(UcCommand::HandoffTimeout {
                                    session_id,
                                    phase: HandoffTimeoutPhase::Acceptance,
                                })
                                .await;
                        });
                        self.sync_status().await;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            "Universal Control: cannot offer handoff to {peer} on {edge}: {err}"
                        );
                        self.release_source(activation_id, release_cursor).await;
                    }
                    Err(_) => {
                        tracing::warn!(
                            "Universal Control: offering handoff to {peer} on {edge} timed out; restoring local input"
                        );
                        self.release_source(activation_id, release_cursor).await;
                        send_input_release_bounded(&self.mesh, &peer, &session_id).await;
                    }
                }
            }
            CaptureSignal::Deactivated { activation_id } => {
                if let Some(outgoing) = self.outgoing.take() {
                    if activation_id.is_none()
                        || outgoing.activation_id.is_none()
                        || activation_id == outgoing.activation_id
                    {
                        send_input_release_bounded(
                            &self.mesh,
                            &outgoing.peer_id,
                            &outgoing.session_id,
                        )
                        .await;
                        tracing::info!(
                            "Universal Control: capture deactivated; released handoff {}",
                            outgoing.session_id
                        );
                        self.sync_status().await;
                    } else {
                        self.outgoing = Some(outgoing);
                    }
                }
            }
            CaptureSignal::DimensionsChanged { width, height } => {
                self.source_dims = (width, height);
                tracing::info!("Universal Control screen geometry updated to {width}x{height}");
            }
            CaptureSignal::Disabled => self.handle_source_disabled().await,
            CaptureSignal::Input(input) => self.relay_captured_input(input).await,
            CaptureSignal::Disconnected => self.handle_source_disconnected().await,
        }
    }

    async fn relay_captured_input(&mut self, input: CaptureInput) {
        if self.outgoing.is_none() {
            return;
        }
        if is_local_release_shortcut(&input, &mut self.source_keys_pressed) {
            let Some(session_id) = self
                .outgoing
                .as_ref()
                .map(|outgoing| outgoing.session_id.clone())
            else {
                return;
            };
            tracing::info!(
                "Universal Control: local release shortcut pressed; returning cursor to this device"
            );
            self.release_session(&session_id).await;
            return;
        }
        let Some(outgoing) = self.outgoing.as_ref() else {
            return;
        };
        if !outgoing.accepted {
            return;
        }
        let peer_id = outgoing.peer_id.clone();
        let session_id = outgoing.session_id.clone();
        let Some(event) = capture_input_to_relay(input) else {
            return;
        };
        let relay_result = tokio::time::timeout(
            Duration::from_secs(2),
            self.mesh.send_input_relay(&peer_id, &session_id, event),
        )
        .await;
        let relay_error = match relay_result {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err.to_string()),
            Err(_) => Some("timed out sending input over the mesh".to_string()),
        };
        if let Some(err) = relay_error {
            tracing::warn!(
                "Universal Control: failed to relay input to {peer_id} for {session_id}: {err}"
            );
            if let Some(outgoing) = self.outgoing.take() {
                self.cleanup_outgoing(outgoing).await;
                self.sync_status().await;
            }
        } else if let Some(outgoing) = self.outgoing.as_mut() {
            outgoing.first_input_seen = true;
        }
    }

    async fn handle_source_disconnected(&mut self) {
        self.source = None;
        self.disable_universal_control(Some("input capture disconnected".to_string()))
            .await;
    }

    async fn handle_source_disabled(&mut self) {
        self.disable_universal_control(Some(
            "InputCapture was suspended by GNOME; enable Universal Control again from GNOME Shell"
                .to_string(),
        ))
        .await;
    }

    async fn release_source(
        &mut self,
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
    ) -> bool {
        let result = if let Some(source) = &self.source {
            source.release(activation_id, cursor_position).await
        } else {
            Err(MediaError::InputUnavailable(
                "InputCapture source is unavailable while releasing capture".to_string(),
            ))
        };
        match result {
            Ok(()) => {
                if self.source_release_error.take().is_some() {
                    self.sync_status().await;
                }
                true
            }
            Err(err) => {
                tracing::warn!("Universal Control: failed to release input capture: {err}");
                self.source_release_error = Some(format!("InputCapture release failed: {err}"));
                self.sync_status().await;
                false
            }
        }
    }

    async fn handle_mesh_event(&mut self, event: UcMeshEvent) {
        match event {
            UcMeshEvent::EdgeAssignment(assignment) => {
                tracing::info!(
                    "peer {} assigned its {} screen edge to this device for Universal Control",
                    assignment.from_device,
                    assignment.edge
                );
            }
            UcMeshEvent::Handoff(handoff) => self.handle_incoming_handoff(handoff).await,
            UcMeshEvent::Answer(answer) => self.handle_handoff_answer(answer).await,
            UcMeshEvent::Released(release) => self.handle_peer_release(release).await,
            UcMeshEvent::Relay(relay) => self.handle_relay(relay).await,
        }
    }

    async fn handle_incoming_handoff(&mut self, handoff: IncomingInputHandoff) {
        if !self.enabled.load(Ordering::Acquire) {
            tracing::info!(
                "Universal Control: rejecting handoff {} from {} because it is disabled",
                handoff.session_id,
                handoff.from_device
            );
            if let Err(err) =
                answer_handoff_bounded(&self.mesh, &handoff.from_device, &handoff.session_id, false)
                    .await
            {
                tracing::warn!(
                    "Universal Control: failed to reject handoff {} from {}: {err}",
                    handoff.session_id,
                    handoff.from_device
                );
            }
            return;
        }
        let busy = self.incoming.is_some()
            || self.pending_incoming.is_some()
            || self.injector_starting
            || self.outgoing.is_some();
        if busy {
            tracing::warn!(
                "Universal Control: rejecting handoff {} from {} (already handling input)",
                handoff.session_id,
                handoff.from_device
            );
            if let Err(err) =
                answer_handoff_bounded(&self.mesh, &handoff.from_device, &handoff.session_id, false)
                    .await
            {
                tracing::warn!(
                    "Universal Control: failed to reject handoff {} from {}: {err}",
                    handoff.session_id,
                    handoff.from_device
                );
            }
            return;
        }
        if self.injector.is_some() {
            self.accept_incoming(&handoff.from_device, &handoff.session_id, &handoff.edge)
                .await;
            self.sync_status().await;
            return;
        }
        tracing::info!(
            "Universal Control: preparing input injection for handoff {} from {} (edge {})",
            handoff.session_id,
            handoff.from_device,
            handoff.edge
        );
        self.pending_incoming = Some(PendingIncoming {
            from_device: handoff.from_device,
            session_id: handoff.session_id,
            edge: handoff.edge,
        });
        self.request_injector_start();
        self.sync_status().await;
    }

    fn request_injector_start(&mut self) {
        self.injector_starting = true;
        self.injector_request = self.injector_request.wrapping_add(1);
        let request = self.injector_request;
        let commands_tx = self.commands_tx.clone();
        tokio::spawn(async move {
            let result = RemoteInputSession::start_injector().await;
            let _ = commands_tx
                .send(UcCommand::InjectorStarted { request, result })
                .await;
        });
    }

    fn discard_invalid_injector(&mut self) {
        if let Some(injector) = self.injector.take() {
            self.discard_injector(injector);
        }
    }

    async fn accept_incoming(&mut self, peer_id: &str, session_id: &str, edge: &str) {
        match answer_handoff_bounded(&self.mesh, peer_id, session_id, true).await {
            Ok(()) => {
                tracing::info!(
                    "Universal Control: accepted handoff {session_id} from {peer_id} (edge {edge})"
                );
                self.incoming = Some(IncomingSession {
                    session_id: session_id.to_string(),
                    peer_id: peer_id.to_string(),
                    edge: edge.to_string(),
                    buttons_pressed: HashSet::new(),
                    keys_pressed: HashSet::new(),
                });
            }
            Err(err) => {
                tracing::warn!(
                    "Universal Control: failed to accept handoff {session_id} from {peer_id}: {err}"
                );
            }
        }
    }

    async fn handle_injector_started(
        &mut self,
        request: u64,
        result: Result<RemoteInputSession, MediaError>,
    ) {
        // Only a disable (which already cleared `injector_starting` and the pending
        // handoff) or a newer start makes this result stale.
        if request != self.injector_request || !self.enabled.load(Ordering::Acquire) {
            if let Ok(injector) = result {
                self.discard_injector(injector);
            }
            return;
        }
        self.injector_starting = false;
        match result {
            Ok(injector) => {
                self.injector = Some(injector);
                if let Some(pending) = self.pending_incoming.take() {
                    self.accept_incoming(&pending.from_device, &pending.session_id, &pending.edge)
                        .await;
                }
            }
            Err(err) => {
                tracing::warn!("Universal Control: input injection unavailable: {err}");
                if let Some(pending) = self.pending_incoming.take() {
                    if let Err(err) = answer_handoff_bounded(
                        &self.mesh,
                        &pending.from_device,
                        &pending.session_id,
                        false,
                    )
                    .await
                    {
                        tracing::warn!(
                            "Universal Control: failed to reject handoff {} from {}: {err}",
                            pending.session_id,
                            pending.from_device
                        );
                    }
                }
                self.disable_universal_control(Some(format!(
                    "RemoteDesktop input unavailable: {err}"
                )))
                .await;
            }
        }
        self.sync_status().await;
    }

    fn discard_injector(&self, injector: RemoteInputSession) {
        tokio::spawn(async move {
            match tokio::time::timeout(SOURCE_STOP_TIMEOUT, injector.stop()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    tracing::debug!("Universal Control: closing stale RemoteDesktop session: {err}")
                }
                Err(_) => tracing::warn!(
                    "Universal Control: closing stale RemoteDesktop session timed out"
                ),
            }
        });
    }

    async fn handle_handoff_timeout(&mut self, session_id: &str, phase: HandoffTimeoutPhase) {
        if !handoff_timeout_expired(self.outgoing.as_ref(), session_id, phase) {
            return;
        }
        let outgoing = self.outgoing.take().expect("expired handoff was checked");
        let reason = match phase {
            HandoffTimeoutPhase::Acceptance => "peer did not accept the handoff",
            HandoffTimeoutPhase::FirstInput => "no input reached the peer after acceptance",
        };
        tracing::warn!(
            "Universal Control: {reason} within the timeout; releasing local capture for {}",
            outgoing.session_id
        );
        self.cleanup_outgoing(outgoing).await;
        self.sync_status().await;
    }

    async fn handle_handoff_answer(&mut self, answer: IncomingInputHandoffAnswer) {
        let matches = self.outgoing.as_ref().is_some_and(|outgoing| {
            outgoing.peer_id == answer.from_device && outgoing.session_id == answer.session_id
        });
        if !matches {
            return;
        }
        if answer.accepted {
            let needs_first_input_timeout = if let Some(outgoing) = self.outgoing.as_mut() {
                outgoing.accepted = true;
                !outgoing.first_input_seen
            } else {
                false
            };
            tracing::info!(
                "Universal Control: peer {} accepted handoff {}",
                answer.from_device,
                answer.session_id
            );
            if needs_first_input_timeout {
                let commands_tx = self.commands_tx.clone();
                let session_id = answer.session_id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(FIRST_INPUT_TIMEOUT).await;
                    let _ = commands_tx
                        .send(UcCommand::HandoffTimeout {
                            session_id,
                            phase: HandoffTimeoutPhase::FirstInput,
                        })
                        .await;
                });
            }
            self.sync_status().await;
        } else if let Some(outgoing) = self.outgoing.take() {
            tracing::info!(
                "Universal Control: peer {} rejected handoff {}; releasing capture",
                answer.from_device,
                answer.session_id
            );
            self.release_source(outgoing.activation_id, outgoing.release_cursor)
                .await;
            self.sync_status().await;
        }
    }

    async fn handle_peer_release(&mut self, release: IncomingInputRelease) {
        if let Some(outgoing) = self.outgoing.as_ref() {
            if outgoing.peer_id == release.from_device && outgoing.session_id == release.session_id
            {
                let outgoing = self.outgoing.take().expect("checked above");
                tracing::info!(
                    "Universal Control: peer {} released handoff {}",
                    release.from_device,
                    release.session_id
                );
                self.release_source(outgoing.activation_id, outgoing.release_cursor)
                    .await;
                self.sync_status().await;
                return;
            }
        }
        if let Some(pending) = self.pending_incoming.as_ref() {
            if pending.from_device == release.from_device
                && pending.session_id == release.session_id
            {
                self.pending_incoming = None;
                tracing::info!(
                    "Universal Control: peer {} cancelled pending handoff {}",
                    release.from_device,
                    release.session_id
                );
                self.sync_status().await;
                return;
            }
        }
        if let Some(incoming) = self.incoming.as_ref() {
            if incoming.peer_id == release.from_device && incoming.session_id == release.session_id
            {
                let incoming = self.incoming.take().expect("checked above");
                tracing::info!(
                    "Universal Control: peer {} released input session {}",
                    release.from_device,
                    release.session_id
                );
                self.release_pressed_input(incoming).await;
                self.sync_status().await;
            }
        }
    }

    async fn handle_relay(&mut self, relay: IncomingInputRelay) {
        let active = self.incoming.as_ref().is_some_and(|incoming| {
            incoming.peer_id == relay.from_device && incoming.session_id == relay.session_id
        });
        if !active {
            return;
        }
        match &relay.event {
            InputRelayEvent::Button { button, pressed } => {
                if let Some(incoming) = self.incoming.as_mut() {
                    if *pressed {
                        incoming.buttons_pressed.insert(*button);
                    } else {
                        incoming.buttons_pressed.remove(button);
                    }
                }
            }
            InputRelayEvent::Key { keycode, pressed } => {
                if let Some(incoming) = self.incoming.as_mut() {
                    if *pressed {
                        incoming.keys_pressed.insert(*keycode);
                    } else {
                        incoming.keys_pressed.remove(keycode);
                    }
                }
            }
            InputRelayEvent::Motion { .. } | InputRelayEvent::Axis { .. } => {}
        }
        let result = {
            let Some(injector) = self.injector.as_mut() else {
                return;
            };
            match relay.event {
                InputRelayEvent::Motion { dx, dy } => injector.inject_motion_delta(dx, dy).await,
                InputRelayEvent::Button { button, pressed } => {
                    injector.inject_button(button, pressed).await
                }
                InputRelayEvent::Axis { axis, steps } => {
                    injector
                        .inject_axis_discrete(axis == PointerAxis::Vertical, steps)
                        .await
                }
                InputRelayEvent::Key { keycode, pressed } => {
                    injector.inject_keycode(keycode, pressed).await
                }
            }
        };
        if let Err(err) = result {
            let session_invalid = is_invalid_remote_session_error(&err);
            tracing::warn!(
                "Universal Control: input injection failed for session {} from {}: {err}",
                relay.session_id,
                relay.from_device
            );
            if session_invalid {
                self.discard_invalid_injector();
                self.disable_universal_control(Some(
                    "GNOME invalidated RemoteDesktop; click the GNOME Shell button to enable Universal Control again".to_string(),
                ))
                .await;
                return;
            }
            if let Some(incoming) = self.incoming.take() {
                self.release_pressed_input(incoming).await;
            }
            send_input_release_bounded(&self.mesh, &relay.from_device, &relay.session_id).await;
            self.sync_status().await;
        }
    }

    async fn release_session(&mut self, session_id: &str) -> bool {
        let matches = |candidate: &str| session_id.is_empty() || session_id == candidate;
        if let Some(outgoing) = self.outgoing.as_ref() {
            if matches(&outgoing.session_id) {
                let outgoing = self.outgoing.take().expect("checked above");
                let released_session = outgoing.session_id.clone();
                self.cleanup_outgoing(outgoing).await;
                tracing::info!("Universal Control: released outgoing session {released_session}");
                self.sync_status().await;
                return true;
            }
        }
        if let Some(pending) = self.pending_incoming.as_ref() {
            if matches(&pending.session_id) {
                let pending = self.pending_incoming.take().expect("checked above");
                send_input_release_bounded(&self.mesh, &pending.from_device, &pending.session_id)
                    .await;
                self.sync_status().await;
                return true;
            }
        }
        if let Some(incoming) = self.incoming.as_ref() {
            if matches(&incoming.session_id) {
                let incoming = self.incoming.take().expect("checked above");
                let peer_id = incoming.peer_id.clone();
                let session_id = incoming.session_id.clone();
                self.release_pressed_input(incoming).await;
                send_input_release_bounded(&self.mesh, &peer_id, &session_id).await;
                self.sync_status().await;
                return true;
            }
        }
        false
    }

    async fn release_pressed_input(&mut self, incoming: IncomingSession) {
        let mut keys: Vec<u32> = incoming.keys_pressed.into_iter().collect();
        keys.sort_unstable();
        let mut buttons: Vec<u32> = incoming.buttons_pressed.into_iter().collect();
        buttons.sort_unstable();
        let completed = {
            let Some(injector) = self.injector.as_mut() else {
                return;
            };
            bounded_input_release(REMOTE_INPUT_RELEASE_TIMEOUT, async {
                for keycode in keys {
                    if let Err(err) = injector.inject_keycode(keycode, false).await {
                        tracing::debug!(
                            "Universal Control: failed to release key {keycode}: {err}"
                        );
                    }
                }
                for button in buttons {
                    if let Err(err) = injector.inject_button(button, false).await {
                        tracing::debug!(
                            "Universal Control: failed to release button {button}: {err}"
                        );
                    }
                }
            })
            .await
        };
        if !completed {
            tracing::warn!(
                "Universal Control: releasing pressed input exceeded {REMOTE_INPUT_RELEASE_TIMEOUT:?}; discarding the RemoteDesktop session"
            );
            if let Some(injector) = self.injector.take() {
                self.discard_injector(injector);
            }
        }
    }
}

fn spawn_source(
    source: InputCaptureSource,
    generation: u64,
    commands_tx: mpsc::Sender<UcCommand>,
) -> SourceHandle {
    let (command_tx, mut command_rx) = mpsc::channel(8);
    tokio::spawn(async move {
        let mut source = source;
        let mut stop_reply = None;
        'worker: loop {
            tokio::select! {
                command = command_rx.recv() => {
                    if handle_source_command(&source, command, &mut stop_reply).await {
                        break 'worker;
                    }
                }
                signal = source.next_signal() => {
                    let disconnected = signal.is_none();
                    let message = match signal {
                        Some(signal) => UcCommand::SourceSignal { generation, signal },
                        None => UcCommand::SourceDisconnected { generation },
                    };
                    let send = commands_tx.send(message);
                    tokio::pin!(send);
                    loop {
                        match next_source_forward_action(&mut command_rx, send.as_mut()).await {
                            SourceForwardAction::Command(command) => {
                                if handle_source_command(&source, command, &mut stop_reply).await {
                                    break 'worker;
                                }
                            }
                            SourceForwardAction::Forwarded(sent) => {
                                if !sent || disconnected {
                                    break 'worker;
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
        source.stop().await;
        if let Some(reply) = stop_reply {
            let _ = reply.send(());
        }
    });
    SourceHandle {
        commands: command_tx,
    }
}

enum SourceForwardAction {
    Command(Option<SourceCommand>),
    Forwarded(bool),
}

async fn next_source_forward_action<F>(
    commands: &mut mpsc::Receiver<SourceCommand>,
    mut send: Pin<&mut F>,
) -> SourceForwardAction
where
    F: Future<Output = Result<(), mpsc::error::SendError<UcCommand>>>,
{
    tokio::select! {
        biased;
        command = commands.recv() => SourceForwardAction::Command(command),
        result = &mut send => SourceForwardAction::Forwarded(result.is_ok()),
    }
}

async fn handle_source_command(
    source: &InputCaptureSource,
    command: Option<SourceCommand>,
    stop_reply: &mut Option<oneshot::Sender<()>>,
) -> bool {
    match command {
        Some(SourceCommand::Release {
            activation_id,
            cursor_position,
            reply,
        }) => {
            let result = source.release(activation_id, cursor_position).await;
            if let Err(err) = &result {
                tracing::warn!("Universal Control: portal release failed: {err}");
            }
            let _ = reply.send(result);
            false
        }
        Some(SourceCommand::Stop { reply }) => {
            *stop_reply = Some(reply);
            true
        }
        None => true,
    }
}

fn capture_input_to_relay(input: CaptureInput) -> Option<InputRelayEvent> {
    match input {
        CaptureInput::PointerMotion { dx, dy } => {
            if !dx.is_finite() || !dy.is_finite() {
                return None;
            }
            if dx == 0.0 && dy == 0.0 {
                return None;
            }
            let dx = dx.clamp(-20_000.0, 20_000.0);
            let dy = dy.clamp(-20_000.0, 20_000.0);
            if dx == 0.0 && dy == 0.0 {
                return None;
            }
            Some(InputRelayEvent::Motion { dx, dy })
        }
        CaptureInput::Button { button, pressed } => {
            Some(InputRelayEvent::Button { button, pressed })
        }
        CaptureInput::Axis { vertical, steps } => {
            if steps == 0 {
                return None;
            }
            Some(InputRelayEvent::Axis {
                axis: if vertical {
                    PointerAxis::Vertical
                } else {
                    PointerAxis::Horizontal
                },
                steps: steps.clamp(-64, 64),
            })
        }
        CaptureInput::Key { keycode, pressed } => Some(InputRelayEvent::Key { keycode, pressed }),
    }
}

fn is_local_release_shortcut(input: &CaptureInput, pressed_keys: &mut HashSet<u32>) -> bool {
    let CaptureInput::Key { keycode, pressed } = input else {
        return false;
    };
    if *pressed {
        pressed_keys.insert(*keycode);
    } else {
        pressed_keys.remove(keycode);
    }
    *pressed
        && *keycode == KEY_LEFT_ARROW
        && (pressed_keys.contains(&KEY_LEFT_META) || pressed_keys.contains(&KEY_RIGHT_META))
        && (pressed_keys.contains(&KEY_LEFT_ALT) || pressed_keys.contains(&KEY_RIGHT_ALT))
}

fn handoff_timeout_expired(
    outgoing: Option<&OutgoingSession>,
    session_id: &str,
    phase: HandoffTimeoutPhase,
) -> bool {
    outgoing.is_some_and(|outgoing| {
        outgoing.session_id == session_id
            && match phase {
                HandoffTimeoutPhase::Acceptance => !outgoing.accepted,
                HandoffTimeoutPhase::FirstInput => outgoing.accepted && !outgoing.first_input_seen,
            }
    })
}

fn is_return_edge(
    incoming_peer_id: Option<&str>,
    edges: &HashMap<String, String>,
    edge: &str,
) -> bool {
    incoming_peer_id.is_some_and(|peer_id| {
        edges
            .get(peer_id)
            .is_some_and(|assigned_edge| assigned_edge == edge)
    })
}

fn release_cursor_position(
    cursor_position: Option<(f32, f32)>,
    edge: Option<&str>,
) -> Option<(f64, f64)> {
    let (x, y) = cursor_position?;
    let (x, y) = (f64::from(x), f64::from(y));
    Some(match edge {
        Some("left") => (x + 1.0, y),
        Some("right") => (x - 1.0, y),
        Some("top") => (x, y + 1.0),
        Some("bottom") => (x, y - 1.0),
        _ => (x, y),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        HandoffTimeoutPhase, LOCAL_RELEASE_TIMEOUT, OutgoingSession, REMOTE_INPUT_RELEASE_TIMEOUT,
        SOURCE_STOP_TIMEOUT, SourceCommand, SourceForwardAction, SourceHandle, UcCommand,
        assigned_edges_for, assigned_peer_disconnected, bounded_input_release,
        capture_input_to_relay, cleanup_disconnected_outgoing, disable_detail,
        handoff_timeout_expired, is_invalid_remote_session_error, is_local_release_shortcut,
        is_return_edge, next_source_forward_action, release_cursor_position,
        should_retry_unavailable,
    };
    use bridgeway_media::{CaptureInput, CaptureSignal, MediaError};
    use bridgeway_net::InputRelayEvent;
    use bridgeway_proto::PointerAxis;
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;
    use tokio::sync::{mpsc, oneshot};
    use tokio::time::timeout;

    #[test]
    fn recognizes_revoked_remote_desktop_sessions_for_recovery() {
        assert!(is_invalid_remote_session_error(
            &MediaError::InputUnavailable(
                "Portal request failed: org.freedesktop.DBus.Error.AccessDenied: Invalid session"
                    .to_string()
            )
        ));
        assert!(!is_invalid_remote_session_error(
            &MediaError::InputUnavailable("invalid pointer button code".to_string())
        ));
    }

    #[test]
    fn disable_status_preserves_reason_and_cleanup_failure() {
        let detail = disable_detail(
            Some("peer disconnected"),
            Some("capture shutdown failed: portal timed out"),
        )
        .unwrap();

        assert!(detail.contains("peer disconnected"));
        assert!(detail.contains("capture shutdown failed: portal timed out"));
    }

    #[test]
    fn disabled_universal_control_does_not_retry_or_clear_unavailable_reason() {
        assert!(!should_retry_unavailable(false, true, true));
        assert!(should_retry_unavailable(true, true, true));
        assert!(!should_retry_unavailable(true, false, true));
        assert!(!should_retry_unavailable(true, true, false));
    }

    #[tokio::test]
    async fn remote_input_release_is_bounded() {
        let completed = bounded_input_release(
            REMOTE_INPUT_RELEASE_TIMEOUT.min(Duration::from_millis(5)),
            std::future::pending(),
        )
        .await;

        assert!(!completed);
    }

    #[test]
    fn assigned_peer_disconnect_requires_explicit_reactivation() {
        let assignments = HashMap::from([
            ("assigned".to_string(), "right".to_string()),
            ("unassigned".to_string(), "none".to_string()),
        ]);
        let previously_online = HashSet::from(["assigned".to_string(), "unassigned".to_string()]);
        let online = HashSet::from(["unassigned".to_string()]);

        assert!(assigned_peer_disconnected(
            &assignments,
            &previously_online,
            &online
        ));
        assert!(!assigned_peer_disconnected(
            &assignments,
            &HashSet::from(["unassigned".to_string()]),
            &HashSet::new()
        ));
    }

    #[test]
    fn maps_capture_input_to_relay_events() {
        assert!(matches!(
            capture_input_to_relay(CaptureInput::PointerMotion { dx: 1.5, dy: -2.0 }),
            Some(InputRelayEvent::Motion { dx, dy }) if dx == 1.5 && dy == -2.0
        ));
        assert!(capture_input_to_relay(CaptureInput::PointerMotion { dx: 0.0, dy: 0.0 }).is_none());
        assert!(
            capture_input_to_relay(CaptureInput::PointerMotion {
                dx: f32::NAN,
                dy: 1.0
            })
            .is_none()
        );
        assert!(matches!(
            capture_input_to_relay(CaptureInput::Axis {
                vertical: false,
                steps: 2
            }),
            Some(InputRelayEvent::Axis {
                axis: PointerAxis::Horizontal,
                steps: 2
            })
        ));
        assert!(
            capture_input_to_relay(CaptureInput::Axis {
                vertical: true,
                steps: 0
            })
            .is_none()
        );
        assert!(matches!(
            capture_input_to_relay(CaptureInput::Key {
                keycode: 30,
                pressed: true
            }),
            Some(InputRelayEvent::Key {
                keycode: 30,
                pressed: true
            })
        ));
    }

    #[test]
    fn bounds_relay_motion_and_scroll_without_losing_direction() {
        assert_eq!(
            capture_input_to_relay(CaptureInput::PointerMotion {
                dx: -21_000.0,
                dy: 21_000.0
            }),
            Some(InputRelayEvent::Motion {
                dx: -20_000.0,
                dy: 20_000.0
            })
        );
        assert_eq!(
            capture_input_to_relay(CaptureInput::Axis {
                vertical: true,
                steps: i32::MIN
            }),
            Some(InputRelayEvent::Axis {
                axis: PointerAxis::Vertical,
                steps: -64
            })
        );
        assert_eq!(
            capture_input_to_relay(CaptureInput::Button {
                button: 0x110,
                pressed: false
            }),
            Some(InputRelayEvent::Button {
                button: 0x110,
                pressed: false
            })
        );
    }

    #[test]
    fn releasing_a_modifier_disarms_the_local_release_shortcut() {
        let mut pressed_keys = std::collections::HashSet::new();
        // Linux input keycodes: Meta, Alt, left arrow.
        for (keycode, pressed, releases_session) in [
            (125, true, false),
            (56, true, false),
            (56, false, false),
            (105, true, false),
            (105, false, false),
            (56, true, false),
            (105, true, true),
        ] {
            assert_eq!(
                is_local_release_shortcut(
                    &CaptureInput::Key { keycode, pressed },
                    &mut pressed_keys,
                ),
                releases_session,
                "keycode {keycode}, pressed {pressed}"
            );
        }
    }

    #[test]
    fn nudges_release_cursor_inside_the_screen() {
        assert_eq!(
            release_cursor_position(Some((100.0, 50.0)), Some("right")),
            Some((99.0, 50.0))
        );
        assert_eq!(
            release_cursor_position(Some((0.0, 50.0)), Some("left")),
            Some((1.0, 50.0))
        );
        assert_eq!(release_cursor_position(None, Some("left")), None);
    }

    #[test]
    fn local_release_shortcut_requires_meta_alt_and_left_arrow() {
        let mut pressed_keys = std::collections::HashSet::new();
        assert!(!is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 125,
                pressed: true
            },
            &mut pressed_keys
        ));
        assert!(!is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 56,
                pressed: true
            },
            &mut pressed_keys
        ));
        assert!(is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 105,
                pressed: true
            },
            &mut pressed_keys
        ));
        assert!(!is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 105,
                pressed: false
            },
            &mut pressed_keys
        ));
    }

    #[test]
    fn local_release_shortcut_accepts_right_side_modifiers() {
        let mut pressed_keys = std::collections::HashSet::new();
        is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 126,
                pressed: true,
            },
            &mut pressed_keys,
        );
        is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 100,
                pressed: true,
            },
            &mut pressed_keys,
        );
        assert!(is_local_release_shortcut(
            &CaptureInput::Key {
                keycode: 105,
                pressed: true
            },
            &mut pressed_keys
        ));
    }

    #[test]
    fn return_requires_the_incoming_peer_to_own_the_crossed_edge() {
        let edges = std::collections::HashMap::from([
            ("pc-a".to_string(), "left".to_string()),
            ("pc-c".to_string(), "right".to_string()),
        ]);

        assert!(is_return_edge(Some("pc-a"), &edges, "left"));
        assert!(!is_return_edge(Some("pc-c"), &edges, "left"));
        assert!(!is_return_edge(Some("pc-a"), &edges, "right"));
        assert!(!is_return_edge(None, &edges, "left"));
    }

    #[test]
    fn handoff_timeouts_only_release_the_matching_stalled_phase() {
        let mut outgoing = OutgoingSession {
            session_id: "session-1".to_string(),
            peer_id: "peer-1".to_string(),
            edge: "right".to_string(),
            activation_id: Some(1),
            release_cursor: Some((99.0, 50.0)),
            accepted: false,
            first_input_seen: false,
        };

        assert!(handoff_timeout_expired(
            Some(&outgoing),
            "session-1",
            HandoffTimeoutPhase::Acceptance
        ));
        assert!(!handoff_timeout_expired(
            Some(&outgoing),
            "session-1",
            HandoffTimeoutPhase::FirstInput
        ));
        assert!(!handoff_timeout_expired(
            Some(&outgoing),
            "stale-session",
            HandoffTimeoutPhase::Acceptance
        ));

        outgoing.accepted = true;
        assert!(!handoff_timeout_expired(
            Some(&outgoing),
            "session-1",
            HandoffTimeoutPhase::Acceptance
        ));
        assert!(handoff_timeout_expired(
            Some(&outgoing),
            "session-1",
            HandoffTimeoutPhase::FirstInput
        ));

        outgoing.first_input_seen = true;
        assert!(!handoff_timeout_expired(
            Some(&outgoing),
            "session-1",
            HandoffTimeoutPhase::FirstInput
        ));
    }

    #[tokio::test]
    async fn disconnect_releases_local_capture_before_remote_cleanup_for_pending_and_active() {
        for accepted in [false, true] {
            let outgoing = OutgoingSession {
                session_id: format!("session-{accepted}"),
                peer_id: "peer".to_string(),
                edge: "right".to_string(),
                activation_id: Some(1),
                release_cursor: Some((99.0, 50.0)),
                accepted,
                first_input_seen: false,
            };
            let (events_tx, mut events_rx) = mpsc::channel(2);
            let local_tx = events_tx.clone();
            let remote_tx = events_tx.clone();
            let local_release = async move {
                local_tx.send("local").await.unwrap();
                Ok::<(), String>(())
            };
            let remote_release = async move {
                remote_tx.send("remote").await.unwrap();
            };

            assert!(
                cleanup_disconnected_outgoing(
                    &outgoing,
                    local_release,
                    remote_release,
                    Duration::from_millis(50),
                )
                .await
            );
            assert_eq!(events_rx.recv().await, Some("local"));
            assert_eq!(events_rx.recv().await, Some("remote"));
        }
    }

    #[tokio::test]
    async fn blocked_local_release_is_bounded_and_still_attempts_peer_cleanup() {
        let outgoing = OutgoingSession {
            session_id: "session-pending".to_string(),
            peer_id: "peer".to_string(),
            edge: "right".to_string(),
            activation_id: Some(1),
            release_cursor: Some((99.0, 50.0)),
            accepted: false,
            first_input_seen: false,
        };
        let local_release = std::future::pending::<Result<(), String>>();
        let (remote_tx, mut remote_rx) = mpsc::channel(1);
        let remote_release = async move {
            remote_tx.send("attempted").await.unwrap();
        };

        assert!(
            !timeout(
                Duration::from_millis(100),
                cleanup_disconnected_outgoing(
                    &outgoing,
                    local_release,
                    remote_release,
                    Duration::from_millis(20),
                )
            )
            .await
            .expect("blocked local release was not bounded")
        );
        assert_eq!(remote_rx.recv().await, Some("attempted"));
    }

    #[tokio::test]
    async fn source_release_forwards_capture_coordinates_and_propagates_worker_error() {
        let (commands, mut receiver) = mpsc::channel(1);
        let source = SourceHandle { commands };
        let portal_error = "portal refused to release activation";
        let worker = async {
            let Some(SourceCommand::Release {
                activation_id,
                cursor_position,
                reply,
            }) = timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
            else {
                panic!("expected a release command");
            };
            assert_eq!(activation_id, Some(42));
            assert_eq!(cursor_position, Some((99.0, 50.0)));
            reply
                .send(Err(MediaError::InputUnavailable(portal_error.to_string())))
                .unwrap();
        };

        let (result, ()) = tokio::join!(source.release(Some(42), Some((99.0, 50.0))), worker);
        assert!(
            matches!(result, Err(MediaError::InputUnavailable(detail)) if detail == portal_error)
        );
    }

    #[tokio::test]
    async fn source_release_times_out_when_the_worker_queue_is_full() {
        let (commands, mut receiver) = mpsc::channel(1);
        let (reply, _stop_ack) = oneshot::channel();
        assert!(commands.try_send(SourceCommand::Stop { reply }).is_ok());
        let source = SourceHandle { commands };

        let result = timeout(
            LOCAL_RELEASE_TIMEOUT + Duration::from_secs(1),
            source.release(None, None),
        )
        .await
        .expect("release waited indefinitely for room in the command queue");
        assert!(
            matches!(result, Err(MediaError::InputUnavailable(detail)) if detail.contains("release did not complete"))
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(SourceCommand::Stop { .. })
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn source_stop_times_out_when_the_worker_keeps_the_acknowledgment() {
        let (commands, mut receiver) = mpsc::channel(1);
        let source = SourceHandle { commands };
        let stop = timeout(SOURCE_STOP_TIMEOUT + Duration::from_secs(1), source.stop());
        let receive_stop = timeout(Duration::from_secs(1), receiver.recv());
        tokio::pin!(stop, receive_stop);
        // Keep the reply sender alive so this exercises the timeout rather
        // than the handler for a dropped reply channel.
        let reply = tokio::select! {
            _ = &mut stop => panic!("stop completed before the worker received it"),
            command = &mut receive_stop => match command.unwrap() {
                Some(SourceCommand::Stop { reply }) => reply,
                _ => panic!("expected a stop command"),
            },
        };

        let result = stop.await.expect("stop waited indefinitely for the worker");
        assert!(
            matches!(result, Err(MediaError::InputUnavailable(detail)) if detail.contains("shutdown did not complete"))
        );
        assert!(
            reply.send(()).is_err(),
            "timed-out stop must discard its reply receiver"
        );
    }

    #[test]
    fn persisted_capture_edge_is_available_after_explicit_reactivation() {
        let saved_edges = HashMap::from([("peer".to_string(), "right".to_string())]);
        assert!(assigned_edges_for(&saved_edges, &HashSet::new()).is_empty());
        assert_eq!(
            assigned_edges_for(&saved_edges, &HashSet::from(["peer".to_string()])),
            vec!["right".to_string()]
        );
        assert_eq!(saved_edges.get("peer").map(String::as_str), Some("right"));
    }

    #[tokio::test]
    async fn blocked_source_signal_forwarding_services_release_and_stop_in_order() {
        let (commands_tx, mut commands_rx) = mpsc::channel(1);
        assert!(commands_tx.try_send(UcCommand::PeersChanged).is_ok());
        let (release_reply, release_result) = oneshot::channel();
        let (source_commands_tx, mut source_commands_rx) = mpsc::channel(1);
        assert!(
            source_commands_tx
                .send(SourceCommand::Release {
                    activation_id: Some(1),
                    cursor_position: Some((20.0, 30.0)),
                    reply: release_reply,
                })
                .await
                .is_ok()
        );

        let button_press = CaptureSignal::Input(CaptureInput::Button {
            button: 1,
            pressed: true,
        });
        let send = commands_tx.send(UcCommand::SourceSignal {
            generation: 1,
            signal: button_press.clone(),
        });
        tokio::pin!(send);
        match next_source_forward_action(&mut source_commands_rx, send.as_mut()).await {
            SourceForwardAction::Command(Some(SourceCommand::Release { reply, .. })) => {
                let _ = reply.send(Ok(()));
            }
            _ => panic!("release was not serviceable during blocked signal forwarding"),
        }
        assert!(release_result.await.unwrap().is_ok());
        assert!(matches!(
            commands_rx.recv().await,
            Some(UcCommand::PeersChanged)
        ));
        assert!(matches!(
            next_source_forward_action(&mut source_commands_rx, send.as_mut()).await,
            SourceForwardAction::Forwarded(true)
        ));
        assert!(matches!(
            commands_rx.recv().await,
            Some(UcCommand::SourceSignal {
                signal: CaptureSignal::Input(CaptureInput::Button { pressed: true, .. }),
                ..
            })
        ));

        for signal in [
            CaptureSignal::Input(CaptureInput::Button {
                button: 1,
                pressed: false,
            }),
            CaptureSignal::Input(CaptureInput::Key {
                keycode: 30,
                pressed: true,
            }),
            CaptureSignal::Input(CaptureInput::Key {
                keycode: 30,
                pressed: false,
            }),
        ] {
            let send = commands_tx.send(UcCommand::SourceSignal {
                generation: 1,
                signal: signal.clone(),
            });
            tokio::pin!(send);
            assert!(matches!(
                next_source_forward_action(&mut source_commands_rx, send.as_mut()).await,
                SourceForwardAction::Forwarded(true)
            ));
            assert!(matches!(
                commands_rx.recv().await,
                Some(UcCommand::SourceSignal { signal: forwarded, .. }) if forwarded == signal
            ));
        }

        assert!(commands_tx.try_send(UcCommand::PeersChanged).is_ok());
        let (stop_reply, stopped) = oneshot::channel();
        assert!(
            source_commands_tx
                .send(SourceCommand::Stop { reply: stop_reply })
                .await
                .is_ok()
        );
        let send = commands_tx.send(UcCommand::SourceDisconnected { generation: 1 });
        tokio::pin!(send);
        match next_source_forward_action(&mut source_commands_rx, send.as_mut()).await {
            SourceForwardAction::Command(Some(SourceCommand::Stop { reply })) => {
                let _ = reply.send(());
            }
            _ => panic!("stop was not serviceable during blocked disconnect forwarding"),
        }
        assert!(stopped.await.is_ok());
    }
}

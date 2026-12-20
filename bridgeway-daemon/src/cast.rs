use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bridgeway_media::{
    CaptureCrop, CaptureInfo, CaptureSession, InputCapabilities, MediaError, RemoteInputSession,
};
use bridgeway_net::{
    IncomingCastAnswer, IncomingCastInputEvent, IncomingCastOffer, IncomingCastStop,
    IncomingMediaChunk, IncomingMediaStreamEnded, Mesh, NetError,
};
use bridgeway_proto::{CastKind, InputEventType};
use bridgeway_viewer::{ViewerMessage, WindowOffer};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, watch};

use crate::{INTERFACE, OBJECT_PATH};

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, thiserror::Error)]
pub enum CastError {
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    Network(#[from] NetError),
    #[error("cast session {0} is unknown")]
    UnknownSession(String),
    #[error("cast peer is not online: {0}")]
    PeerOffline(String),
    #[error("cast session is not an incoming offer awaiting a decision: {0}")]
    InvalidDecision(String),
    #[error("receiver viewer could not start: {0}")]
    Viewer(#[from] std::io::Error),
    #[error("receiver viewer did not become ready: {0}")]
    ViewerStartup(String),
}

#[derive(Clone)]
pub struct CastManager {
    inner: Arc<CastManagerInner>,
}

struct CastManagerInner {
    mesh: Arc<Mesh>,
    bus: std::sync::OnceLock<zbus::Connection>,
    sessions: Mutex<HashMap<String, ManagedSession>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CastRole {
    Source,
    Receiver,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CastState {
    Pending,
    Accepting,
    Rejecting,
    Active,
}

struct ManagedSession {
    peer_id: String,
    role: CastRole,
    state: CastState,
    cancel_tx: watch::Sender<bool>,
    capture: Option<Arc<Mutex<Option<CaptureSession>>>>,
    capture_info: Option<CaptureInfo>,
    input: Option<Arc<Mutex<Option<RemoteInputSession>>>>,
    incoming_offer: Option<WindowOffer>,
    viewer: Option<ViewerProcess>,
}

struct ViewerProcess {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
}

fn can_decide(role: CastRole, state: CastState) -> bool {
    role == CastRole::Receiver && state == CastState::Pending
}

impl CastManager {
    pub fn new(mesh: Arc<Mesh>) -> Self {
        Self {
            inner: Arc::new(CastManagerInner {
                mesh,
                bus: std::sync::OnceLock::new(),
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn set_bus_connection(&self, bus: zbus::Connection) {
        if self.inner.bus.set(bus).is_err() {
            tracing::warn!("cast manager D-Bus connection was already initialized");
        }
    }

    pub async fn start_window_cast(
        &self,
        device_id: &str,
        window_title: String,
    ) -> Result<String, CastError> {
        self.start_window_cast_inner(device_id, window_title, None, None)
            .await
    }

    pub async fn start_window_cast_with_dimensions(
        &self,
        device_id: &str,
        window_title: String,
        dimensions: (u32, u32),
    ) -> Result<String, CastError> {
        self.start_window_cast_inner(device_id, window_title, Some(dimensions), None)
            .await
    }

    pub async fn start_window_cast_with_crop(
        &self,
        device_id: &str,
        window_title: String,
        dimensions: (u32, u32),
        crop: CaptureCrop,
    ) -> Result<String, CastError> {
        self.start_window_cast_inner(device_id, window_title, Some(dimensions), Some(crop))
            .await
    }

    async fn start_window_cast_inner(
        &self,
        device_id: &str,
        window_title: String,
        dimensions: Option<(u32, u32)>,
        crop: Option<CaptureCrop>,
    ) -> Result<String, CastError> {
        self.ensure_peer_online(device_id).await?;
        let capture = match (dimensions, crop) {
            (Some(dimensions), Some(crop)) => {
                CaptureSession::start_with_crop(window_title.clone(), dimensions, crop).await?
            }
            (Some(dimensions), None) => {
                CaptureSession::start_with_dimensions(window_title.clone(), dimensions).await?
            }
            (None, _) => CaptureSession::start(window_title.clone()).await?,
        };
        self.start_capture_cast(device_id, capture, CastKind::Window)
            .await
    }

    async fn ensure_peer_online(&self, device_id: &str) -> Result<(), CastError> {
        if self
            .inner
            .mesh
            .peers()
            .await
            .iter()
            .any(|peer| peer.device_id == device_id && peer.online)
        {
            Ok(())
        } else {
            Err(CastError::PeerOffline(device_id.to_string()))
        }
    }

    async fn start_capture_cast(
        &self,
        device_id: &str,
        capture: CaptureSession,
        kind: CastKind,
    ) -> Result<String, CastError> {
        let info = capture.info().clone();
        let session_id = new_session_id();
        let capture = Arc::new(Mutex::new(Some(capture)));
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        self.inner.sessions.lock().await.insert(
            session_id.clone(),
            ManagedSession {
                peer_id: device_id.to_string(),
                role: CastRole::Source,
                state: CastState::Pending,
                cancel_tx,
                capture: Some(capture),
                capture_info: Some(info.clone()),
                input: Some(Arc::new(Mutex::new(None))),
                incoming_offer: None,
                viewer: None,
            },
        );

        if let Err(err) = self
            .inner
            .mesh
            .offer_cast(
                device_id,
                session_id.clone(),
                kind,
                info.window_title,
                info.width,
                info.height,
                info.codec,
            )
            .await
        {
            self.remove_local_session(&session_id).await;
            return Err(err.into());
        }
        Ok(session_id)
    }

    pub async fn stop_session(&self, session_id: &str) -> Result<(), CastError> {
        let peer_id = self
            .inner
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|session| session.peer_id.clone())
            .ok_or_else(|| CastError::UnknownSession(session_id.to_string()))?;
        let result = self
            .inner
            .mesh
            .stop_cast(&peer_id, session_id)
            .await
            .map_err(CastError::from);
        self.remove_local_session(session_id).await;
        self.emit_session_changed(session_id, &peer_id, "stopped")
            .await;
        result
    }

    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self
            .inner
            .sessions
            .lock()
            .await
            .iter()
            .map(|(session_id, session)| (session_id.clone(), session.peer_id.clone()))
            .collect();
        for (session_id, peer_id) in sessions {
            if let Err(err) = self.inner.mesh.stop_cast(&peer_id, &session_id).await {
                tracing::debug!("stopping cast {session_id} during shutdown: {err}");
            }
            self.remove_local_session(&session_id).await;
            self.emit_session_changed(&session_id, &peer_id, "stopped")
                .await;
        }
    }

    pub async fn pending_offers(&self) -> Vec<(String, String, String, u32, u32)> {
        let sessions = self.inner.sessions.lock().await;
        let mut offers = sessions
            .iter()
            .filter_map(|(session_id, session)| {
                let offer = session.incoming_offer.as_ref()?;
                (session.role == CastRole::Receiver && session.state == CastState::Pending).then(
                    || {
                        (
                            session_id.clone(),
                            offer.from_device.clone(),
                            offer.title.clone(),
                            offer.width,
                            offer.height,
                        )
                    },
                )
            })
            .collect::<Vec<_>>();
        offers.sort_by(|left, right| left.0.cmp(&right.0));
        offers
    }

    pub async fn accept_incoming_cast(&self, session_id: &str) -> Result<(), CastError> {
        let (peer_id, offer) = {
            let mut sessions = self.inner.sessions.lock().await;
            let session = sessions
                .get_mut(session_id)
                .ok_or_else(|| CastError::UnknownSession(session_id.to_string()))?;
            if !can_decide(session.role, session.state) {
                return Err(CastError::InvalidDecision(session_id.to_string()));
            }
            let offer = session
                .incoming_offer
                .clone()
                .ok_or_else(|| CastError::InvalidDecision(session_id.to_string()))?;
            session.state = CastState::Accepting;
            (session.peer_id.clone(), offer)
        };

        let (child, stdin, lines) = match start_viewer(&offer).await {
            Ok(process) => process,
            Err(err) => {
                let _ = self
                    .inner
                    .mesh
                    .answer_cast(&peer_id, session_id, false)
                    .await;
                self.remove_local_session(session_id).await;
                self.emit_session_changed(session_id, &peer_id, "rejected")
                    .await;
                return Err(err.into());
            }
        };
        let mut child = Some(child);
        let inserted = {
            let mut sessions = self.inner.sessions.lock().await;
            if let Some(session) = sessions.get_mut(session_id)
                && session.peer_id == peer_id
                && session.role == CastRole::Receiver
                && session.state == CastState::Accepting
            {
                session.state = CastState::Active;
                session.incoming_offer = None;
                session.viewer = Some(ViewerProcess {
                    child: child.take().expect("viewer child is only consumed once"),
                    stdin: Arc::new(Mutex::new(stdin)),
                });
                true
            } else {
                false
            }
        };
        if !inserted {
            if let Some(mut child) = child {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            return Err(CastError::InvalidDecision(session_id.to_string()));
        }

        if let Err(err) = self
            .inner
            .mesh
            .answer_cast(&peer_id, session_id, true)
            .await
        {
            self.remove_local_session(session_id).await;
            self.emit_session_changed(session_id, &peer_id, "stopped")
                .await;
            return Err(err.into());
        }

        self.spawn_viewer_control(peer_id.clone(), session_id.to_string(), lines);
        if let Some(bus) = self.inner.bus.get() {
            if let Err(err) = bus
                .emit_signal(
                    None::<&str>,
                    OBJECT_PATH,
                    INTERFACE,
                    "IncomingCastStarted",
                    &(session_id, &peer_id, &offer.title, "window"),
                )
                .await
            {
                tracing::warn!("failed to emit IncomingCastStarted: {err}");
            }
        }
        self.emit_session_changed(session_id, &peer_id, "active")
            .await;
        Ok(())
    }

    pub async fn reject_incoming_cast(&self, session_id: &str) -> Result<(), CastError> {
        let peer_id = {
            let mut sessions = self.inner.sessions.lock().await;
            let session = sessions
                .get_mut(session_id)
                .ok_or_else(|| CastError::UnknownSession(session_id.to_string()))?;
            if !can_decide(session.role, session.state) {
                return Err(CastError::InvalidDecision(session_id.to_string()));
            }
            session.state = CastState::Rejecting;
            session.peer_id.clone()
        };
        let result = self
            .inner
            .mesh
            .answer_cast(&peer_id, session_id, false)
            .await
            .map_err(CastError::from);
        self.remove_local_session(session_id).await;
        self.emit_session_changed(session_id, &peer_id, "rejected")
            .await;
        result
    }

    fn spawn_viewer_control(
        &self,
        peer_id: String,
        session_id: String,
        mut lines: Lines<BufReader<ChildStdout>>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                match lines.next_line().await {
                    Ok(Some(action)) => match serde_json::from_str::<ViewerMessage>(&action) {
                        Ok(ViewerMessage::Input {
                            event_type,
                            x_norm,
                            y_norm,
                            button_or_key,
                            state,
                        }) => {
                            manager
                                .handle_viewer_input(
                                    &peer_id,
                                    &session_id,
                                    event_type,
                                    x_norm,
                                    y_norm,
                                    button_or_key,
                                    state,
                                )
                                .await;
                        }
                        Ok(message) => {
                            manager
                                .handle_viewer_action(&peer_id, &session_id, message)
                                .await;
                        }
                        Err(err) => {
                            tracing::warn!("invalid viewer message for cast {session_id}: {err}")
                        }
                    },
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!("reading viewer events for {session_id} failed: {err}");
                        break;
                    }
                }
            }
            manager.handle_viewer_exit(&peer_id, &session_id).await;
        });
    }

    async fn emit_incoming_cast_offered(&self, offer: &WindowOffer) {
        let Some(bus) = self.inner.bus.get() else {
            tracing::warn!("cannot emit IncomingCastOffered before D-Bus startup");
            return;
        };
        if let Err(err) = bus
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                INTERFACE,
                "IncomingCastOffered",
                &(
                    &offer.session_id,
                    &offer.from_device,
                    &offer.title,
                    offer.width,
                    offer.height,
                ),
            )
            .await
        {
            tracing::warn!("failed to emit IncomingCastOffered: {err}");
        }
    }

    pub async fn handle_incoming_offer(&self, offer: IncomingCastOffer) {
        if offer.kind != CastKind::Window {
            tracing::warn!(
                "rejecting unsupported cast kind for session {}",
                offer.session_id
            );
            let _ = self
                .inner
                .mesh
                .answer_cast(&offer.from_device, &offer.session_id, false)
                .await;
            return;
        }
        let window = match WindowOffer::new(
            offer.from_device.clone(),
            offer.session_id.clone(),
            offer.title.clone(),
            offer.width,
            offer.height,
        ) {
            Ok(window) => window,
            Err(_) => {
                tracing::warn!(
                    "rejecting unsupported or invalid cast offer {}",
                    offer.session_id
                );
                let _ = self
                    .inner
                    .mesh
                    .answer_cast(&offer.from_device, &offer.session_id, false)
                    .await;
                return;
            }
        };

        if self
            .inner
            .sessions
            .lock()
            .await
            .contains_key(&offer.session_id)
        {
            tracing::warn!(
                "rejecting duplicate local cast session {}",
                offer.session_id
            );
            let _ = self
                .inner
                .mesh
                .answer_cast(&offer.from_device, &offer.session_id, false)
                .await;
            return;
        }

        let (cancel_tx, _cancel_rx) = watch::channel(false);
        self.inner.sessions.lock().await.insert(
            offer.session_id.clone(),
            ManagedSession {
                peer_id: offer.from_device.clone(),
                role: CastRole::Receiver,
                state: CastState::Pending,
                cancel_tx,
                capture: None,
                capture_info: None,
                input: None,
                incoming_offer: Some(window.clone()),
                viewer: None,
            },
        );
        self.emit_incoming_cast_offered(&window).await;
    }

    pub async fn handle_cast_answer(&self, answer: IncomingCastAnswer) {
        let (capture, input, capture_info) = {
            let mut sessions = self.inner.sessions.lock().await;
            let Some(session) = sessions.get_mut(&answer.session_id) else {
                return;
            };
            if session.peer_id != answer.from_device
                || session.role != CastRole::Source
                || session.state != CastState::Pending
            {
                return;
            }
            if answer.accepted {
                session.state = CastState::Active;
                (
                    session.capture.clone(),
                    session.input.clone(),
                    session.capture_info.clone(),
                )
            } else {
                (None, None, None)
            }
        };
        if !answer.accepted {
            self.remove_local_session(&answer.session_id).await;
            self.emit_session_changed(&answer.session_id, &answer.from_device, "stopped")
                .await;
            return;
        }
        let Some(capture) = capture else {
            return;
        };
        let manager = self.clone();
        let peer_id = answer.from_device.clone();
        let session_id = answer.session_id.clone();
        let task_peer_id = peer_id.clone();
        let task_session_id = session_id.clone();
        let mesh = self.inner.mesh.clone();
        let cancel_rx = {
            let sessions = self.inner.sessions.lock().await;
            let Some(session) = sessions.get(&session_id) else {
                return;
            };
            session.cancel_tx.subscribe()
        };
        tokio::spawn(async move {
            let outcome = stream_capture(
                mesh,
                task_peer_id,
                task_session_id.clone(),
                capture,
                cancel_rx,
            )
            .await;
            if let Err(err) = outcome {
                tracing::warn!("cast {task_session_id} media stream failed: {err}");
                let _ = manager.stop_session(&task_session_id).await;
            }
        });
        if let (Some(input), Some(info)) = (input, capture_info) {
            let manager = self.clone();
            let session_id = session_id.clone();
            let peer_id = peer_id.clone();
            tokio::spawn(async move {
                match RemoteInputSession::start(info.pipewire_node_id).await {
                    Ok(remote_input) => {
                        let capabilities = remote_input.capabilities();
                        let active = {
                            let sessions = manager.inner.sessions.lock().await;
                            sessions.get(&session_id).is_some_and(|session| {
                                session.peer_id == peer_id
                                    && session.role == CastRole::Source
                                    && session.state == CastState::Active
                            })
                        };
                        if active {
                            *input.lock().await = Some(remote_input);
                            manager
                                .emit_input_status(
                                    &session_id,
                                    &peer_id,
                                    capabilities,
                                    capabilities.detail(),
                                )
                                .await;
                        } else {
                            let _ = remote_input.stop().await;
                        }
                    }
                    Err(err) => {
                        tracing::warn!("cast {session_id} input permission unavailable: {err}");
                        manager
                            .emit_input_status(
                                &session_id,
                                &peer_id,
                                InputCapabilities {
                                    keyboard: false,
                                    pointer: false,
                                },
                                err.to_string(),
                            )
                            .await;
                    }
                }
            });
        }
        self.emit_session_changed(&session_id, &peer_id, "active")
            .await;
    }

    pub async fn handle_peer_stop(&self, stopped: IncomingCastStop) {
        if self
            .inner
            .sessions
            .lock()
            .await
            .get(&stopped.session_id)
            .is_some_and(|session| session.peer_id == stopped.from_device)
        {
            self.remove_local_session(&stopped.session_id).await;
            self.emit_session_changed(&stopped.session_id, &stopped.from_device, "stopped")
                .await;
        }
    }

    pub async fn handle_media_chunk(&self, chunk: IncomingMediaChunk) {
        let stdin = {
            let sessions = self.inner.sessions.lock().await;
            sessions.get(&chunk.session_id).and_then(|session| {
                (session.peer_id == chunk.from_device
                    && session.role == CastRole::Receiver
                    && session.state == CastState::Active)
                    .then(|| session.viewer.as_ref().map(|viewer| viewer.stdin.clone()))
                    .flatten()
            })
        };
        let Some(stdin) = stdin else {
            tracing::debug!("discarding media for inactive cast {}", chunk.session_id);
            return;
        };
        if let Err(err) = stdin.lock().await.write_all(&chunk.data).await {
            tracing::warn!(
                "writing media to viewer for {} failed: {err}",
                chunk.session_id
            );
            self.handle_viewer_action(&chunk.from_device, &chunk.session_id, ViewerMessage::Stop)
                .await;
        }
    }

    pub async fn handle_media_ended(&self, ended: IncomingMediaStreamEnded) {
        let stdin = {
            let sessions = self.inner.sessions.lock().await;
            sessions.get(&ended.session_id).and_then(|session| {
                (session.peer_id == ended.from_device && session.role == CastRole::Receiver)
                    .then(|| session.viewer.as_ref().map(|viewer| viewer.stdin.clone()))
                    .flatten()
            })
        };
        if let Some(stdin) = stdin {
            let _ = stdin.lock().await.shutdown().await;
        }
    }

    pub async fn handle_input_event(&self, event: IncomingCastInputEvent) {
        let input = {
            let sessions = self.inner.sessions.lock().await;
            sessions.get(&event.session_id).and_then(|session| {
                (session.peer_id == event.from_device
                    && session.role == CastRole::Source
                    && session.state == CastState::Active)
                    .then(|| session.input.clone())
                    .flatten()
            })
        };
        let Some(input) = input else {
            tracing::debug!("discarding input for inactive cast {}", event.session_id);
            return;
        };
        let (error, failed_input) = {
            let mut input = input.lock().await;
            let Some(remote_input) = input.as_ref() else {
                tracing::debug!(
                    "input permission is unavailable for cast {}",
                    event.session_id
                );
                return;
            };
            match remote_input
                .inject(
                    event.event_type,
                    event.x_norm,
                    event.y_norm,
                    event.button_or_key,
                    event.state,
                )
                .await
            {
                Ok(()) => (None, None),
                Err(err) => (Some(err.to_string()), input.take()),
            }
        };
        if let Some(input) = failed_input
            && let Err(err) = input.stop().await
        {
            tracing::warn!("closing failed cast input session failed: {err}");
        }
        if let Some(detail) = error {
            tracing::warn!(
                "cast {} input injection stopped: {detail}",
                event.session_id
            );
            self.emit_input_status(
                &event.session_id,
                &event.from_device,
                InputCapabilities {
                    keyboard: false,
                    pointer: false,
                },
                detail,
            )
            .await;
        }
    }

    async fn handle_viewer_input(
        &self,
        peer_id: &str,
        session_id: &str,
        event_type: InputEventType,
        x_norm: f32,
        y_norm: f32,
        button_or_key: u32,
        state: u8,
    ) {
        let active = self
            .inner
            .sessions
            .lock()
            .await
            .get(session_id)
            .is_some_and(|session| {
                session.peer_id == peer_id
                    && session.role == CastRole::Receiver
                    && session.state == CastState::Active
            });
        if !active {
            tracing::debug!("discarding viewer input for inactive cast {session_id}");
            return;
        }
        if let Err(err) = self
            .inner
            .mesh
            .send_cast_input(
                peer_id,
                session_id,
                event_type,
                x_norm,
                y_norm,
                button_or_key,
                state,
            )
            .await
        {
            tracing::warn!("could not relay viewer input for {session_id}: {err}");
        }
    }

    async fn handle_viewer_action(&self, peer_id: &str, session_id: &str, action: ViewerMessage) {
        match action {
            ViewerMessage::Ready => {}
            ViewerMessage::Stop | ViewerMessage::Ended => {
                let active = self
                    .inner
                    .sessions
                    .lock()
                    .await
                    .get(session_id)
                    .is_some_and(|session| {
                        session.peer_id == peer_id
                            && session.role == CastRole::Receiver
                            && session.state == CastState::Active
                    });
                if active {
                    let _ = self.inner.mesh.stop_cast(peer_id, session_id).await;
                }
                self.remove_local_session(session_id).await;
                self.emit_session_changed(session_id, peer_id, "stopped")
                    .await;
            }
            ViewerMessage::Input { .. } => {
                tracing::warn!("input message reached the action handler for cast {session_id}");
            }
        }
    }

    async fn handle_viewer_exit(&self, peer_id: &str, session_id: &str) {
        let state = self
            .inner
            .sessions
            .lock()
            .await
            .get(session_id)
            .filter(|session| session.peer_id == peer_id && session.role == CastRole::Receiver)
            .map(|session| session.state);
        match state {
            Some(CastState::Pending | CastState::Accepting | CastState::Rejecting) => {
                let _ = self
                    .inner
                    .mesh
                    .answer_cast(peer_id, session_id, false)
                    .await;
            }
            Some(CastState::Active) => {
                let _ = self.inner.mesh.stop_cast(peer_id, session_id).await;
            }
            None => return,
        }
        self.remove_local_session(session_id).await;
        self.emit_session_changed(session_id, peer_id, "stopped")
            .await;
    }

    async fn emit_session_changed(&self, session_id: &str, peer_id: &str, state: &str) {
        let Some(bus) = self.inner.bus.get() else {
            tracing::warn!("cannot emit CastSessionChanged before D-Bus startup");
            return;
        };
        if let Err(err) = bus
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                INTERFACE,
                "CastSessionChanged",
                &(session_id, peer_id, state),
            )
            .await
        {
            tracing::warn!("failed to emit CastSessionChanged: {err}");
        }
    }

    async fn emit_input_status(
        &self,
        session_id: &str,
        peer_id: &str,
        capabilities: InputCapabilities,
        detail: String,
    ) {
        let Some(bus) = self.inner.bus.get() else {
            tracing::warn!("cannot emit CastInputStatus before D-Bus startup");
            return;
        };
        if let Err(err) = bus
            .emit_signal(
                None::<&str>,
                OBJECT_PATH,
                INTERFACE,
                "CastInputStatus",
                &(
                    session_id,
                    peer_id,
                    capabilities.keyboard,
                    capabilities.pointer,
                    detail,
                ),
            )
            .await
        {
            tracing::warn!("failed to emit CastInputStatus: {err}");
        }
    }

    async fn remove_local_session(&self, session_id: &str) {
        let session = self.inner.sessions.lock().await.remove(session_id);
        let Some(mut session) = session else {
            return;
        };
        session.cancel_tx.send_replace(true);
        if let Some(mut viewer) = session.viewer.take() {
            let _ = viewer.child.kill().await;
            let _ = viewer.child.wait().await;
        }
        if let Some(input) = session.input.take()
            && let Some(input) = input.lock().await.take()
            && let Err(err) = input.stop().await
        {
            tracing::warn!("stopping cast input session {session_id} failed: {err}");
        }
        if let Some(capture) = session.capture.take()
            && let Some(capture) = capture.lock().await.take()
            && let Err(err) = capture.stop().await
        {
            tracing::warn!("stopping cast capture {session_id} failed: {err}");
        }
    }
}

async fn stream_capture(
    mesh: Arc<Mesh>,
    peer_id: String,
    session_id: String,
    capture: Arc<Mutex<Option<CaptureSession>>>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(), CastError> {
    let mut capture = capture
        .lock()
        .await
        .take()
        .ok_or_else(|| CastError::UnknownSession(session_id.clone()))?;
    let result = async {
        let mut media = mesh.open_media_stream(&peer_id, &session_id).await?;
        loop {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => break,
                chunk = capture.next_chunk() => match chunk? {
                    Some(chunk) => media.write_chunk(&chunk).await?,
                    None => {
                        media.finish()?;
                        break;
                    }
                }
            }
        }
        Ok::<(), CastError>(())
    }
    .await;
    let stop_result = capture.stop().await.map_err(CastError::from);
    if *cancel_rx.borrow() {
        return Ok(());
    }
    result?;
    stop_result
}

fn spawn_viewer(
    offer: &WindowOffer,
) -> Result<(Child, ChildStdin, tokio::process::ChildStdout), std::io::Error> {
    let executable = std::env::var_os("BRIDGEWAY_VIEWER_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(|parent| parent.join("bridgeway-viewer")))
        })
        .unwrap_or_else(|| PathBuf::from("bridgeway-viewer"));
    let mut child = Command::new(executable)
        .arg("--from")
        .arg(&offer.from_device)
        .arg("--session")
        .arg(&offer.session_id)
        .arg("--title")
        .arg(&offer.title)
        .arg("--width")
        .arg(offer.width.to_string())
        .arg("--height")
        .arg(offer.height.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("viewer process did not expose its video input"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("viewer process did not expose its control output"))?;
    Ok((child, stdin, stdout))
}

async fn start_viewer(
    offer: &WindowOffer,
) -> Result<(Child, ChildStdin, Lines<BufReader<ChildStdout>>), CastError> {
    let (mut child, stdin, stdout) = spawn_viewer(offer)?;
    let mut lines = BufReader::new(stdout).lines();
    let startup_error = match tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await
    {
        Ok(Ok(Some(message))) => viewer_readiness_error(&message),
        Ok(Ok(None)) => Some("viewer exited before becoming ready".to_string()),
        Ok(Err(err)) => Some(format!("could not read viewer readiness: {err}")),
        Err(_) => Some("timed out waiting for the viewer to become ready".to_string()),
    };
    if let Some(message) = startup_error {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(CastError::ViewerStartup(message));
    }
    Ok((child, stdin, lines))
}

fn viewer_readiness_error(message: &str) -> Option<String> {
    match serde_json::from_str::<ViewerMessage>(message) {
        Ok(ViewerMessage::Ready) => None,
        Ok(_) => Some("viewer sent a control message before readiness".to_string()),
        Err(err) => Some(format!("viewer sent an invalid readiness message: {err}")),
    }
}

fn new_session_id() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let serial = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
    format!("{timestamp:x}-{serial:x}")
}

#[cfg(test)]
mod tests {
    use super::{CastRole, CastState, can_decide, viewer_readiness_error};

    #[test]
    fn incoming_offer_can_be_decided_only_once_by_receiver() {
        assert!(can_decide(CastRole::Receiver, CastState::Pending));
        assert!(!can_decide(CastRole::Receiver, CastState::Accepting));
        assert!(!can_decide(CastRole::Receiver, CastState::Rejecting));
        assert!(!can_decide(CastRole::Receiver, CastState::Active));
        assert!(!can_decide(CastRole::Source, CastState::Pending));
    }

    #[test]
    fn viewer_startup_requires_a_ready_message() {
        assert_eq!(viewer_readiness_error(r#"{"type":"ready"}"#), None);
        assert!(viewer_readiness_error(r#"{"type":"stop"}"#).is_some());
        assert!(viewer_readiness_error("not JSON").is_some());
    }
}

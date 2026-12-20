//! Portal-backed display capture and low-latency H.264 encoding.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::Arc;

use ashpd::desktop::PersistMode;
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, BarrierPosition, Capabilities as CaptureCapabilities,
    CreateSessionOptions, InputCapture, ReleaseOptions,
};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, NotifyKeyboardKeycodeOptions, NotifyKeyboardKeysymOptions,
    NotifyPointerAxisDiscreteOptions, NotifyPointerButtonOptions,
    NotifyPointerMotionAbsoluteOptions, NotifyPointerMotionOptions, RemoteDesktop,
    SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
};
use bridgeway_proto::CHUNK_SIZE;
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use reis::tokio::EiConvertEventStream;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, ChildStdout, Command};

const VIDEO_BITRATE_KBPS: u32 = 12_000;
const VIDEO_MAX_BITRATE_KBPS: u32 = 50_000;
const VIDEO_REFERENCE_PIXELS: u64 = 1920 * 1080;

fn video_bitrate_kbps(width: u32, height: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height);
    let scaled_bitrate = u64::from(VIDEO_BITRATE_KBPS)
        .saturating_mul(pixels)
        .div_ceil(VIDEO_REFERENCE_PIXELS);
    u32::try_from(scaled_bitrate)
        .unwrap_or(VIDEO_MAX_BITRATE_KBPS)
        .clamp(VIDEO_BITRATE_KBPS, VIDEO_MAX_BITRATE_KBPS)
}

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("ScreenCast portal is unavailable: {0}")]
    Portal(String),
    #[error("media capability unavailable: {0}")]
    Unavailable(String),
    #[error("GStreamer pipeline failed: {0}")]
    Pipeline(String),
    #[error("RemoteDesktop input unavailable: {0}")]
    InputUnavailable(String),
    #[error("media I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Encoder {
    Vaapi,
    Software,
}

impl H264Encoder {
    fn element(self) -> &'static str {
        match self {
            Self::Vaapi => "vah264enc",
            Self::Software => "x264enc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureInfo {
    pub window_title: String,
    pub width: u32,
    pub height: u32,
    pub crop_left: u32,
    pub crop_top: u32,
    pub codec: String,
    pub encoder: H264Encoder,
    pub pipewire_node_id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputCapabilities {
    pub keyboard: bool,
    pub pointer: bool,
}

impl InputCapabilities {
    pub fn detail(self) -> String {
        match (self.keyboard, self.pointer) {
            (true, true) => "keyboard and pointer input are available".to_string(),
            (true, false) => {
                "keyboard input is available; pointer input is unavailable".to_string()
            }
            (false, true) => {
                "pointer input is available; keyboard input is unavailable".to_string()
            }
            (false, false) => "keyboard and pointer input are unavailable".to_string(),
        }
    }
}

/// A RemoteDesktop session scoped to the source PC's active cast.
pub struct RemoteInputSession {
    remote: RemoteDesktop,
    session: Arc<ashpd::desktop::Session<RemoteDesktop>>,
    capabilities: InputCapabilities,
    pipewire_node_id: u32,
    crop_left: u32,
    crop_top: u32,
    width: u32,
    height: u32,
    absolute_motion_supported: bool,
    last_pointer_norm: Option<(f32, f32)>,
}

impl RemoteInputSession {
    pub async fn start(info: &CaptureInfo) -> Result<Self, MediaError> {
        let remote = RemoteDesktop::new()
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
        let session = remote
            .create_session(Default::default())
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
        let selected = async {
            remote
                .select_devices(
                    &session,
                    SelectDevicesOptions::default()
                        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER),
                )
                .await
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?
                .response()
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
            remote
                .start(&session, None, StartOptions::default())
                .await
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?
                .response()
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))
        }
        .await;
        let selected = match selected {
            Ok(selected) => selected,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };
        Self::from_combined(
            remote,
            Arc::new(session),
            InputCapabilities {
                keyboard: selected.devices().contains(DeviceType::KEYBOARD),
                pointer: selected.devices().contains(DeviceType::POINTER),
            },
            info,
        )
    }

    /// Start a RemoteDesktop session that only injects input (no ScreenCast
    /// stream). Used on the receiving peer of a Universal Control handoff.
    pub async fn start_injector() -> Result<Self, MediaError> {
        let remote = RemoteDesktop::new()
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
        let session = remote
            .create_session(Default::default())
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
        let selected = async {
            remote
                .select_devices(
                    &session,
                    SelectDevicesOptions::default()
                        .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER),
                )
                .await
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?
                .response()
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
            remote
                .start(&session, None, StartOptions::default())
                .await
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?
                .response()
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))
        }
        .await;
        let selected = match selected {
            Ok(selected) => selected,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };
        let capabilities = InputCapabilities {
            keyboard: selected.devices().contains(DeviceType::KEYBOARD),
            pointer: selected.devices().contains(DeviceType::POINTER),
        };
        if !capabilities.keyboard && !capabilities.pointer {
            let _ = session.close().await;
            return Err(MediaError::InputUnavailable(capabilities.detail()));
        }
        Ok(Self {
            remote,
            session: Arc::new(session),
            capabilities,
            pipewire_node_id: 0,
            crop_left: 0,
            crop_top: 0,
            width: 0,
            height: 0,
            absolute_motion_supported: false,
            last_pointer_norm: None,
        })
    }

    fn from_combined(
        remote: RemoteDesktop,
        session: Arc<ashpd::desktop::Session<RemoteDesktop>>,
        capabilities: InputCapabilities,
        info: &CaptureInfo,
    ) -> Result<Self, MediaError> {
        if !capabilities.keyboard && !capabilities.pointer {
            return Err(MediaError::InputUnavailable(capabilities.detail()));
        }
        Ok(Self {
            remote,
            session,
            capabilities,
            pipewire_node_id: info.pipewire_node_id,
            crop_left: info.crop_left,
            crop_top: info.crop_top,
            width: info.width,
            height: info.height,
            absolute_motion_supported: true,
            last_pointer_norm: None,
        })
    }

    pub fn capabilities(&self) -> InputCapabilities {
        self.capabilities
    }

    pub async fn inject(
        &mut self,
        event_type: bridgeway_proto::InputEventType,
        x_norm: f32,
        y_norm: f32,
        button_or_key: u32,
        state: u8,
    ) -> Result<(), MediaError> {
        let key_state = match state {
            0 => KeyState::Released,
            1 => KeyState::Pressed,
            _ => {
                return Err(MediaError::InputUnavailable(
                    "invalid input state".to_string(),
                ));
            }
        };
        match event_type {
            bridgeway_proto::InputEventType::Motion => {
                if !self.capabilities.pointer {
                    return Err(MediaError::InputUnavailable(
                        "pointer access was denied".to_string(),
                    ));
                }
                let previous = self.last_pointer_norm;
                self.last_pointer_norm = Some((x_norm, y_norm));
                if self.absolute_motion_supported {
                    let (x, y) = stream_pointer_coordinates(
                        x_norm,
                        y_norm,
                        self.crop_left,
                        self.crop_top,
                        self.width,
                        self.height,
                    );
                    match self
                        .remote
                        .notify_pointer_motion_absolute(
                            &self.session,
                            self.pipewire_node_id,
                            x,
                            y,
                            NotifyPointerMotionAbsoluteOptions::default(),
                        )
                        .await
                    {
                        Ok(()) => return Ok(()),
                        Err(err) => {
                            self.absolute_motion_supported = false;
                            tracing::warn!(
                                "absolute pointer motion rejected by portal ({err}); falling back to relative pointer motion"
                            );
                        }
                    }
                }
                let Some((dx, dy)) =
                    relative_pointer_delta(previous, (x_norm, y_norm), self.width, self.height)
                else {
                    return Ok(());
                };
                self.remote
                    .notify_pointer_motion(
                        &self.session,
                        dx,
                        dy,
                        NotifyPointerMotionOptions::default(),
                    )
                    .await
                    .map_err(|err| MediaError::InputUnavailable(err.to_string()))
            }
            bridgeway_proto::InputEventType::Button => {
                if !self.capabilities.pointer {
                    return Err(MediaError::InputUnavailable(
                        "pointer access was denied".to_string(),
                    ));
                }
                let button = i32::try_from(button_or_key).map_err(|_| {
                    MediaError::InputUnavailable("invalid pointer button code".to_string())
                })?;
                self.remote
                    .notify_pointer_button(
                        &self.session,
                        button,
                        key_state,
                        NotifyPointerButtonOptions::default(),
                    )
                    .await
                    .map_err(|err| MediaError::InputUnavailable(err.to_string()))
            }
            bridgeway_proto::InputEventType::Scroll => {
                if !self.capabilities.pointer {
                    return Err(MediaError::InputUnavailable(
                        "pointer access was denied".to_string(),
                    ));
                }
                let axis = match state {
                    0 => Axis::Vertical,
                    1 => Axis::Horizontal,
                    _ => {
                        return Err(MediaError::InputUnavailable(
                            "invalid scroll axis".to_string(),
                        ));
                    }
                };
                let steps = button_or_key as i32;
                self.remote
                    .notify_pointer_axis_discrete(
                        &self.session,
                        axis,
                        steps,
                        NotifyPointerAxisDiscreteOptions::default(),
                    )
                    .await
                    .map_err(|err| MediaError::InputUnavailable(err.to_string()))
            }
            bridgeway_proto::InputEventType::Key => {
                if !self.capabilities.keyboard {
                    return Err(MediaError::InputUnavailable(
                        "keyboard access was denied".to_string(),
                    ));
                }
                let keysym = i32::try_from(button_or_key).map_err(|_| {
                    MediaError::InputUnavailable("invalid keyboard keysym".to_string())
                })?;
                self.remote
                    .notify_keyboard_keysym(
                        &self.session,
                        keysym,
                        key_state,
                        NotifyKeyboardKeysymOptions::default(),
                    )
                    .await
                    .map_err(|err| MediaError::InputUnavailable(err.to_string()))
            }
        }
    }

    fn pressed_key_state(pressed: bool) -> KeyState {
        if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        }
    }

    /// Inject relative pointer motion (Universal Control handoff).
    pub async fn inject_motion_delta(&mut self, dx: f32, dy: f32) -> Result<(), MediaError> {
        if !self.capabilities.pointer {
            return Err(MediaError::InputUnavailable(
                "pointer access was denied".to_string(),
            ));
        }
        if !dx.is_finite() || !dy.is_finite() {
            return Err(MediaError::InputUnavailable(
                "invalid pointer motion delta".to_string(),
            ));
        }
        self.remote
            .notify_pointer_motion(
                &self.session,
                f64::from(dx),
                f64::from(dy),
                NotifyPointerMotionOptions::default(),
            )
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))
    }

    /// Inject a pointer button press/release (Linux evdev button code).
    pub async fn inject_button(&mut self, button: u32, pressed: bool) -> Result<(), MediaError> {
        if !self.capabilities.pointer {
            return Err(MediaError::InputUnavailable(
                "pointer access was denied".to_string(),
            ));
        }
        let button = i32::try_from(button)
            .map_err(|_| MediaError::InputUnavailable("invalid pointer button code".to_string()))?;
        self.remote
            .notify_pointer_button(
                &self.session,
                button,
                Self::pressed_key_state(pressed),
                NotifyPointerButtonOptions::default(),
            )
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))
    }

    /// Inject discrete pointer scroll steps.
    pub async fn inject_axis_discrete(
        &mut self,
        vertical: bool,
        steps: i32,
    ) -> Result<(), MediaError> {
        if !self.capabilities.pointer {
            return Err(MediaError::InputUnavailable(
                "pointer access was denied".to_string(),
            ));
        }
        let axis = if vertical {
            Axis::Vertical
        } else {
            Axis::Horizontal
        };
        self.remote
            .notify_pointer_axis_discrete(
                &self.session,
                axis,
                steps,
                NotifyPointerAxisDiscreteOptions::default(),
            )
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))
    }

    /// Inject a keyboard key press/release by Linux evdev keycode.
    pub async fn inject_keycode(&mut self, keycode: u32, pressed: bool) -> Result<(), MediaError> {
        if !self.capabilities.keyboard {
            return Err(MediaError::InputUnavailable(
                "keyboard access was denied".to_string(),
            ));
        }
        let keycode = i32::try_from(keycode)
            .map_err(|_| MediaError::InputUnavailable("invalid keyboard keycode".to_string()))?;
        self.remote
            .notify_keyboard_keycode(
                &self.session,
                keycode,
                Self::pressed_key_state(pressed),
                NotifyKeyboardKeycodeOptions::default(),
            )
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))
    }

    pub async fn stop(self) -> Result<(), MediaError> {
        if let Ok(session) = Arc::try_unwrap(self.session) {
            session
                .close()
                .await
                .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
        }
        Ok(())
    }
}

/// One input event captured from a Universal Control source barrier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureInput {
    PointerMotion { dx: f32, dy: f32 },
    Button { button: u32, pressed: bool },
    Axis { vertical: bool, steps: i32 },
    Key { keycode: u32, pressed: bool },
}

/// Signals produced by an [`InputCaptureSource`].
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureSignal {
    Activated {
        activation_id: Option<u32>,
        barrier_id: Option<u32>,
        edge: Option<String>,
        cursor_position: Option<(f32, f32)>,
    },
    Deactivated {
        activation_id: Option<u32>,
    },
    Input(CaptureInput),
    Disconnected,
}

/// Active InputCapture portal session with pointer barriers on the local
/// screen edges assigned to remote peers. Captured input is read from the
/// portal EIS connection via `reis`.
pub struct InputCaptureSource {
    signals: tokio::sync::mpsc::Receiver<CaptureSignal>,
    commands: tokio::sync::mpsc::Sender<CaptureCommand>,
    width: u32,
    height: u32,
}

enum CaptureCommand {
    Release {
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
        reply: tokio::sync::oneshot::Sender<Result<(), MediaError>>,
    },
    Stop {
        reply: tokio::sync::oneshot::Sender<()>,
    },
}

struct PreparedCapture {
    capture: InputCapture,
    session: Arc<ashpd::desktop::Session<InputCapture>>,
    context: ei::Context,
    _connection: reis::event::Connection,
    events: EiConvertEventStream,
    barrier_edges: HashMap<u32, String>,
    only_edge: Option<String>,
    width: u32,
    height: u32,
}

impl InputCaptureSource {
    /// Create an InputCapture session with pointer barriers on every region's
    /// `edges` (valid edge names: `left`, `right`, `top`, `bottom`), connect
    /// its EIS stream and enable capture.
    pub async fn start(edges: &[String]) -> Result<Self, MediaError> {
        let unique_edges: Vec<String> = edges
            .iter()
            .filter(|edge| matches!(edge.as_str(), "left" | "right" | "top" | "bottom"))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_edges.is_empty() {
            return Err(MediaError::InputUnavailable(
                "no screen edge is assigned for Universal Control".to_string(),
            ));
        }
        let (command_tx, command_rx) = tokio::sync::mpsc::channel(8);
        let (signal_tx, signal_rx) = tokio::sync::mpsc::channel(256);
        let (setup_tx, setup_rx) = tokio::sync::oneshot::channel();
        // `reis`'s high-level event stream is not `Send` (it carries
        // non-thread-safe callback slots), so the capture loop runs on a
        // dedicated current-thread runtime and talks to us over channels.
        std::thread::Builder::new()
            .name("bridgeway-input-capture".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(err) => {
                        let _ = setup_tx.send(Err(MediaError::InputUnavailable(format!(
                            "capture runtime: {err}"
                        ))));
                        return;
                    }
                };
                runtime.block_on(run_input_capture(
                    unique_edges,
                    command_rx,
                    signal_tx,
                    setup_tx,
                ));
            })
            .map_err(|err| {
                MediaError::InputUnavailable(format!("cannot spawn capture thread: {err}"))
            })?;
        let (width, height) = setup_rx.await.map_err(|_| {
            MediaError::InputUnavailable(
                "InputCapture task exited before setup completed".to_string(),
            )
        })??;
        Ok(Self {
            signals: signal_rx,
            commands: command_tx,
            width,
            height,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Wait for the next capture signal or captured input event.
    pub async fn next_signal(&mut self) -> Option<CaptureSignal> {
        self.signals.recv().await
    }

    /// Release an ongoing capture so the cursor returns to the local screen.
    pub async fn release(
        &self,
        activation_id: Option<u32>,
        cursor_position: Option<(f64, f64)>,
    ) -> Result<(), MediaError> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.commands
            .send(CaptureCommand::Release {
                activation_id,
                cursor_position,
                reply: reply_tx,
            })
            .await
            .map_err(|_| {
                MediaError::InputUnavailable("InputCapture task is not running".to_string())
            })?;
        reply_rx.await.map_err(|_| {
            MediaError::InputUnavailable("InputCapture task stopped before releasing".to_string())
        })?
    }

    pub async fn stop(self) {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if self
            .commands
            .send(CaptureCommand::Stop { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

async fn prepare_input_capture(edges: &[String]) -> Result<PreparedCapture, MediaError> {
    let capture = InputCapture::new()
        .await
        .map_err(|err| MediaError::InputUnavailable(format!("InputCapture portal: {err}")))?;
    let (session, capabilities) = capture
        .create_session(
            None,
            CreateSessionOptions::default()
                .set_capabilities(CaptureCapabilities::KEYBOARD | CaptureCapabilities::POINTER),
        )
        .await
        .map_err(|err| MediaError::InputUnavailable(err.to_string()))?;
    if !capabilities.contains(CaptureCapabilities::POINTER) {
        let _ = session.close().await;
        return Err(MediaError::InputUnavailable(
            "InputCapture pointer access was denied".to_string(),
        ));
    }
    let session = Arc::new(session);

    let zones = match capture.zones(&session, Default::default()).await {
        Ok(request) => request
            .response()
            .map_err(|err| MediaError::InputUnavailable(err.to_string())),
        Err(err) => Err(MediaError::InputUnavailable(err.to_string())),
    };
    let zones = match zones {
        Ok(zones) => zones,
        Err(err) => {
            let _ = session.close().await;
            return Err(err);
        }
    };
    if zones.regions().is_empty() {
        let _ = session.close().await;
        return Err(MediaError::InputUnavailable(
            "InputCapture portal reported no screen regions".to_string(),
        ));
    }

    let mut barriers = Vec::new();
    let mut barrier_edges = HashMap::new();
    let mut next_id: u32 = 1;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    for edge in edges {
        for region in zones.regions() {
            let position = match barrier_position(edge, *region) {
                Ok(position) => position,
                Err(err) => {
                    let _ = session.close().await;
                    return Err(err);
                }
            };
            let Some(barrier_id) = BarrierID::new(next_id) else {
                let _ = session.close().await;
                return Err(MediaError::InputUnavailable(
                    "exhausted barrier ids".to_string(),
                ));
            };
            barriers.push(Barrier::new(barrier_id, position));
            barrier_edges.insert(next_id, edge.clone());
            let Some(following_id) = next_id.checked_add(1) else {
                let _ = session.close().await;
                return Err(MediaError::InputUnavailable(
                    "exhausted barrier ids".to_string(),
                ));
            };
            next_id = following_id;
            let right = (i64::from(region.x_offset()) + i64::from(region.width())).max(0);
            let bottom = (i64::from(region.y_offset()) + i64::from(region.height())).max(0);
            width = width.max(u32::try_from(right).unwrap_or(u32::MAX));
            height = height.max(u32::try_from(bottom).unwrap_or(u32::MAX));
        }
    }
    let barriers_response = match capture
        .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
        .await
    {
        Ok(request) => request
            .response()
            .map_err(|err| MediaError::InputUnavailable(err.to_string())),
        Err(err) => Err(MediaError::InputUnavailable(err.to_string())),
    };
    let barriers_response = match barriers_response {
        Ok(response) => response,
        Err(err) => {
            let _ = session.close().await;
            return Err(err);
        }
    };
    if !barriers_response.failed_barriers().is_empty() {
        let failed = barriers_response.failed_barriers().to_vec();
        let _ = session.close().await;
        return Err(MediaError::InputUnavailable(format!(
            "portal rejected pointer barriers {failed:?}"
        )));
    }

    let fd: OwnedFd = match capture.connect_to_eis(&session, Default::default()).await {
        Ok(fd) => fd,
        Err(err) => {
            let _ = session.close().await;
            return Err(MediaError::InputUnavailable(err.to_string()));
        }
    };
    let stream = UnixStream::from(fd);
    if let Err(err) = stream.set_nonblocking(true) {
        let _ = session.close().await;
        return Err(MediaError::Io(err));
    }
    let context = match ei::Context::new(stream) {
        Ok(context) => context,
        Err(err) => {
            let _ = session.close().await;
            return Err(MediaError::InputUnavailable(format!("EIS context: {err}")));
        }
    };
    let _ = context.flush();
    let (connection, events) = match context
        .handshake_tokio("bridgeway", ei::handshake::ContextType::Receiver)
        .await
    {
        Ok(handshake) => handshake,
        Err(err) => {
            let _ = session.close().await;
            return Err(MediaError::InputUnavailable(format!(
                "EIS handshake: {err}"
            )));
        }
    };
    let only_edge = if edges.len() == 1 {
        edges.first().cloned()
    } else {
        None
    };
    Ok(PreparedCapture {
        capture,
        session,
        context,
        _connection: connection,
        events,
        barrier_edges,
        only_edge,
        width: width.max(1),
        height: height.max(1),
    })
}

async fn run_input_capture(
    edges: Vec<String>,
    mut commands: tokio::sync::mpsc::Receiver<CaptureCommand>,
    signals: tokio::sync::mpsc::Sender<CaptureSignal>,
    setup: tokio::sync::oneshot::Sender<Result<(u32, u32), MediaError>>,
) {
    let mut prepared = match prepare_input_capture(&edges).await {
        Ok(prepared) => prepared,
        Err(err) => {
            let _ = setup.send(Err(err));
            return;
        }
    };
    let mut activated = match prepared.capture.receive_activated().await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = setup.send(Err(MediaError::InputUnavailable(err.to_string())));
            let _ = prepared.session.close().await;
            return;
        }
    };
    let mut deactivated = match prepared.capture.receive_deactivated().await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = setup.send(Err(MediaError::InputUnavailable(err.to_string())));
            let _ = prepared.session.close().await;
            return;
        }
    };
    if let Err(err) = prepared
        .capture
        .enable(&prepared.session, Default::default())
        .await
    {
        let _ = setup.send(Err(MediaError::InputUnavailable(err.to_string())));
        let _ = prepared.session.close().await;
        return;
    }
    if setup.send(Ok((prepared.width, prepared.height))).is_err() {
        let _ = prepared
            .capture
            .disable(&prepared.session, Default::default())
            .await;
        let _ = prepared.session.close().await;
        return;
    }

    let mut scroll_acc = (0.0f32, 0.0f32);
    let mut pending: VecDeque<CaptureSignal> = VecDeque::new();
    let mut stop_reply: Option<tokio::sync::oneshot::Sender<()>> = None;
    'events: loop {
        if let Some(signal) = pending.pop_front() {
            if signals.send(signal).await.is_err() {
                break 'events;
            }
            continue;
        }
        tokio::select! {
            biased;
            command = commands.recv() => {
                match command {
                    Some(CaptureCommand::Release { activation_id, cursor_position, reply }) => {
                        let result = prepared
                            .capture
                            .release(
                                &prepared.session,
                                ReleaseOptions::default()
                                    .set_activation_id(activation_id)
                                    .set_cursor_position(cursor_position),
                            )
                            .await
                            .map_err(|err| MediaError::InputUnavailable(err.to_string()));
                        let _ = reply.send(result);
                    }
                    Some(CaptureCommand::Stop { reply }) => {
                        stop_reply = Some(reply);
                        break 'events;
                    }
                    None => break 'events,
                }
            }
            activated_signal = activated.next() => {
                let Some(activated_signal) = activated_signal else {
                    let _ = signals.send(CaptureSignal::Disconnected).await;
                    break 'events;
                };
                let barrier_id = match activated_signal.barrier_id() {
                    Some(ActivatedBarrier::Barrier(id)) => Some(id.get()),
                    Some(ActivatedBarrier::UnknownBarrier) | None => None,
                };
                let edge = barrier_id
                    .and_then(|id| prepared.barrier_edges.get(&id).cloned())
                    .or_else(|| prepared.only_edge.clone());
                let signal = CaptureSignal::Activated {
                    activation_id: activated_signal.activation_id(),
                    barrier_id,
                    edge,
                    cursor_position: activated_signal.cursor_position(),
                };
                if signals.send(signal).await.is_err() {
                    break 'events;
                }
            }
            deactivated_signal = deactivated.next() => {
                let Some(deactivated_signal) = deactivated_signal else {
                    let _ = signals.send(CaptureSignal::Disconnected).await;
                    break 'events;
                };
                if signals
                    .send(CaptureSignal::Deactivated {
                        activation_id: deactivated_signal.activation_id(),
                    })
                    .await
                    .is_err()
                {
                    break 'events;
                }
            }
            event = prepared.events.next() => {
                match event {
                    Some(Ok(event)) => {
                        let mut converted = Vec::new();
                        convert_ei_event(
                            event,
                            &prepared.context,
                            &mut scroll_acc,
                            &mut converted,
                        );
                        for signal in converted {
                            pending.push_back(signal);
                        }
                    }
                    Some(Err(err)) => {
                        tracing::warn!("EIS event stream failed: {err}");
                        let _ = signals.send(CaptureSignal::Disconnected).await;
                        break 'events;
                    }
                    None => {
                        let _ = signals.send(CaptureSignal::Disconnected).await;
                        break 'events;
                    }
                }
            }
        }
    }
    let _ = prepared
        .capture
        .disable(&prepared.session, Default::default())
        .await;
    let _ = prepared.session.close().await;
    if let Some(reply) = stop_reply {
        let _ = reply.send(());
    }
}

fn convert_ei_event(
    event: EiEvent,
    context: &ei::Context,
    scroll_acc: &mut (f32, f32),
    out: &mut Vec<CaptureSignal>,
) {
    match event {
        EiEvent::SeatAdded(seat) => {
            seat.seat.bind_capabilities(
                DeviceCapability::Pointer
                    | DeviceCapability::Scroll
                    | DeviceCapability::Button
                    | DeviceCapability::Keyboard,
            );
            if let Err(err) = context.flush() {
                tracing::warn!("failed to flush EIS seat capabilities: {err}");
            }
        }
        EiEvent::PointerMotion(motion) => {
            out.push(CaptureSignal::Input(CaptureInput::PointerMotion {
                dx: motion.dx,
                dy: motion.dy,
            }))
        }
        EiEvent::Button(button) => out.push(CaptureSignal::Input(CaptureInput::Button {
            button: button.button,
            pressed: matches!(button.state, ei::button::ButtonState::Press),
        })),
        EiEvent::KeyboardKey(key) => out.push(CaptureSignal::Input(CaptureInput::Key {
            keycode: key.key,
            pressed: matches!(key.state, ei::keyboard::KeyState::Press),
        })),
        EiEvent::ScrollDiscrete(scroll) => {
            if scroll.discrete_dy != 0 {
                out.push(CaptureSignal::Input(CaptureInput::Axis {
                    vertical: true,
                    steps: scroll.discrete_dy.clamp(-64, 64),
                }));
            }
            if scroll.discrete_dx != 0 {
                out.push(CaptureSignal::Input(CaptureInput::Axis {
                    vertical: false,
                    steps: scroll.discrete_dx.clamp(-64, 64),
                }));
            }
        }
        EiEvent::ScrollDelta(delta) => {
            scroll_acc.0 += delta.dx;
            scroll_acc.1 += delta.dy;
            let steps_x = scroll_acc.0.trunc();
            let steps_y = scroll_acc.1.trunc();
            scroll_acc.0 -= steps_x;
            scroll_acc.1 -= steps_y;
            if steps_y != 0.0 {
                out.push(CaptureSignal::Input(CaptureInput::Axis {
                    vertical: true,
                    steps: (steps_y as i32).clamp(-64, 64),
                }));
            }
            if steps_x != 0.0 {
                out.push(CaptureSignal::Input(CaptureInput::Axis {
                    vertical: false,
                    steps: (steps_x as i32).clamp(-64, 64),
                }));
            }
        }
        EiEvent::Disconnected(_) => out.push(CaptureSignal::Disconnected),
        EiEvent::Frame(_)
        | EiEvent::SeatRemoved(_)
        | EiEvent::DeviceAdded(_)
        | EiEvent::DeviceRemoved(_)
        | EiEvent::DevicePaused(_)
        | EiEvent::DeviceResumed(_)
        | EiEvent::KeyboardModifiers(_)
        | EiEvent::DeviceStartEmulating(_)
        | EiEvent::DeviceStopEmulating(_)
        | EiEvent::PointerMotionAbsolute(_)
        | EiEvent::ScrollStop(_)
        | EiEvent::ScrollCancel(_)
        | EiEvent::TouchDown(_)
        | EiEvent::TouchUp(_)
        | EiEvent::TouchMotion(_)
        | EiEvent::TouchCancel(_)
        | EiEvent::TextKeysym(_)
        | EiEvent::TextUtf8(_) => {}
    }
}

fn barrier_position(
    edge: &str,
    region: ashpd::desktop::input_capture::Region,
) -> Result<BarrierPosition, MediaError> {
    let width = i32::try_from(region.width())
        .map_err(|_| MediaError::InputUnavailable("invalid screen region width".to_string()))?;
    let height = i32::try_from(region.height())
        .map_err(|_| MediaError::InputUnavailable("invalid screen region height".to_string()))?;
    if width <= 0 || height <= 0 {
        return Err(MediaError::InputUnavailable(
            "empty InputCapture screen region".to_string(),
        ));
    }
    let x = region.x_offset();
    let y = region.y_offset();
    let position = match edge {
        "left" => BarrierPosition::new(x, y, x, y + height - 1),
        "right" => BarrierPosition::new(x + width, y, x + width, y + height - 1),
        "top" => BarrierPosition::new(x, y, x + width - 1, y),
        "bottom" => BarrierPosition::new(x, y + height, x + width - 1, y + height),
        _ => {
            return Err(MediaError::InputUnavailable(format!(
                "invalid Universal Control edge {edge:?}"
            )));
        }
    };
    Ok(position)
}

enum PortalSession {
    Combined(Arc<ashpd::desktop::Session<RemoteDesktop>>),
    ScreencastOnly(ashpd::desktop::Session<Screencast>),
}

impl PortalSession {
    async fn close(self) -> Result<(), MediaError> {
        match self {
            Self::Combined(session) => {
                if let Ok(session) = Arc::try_unwrap(session) {
                    session
                        .close()
                        .await
                        .map_err(|err| MediaError::Portal(err.to_string()))?;
                }
                Ok(())
            }
            Self::ScreencastOnly(session) => session
                .close()
                .await
                .map_err(|err| MediaError::Portal(err.to_string())),
        }
    }
}

/// Active portal and GStreamer capture. Encoded data is read as bounded chunks
/// and can be passed directly to the mesh media stream.
pub struct CaptureSession {
    portal_session: PortalSession,
    _pipewire_fd: std::os::fd::OwnedFd,
    child: Child,
    output: EncodedOutput<ChildStdout>,
    info: CaptureInfo,
    input_session: Option<RemoteInputSession>,
    input_error: Option<String>,
}

impl CaptureSession {
    /// Ask the ScreenCast portal to select one window and start encoding it.
    pub async fn start(window_title: impl Into<String>) -> Result<Self, MediaError> {
        Self::start_source(window_title.into(), SourceType::WINDOW, None, None).await
    }

    /// Start capture using the dimensions of the focused GNOME window.
    pub async fn start_with_dimensions(
        window_title: impl Into<String>,
        dimensions: (u32, u32),
    ) -> Result<Self, MediaError> {
        Self::start_source(
            window_title.into(),
            SourceType::WINDOW,
            Some(dimensions),
            None,
        )
        .await
    }

    /// Start capture cropped to the real visible area of the focused window.
    pub async fn start_with_crop(
        window_title: impl Into<String>,
        dimensions: (u32, u32),
        crop: CaptureCrop,
    ) -> Result<Self, MediaError> {
        Self::start_source(
            window_title.into(),
            SourceType::WINDOW,
            Some(dimensions),
            Some(crop),
        )
        .await
    }

    async fn start_source(
        window_title: String,
        source: SourceType,
        preferred_dimensions: Option<(u32, u32)>,
        crop: Option<CaptureCrop>,
    ) -> Result<Self, MediaError> {
        let portal = Screencast::new()
            .await
            .map_err(|err| MediaError::Portal(err.to_string()))?;
        let available_sources = portal
            .available_source_types()
            .await
            .map_err(|err| MediaError::Portal(err.to_string()))?;
        ensure_capture_source_available(available_sources, source)?;
        let encoder = probe_encoder().await?;
        let select_options = || {
            SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::METADATA)
                .set_sources(source)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot)
        };

        let (portal_session, node_id, geometry, pipewire_fd, combined_remote) =
            match RemoteDesktop::new().await {
                Ok(remote) => {
                    let session = remote
                        .create_session(Default::default())
                        .await
                        .map_err(|err| MediaError::Portal(err.to_string()))?;
                    let selected = async {
                        remote
                            .select_devices(
                                &session,
                                SelectDevicesOptions::default()
                                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER),
                            )
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?
                            .response()
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        portal
                            .select_sources(&session, select_options())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?
                            .response()
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        let response = remote
                            .start(&session, None, StartOptions::default())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?
                            .response()
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        let stream = response.streams().first().ok_or_else(|| {
                            MediaError::Unavailable("portal selected no capture stream".to_string())
                        })?;
                        let geometry = capture_geometry(stream.size(), preferred_dimensions, crop)?;
                        let node_id = stream.pipe_wire_node_id();
                        let pipewire_fd = portal
                            .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        Ok::<_, MediaError>((node_id, geometry, pipewire_fd, response.devices()))
                    }
                    .await;
                    match selected {
                        Ok((node_id, geometry, pipewire_fd, devices)) => {
                            let session = Arc::new(session);
                            let capabilities = InputCapabilities {
                                keyboard: devices.contains(DeviceType::KEYBOARD),
                                pointer: devices.contains(DeviceType::POINTER),
                            };
                            (
                                PortalSession::Combined(session.clone()),
                                node_id,
                                geometry,
                                pipewire_fd,
                                Some((remote, session, capabilities)),
                            )
                        }
                        Err(err) => {
                            let _ = session.close().await;
                            return Err(err);
                        }
                    }
                }
                Err(remote_err) => {
                    tracing::warn!(
                        "RemoteDesktop portal unavailable ({remote_err}); starting ScreenCast-only capture"
                    );
                    let session = portal
                        .create_session(Default::default())
                        .await
                        .map_err(|err| MediaError::Portal(err.to_string()))?;
                    let selected = async {
                        portal
                            .select_sources(&session, select_options())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?
                            .response()
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        let response = portal
                            .start(&session, None, Default::default())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?
                            .response()
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        let stream = response.streams().first().ok_or_else(|| {
                            MediaError::Unavailable("portal selected no capture stream".to_string())
                        })?;
                        let geometry = capture_geometry(stream.size(), preferred_dimensions, crop)?;
                        let node_id = stream.pipe_wire_node_id();
                        let pipewire_fd = portal
                            .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                            .await
                            .map_err(|err| MediaError::Portal(err.to_string()))?;
                        Ok::<_, MediaError>((node_id, geometry, pipewire_fd))
                    }
                    .await;
                    match selected {
                        Ok((node_id, geometry, pipewire_fd)) => (
                            PortalSession::ScreencastOnly(session),
                            node_id,
                            geometry,
                            pipewire_fd,
                            None,
                        ),
                        Err(err) => {
                            let _ = session.close().await;
                            return Err(err);
                        }
                    }
                }
            };

        let bitrate_kbps = video_bitrate_kbps(geometry.width, geometry.height);
        let (child, stdout) = match spawn_pipeline(
            pipewire_fd.as_fd().as_raw_fd(),
            node_id,
            geometry,
            bitrate_kbps,
            encoder,
        ) {
            Ok(child) => child,
            Err(err) => {
                let _ = portal_session.close().await;
                return Err(err);
            }
        };
        tracing::info!(
            node_id,
            width = geometry.width,
            height = geometry.height,
            crop_left = geometry.crop_left,
            crop_top = geometry.crop_top,
            crop_right = geometry.crop_right,
            crop_bottom = geometry.crop_bottom,
            bitrate_kbps,
            ?encoder,
            ?source,
            "portal capture started"
        );

        let info = CaptureInfo {
            window_title: window_title.into(),
            width: geometry.width,
            height: geometry.height,
            crop_left: geometry.crop_left,
            crop_top: geometry.crop_top,
            codec: "video/x-h264".to_string(),
            encoder,
            pipewire_node_id: node_id,
        };
        let (input_session, input_error) = match combined_remote {
            Some((remote, session, capabilities)) => {
                match RemoteInputSession::from_combined(remote, session, capabilities, &info) {
                    Ok(input) => (Some(input), None),
                    Err(err) => (None, Some(err.to_string())),
                }
            }
            None => (
                None,
                Some("RemoteDesktop portal is unavailable for this capture".to_string()),
            ),
        };

        Ok(Self {
            portal_session,
            _pipewire_fd: pipewire_fd,
            child,
            output: EncodedOutput::new(stdout),
            info,
            input_session,
            input_error,
        })
    }

    pub fn info(&self) -> &CaptureInfo {
        &self.info
    }

    /// Take the RemoteDesktop input handle bound to this capture's portal session.
    pub fn take_input_session(&mut self) -> Result<RemoteInputSession, String> {
        self.input_session.take().ok_or_else(|| {
            self.input_error
                .clone()
                .unwrap_or_else(|| "keyboard and pointer input are unavailable".to_string())
        })
    }

    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MediaError> {
        let chunk = self.output.next_chunk().await?;
        if chunk.is_none()
            && let Some(status) = self.child.try_wait()?
            && !status.success()
        {
            return Err(MediaError::Pipeline(format!(
                "gst-launch-1.0 exited with status {status}"
            )));
        }
        Ok(chunk)
    }

    /// Stop the encoder and close the portal session.
    pub async fn stop(mut self) -> Result<(), MediaError> {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        self.portal_session.close().await
    }
}

fn stream_pointer_coordinates(
    x_norm: f32,
    y_norm: f32,
    crop_left: u32,
    crop_top: u32,
    width: u32,
    height: u32,
) -> (f64, f64) {
    let max_x = f64::from(width.saturating_sub(1));
    let max_y = f64::from(height.saturating_sub(1));
    let x = f64::from(crop_left) + f64::from(x_norm.clamp(0.0, 1.0)) * max_x;
    let y = f64::from(crop_top) + f64::from(y_norm.clamp(0.0, 1.0)) * max_y;
    (x, y)
}

fn relative_pointer_delta(
    previous: Option<(f32, f32)>,
    current: (f32, f32),
    width: u32,
    height: u32,
) -> Option<(f64, f64)> {
    let (prev_x, prev_y) = previous?;
    let dx = (f64::from(current.0.clamp(0.0, 1.0)) - f64::from(prev_x.clamp(0.0, 1.0)))
        * f64::from(width.max(1));
    let dy = (f64::from(current.1.clamp(0.0, 1.0)) - f64::from(prev_y.clamp(0.0, 1.0)))
        * f64::from(height.max(1));
    ((dx.abs() >= f64::EPSILON) || (dy.abs() >= f64::EPSILON)).then_some((dx, dy))
}

fn ensure_capture_source_available(
    available_sources: SourceType,
    requested_source: SourceType,
) -> Result<(), MediaError> {
    if available_sources.contains(requested_source) {
        return Ok(());
    }
    let requested = match requested_source {
        SourceType::MONITOR => "monitor",
        SourceType::WINDOW => "window",
        _ => "requested",
    };
    Err(MediaError::Unavailable(format!(
        "ScreenCast portal does not advertise {requested} capture (AvailableSourceTypes={})",
        available_sources.bits()
    )))
}

const MAX_CAPTURE_DIMENSION: u32 = 16_384;
const MAX_CAPTURE_PIXELS: u64 = 16 * 1024 * 1024;

/// Cropping of the source window inside the portal's monitor-sized buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureCrop {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureGeometry {
    width: u32,
    height: u32,
    crop_left: u32,
    crop_top: u32,
    crop_right: u32,
    crop_bottom: u32,
}

fn validate_capture_dimensions(width: u32, height: u32) -> Result<(), MediaError> {
    if width == 0
        || height == 0
        || width > MAX_CAPTURE_DIMENSION
        || height > MAX_CAPTURE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_CAPTURE_PIXELS
    {
        return Err(MediaError::Unavailable(
            "capture dimensions are outside the supported range".to_string(),
        ));
    }
    Ok(())
}

fn capture_geometry(
    stream_size: Option<(i32, i32)>,
    preferred_dimensions: Option<(u32, u32)>,
    crop: Option<CaptureCrop>,
) -> Result<CaptureGeometry, MediaError> {
    let stream = match stream_size {
        Some((width, height)) => {
            let width = u32::try_from(width).map_err(|_| {
                MediaError::Unavailable("portal returned invalid capture width".to_string())
            })?;
            let height = u32::try_from(height).map_err(|_| {
                MediaError::Unavailable("portal returned invalid capture height".to_string())
            })?;
            if width == 0
                || height == 0
                || width > MAX_CAPTURE_DIMENSION
                || height > MAX_CAPTURE_DIMENSION
            {
                return Err(MediaError::Unavailable(
                    "portal capture dimensions are outside the supported range".to_string(),
                ));
            }
            Some((width, height))
        }
        None => None,
    };
    let desired = match (stream, preferred_dimensions) {
        (_, Some((width, height))) => {
            if width == 0 || height == 0 {
                return Err(MediaError::Unavailable(
                    "capture dimensions are outside the supported range".to_string(),
                ));
            }
            (width, height)
        }
        (Some(stream), None) => stream,
        (None, None) => {
            return Err(MediaError::Unavailable(
                "portal did not provide capture dimensions".to_string(),
            ));
        }
    };

    let Some((stream_width, stream_height)) = stream else {
        // Without the portal buffer size, apply the requested crop as-is.
        let crop = crop.unwrap_or(CaptureCrop {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        });
        let width = even_capture_dimension(desired.0);
        let height = even_capture_dimension(desired.1);
        validate_capture_dimensions(width, height)?;
        return Ok(CaptureGeometry {
            width,
            height,
            crop_left: crop.left,
            crop_top: crop.top,
            crop_right: crop.right,
            crop_bottom: crop.bottom,
        });
    };

    let crop = crop.unwrap_or(CaptureCrop {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    });
    let crop_left = crop.left.min(stream_width.saturating_sub(1));
    let crop_top = crop.top.min(stream_height.saturating_sub(1));
    let available_width = stream_width - crop_left;
    let available_height = stream_height - crop_top;
    let width = even_capture_dimension(desired.0.min(available_width));
    let height = even_capture_dimension(desired.1.min(available_height));
    validate_capture_dimensions(width, height)?;
    Ok(CaptureGeometry {
        width,
        height,
        crop_left,
        crop_top,
        crop_right: available_width - width,
        crop_bottom: available_height - height,
    })
}

fn even_capture_dimension(dimension: u32) -> u32 {
    dimension & !1
}

async fn probe_encoder() -> Result<H264Encoder, MediaError> {
    let version = Command::new("gst-launch-1.0")
        .arg("--version")
        .output()
        .await
        .map_err(|err| {
            MediaError::Unavailable(format!("gst-launch-1.0 is not available: {err}"))
        })?;
    if !version.status.success() {
        return Err(MediaError::Unavailable(
            "gst-launch-1.0 failed its version check".to_string(),
        ));
    }
    for element in [
        "pipewiresrc",
        "videoconvert",
        "videocrop",
        "videoscale",
        "h264parse",
        "fdsink",
    ] {
        if !plugin_available(element).await {
            return Err(MediaError::Unavailable(format!(
                "required GStreamer element {element} is not installed"
            )));
        }
    }
    let vaapi = plugin_available("vah264enc").await;
    let software = plugin_available("x264enc").await;
    choose_encoder(vaapi, software)
}

async fn plugin_available(name: &str) -> bool {
    Command::new("gst-inspect-1.0")
        .arg(name)
        .output()
        .await
        .is_ok_and(|output| output.status.success())
}

fn choose_encoder(
    vaapi_available: bool,
    software_available: bool,
) -> Result<H264Encoder, MediaError> {
    if vaapi_available {
        Ok(H264Encoder::Vaapi)
    } else if software_available {
        Ok(H264Encoder::Software)
    } else {
        Err(MediaError::Unavailable(
            "neither vah264enc (VA-API) nor x264enc is installed".to_string(),
        ))
    }
}

fn pipeline_arguments(
    pipewire_fd: i32,
    node_id: u32,
    geometry: CaptureGeometry,
    bitrate_kbps: u32,
    encoder: H264Encoder,
) -> Vec<String> {
    let mut arguments = vec![
        "-q".to_string(),
        "pipewiresrc".to_string(),
        format!("fd={pipewire_fd}"),
        format!("path={node_id}"),
        "do-timestamp=true".to_string(),
        "!".to_string(),
        "queue".to_string(),
        "max-size-buffers=2".to_string(),
        "max-size-bytes=0".to_string(),
        "max-size-time=0".to_string(),
        "leaky=downstream".to_string(),
        "!".to_string(),
        "videoconvert".to_string(),
        "!".to_string(),
        "videocrop".to_string(),
        format!("left={}", geometry.crop_left),
        format!("top={}", geometry.crop_top),
        format!("right={}", geometry.crop_right),
        format!("bottom={}", geometry.crop_bottom),
        "!".to_string(),
        "videoscale".to_string(),
        "!".to_string(),
        format!(
            "video/x-raw,format=NV12,width={},height={}",
            geometry.width, geometry.height
        ),
        "!".to_string(),
        encoder.element().to_string(),
        format!("bitrate={bitrate_kbps}"),
    ];
    match encoder {
        H264Encoder::Vaapi => arguments.push("b-frames=0".to_string()),
        H264Encoder::Software => {
            arguments.push("tune=zerolatency".to_string());
            arguments.push("speed-preset=ultrafast".to_string());
        }
    }
    arguments.extend(
        [
            "!",
            "h264parse",
            "config-interval=-1",
            "!",
            "video/x-h264,stream-format=byte-stream,alignment=au",
            "!",
            "fdsink",
            "fd=1",
            "sync=false",
        ]
        .into_iter()
        .map(str::to_string),
    );
    arguments
}

fn spawn_pipeline(
    pipewire_fd: i32,
    node_id: u32,
    geometry: CaptureGeometry,
    bitrate_kbps: u32,
    encoder: H264Encoder,
) -> Result<(Child, ChildStdout), MediaError> {
    let mut command = Command::new("gst-launch-1.0");
    command.args(pipeline_arguments(
        pipewire_fd,
        node_id,
        geometry,
        bitrate_kbps,
        encoder,
    ));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);

    unsafe {
        command.as_std_mut().pre_exec(move || {
            if libc::fcntl(pipewire_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = command
        .spawn()
        .map_err(|err| MediaError::Pipeline(format!("could not start gst-launch-1.0: {err}")))?;
    let stdout = child.stdout.take().ok_or_else(|| {
        MediaError::Pipeline("gst-launch-1.0 did not expose its encoded output".to_string())
    })?;
    Ok((child, stdout))
}

async fn read_encoded_chunk<R>(reader: &mut R) -> Result<Option<Vec<u8>>, MediaError>
where
    R: AsyncRead + Unpin,
{
    let mut chunk = vec![0; CHUNK_SIZE];
    let read = reader.read(&mut chunk).await?;
    if read == 0 {
        return Ok(None);
    }
    chunk.truncate(read);
    Ok(Some(chunk))
}

struct EncodedOutput<R> {
    reader: R,
    ended: bool,
}

impl<R> EncodedOutput<R>
where
    R: AsyncRead + Unpin,
{
    fn new(reader: R) -> Self {
        Self {
            reader,
            ended: false,
        }
    }

    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MediaError> {
        if self.ended {
            return Ok(None);
        }
        let chunk = read_encoded_chunk(&mut self.reader).await?;
        if chunk.is_none() {
            self.ended = true;
        }
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncWriteExt, duplex};

    use super::{
        CaptureCrop, EncodedOutput, H264Encoder, InputCapabilities, MediaError, capture_geometry,
        choose_encoder, pipeline_arguments, video_bitrate_kbps,
    };

    fn screen_region(
        width: u32,
        height: u32,
        x: i32,
        y: i32,
    ) -> ashpd::desktop::input_capture::Region {
        // Region is constructed by deserializing the portal's D-Bus tuple.
        use ashpd::wire::{LE, serialized::Context, to_bytes};

        to_bytes(Context::new(LE, 0), &(width, height, x, y))
            .unwrap()
            .deserialize()
            .unwrap()
            .0
    }

    #[test]
    fn positions_barriers_on_each_edge_of_an_offset_screen() {
        let region = screen_region(1920, 1080, -1920, 120);
        for (edge, expected) in [
            ("left", (-1920, 120, -1920, 1199)),
            ("right", (0, 120, 0, 1199)),
            ("top", (-1920, 120, -1, 120)),
            ("bottom", (-1920, 1200, -1, 1200)),
        ] {
            assert_eq!(
                super::barrier_position(edge, region).unwrap().as_tuple(),
                expected,
                "{edge}"
            );
        }
    }

    #[test]
    fn rejects_empty_or_unrepresentable_portal_regions_and_unassigned_edges() {
        for (edge, region) in [
            ("left", screen_region(0, 1080, 0, 0)),
            ("top", screen_region(1920, 0, 0, 0)),
            ("right", screen_region(u32::MAX, 1080, 0, 0)),
            ("bottom", screen_region(1920, u32::MAX, 0, 0)),
            ("none", screen_region(1920, 1080, 0, 0)),
        ] {
            assert!(
                matches!(
                    super::barrier_position(edge, region),
                    Err(MediaError::InputUnavailable(_))
                ),
                "unexpected barrier for {edge} on {region:?}"
            );
        }
    }

    #[test]
    fn capture_uses_portal_size_when_no_window_dimensions_are_known() {
        let geometry = capture_geometry(Some((2560, 1440)), None, None).unwrap();
        assert_eq!((geometry.width, geometry.height), (2560, 1440));
        assert_eq!(
            (
                geometry.crop_left,
                geometry.crop_top,
                geometry.crop_right,
                geometry.crop_bottom,
            ),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn capture_requires_portal_dimensions() {
        assert!(matches!(
            capture_geometry(None, None, None),
            Err(MediaError::Unavailable(message))
                if message == "portal did not provide capture dimensions"
        ));
    }

    #[test]
    fn capture_crops_monitor_canvas_to_the_real_window_size() {
        let normal_window = capture_geometry(Some((1920, 1080)), Some((800, 600)), None).unwrap();
        assert_eq!(
            (
                normal_window.width,
                normal_window.height,
                normal_window.crop_left,
                normal_window.crop_top,
                normal_window.crop_right,
                normal_window.crop_bottom,
            ),
            (800, 600, 0, 0, 1120, 480)
        );

        let maximized_above_dock =
            capture_geometry(Some((1920, 1080)), Some((1920, 1000)), None).unwrap();
        assert_eq!(
            (
                maximized_above_dock.width,
                maximized_above_dock.height,
                maximized_above_dock.crop_left,
                maximized_above_dock.crop_top,
                maximized_above_dock.crop_right,
                maximized_above_dock.crop_bottom,
            ),
            (1920, 1000, 0, 0, 0, 80)
        );
    }

    #[test]
    fn capture_clips_window_shadow_with_explicit_crop() {
        let crop = CaptureCrop {
            left: 16,
            top: 14,
            right: 16,
            bottom: 16,
        };
        let geometry = capture_geometry(Some((1920, 1080)), Some((848, 620)), Some(crop)).unwrap();
        assert_eq!(
            (
                geometry.width,
                geometry.height,
                geometry.crop_left,
                geometry.crop_top,
                geometry.crop_right,
                geometry.crop_bottom,
            ),
            (848, 620, 16, 14, 1056, 446)
        );
    }

    #[test]
    fn capture_clamps_window_size_to_stream_and_rounds_to_even_dimensions() {
        let clamped = capture_geometry(Some((1920, 1080)), Some((2400, 700)), None).unwrap();
        assert_eq!(
            (
                clamped.width,
                clamped.height,
                clamped.crop_right,
                clamped.crop_bottom,
            ),
            (1920, 700, 0, 380)
        );

        let rounded = capture_geometry(Some((1920, 1080)), Some((801, 601)), None).unwrap();
        assert_eq!(
            (
                rounded.width,
                rounded.height,
                rounded.crop_right,
                rounded.crop_bottom,
            ),
            (800, 600, 1120, 480)
        );
    }

    #[test]
    fn focused_window_dimensions_work_when_portal_omits_dimensions() {
        let geometry = capture_geometry(None, Some((800, 600)), None).unwrap();
        assert_eq!((geometry.width, geometry.height), (800, 600));
        assert_eq!(
            (
                geometry.crop_left,
                geometry.crop_top,
                geometry.crop_right,
                geometry.crop_bottom,
            ),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn rejects_unsupported_focused_window_dimensions() {
        assert!(capture_geometry(None, Some((0, 600)), None).is_err());
        assert!(capture_geometry(None, Some((16_384, 16_384)), None).is_err());
    }

    #[test]
    fn pipeline_crops_to_window_size_before_scaling_and_encoding() {
        let geometry = capture_geometry(Some((1920, 1080)), Some((800, 600)), None).unwrap();
        let arguments = pipeline_arguments(7, 42, geometry, 12_000, H264Encoder::Vaapi);
        let crop_index = arguments
            .iter()
            .position(|argument| argument == "videocrop")
            .unwrap();
        assert_eq!(arguments[crop_index + 1], "left=0");
        assert_eq!(arguments[crop_index + 2], "top=0");
        assert_eq!(arguments[crop_index + 3], "right=1120");
        assert_eq!(arguments[crop_index + 4], "bottom=480");
        assert!(
            arguments
                .iter()
                .any(|argument| argument == "video/x-raw,format=NV12,width=800,height=600")
        );
        assert!(
            crop_index
                < arguments
                    .iter()
                    .position(|arg| arg == "videoscale")
                    .unwrap()
        );
    }

    #[test]
    fn prefers_vaapi_and_falls_back_to_software() {
        assert_eq!(choose_encoder(true, true).unwrap(), H264Encoder::Vaapi);
        assert_eq!(choose_encoder(false, true).unwrap(), H264Encoder::Software);
        assert!(matches!(
            choose_encoder(false, false),
            Err(MediaError::Unavailable(_))
        ));
    }

    #[test]
    fn encoder_bitrate_scales_with_capture_resolution_and_is_capped() {
        assert_eq!(video_bitrate_kbps(1280, 720), 12_000);
        assert_eq!(video_bitrate_kbps(1920, 1080), 12_000);
        assert_eq!(video_bitrate_kbps(2560, 1440), 21_334);
        assert_eq!(video_bitrate_kbps(16_384, 1024), 50_000);
    }

    #[test]
    fn input_permission_status_describes_partial_and_missing_access() {
        assert_eq!(
            InputCapabilities {
                keyboard: false,
                pointer: false,
            }
            .detail(),
            "keyboard and pointer input are unavailable"
        );
        assert_eq!(
            InputCapabilities {
                keyboard: true,
                pointer: false,
            }
            .detail(),
            "keyboard input is available; pointer input is unavailable"
        );
    }

    #[tokio::test]
    async fn reads_encoded_chunks_until_end_of_stream() {
        let (mut writer, reader) = duplex(8);
        let writer_task = tokio::spawn(async move {
            writer.write_all(b"encoded h264 output").await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let mut source = EncodedOutput::new(reader);
        let mut output = Vec::new();
        while let Some(chunk) = source.next_chunk().await.unwrap() {
            assert!(!chunk.is_empty());
            output.extend(chunk);
        }
        assert!(source.next_chunk().await.unwrap().is_none());
        writer_task.await.unwrap();
        assert_eq!(output, b"encoded h264 output");
    }

    #[test]
    fn maps_normalized_pointer_into_cropped_stream_coordinates() {
        assert_eq!(
            super::stream_pointer_coordinates(0.5, 0.25, 24, 36, 1201, 801),
            (624.0, 236.0)
        );
        assert_eq!(
            super::stream_pointer_coordinates(0.0, 1.0, 0, 0, 1920, 1080),
            (0.0, 1079.0)
        );
    }

    #[test]
    fn computes_relative_pointer_delta_from_normalized_samples() {
        assert_eq!(
            super::relative_pointer_delta(None, (0.5, 0.5), 1000, 500),
            None
        );
        assert_eq!(
            super::relative_pointer_delta(Some((0.25, 0.5)), (0.25, 0.5), 1000, 500),
            None
        );
        assert_eq!(
            super::relative_pointer_delta(Some((0.25, 0.5)), (0.5, 0.25), 1000, 500),
            Some((250.0, -125.0))
        );
    }
}

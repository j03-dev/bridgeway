//! Portal-backed display capture and low-latency H.264 encoding.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::Arc;

use ashpd::desktop::PersistMode;
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, NotifyKeyboardKeysymOptions, NotifyPointerAxisDiscreteOptions,
    NotifyPointerButtonOptions, NotifyPointerMotionAbsoluteOptions, NotifyPointerMotionOptions,
    RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
};
use bridgeway_proto::CHUNK_SIZE;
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

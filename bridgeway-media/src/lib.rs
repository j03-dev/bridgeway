//! Portal-backed display capture and low-latency H.264 encoding.

use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;

use ashpd::desktop::PersistMode;
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, NotifyKeyboardKeysymOptions, NotifyPointerAxisDiscreteOptions,
    NotifyPointerButtonOptions, NotifyPointerMotionAbsoluteOptions, RemoteDesktop,
    SelectDevicesOptions, StartOptions,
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
    session: ashpd::desktop::Session<RemoteDesktop>,
    capabilities: InputCapabilities,
    pipewire_node_id: u32,
}

impl RemoteInputSession {
    pub async fn start(pipewire_node_id: u32) -> Result<Self, MediaError> {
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
        let devices = selected.devices();
        let capabilities = InputCapabilities {
            keyboard: devices.contains(DeviceType::KEYBOARD),
            pointer: devices.contains(DeviceType::POINTER),
        };
        if !capabilities.keyboard && !capabilities.pointer {
            let detail = capabilities.detail();
            let _ = session.close().await;
            return Err(MediaError::InputUnavailable(detail));
        }
        Ok(Self {
            remote,
            session,
            capabilities,
            pipewire_node_id,
        })
    }

    pub fn capabilities(&self) -> InputCapabilities {
        self.capabilities
    }

    pub async fn inject(
        &self,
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
                self.remote
                    .notify_pointer_motion_absolute(
                        &self.session,
                        self.pipewire_node_id,
                        f64::from(x_norm),
                        f64::from(y_norm),
                        NotifyPointerMotionAbsoluteOptions::default(),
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
        self.session
            .close()
            .await
            .map_err(|err| MediaError::InputUnavailable(err.to_string()))
    }
}

/// Active portal and GStreamer capture. Encoded data is read as bounded chunks
/// and can be passed directly to the mesh media stream.
pub struct CaptureSession {
    portal_session: ashpd::desktop::Session<Screencast>,
    _pipewire_fd: std::os::fd::OwnedFd,
    child: Child,
    output: EncodedOutput<ChildStdout>,
    info: CaptureInfo,
}

impl CaptureSession {
    /// Ask the ScreenCast portal to select one window and start encoding it.
    pub async fn start(window_title: impl Into<String>) -> Result<Self, MediaError> {
        Self::start_source(window_title.into(), SourceType::WINDOW, None).await
    }

    /// Start capture using the dimensions of the focused GNOME window.
    pub async fn start_with_dimensions(
        window_title: impl Into<String>,
        dimensions: (u32, u32),
    ) -> Result<Self, MediaError> {
        Self::start_source(window_title.into(), SourceType::WINDOW, Some(dimensions)).await
    }

    async fn start_source(
        window_title: String,
        source: SourceType,
        preferred_dimensions: Option<(u32, u32)>,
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
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(|err| MediaError::Portal(err.to_string()))?;

        let selected = async {
            let options = SelectSourcesOptions::default()
                .set_cursor_mode(CursorMode::METADATA)
                .set_sources(source)
                .set_multiple(false)
                .set_persist_mode(PersistMode::DoNot);
            portal
                .select_sources(&session, options)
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
            let (width, height) = capture_dimensions(stream.size(), preferred_dimensions)?;
            let node_id = stream.pipe_wire_node_id();
            let pipewire_fd = portal
                .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                .await
                .map_err(|err| MediaError::Portal(err.to_string()))?;
            Ok::<_, MediaError>((node_id, width, height, pipewire_fd))
        }
        .await;

        let (node_id, width, height, pipewire_fd) = match selected {
            Ok(selected) => selected,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };
        let bitrate_kbps = video_bitrate_kbps(width, height);
        let (child, stdout) = match spawn_pipeline(
            pipewire_fd.as_fd().as_raw_fd(),
            node_id,
            width,
            height,
            bitrate_kbps,
            encoder,
        ) {
            Ok(child) => child,
            Err(err) => {
                let _ = session.close().await;
                return Err(err);
            }
        };
        tracing::info!(
            node_id,
            width,
            height,
            bitrate_kbps,
            ?encoder,
            ?source,
            "portal capture started"
        );

        Ok(Self {
            portal_session: session,
            _pipewire_fd: pipewire_fd,
            child,
            output: EncodedOutput::new(stdout),
            info: CaptureInfo {
                window_title: window_title.into(),
                width,
                height,
                codec: "video/x-h264".to_string(),
                encoder,
                pipewire_node_id: node_id,
            },
        })
    }

    pub fn info(&self) -> &CaptureInfo {
        &self.info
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
        self.portal_session
            .close()
            .await
            .map_err(|err| MediaError::Portal(err.to_string()))
    }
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

fn capture_dimensions(
    stream_size: Option<(i32, i32)>,
    preferred_dimensions: Option<(u32, u32)>,
) -> Result<(u32, u32), MediaError> {
    let dimensions = if let Some((width, height)) = stream_size {
        (
            u32::try_from(width).map_err(|_| {
                MediaError::Unavailable("portal returned invalid capture width".to_string())
            })?,
            u32::try_from(height).map_err(|_| {
                MediaError::Unavailable("portal returned invalid capture height".to_string())
            })?,
        )
    } else if let Some(dimensions) = preferred_dimensions {
        dimensions
    } else {
        return Err(MediaError::Unavailable(
            "portal did not provide capture dimensions".to_string(),
        ));
    };
    let (width, height) = dimensions;
    if width == 0
        || height == 0
        || width > 16_384
        || height > 16_384
        || u64::from(width) * u64::from(height) > 16_777_216
    {
        return Err(MediaError::Unavailable(
            "capture dimensions are outside the supported range".to_string(),
        ));
    }
    Ok((width, height))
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

fn spawn_pipeline(
    pipewire_fd: i32,
    node_id: u32,
    width: u32,
    height: u32,
    bitrate_kbps: u32,
    encoder: H264Encoder,
) -> Result<(Child, ChildStdout), MediaError> {
    let mut command = Command::new("gst-launch-1.0");
    command.args(["-q", "pipewiresrc"]);
    command
        .arg(format!("fd={pipewire_fd}"))
        .arg(format!("path={node_id}"))
        .args([
            "do-timestamp=true",
            "!",
            "queue",
            "max-size-buffers=2",
            "max-size-bytes=0",
            "max-size-time=0",
            "leaky=downstream",
            "!",
            "videoconvert",
            "!",
            "videoscale",
            "!",
        ])
        .arg(format!(
            "video/x-raw,format=NV12,width={width},height={height}"
        ))
        .arg("!")
        .arg(encoder.element())
        .arg(format!("bitrate={bitrate_kbps}"));
    match encoder {
        H264Encoder::Vaapi => {
            command.arg("b-frames=0");
        }
        H264Encoder::Software => {
            command.args(["tune=zerolatency", "speed-preset=ultrafast"]);
        }
    }
    command
        .args([
            "!",
            "h264parse",
            "config-interval=-1",
            "!",
            "video/x-h264,stream-format=byte-stream,alignment=au",
            "!",
            "fdsink",
            "fd=1",
            "sync=false",
        ])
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
        EncodedOutput, H264Encoder, InputCapabilities, MediaError, capture_dimensions,
        choose_encoder, video_bitrate_kbps,
    };

    #[test]
    fn capture_uses_portal_size_when_available() {
        assert_eq!(
            capture_dimensions(Some((2560, 1440)), None).unwrap(),
            (2560, 1440)
        );
    }

    #[test]
    fn capture_requires_portal_dimensions() {
        assert!(matches!(
            capture_dimensions(None, None),
            Err(MediaError::Unavailable(message))
                if message == "portal did not provide capture dimensions"
        ));
    }

    #[test]
    fn portal_dimensions_take_priority_over_logical_window_geometry() {
        assert_eq!(
            capture_dimensions(Some((1920, 1080)), Some((800, 600))).unwrap(),
            (1920, 1080)
        );
    }

    #[test]
    fn focused_window_dimensions_work_when_portal_omits_dimensions() {
        assert_eq!(
            capture_dimensions(None, Some((800, 600))).unwrap(),
            (800, 600)
        );
    }

    #[test]
    fn rejects_unsupported_focused_window_dimensions() {
        assert!(capture_dimensions(None, Some((0, 600))).is_err());
        assert!(capture_dimensions(None, Some((16_384, 16_384))).is_err());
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
}

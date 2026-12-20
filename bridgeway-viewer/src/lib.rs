//! Receiver-side window-cast state and optional GTK4 viewer.

use bridgeway_proto::InputEventType;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowOffer {
    pub from_device: String,
    pub session_id: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

impl WindowOffer {
    pub fn new(
        from_device: String,
        session_id: String,
        title: String,
        width: u32,
        height: u32,
    ) -> Result<Self, ViewerError> {
        let pixels = u64::from(width) * u64::from(height);
        if from_device.trim().is_empty()
            || session_id.trim().is_empty()
            || session_id.len() > 128
            || title.len() > 1024
            || width == 0
            || height == 0
            || width > 16_384
            || height > 16_384
            || pixels > 16_777_216
        {
            return Err(ViewerError::InvalidOffer);
        }
        Ok(Self {
            from_device,
            session_id,
            title,
            width,
            height,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewerMessage {
    Ready,
    Stop,
    Ended,
    Input {
        event_type: InputEventType,
        x_norm: f32,
        y_norm: f32,
        button_or_key: u32,
        state: u8,
    },
}

#[cfg(any(feature = "gtk-ui", test))]
fn gtk_application_arguments(arguments: impl IntoIterator<Item = String>) -> Vec<String> {
    arguments.into_iter().take(1).collect()
}

#[cfg(any(feature = "gtk-ui", test))]
fn fitted_window_size(
    source_width: u32,
    source_height: u32,
    max_width: u32,
    max_height: u32,
) -> (u32, u32) {
    let scale = (f64::from(max_width) / f64::from(source_width))
        .min(f64::from(max_height) / f64::from(source_height))
        .min(1.0);
    (
        (f64::from(source_width) * scale).round().max(1.0) as u32,
        (f64::from(source_height) * scale).round().max(1.0) as u32,
    )
}

#[cfg(any(feature = "gtk-ui", test))]
fn source_covers_monitor(
    source_width: u32,
    source_height: u32,
    monitor_width: u32,
    monitor_height: u32,
    scale_factor: i32,
) -> bool {
    let scale = u32::try_from(scale_factor.max(1)).unwrap_or(1);
    source_width >= monitor_width.saturating_mul(scale)
        && source_height >= monitor_height.saturating_mul(scale)
}

#[cfg(any(feature = "gtk-ui", test))]
fn normalize_pointer(
    x: f64,
    y: f64,
    widget_width: f64,
    widget_height: f64,
    frame_width: u32,
    frame_height: u32,
) -> Option<(f32, f32)> {
    if !x.is_finite()
        || !y.is_finite()
        || !widget_width.is_finite()
        || !widget_height.is_finite()
        || widget_width <= 0.0
        || widget_height <= 0.0
        || frame_width == 0
        || frame_height == 0
    {
        return None;
    }
    let scale =
        (widget_width / f64::from(frame_width)).min(widget_height / f64::from(frame_height));
    let image_width = f64::from(frame_width) * scale;
    let image_height = f64::from(frame_height) * scale;
    let left = (widget_width - image_width) / 2.0;
    let top = (widget_height - image_height) / 2.0;
    if x < left || y < top || x >= left + image_width || y >= top + image_height {
        return None;
    }
    Some((
        (((x - left) / image_width) as f32).clamp(0.0, 1.0),
        (((y - top) / image_height) as f32).clamp(0.0, 1.0),
    ))
}

/// Convert a GTK scroll delta into bounded discrete steps accepted by the mesh protocol.
#[cfg(any(feature = "gtk-ui", test))]
fn quantize_scroll_steps(delta: f64) -> Option<i32> {
    if !delta.is_finite() || delta.abs() < f64::EPSILON {
        return None;
    }
    let steps = if delta.round() == 0.0 {
        delta.signum() as i32
    } else {
        delta.round() as i32
    };
    Some(steps.clamp(-20, 20))
}

#[cfg(any(feature = "gtk-ui", test))]
fn decoder_pipeline_arguments(decoder: &str, dimensions: &str) -> Vec<String> {
    [
        "-q",
        "fdsrc",
        "fd=0",
        "do-timestamp=true",
        "!",
        "h264parse",
        "!",
        decoder,
        "!",
        "videoconvert",
        "!",
        "videoscale",
        "!",
        dimensions,
        "!",
        "fdsink",
        "fd=1",
        "sync=false",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerState {
    Playing,
    Closed,
    StreamEnded,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ViewerError {
    #[error("invalid incoming window-cast metadata")]
    InvalidOffer,
    #[error("invalid viewer state transition from {0:?}")]
    InvalidTransition(ViewerState),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerSession {
    offer: WindowOffer,
    state: ViewerState,
}

impl ViewerSession {
    pub fn new(offer: WindowOffer) -> Self {
        Self {
            offer,
            state: ViewerState::Playing,
        }
    }

    pub fn offer(&self) -> &WindowOffer {
        &self.offer
    }

    pub fn state(&self) -> ViewerState {
        self.state
    }

    pub fn close(&mut self) -> Result<(), ViewerError> {
        match self.state {
            ViewerState::Playing | ViewerState::StreamEnded => self.state = ViewerState::Closed,
            state => return Err(ViewerError::InvalidTransition(state)),
        }
        Ok(())
    }

    pub fn stream_ended(&mut self) -> Result<(), ViewerError> {
        if self.state != ViewerState::Playing {
            return Err(ViewerError::InvalidTransition(self.state));
        }
        self.state = ViewerState::StreamEnded;
        Ok(())
    }
}

#[cfg(feature = "gtk-ui")]
pub mod gtk_ui {
    use std::cell::{Cell, RefCell};
    use std::io::{self, Read, Write};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::time::Duration;

    use gtk4::glib::translate::IntoGlib;
    use gtk4::prelude::*;

    use bridgeway_proto::InputEventType;

    use crate::{ViewerMessage, WindowOffer};

    pub fn run(offer: WindowOffer) -> Result<(), String> {
        let frame_size = (offer.width as usize)
            .checked_mul(offer.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| "window dimensions overflow the decoded frame size".to_string())?;
        let (frame_tx, frame_rx) = mpsc::sync_channel(1);
        let decoder_child = Rc::new(RefCell::new(None));
        let frame_thread = Rc::new(RefCell::new(None));
        let decoder_child_for_cleanup = decoder_child.clone();
        let frame_thread_for_cleanup = frame_thread.clone();
        let decoder = choose_decoder()?;
        let (child, stdout) = start_decoder(&offer, decoder)?;
        *decoder_child.borrow_mut() = Some(child);
        *frame_thread.borrow_mut() = Some(std::thread::spawn(move || {
            read_frames(stdout, frame_size, frame_tx)
        }));

        let app = gtk4::Application::builder()
            .application_id("org.bridgeway.Viewer")
            .build();
        let (max_width, max_height, monitor_scale) = primary_monitor_geometry();
        let (viewer_width, viewer_height) =
            crate::fitted_window_size(offer.width, offer.height, max_width, max_height);
        let fullscreen = crate::source_covers_monitor(
            offer.width,
            offer.height,
            max_width,
            max_height,
            monitor_scale,
        );
        let activation_offer = offer.clone();
        let frame_rx = Rc::new(RefCell::new(frame_rx));
        app.connect_activate(move |app| {
            let window = gtk4::ApplicationWindow::builder()
                .application(app)
                .title(&activation_offer.title)
                .decorated(false)
                .default_width(viewer_width as i32)
                .default_height(viewer_height as i32)
                .build();
            let picture = gtk4::Picture::new();
            picture.set_keep_aspect_ratio(true);
            picture.set_focusable(true);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            window.set_child(Some(&picture));

            let terminal_sent = Rc::new(Cell::new(false));
            let terminal_for_close = terminal_sent.clone();
            window.connect_close_request(move |_| {
                if !terminal_for_close.replace(true) {
                    emit_message(&ViewerMessage::Stop);
                }
                gtk4::glib::Propagation::Proceed
            });

            let last_pointer = Rc::new(Cell::new((0.5_f32, 0.5_f32)));
            let motion_pointer = last_pointer.clone();
            let motion_offer = activation_offer.clone();
            let motion_picture = picture.clone();
            let motion = gtk4::EventControllerMotion::new();
            motion.connect_motion(move |_controller, x, y| {
                let Some((x_norm, y_norm)) = normalized_pointer(
                    &motion_picture,
                    x,
                    y,
                    motion_offer.width,
                    motion_offer.height,
                ) else {
                    return;
                };
                motion_pointer.set((x_norm, y_norm));
                emit_message(&ViewerMessage::Input {
                    event_type: InputEventType::Motion,
                    x_norm,
                    y_norm,
                    button_or_key: 0,
                    state: 0,
                });
            });
            picture.add_controller(motion);

            let click_pointer = last_pointer.clone();
            let click_offer = activation_offer.clone();
            let click_picture = picture.clone();
            let click = gtk4::GestureClick::new();
            click.connect_pressed(move |gesture, _presses, x, y| {
                click_picture.grab_focus();
                let Some(button) = linux_button_code(gesture.current_button()) else {
                    return;
                };
                let Some((x_norm, y_norm)) =
                    normalized_pointer(&click_picture, x, y, click_offer.width, click_offer.height)
                else {
                    return;
                };
                click_pointer.set((x_norm, y_norm));
                emit_message(&ViewerMessage::Input {
                    event_type: InputEventType::Button,
                    x_norm,
                    y_norm,
                    button_or_key: button,
                    state: 1,
                });
            });
            let release_pointer = last_pointer.clone();
            let release_offer = activation_offer.clone();
            let release_picture = picture.clone();
            click.connect_released(move |gesture, _presses, x, y| {
                let Some(button) = linux_button_code(gesture.current_button()) else {
                    return;
                };
                let Some((x_norm, y_norm)) = normalized_pointer(
                    &release_picture,
                    x,
                    y,
                    release_offer.width,
                    release_offer.height,
                ) else {
                    return;
                };
                release_pointer.set((x_norm, y_norm));
                emit_message(&ViewerMessage::Input {
                    event_type: InputEventType::Button,
                    x_norm,
                    y_norm,
                    button_or_key: button,
                    state: 0,
                });
            });
            picture.add_controller(click);

            let scroll_pointer = last_pointer.clone();
            let scroll =
                gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
            scroll.connect_scroll(move |_controller, dx, dy| {
                let (x_norm, y_norm) = scroll_pointer.get();
                for (delta, axis) in [(dy, 0_u8), (dx, 1_u8)] {
                    let Some(steps) = crate::quantize_scroll_steps(delta) else {
                        continue;
                    };
                    emit_message(&ViewerMessage::Input {
                        event_type: InputEventType::Scroll,
                        x_norm,
                        y_norm,
                        button_or_key: steps as u32,
                        state: axis,
                    });
                }
                gtk4::glib::Propagation::Stop
            });
            picture.add_controller(scroll);

            let key_pointer = last_pointer.clone();
            let keys = gtk4::EventControllerKey::new();
            keys.connect_key_pressed(move |_controller, keyval, _keycode, _modifiers| {
                let (x_norm, y_norm) = key_pointer.get();
                let keysym: u32 = keyval.into_glib();
                emit_message(&ViewerMessage::Input {
                    event_type: InputEventType::Key,
                    x_norm,
                    y_norm,
                    button_or_key: keysym,
                    state: 1,
                });
                gtk4::glib::Propagation::Stop
            });
            let key_pointer = last_pointer.clone();
            keys.connect_key_released(move |_controller, keyval, _keycode, _modifiers| {
                let (x_norm, y_norm) = key_pointer.get();
                let keysym: u32 = keyval.into_glib();
                emit_message(&ViewerMessage::Input {
                    event_type: InputEventType::Key,
                    x_norm,
                    y_norm,
                    button_or_key: keysym,
                    state: 0,
                });
            });
            window.add_controller(keys);

            let picture_for_frames = picture.clone();
            let frame_rx = frame_rx.clone();
            let terminal_for_frames = terminal_sent.clone();
            let app_for_frames = app.clone();
            let frame_width = activation_offer.width as i32;
            let frame_height = activation_offer.height as i32;
            let frame_stride = activation_offer.width as usize * 4;
            gtk4::glib::timeout_add_local(Duration::from_millis(16), move || {
                let mut latest = None;
                let mut stream_ended = false;
                loop {
                    let result = frame_rx.borrow().try_recv();
                    match result {
                        Ok(frame) => latest = Some(frame),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            stream_ended = true;
                            break;
                        }
                    }
                }
                if let Some(frame) = latest {
                    let bytes = gtk4::glib::Bytes::from_owned(frame);
                    let texture = gtk4::gdk::MemoryTexture::new(
                        frame_width,
                        frame_height,
                        gtk4::gdk::MemoryFormat::B8g8r8a8,
                        &bytes,
                        frame_stride,
                    );
                    picture_for_frames.set_paintable(Some(&texture));
                }
                if stream_ended && !terminal_for_frames.replace(true) {
                    emit_message(&ViewerMessage::Ended);
                    app_for_frames.quit();
                    return gtk4::glib::ControlFlow::Break;
                }
                gtk4::glib::ControlFlow::Continue
            });
            window.present();
            if fullscreen {
                window.fullscreen();
            }
            picture.grab_focus();
            emit_message(&ViewerMessage::Ready);
        });
        let gtk_arguments = crate::gtk_application_arguments(std::env::args());
        let gtk_arguments: Vec<&str> = gtk_arguments.iter().map(String::as_str).collect();
        app.run_with_args(&gtk_arguments);

        if let Some(mut child) = decoder_child_for_cleanup.borrow_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(frame_thread) = frame_thread_for_cleanup.borrow_mut().take() {
            let _ = frame_thread.join();
        }
        Ok(())
    }

    fn choose_decoder() -> Result<&'static str, String> {
        if !plugin_available("h264parse")
            || !plugin_available("videoconvert")
            || !plugin_available("videoscale")
            || !plugin_available("fdsink")
        {
            return Err("GStreamer is missing an H.264 viewer pipeline element".to_string());
        }
        if plugin_available("avdec_h264") {
            Ok("avdec_h264")
        } else if plugin_available("openh264dec") {
            Ok("openh264dec")
        } else {
            Err("GStreamer has no H.264 decoder (avdec_h264 or openh264dec)".to_string())
        }
    }

    fn primary_monitor_geometry() -> (u32, u32, i32) {
        let Some(display) = gtk4::gdk::Display::default() else {
            return (1280, 900, 1);
        };
        let monitors = display.monitors();
        let Some(monitor) = monitors
            .item(0)
            .and_then(|item| item.downcast::<gtk4::gdk::Monitor>().ok())
        else {
            return (1280, 900, 1);
        };
        let geometry = monitor.geometry();
        (
            u32::try_from(geometry.width()).unwrap_or(1280).max(1),
            u32::try_from(geometry.height()).unwrap_or(900).max(1),
            monitor.scale_factor().max(1),
        )
    }

    fn plugin_available(name: &str) -> bool {
        Command::new("gst-inspect-1.0")
            .arg(name)
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn start_decoder(offer: &WindowOffer, decoder: &str) -> Result<(Child, ChildStdout), String> {
        let dimensions = format!(
            "video/x-raw,format=BGRA,width={},height={}",
            offer.width, offer.height
        );
        let mut child = Command::new("gst-launch-1.0")
            .args(crate::decoder_pipeline_arguments(decoder, &dimensions))
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|err| format!("could not start GStreamer H.264 decoder: {err}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "GStreamer decoder did not expose raw frames".to_string())?;
        Ok((child, stdout))
    }

    fn read_frames(mut stdout: ChildStdout, frame_size: usize, tx: mpsc::SyncSender<Vec<u8>>) {
        loop {
            let mut frame = vec![0; frame_size];
            match stdout.read_exact(&mut frame) {
                Ok(_) => {
                    if tx.try_send(frame).is_err() {
                        continue;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return,
                Err(_) => return,
            }
        }
    }

    fn normalized_pointer(
        picture: &gtk4::Picture,
        x: f64,
        y: f64,
        frame_width: u32,
        frame_height: u32,
    ) -> Option<(f32, f32)> {
        crate::normalize_pointer(
            x,
            y,
            f64::from(picture.width()),
            f64::from(picture.height()),
            frame_width,
            frame_height,
        )
    }

    fn linux_button_code(button: u32) -> Option<u32> {
        match button {
            1 => Some(0x110),
            2 => Some(0x112),
            3 => Some(0x111),
            8 => Some(0x116),
            9 => Some(0x115),
            _ => None,
        }
    }

    fn emit_message(message: &ViewerMessage) {
        let mut stdout = io::stdout().lock();
        if let Ok(line) = serde_json::to_string(message) {
            let _ = writeln!(stdout, "{line}");
        }
        let _ = stdout.flush();
    }
}

#[cfg(test)]
mod tests {
    use bridgeway_proto::InputEventType;

    use super::{
        ViewerMessage, ViewerSession, ViewerState, WindowOffer, decoder_pipeline_arguments,
        fitted_window_size, gtk_application_arguments, normalize_pointer, quantize_scroll_steps,
        source_covers_monitor,
    };

    fn offer() -> WindowOffer {
        WindowOffer::new(
            "source-pc".to_string(),
            "cast-1".to_string(),
            "Editor".to_string(),
            1920,
            1080,
        )
        .unwrap()
    }

    #[test]
    fn normalized_pointer_maps_through_a_letterboxed_image() {
        assert_eq!(
            normalize_pointer(500.0, 500.0, 1000.0, 1000.0, 1920, 1080),
            Some((0.5, 0.5))
        );
        assert_eq!(
            normalize_pointer(500.0, 100.0, 1000.0, 1000.0, 1920, 1080),
            None
        );
        assert_eq!(
            normalize_pointer(500.0, 218.75, 1000.0, 1000.0, 1920, 1080),
            Some((0.5, 0.0))
        );
        assert_eq!(normalize_pointer(50.0, 250.0, 1000.0, 500.0, 4, 3), None);
        assert_eq!(
            normalize_pointer(f64::NAN, 250.0, 1000.0, 500.0, 1920, 1080),
            None
        );
    }

    #[test]
    fn scroll_steps_ignore_non_finite_and_clamp_smooth_deltas() {
        assert_eq!(quantize_scroll_steps(0.0), None);
        assert_eq!(quantize_scroll_steps(f64::NAN), None);
        assert_eq!(quantize_scroll_steps(f64::INFINITY), None);
        assert_eq!(quantize_scroll_steps(0.2), Some(1));
        assert_eq!(quantize_scroll_steps(-0.2), Some(-1));
        assert_eq!(quantize_scroll_steps(42.7), Some(20));
        assert_eq!(quantize_scroll_steps(-85.0), Some(-20));
    }

    #[test]
    fn gtk_arguments_exclude_viewer_options() {
        let arguments = [
            "bridgeway-viewer",
            "--from",
            "source-pc",
            "--session",
            "cast-1",
        ]
        .into_iter()
        .map(str::to_owned);

        assert_eq!(
            gtk_application_arguments(arguments),
            vec!["bridgeway-viewer".to_owned()]
        );
    }

    #[test]
    fn viewer_uses_fullscreen_only_when_source_covers_the_monitor() {
        assert!(source_covers_monitor(1920, 1080, 1920, 1080, 1));
        assert!(!source_covers_monitor(1920, 1048, 1920, 1080, 1));
        assert!(source_covers_monitor(3840, 2160, 1920, 1080, 2));
        assert!(!source_covers_monitor(1920, 1080, 1920, 1080, 2));
    }

    #[test]
    fn viewer_size_preserves_source_aspect_and_fits_available_space() {
        assert_eq!(fitted_window_size(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fitted_window_size(1920, 1080, 1280, 900), (1280, 720));
        assert_eq!(fitted_window_size(1080, 1920, 900, 1200), (675, 1200));
    }

    #[test]
    fn decoder_pipeline_connects_raw_video_caps_with_a_separator() {
        let arguments = decoder_pipeline_arguments(
            "avdec_h264",
            "video/x-raw,format=BGRA,width=1920,height=1080",
        );
        let caps_index = arguments
            .iter()
            .position(|argument| argument.starts_with("video/x-raw"))
            .unwrap();

        assert_eq!(arguments[caps_index - 1], "!");
        assert_eq!(arguments[caps_index + 1], "!");
    }

    #[test]
    fn viewer_starts_playing_and_stream_shutdown_follow_session_state() {
        let mut viewer = ViewerSession::new(offer());
        assert_eq!(viewer.state(), ViewerState::Playing);
        viewer.stream_ended().unwrap();
        assert_eq!(viewer.state(), ViewerState::StreamEnded);
        viewer.close().unwrap();
        assert_eq!(viewer.state(), ViewerState::Closed);
    }

    #[test]
    fn viewer_close_is_terminal() {
        let mut closed = ViewerSession::new(offer());
        closed.close().unwrap();
        assert_eq!(closed.state(), ViewerState::Closed);
        assert!(closed.stream_ended().is_err());
    }

    #[test]
    fn rejects_invalid_window_dimensions() {
        assert!(
            WindowOffer::new(
                "source-pc".to_string(),
                "cast-1".to_string(),
                "Editor".to_string(),
                0,
                1080,
            )
            .is_err()
        );
        assert!(
            WindowOffer::new(
                "source-pc".to_string(),
                "cast-1".to_string(),
                "Editor".to_string(),
                16_384,
                16_384,
            )
            .is_err()
        );
    }

    #[test]
    fn viewer_control_and_input_messages_round_trip() {
        let messages = [
            ViewerMessage::Ready,
            ViewerMessage::Stop,
            ViewerMessage::Ended,
            ViewerMessage::Input {
                event_type: InputEventType::Button,
                x_norm: 0.25,
                y_norm: 0.75,
                button_or_key: 0x110,
                state: 1,
            },
        ];
        for message in messages {
            let encoded = serde_json::to_string(&message).unwrap();
            let decoded: ViewerMessage = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, message);
        }
    }
}

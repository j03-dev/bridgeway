//! Wire frames and length-prefixed codec shared by Bridgeway peers.
//!
//! Stream 0 is a bidirectional control stream carrying [`Frame`] values.
//! Data streams carry a header followed by raw/zstd chunks or media packets.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Control stream number for all [`Frame`] messages.
pub const CONTROL_STREAM: u64 = 0;

/// Guard against absurd frame lengths from a malformed or hostile peer.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Capabilities advertised in [`Frame::Hello`] (bit flags).
pub mod capabilities {
    pub const CLIPBOARD: u64 = 1 << 0;
    pub const FILE_TRANSFER: u64 = 1 << 1;
    pub const WINDOW_CAST: u64 = 1 << 2;
    pub const INPUT_RELAY: u64 = 1 << 4;
    pub const INPUT_CONTROL: u64 = 1 << 5;
}

/// Target uncompressed size of a file-transfer chunk.
pub const CHUNK_SIZE: usize = 64 * 1024;

/// Upper bound for a single encoded chunk length prefix (larger than
/// [`CHUNK_SIZE`] to leave room for zstd framing).
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;

/// Upper bound for a clipboard payload accepted from or sent to a peer.
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;

/// Upper bound for the number of files in one clipboard file offer.
pub const MAX_CLIPBOARD_FILES: usize = 32;

/// Messages exchanged on the bidirectional control stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Frame {
    /// First message on a fresh connection.
    Hello {
        device_id: String,
        hostname: String,
        beacon_token: String,
        capabilities: u64,
        cert_fingerprint: String,
    },
    /// Phase 1 peer state, used to drive the D-Bus/CLI status view.
    PeerStatus {
        device_id: String,
        hostname: String,
        online: bool,
        nearby: bool,
    },
    /// Universal Clipboard announcement (Phase 2).
    ClipboardOffer {
        offer_id: String,
        mime_types: Vec<String>,
        byte_size: u64,
        sha256: String,
    },
    /// Lazy clipboard payload request (Phase 2).
    ClipboardRequest { offer_id: String, mime_type: String },
    /// Window/screen cast announcement (Phase 4).
    CastOffer {
        session_id: String,
        kind: CastKind,
        title: String,
        width: u32,
        height: u32,
        codec: String,
    },
    /// Receiver answer to a [`Frame::CastOffer`].
    CastAck { session_id: String, accepted: bool },
    /// Normalized input event relayed over the control stream (Phase 4–5).
    InputEvent {
        session_id: String,
        event_type: InputEventType,
        x_norm: f32,
        y_norm: f32,
        button_or_key: u32,
        state: u8,
    },
    /// Clipboard file list announcement; file contents remain on the source
    /// until the receiver requests them for a paste.
    ClipboardFilesOffer {
        offer_id: String,
        files: Vec<ClipboardFileInfo>,
    },
    /// Request the files from a previously announced clipboard file list.
    ClipboardFilesRequest { offer_id: String },
    /// Stop an active or pending cast session.
    CastStop { session_id: String },
    /// Universal Control: the sender assigned `edge` of its own screens to the
    /// receiver. `device_id` is the sender's device id.
    EdgeAssignment { device_id: String, edge: String },
    /// Universal Control: the sender captured the pointer at its `edge` and
    /// wants to drive the receiver's pointer.
    InputHandoff {
        session_id: String,
        edge: String,
        width: u32,
        height: u32,
    },
    /// Receiver answer to [`Frame::InputHandoff`].
    InputHandoffAck { session_id: String, accepted: bool },
    /// Universal Control: end an input session (sent by either peer).
    InputRelease { session_id: String },
    /// Universal Control: relative pointer motion in logical pixels.
    PointerMotion {
        session_id: String,
        dx: f32,
        dy: f32,
    },
    /// Universal Control: pointer button press (Linux input button code).
    PointerButton {
        session_id: String,
        button: u32,
        pressed: bool,
    },
    /// Universal Control: pointer scroll steps.
    PointerAxis {
        session_id: String,
        axis: PointerAxis,
        steps: i32,
    },
    /// Universal Control: keyboard key press/release (evdev keycode).
    KeyboardKey {
        session_id: String,
        keycode: u32,
        pressed: bool,
    },
}

/// Scroll axis for [`Frame::PointerAxis`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerAxis {
    Vertical,
    Horizontal,
}

/// Kind of a cast session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CastKind {
    Window,
    Screen,
}

/// Type of a relayed input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEventType {
    Motion,
    Button,
    Scroll,
    Key,
}

/// Compression applied to the payload chunks of a file transfer stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Compression {
    /// Payload chunks are written as-is (already-compressed formats).
    #[default]
    None,
    /// Each payload chunk is independently zstd-compressed.
    Zstd,
}

/// Header preceding a file transfer data stream (Phase 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStreamHeader {
    pub transfer_id: String,
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub auto_open: bool,
    pub compression: Compression,
}

/// Header preceding a clipboard payload data stream (Phase 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPayloadHeader {
    pub offer_id: String,
    pub mime_type: String,
    pub total_bytes: u64,
}

/// Header preceding a clipboard file transfer data stream (Phase 2 file
/// clipboard): one stream per file copied from a file manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFileHeader {
    pub offer_id: String,
    pub file_index: u32,
    pub file_count: u32,
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub compression: Compression,
}

/// Metadata advertised for a copied file before its bytes are requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFileInfo {
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: u64,
}

/// Tagged header identifying the kind of unidirectional data stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DataStreamHeader {
    File(FileStreamHeader),
    Clipboard(ClipboardPayloadHeader),
    ClipboardFile(ClipboardFileHeader),
    Media(MediaStreamHeader),
}

/// Header preceding a media data stream (Phase 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaStreamHeader {
    pub session_id: String,
    pub codec: String,
}

/// Encoding/decoding failures for the length-prefixed framing.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame of {0} bytes exceeds limit of {MAX_FRAME_BYTES}")]
    FrameTooLarge(usize),
    #[error("empty frame")]
    EmptyFrame,
    #[error("serialization error: {0}")]
    Codec(String),
}

impl From<postcard::Error> for ProtocolError {
    fn from(err: postcard::Error) -> Self {
        Self::Codec(err.to_string())
    }
}

/// Serialize `frame` and write it with a little-endian `u32` length prefix.
pub async fn write_frame<W, T>(writer: &mut W, frame: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = postcard::to_allocvec(frame).map_err(|e| ProtocolError::Codec(e.to_string()))?;
    let len =
        u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge(payload.len()))?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Write one file-transfer payload chunk with a little-endian `u32` length
/// prefix.
pub async fn write_chunk<W>(writer: &mut W, chunk: &[u8]) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
{
    if chunk.is_empty() {
        return Ok(());
    }
    if chunk.len() > MAX_CHUNK_BYTES {
        return Err(ProtocolError::FrameTooLarge(chunk.len()));
    }
    let len = u32::try_from(chunk.len()).map_err(|_| ProtocolError::FrameTooLarge(chunk.len()))?;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(chunk).await?;
    Ok(())
}

/// Read one payload chunk. Returns `Ok(None)` on a clean end of stream.
pub async fn read_chunk<R>(reader: &mut R) -> Result<Option<Vec<u8>>, ProtocolError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    let mut filled = 0;
    while filled < len_buf.len() {
        let n = reader.read(&mut len_buf[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(ProtocolError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated chunk length",
            )));
        }
        filled += n;
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(ProtocolError::EmptyFrame);
    }
    if len > MAX_CHUNK_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut chunk = vec![0u8; len];
    reader.read_exact(&mut chunk).await?;
    Ok(Some(chunk))
}

/// Read a length prefix and deserialize one frame.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(ProtocolError::EmptyFrame);
    }
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    postcard::from_bytes(&payload).map_err(|e| ProtocolError::Codec(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn hello_round_trip() {
        let (mut a, mut b) = duplex(4096);
        let frame = Frame::Hello {
            device_id: "dev-a".into(),
            hostname: "laptop-a".into(),
            beacon_token: "abcd".into(),
            capabilities: capabilities::CLIPBOARD | capabilities::FILE_TRANSFER,
            cert_fingerprint: "00ff".into(),
        };
        write_frame(&mut a, &frame).await.unwrap();
        let decoded: Frame = read_frame(&mut b).await.unwrap();
        assert_eq!(decoded, frame);
    }

    #[tokio::test]
    async fn clipboard_file_offer_round_trip() {
        let (mut a, mut b) = duplex(4096);
        let frame = Frame::ClipboardFilesOffer {
            offer_id: "offer-1".into(),
            files: vec![ClipboardFileInfo {
                filename: "report.txt".into(),
                mime_type: "text/plain".into(),
                total_bytes: 12,
            }],
        };
        write_frame(&mut a, &frame).await.unwrap();
        let decoded: Frame = read_frame(&mut b).await.unwrap();
        assert_eq!(decoded, frame);
    }

    #[tokio::test]
    async fn cast_control_and_media_headers_round_trip() {
        let frames = [
            Frame::CastOffer {
                session_id: "cast-1".into(),
                kind: CastKind::Window,
                title: "Editor".into(),
                width: 1920,
                height: 1080,
                codec: "video/x-h264".into(),
            },
            Frame::CastAck {
                session_id: "cast-1".into(),
                accepted: true,
            },
            Frame::CastStop {
                session_id: "cast-1".into(),
            },
        ];
        for frame in frames {
            let (mut writer, mut reader) = duplex(4096);
            write_frame(&mut writer, &frame).await.unwrap();
            let decoded: Frame = read_frame(&mut reader).await.unwrap();
            assert_eq!(decoded, frame);
        }

        let (mut writer, mut reader) = duplex(4096);
        let header = DataStreamHeader::Media(MediaStreamHeader {
            session_id: "cast-1".into(),
            codec: "video/x-h264".into(),
        });
        write_frame(&mut writer, &header).await.unwrap();
        let decoded: DataStreamHeader = read_frame(&mut reader).await.unwrap();
        assert_eq!(decoded, header);
    }

    #[tokio::test]
    async fn data_stream_headers_round_trip() {
        let (mut a, mut b) = duplex(4096);
        let header = DataStreamHeader::Clipboard(ClipboardPayloadHeader {
            offer_id: "offer-1".into(),
            mime_type: "text/plain;charset=utf-8".into(),
            total_bytes: 5,
        });
        write_frame(&mut a, &header).await.unwrap();
        let decoded: DataStreamHeader = read_frame(&mut b).await.unwrap();
        assert_eq!(decoded, header);
    }

    #[tokio::test]
    async fn universal_control_frames_round_trip() {
        let frames = [
            Frame::EdgeAssignment {
                device_id: "dev-a".into(),
                edge: "right".into(),
            },
            Frame::InputHandoff {
                session_id: "uc-1".into(),
                edge: "right".into(),
                width: 1920,
                height: 1080,
            },
            Frame::InputHandoffAck {
                session_id: "uc-1".into(),
                accepted: true,
            },
            Frame::InputRelease {
                session_id: "uc-1".into(),
            },
            Frame::PointerMotion {
                session_id: "uc-1".into(),
                dx: 1.5,
                dy: -2.25,
            },
            Frame::PointerButton {
                session_id: "uc-1".into(),
                button: 0x110,
                pressed: true,
            },
            Frame::PointerAxis {
                session_id: "uc-1".into(),
                axis: PointerAxis::Vertical,
                steps: -3,
            },
            Frame::KeyboardKey {
                session_id: "uc-1".into(),
                keycode: 30,
                pressed: false,
            },
        ];
        for frame in frames {
            let (mut writer, mut reader) = duplex(4096);
            write_frame(&mut writer, &frame).await.unwrap();
            let decoded: Frame = read_frame(&mut reader).await.unwrap();
            assert_eq!(decoded, frame);
        }
    }

    #[tokio::test]
    async fn decodes_consecutive_universal_control_frames_in_order() {
        let sequence = [
            Frame::InputHandoffAck {
                session_id: "declined".into(),
                accepted: false,
            },
            Frame::PointerAxis {
                session_id: "active".into(),
                axis: PointerAxis::Horizontal,
                steps: 64,
            },
            Frame::InputRelease {
                session_id: "active".into(),
            },
            Frame::EdgeAssignment {
                device_id: "pc-a".into(),
                edge: "none".into(),
            },
        ];
        let (mut writer, mut reader) = duplex(256);
        for frame in &sequence {
            write_frame(&mut writer, frame).await.unwrap();
        }
        for expected in sequence {
            assert_eq!(read_frame::<_, Frame>(&mut reader).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes())
            .await
            .unwrap();
        let result: Result<Frame, _> = read_frame(&mut b).await;
        assert!(matches!(result, Err(ProtocolError::FrameTooLarge(_))));
    }

    #[tokio::test]
    async fn chunks_round_trip_and_detect_eof() {
        let (mut a, mut b) = duplex(4096);
        write_chunk(&mut a, b"hello").await.unwrap();
        write_chunk(&mut a, b"world").await.unwrap();
        a.shutdown().await.unwrap();
        assert_eq!(
            read_chunk(&mut b).await.unwrap().as_deref(),
            Some(&b"hello"[..])
        );
        assert_eq!(
            read_chunk(&mut b).await.unwrap().as_deref(),
            Some(&b"world"[..])
        );
        assert!(read_chunk(&mut b).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_chunk() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&((MAX_CHUNK_BYTES as u32) + 1).to_le_bytes())
            .await
            .unwrap();
        let result = read_chunk(&mut b).await;
        assert!(matches!(result, Err(ProtocolError::FrameTooLarge(_))));
    }
}

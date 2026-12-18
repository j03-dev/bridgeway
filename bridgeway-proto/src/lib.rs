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
    pub const SCREEN_CAST: u64 = 1 << 3;
    pub const INPUT_RELAY: u64 = 1 << 4;
}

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

/// Header preceding a file transfer data stream (Phase 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStreamHeader {
    pub transfer_id: String,
    pub filename: String,
    pub mime_type: String,
    pub total_bytes: u64,
    pub auto_open: bool,
}

/// Header preceding a clipboard payload data stream (Phase 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardPayloadHeader {
    pub offer_id: String,
    pub mime_type: String,
    pub total_bytes: u64,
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
    async fn rejects_oversized_frame() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes())
            .await
            .unwrap();
        let result: Result<Frame, _> = read_frame(&mut b).await;
        assert!(matches!(result, Err(ProtocolError::FrameTooLarge(_))));
    }
}

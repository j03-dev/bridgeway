//! Universal Clipboard payload streams (Phase 2).
//!
//! A peer that accepted a [`Frame::ClipboardOffer`](bridgeway_proto::Frame)
//! sends a [`Frame::ClipboardRequest`](bridgeway_proto::Frame) for one MIME
//! type. The offer owner opens a unidirectional QUIC stream with a
//! [`bridgeway_proto::DataStreamHeader::Clipboard`] header followed by raw
//! length-prefixed chunks. Payloads are fetched lazily: the bytes are only read
//! from the local clipboard / offer cache when the request arrives.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bridgeway_proto::{
    CHUNK_SIZE, ClipboardFileHeader, ClipboardPayloadHeader, DataStreamHeader, MAX_CLIPBOARD_BYTES,
    MAX_CLIPBOARD_FILES, read_chunk, read_frame, write_chunk, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::{NetError, transfer};

/// A locally published clipboard snapshot kept so remote peers can lazily
/// request individual MIME payloads.
#[derive(Debug, Clone)]
pub(crate) struct LocalClipboardOffer {
    pub offer_id: String,
    pub mime_types: Vec<String>,
    pub payloads: HashMap<String, Vec<u8>>,
}

/// Write a clipboard payload stream: tagged header frame + raw chunks.
pub(crate) async fn write_clipboard_stream<W>(
    writer: &mut W,
    header: &ClipboardPayloadHeader,
    data: &[u8],
) -> Result<(), NetError>
where
    W: AsyncWrite + Unpin,
{
    write_frame(writer, &DataStreamHeader::Clipboard(header.clone())).await?;
    for chunk in data.chunks(CHUNK_SIZE) {
        write_chunk(writer, chunk).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Read the chunks of a clipboard payload stream after its header was decoded.
pub(crate) async fn read_clipboard_payload<R>(
    reader: &mut R,
    header: &ClipboardPayloadHeader,
) -> Result<Vec<u8>, NetError>
where
    R: AsyncRead + Unpin,
{
    if header.offer_id.trim().is_empty() {
        return Err(NetError::Clipboard(
            "clipboard payload header has an empty offer_id".to_string(),
        ));
    }
    if header.mime_type.trim().is_empty() {
        return Err(NetError::Clipboard(
            "clipboard payload header has an empty mime_type".to_string(),
        ));
    }
    if header.total_bytes as usize > MAX_CLIPBOARD_BYTES {
        return Err(NetError::Clipboard(format!(
            "clipboard payload of {} bytes exceeds limit of {MAX_CLIPBOARD_BYTES}",
            header.total_bytes
        )));
    }
    let expected = usize::try_from(header.total_bytes)
        .map_err(|_| NetError::Clipboard("clipboard payload size overflow".to_string()))?;
    let mut data = Vec::with_capacity(expected.min(CHUNK_SIZE));
    while let Some(chunk) = read_chunk(reader).await? {
        if data.len().saturating_add(chunk.len()) > expected {
            return Err(NetError::Clipboard(format!(
                "clipboard payload exceeds declared {} bytes",
                header.total_bytes
            )));
        }
        data.extend_from_slice(&chunk);
    }
    if data.len() != expected {
        return Err(NetError::Clipboard(format!(
            "incomplete clipboard payload: expected {} bytes, received {}",
            header.total_bytes,
            data.len()
        )));
    }
    Ok(data)
}

/// Serve one `ClipboardRequest` by opening a unidirectional data stream.
pub(crate) async fn serve_clipboard_request(
    conn: &quinn::Connection,
    offer: &LocalClipboardOffer,
    requested_offer_id: &str,
    mime_type: &str,
) -> Result<(), NetError> {
    if requested_offer_id != offer.offer_id {
        return Err(NetError::Clipboard(format!(
            "requested offer {requested_offer_id} does not match cached offer {}",
            offer.offer_id
        )));
    }
    if !offer.mime_types.iter().any(|mime| mime == mime_type) {
        return Err(NetError::Clipboard(format!(
            "offer {} does not advertise {mime_type}",
            offer.offer_id
        )));
    }
    let data = offer.payloads.get(mime_type).ok_or_else(|| {
        NetError::Clipboard(format!(
            "offer {} has no payload for {mime_type}",
            offer.offer_id
        ))
    })?;
    let header = ClipboardPayloadHeader {
        offer_id: offer.offer_id.clone(),
        mime_type: mime_type.to_string(),
        total_bytes: data.len() as u64,
    };
    let mut send = conn
        .open_uni()
        .await
        .map_err(|err| NetError::Clipboard(format!("open clipboard data stream: {err}")))?;
    write_clipboard_stream(&mut send, &header, data).await?;
    send.finish()
        .map_err(|err| NetError::Clipboard(format!("finish clipboard data stream: {err}")))?;
    Ok(())
}

/// Write a clipboard file stream: tagged header frame + raw/zstd chunks.
pub(crate) async fn write_clipboard_file_stream<W>(
    writer: &mut W,
    header: &ClipboardFileHeader,
    path: &Path,
) -> Result<(), NetError>
where
    W: AsyncWrite + Unpin,
{
    write_frame(writer, &DataStreamHeader::ClipboardFile(header.clone())).await?;
    transfer::write_file_chunks(writer, path, header.total_bytes, header.compression).await
}

/// Receive a clipboard file stream after its header was decoded and save it
/// under `download_dir` with a sanitized, unique filename.
pub(crate) async fn read_clipboard_file<R>(
    reader: &mut R,
    header: &ClipboardFileHeader,
    download_dir: &Path,
) -> Result<PathBuf, NetError>
where
    R: AsyncRead + Unpin,
{
    if header.offer_id.trim().is_empty() || header.offer_id.len() > 128 {
        return Err(NetError::Clipboard(
            "clipboard file header has an invalid offer_id".to_string(),
        ));
    }
    if header.file_count == 0 || header.file_count as usize > MAX_CLIPBOARD_FILES {
        return Err(NetError::Clipboard(format!(
            "clipboard file header has invalid file_count {}",
            header.file_count
        )));
    }
    if header.file_index >= header.file_count {
        return Err(NetError::Clipboard(format!(
            "clipboard file index {} out of range for {} file(s)",
            header.file_index, header.file_count
        )));
    }
    if header.filename.trim().is_empty() || header.mime_type.trim().is_empty() {
        return Err(NetError::Clipboard(
            "clipboard file header is missing filename or mime type".to_string(),
        ));
    }
    transfer::receive_file_chunks(
        reader,
        &header.filename,
        header.total_bytes,
        header.compression,
        download_dir,
    )
    .await
}

/// Decode the next unidirectional stream header once accepted from QUIC.
pub(crate) async fn read_data_stream_header<R>(reader: &mut R) -> Result<DataStreamHeader, NetError>
where
    R: AsyncRead + Unpin,
{
    Ok(read_frame::<_, DataStreamHeader>(reader).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridgeway_proto::{CHUNK_SIZE, Compression, FileStreamHeader};
    use tokio::io::{AsyncWriteExt, duplex};

    #[tokio::test]
    async fn clipboard_stream_round_trip() {
        let data: Vec<u8> = (0..(CHUNK_SIZE * 2 + 7))
            .map(|index| (index * 31 % 251) as u8)
            .collect();
        let header = ClipboardPayloadHeader {
            offer_id: "offer-1".to_string(),
            mime_type: "image/png".to_string(),
            total_bytes: data.len() as u64,
        };
        let (mut writer, mut reader) = duplex(256 * 1024);
        let sent_header = header.clone();
        let sent_data = data.clone();
        let task = tokio::spawn(async move {
            write_clipboard_stream(&mut writer, &sent_header, &sent_data)
                .await
                .unwrap();
            writer.shutdown().await.unwrap();
        });
        let decoded: DataStreamHeader = read_frame(&mut reader).await.unwrap();
        let DataStreamHeader::Clipboard(decoded_header) = decoded else {
            panic!("expected clipboard stream header");
        };
        assert_eq!(decoded_header, header);
        let received = read_clipboard_payload(&mut reader, &decoded_header)
            .await
            .unwrap();
        assert_eq!(received, data);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_clipboard_payload_larger_than_declared() {
        let (mut writer, mut reader) = duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::Clipboard(ClipboardPayloadHeader {
                offer_id: "offer-2".to_string(),
                mime_type: "text/plain;charset=utf-8".to_string(),
                total_bytes: 2,
            });
            write_frame(&mut writer, &header).await.unwrap();
            write_chunk(&mut writer, b"hello").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let decoded: DataStreamHeader = read_frame(&mut reader).await.unwrap();
        let DataStreamHeader::Clipboard(header) = decoded else {
            panic!("expected clipboard stream header");
        };
        let err = read_clipboard_payload(&mut reader, &header)
            .await
            .unwrap_err();
        assert!(matches!(err, NetError::Clipboard(_)));
    }

    #[tokio::test]
    async fn rejects_oversized_clipboard_header() {
        let (mut writer, mut reader) = duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::Clipboard(ClipboardPayloadHeader {
                offer_id: "offer-3".to_string(),
                mime_type: "image/png".to_string(),
                total_bytes: MAX_CLIPBOARD_BYTES as u64 + 1,
            });
            write_frame(&mut writer, &header).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let decoded: DataStreamHeader = read_frame(&mut reader).await.unwrap();
        let DataStreamHeader::Clipboard(header) = decoded else {
            panic!("expected clipboard stream header");
        };
        assert!(read_clipboard_payload(&mut reader, &header).await.is_err());
    }

    #[tokio::test]
    async fn clipboard_file_stream_round_trip() {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join("shot.png");
        let data: Vec<u8> = (0..70_000u32).map(|i| (i * 37 % 256) as u8).collect();
        tokio::fs::write(&src, &data).await.unwrap();
        let header = ClipboardFileHeader {
            offer_id: "offer-files-1".to_string(),
            file_index: 0,
            file_count: 1,
            filename: "shot.png".to_string(),
            mime_type: "image/png".to_string(),
            total_bytes: data.len() as u64,
            compression: transfer::compression_for_mime("image/png"),
        };
        let (mut writer, mut reader) = duplex(256 * 1024);
        let sent_header = header.clone();
        let sent_path = src.clone();
        let task = tokio::spawn(async move {
            write_clipboard_file_stream(&mut writer, &sent_header, &sent_path)
                .await
                .unwrap();
            writer.shutdown().await.unwrap();
        });
        let decoded: DataStreamHeader = read_frame(&mut reader).await.unwrap();
        let DataStreamHeader::ClipboardFile(decoded_header) = decoded else {
            panic!("expected clipboard file stream header");
        };
        assert_eq!(decoded_header, header);
        let local_path = read_clipboard_file(&mut reader, &decoded_header, dst_dir.path())
            .await
            .unwrap();
        assert_eq!(local_path, dst_dir.path().join("shot.png"));
        assert_eq!(tokio::fs::read(&local_path).await.unwrap(), data);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_clipboard_file_header() {
        let dst = tempfile::tempdir().unwrap();
        let (_writer, mut reader) = duplex(4096);
        let header = ClipboardFileHeader {
            offer_id: "offer-bad".to_string(),
            file_index: 1,
            file_count: 1,
            filename: "evil".to_string(),
            mime_type: "text/plain".to_string(),
            total_bytes: 0,
            compression: Compression::None,
        };
        let err = read_clipboard_file(&mut reader, &header, dst.path())
            .await
            .unwrap_err();
        assert!(matches!(err, NetError::Clipboard(_)));
    }

    #[tokio::test]
    async fn file_and_clipboard_headers_are_distinguishable() {
        let (mut writer, mut reader) = duplex(4096);
        let file_header = DataStreamHeader::File(FileStreamHeader {
            transfer_id: "t-1".to_string(),
            filename: "a.txt".to_string(),
            mime_type: "text/plain".to_string(),
            total_bytes: 0,
            auto_open: false,
            compression: Compression::None,
        });
        tokio::spawn(async move {
            write_frame(&mut writer, &file_header).await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let decoded = read_data_stream_header(&mut reader).await.unwrap();
        assert!(matches!(decoded, DataStreamHeader::File(_)));
    }
}

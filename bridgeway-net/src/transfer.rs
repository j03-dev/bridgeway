//! File transfer streams (Phase 2).
//!
//! A sender opens a unidirectional QUIC stream, writes a
//! [`FileStreamHeader`] frame, then a sequence of length-prefixed payload
//! chunks (raw or zstd-compressed). The receiver writes to a temporary file
//! under the downloads folder, verifies the declared size, and atomically
//! renames it into place.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bridgeway_proto::{
    CHUNK_SIZE, Compression, DataStreamHeader, FileStreamHeader, read_chunk, read_frame,
    write_chunk, write_frame,
};
use tokio::fs::{self, File};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::NetError;

static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Metadata for a completed incoming file transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedFile {
    pub transfer_id: String,
    pub local_path: PathBuf,
    pub mime_type: String,
    pub auto_open: bool,
    pub total_bytes: u64,
}

/// Generate a unique transfer ID for this process/daemon session.
pub fn new_transfer_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{now:016x}{seq:08x}")
}

/// Resolve the directory where incoming files are saved.
///
/// Precedence: explicit override (tests/daemon config) > `BRIDGEWAY_DOWNLOAD_DIR`
/// > `$XDG_DOWNLOAD_DIR` / `~/Downloads/Bridgeway`.
pub fn resolve_download_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if let Ok(dir) = std::env::var("BRIDGEWAY_DOWNLOAD_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Bridgeway")
}

/// Detect a MIME type from the file extension, defaulting to
/// `application/octet-stream`.
pub fn mime_type_for_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_string()
}

/// Use raw chunks for formats that are already compressed and zstd otherwise.
pub fn compression_for_mime(mime: &str) -> Compression {
    let essence = mime
        .split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "image/png" | "image/jpeg" | "video/mp4" | "image/webp" | "image/avif" | "image/gif"
        | "video/webm" | "application/zip" | "application/gzip" | "application/zstd"
        | "application/x-zstd" => Compression::None,
        _ => Compression::Zstd,
    }
}

/// Keep only the final path component and strip control characters so a
/// remote peer cannot escape the downloads folder.
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch.is_control() || ch == '\0' {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let cleaned = cleaned.trim();
    let mut name = if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "received-file".to_string()
    } else {
        cleaned.to_string()
    };
    if name.chars().count() > 200 {
        let extension = Path::new(&name)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!(".{ext}"))
            .unwrap_or_default();
        let max_stem = 200usize.saturating_sub(extension.chars().count());
        let stem: String = Path::new(&name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("file")
            .chars()
            .take(max_stem)
            .collect();
        name = format!("{stem}{extension}");
    }
    name
}

/// Write a file as a transfer stream: header frame followed by payload chunks.
/// Returns the header that was sent.
pub async fn write_file_stream<W>(
    writer: &mut W,
    path: &Path,
    transfer_id: &str,
    auto_open: bool,
) -> Result<FileStreamHeader, NetError>
where
    W: AsyncWrite + Unpin,
{
    let metadata = fs::metadata(path).await?;
    if !metadata.is_file() {
        return Err(NetError::Transfer(format!(
            "not a regular file: {}",
            path.display()
        )));
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| "file".to_string());
    let mime_type = mime_type_for_path(path);
    let compression = compression_for_mime(&mime_type);
    let header = FileStreamHeader {
        transfer_id: transfer_id.to_string(),
        filename,
        mime_type,
        total_bytes: metadata.len(),
        auto_open,
        compression,
    };
    write_frame(writer, &DataStreamHeader::File(header.clone())).await?;
    write_file_chunks(writer, path, metadata.len(), compression).await?;
    Ok(header)
}

/// Stream the contents of `path` as raw or zstd chunks after a header frame
/// was already written. Verifies the file size matches `total_bytes`.
pub(crate) async fn write_file_chunks<W>(
    writer: &mut W,
    path: &Path,
    total_bytes: u64,
    compression: Compression,
) -> Result<(), NetError>
where
    W: AsyncWrite + Unpin,
{
    let mut file = File::open(path).await?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut sent: u64 = 0;
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        sent += n as u64;
        if sent > total_bytes {
            return Err(NetError::Transfer(format!(
                "file changed while sending: exceeded declared {total_bytes} bytes"
            )));
        }
        match compression {
            Compression::None => write_chunk(writer, &buf[..n]).await?,
            Compression::Zstd => {
                let compressed = zstd::bulk::compress(&buf[..n], 3)
                    .map_err(|err| NetError::Transfer(format!("zstd compression failed: {err}")))?;
                write_chunk(writer, &compressed).await?;
            }
        }
    }
    writer.flush().await?;
    if sent != total_bytes {
        return Err(NetError::Transfer(format!(
            "file changed while sending: expected {total_bytes} bytes, sent {sent}"
        )));
    }
    Ok(())
}

/// Read a transfer stream and save it under `dest_dir`.
pub async fn read_file_stream<R>(reader: &mut R, dest_dir: &Path) -> Result<ReceivedFile, NetError>
where
    R: AsyncRead + Unpin,
{
    match read_frame::<_, DataStreamHeader>(reader).await? {
        DataStreamHeader::File(header) => {
            read_file_stream_with_header(reader, header, dest_dir).await
        }
        DataStreamHeader::Clipboard(_) => Err(NetError::Transfer(
            "expected a file stream header, got clipboard payload".to_string(),
        )),
        DataStreamHeader::ClipboardFile(_) => Err(NetError::Transfer(
            "expected a file stream header, got clipboard file".to_string(),
        )),
        DataStreamHeader::Media(_) => Err(NetError::Transfer(
            "expected a file stream header, got media".to_string(),
        )),
    }
}

/// Read file payload chunks after the tagged header was already decoded.
pub async fn read_file_stream_with_header<R>(
    reader: &mut R,
    header: FileStreamHeader,
    dest_dir: &Path,
) -> Result<ReceivedFile, NetError>
where
    R: AsyncRead + Unpin,
{
    if header.transfer_id.trim().is_empty() {
        return Err(NetError::Transfer(
            "file stream header has an empty transfer_id".to_string(),
        ));
    }
    fs::create_dir_all(dest_dir).await?;
    let filename = sanitize_filename(&header.filename);
    let local_path = receive_file_chunks(
        reader,
        &filename,
        header.total_bytes,
        header.compression,
        dest_dir,
    )
    .await?;
    Ok(ReceivedFile {
        transfer_id: header.transfer_id,
        local_path,
        mime_type: header.mime_type,
        auto_open: header.auto_open,
        total_bytes: header.total_bytes,
    })
}

/// Receive raw/zstd chunks after a file or clipboard-file header into a
/// unique, sanitized destination under `dest_dir`.
pub(crate) async fn receive_file_chunks<R>(
    reader: &mut R,
    filename: &str,
    total_bytes: u64,
    compression: Compression,
    dest_dir: &Path,
) -> Result<PathBuf, NetError>
where
    R: AsyncRead + Unpin,
{
    fs::create_dir_all(dest_dir).await?;
    let filename = sanitize_filename(filename);
    let final_path = unique_destination(dest_dir, &filename).await;
    let part_path = part_path_for(&final_path);

    let outcome = receive_chunks(reader, total_bytes, compression, &part_path).await;
    match outcome {
        Ok(()) => {
            fs::rename(&part_path, &final_path).await?;
            Ok(final_path)
        }
        Err(err) => {
            let _ = fs::remove_file(&part_path).await;
            Err(err)
        }
    }
}

async fn receive_chunks<R>(
    reader: &mut R,
    total_bytes: u64,
    compression: Compression,
    part_path: &Path,
) -> Result<(), NetError>
where
    R: AsyncRead + Unpin,
{
    let mut file = File::create(part_path).await?;
    let mut written: u64 = 0;
    while let Some(payload) = read_chunk(reader).await? {
        let data = match compression {
            Compression::None => payload,
            Compression::Zstd => zstd::bulk::decompress(&payload, CHUNK_SIZE)
                .map_err(|err| NetError::Transfer(format!("zstd decompression failed: {err}")))?,
        };
        if data.len() > CHUNK_SIZE {
            return Err(NetError::Transfer(format!(
                "chunk of {} bytes exceeds limit of {CHUNK_SIZE}",
                data.len()
            )));
        }
        written = written
            .checked_add(data.len() as u64)
            .ok_or_else(|| NetError::Transfer("file size overflow".to_string()))?;
        if written > total_bytes {
            return Err(NetError::Transfer(format!(
                "received more than the declared {total_bytes} bytes"
            )));
        }
        file.write_all(&data).await?;
    }
    file.flush().await?;
    if written != total_bytes {
        return Err(NetError::Transfer(format!(
            "incomplete transfer: expected {total_bytes} bytes, received {written}"
        )));
    }
    Ok(())
}

fn part_path_for(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

async fn unique_destination(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !fs::try_exists(&candidate).await.unwrap_or(false) {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let extension = path.extension().and_then(|e| e.to_str());
    for index in 1..10_000u32 {
        let name = match extension {
            Some(ext) if !ext.is_empty() => format!("{stem} ({index}).{ext}"),
            _ => format!("{stem} ({index})"),
        };
        let candidate = dir.join(name);
        if !fs::try_exists(&candidate).await.unwrap_or(false) {
            return candidate;
        }
    }
    dir.join(format!("{}-{filename}", new_transfer_id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridgeway_proto::{ClipboardFileHeader, write_chunk, write_frame};

    #[test]
    fn selects_compression_by_mime() {
        assert_eq!(compression_for_mime("image/png"), Compression::None);
        assert_eq!(compression_for_mime("image/jpeg"), Compression::None);
        assert_eq!(compression_for_mime("video/mp4"), Compression::None);
        assert_eq!(compression_for_mime("text/plain"), Compression::Zstd);
        assert_eq!(
            compression_for_mime("application/octet-stream"),
            Compression::Zstd
        );
    }

    #[test]
    fn sanitizes_filenames() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("C:\\tmp\\shot.png"), "shot.png");
        assert_eq!(sanitize_filename("  "), "received-file");
        assert_eq!(sanitize_filename(".."), "received-file");
        assert_eq!(sanitize_filename("a\u{0}b.txt"), "a_b.txt");
    }

    async fn round_trip(filename: &str, data: &[u8]) -> (FileStreamHeader, ReceivedFile) {
        let src_dir = tempfile::tempdir().unwrap();
        let dst_dir = tempfile::tempdir().unwrap();
        let src = src_dir.path().join(filename);
        tokio::fs::write(&src, data).await.unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(128 * 1024);
        let src_clone = src.clone();
        let writer_task = tokio::spawn(async move {
            let result = write_file_stream(&mut writer, &src_clone, "tid-1", true).await;
            let _ = writer.shutdown().await;
            result
        });
        let received = read_file_stream(&mut reader, dst_dir.path()).await.unwrap();
        let header = writer_task.await.unwrap().unwrap();
        assert_eq!(header.transfer_id, "tid-1");
        assert_eq!(received.transfer_id, "tid-1");
        assert_eq!(received.local_path, dst_dir.path().join(filename));
        assert_eq!(tokio::fs::read(&received.local_path).await.unwrap(), data);
        assert_eq!(received.auto_open, true);
        assert_eq!(received.mime_type, header.mime_type);
        assert_eq!(received.total_bytes, data.len() as u64);
        (header, received)
    }

    #[tokio::test]
    async fn stream_round_trip_zstd_text() {
        let data = vec![b'a'; 200_000];
        let (header, _) = round_trip("notes.txt", &data).await;
        assert_eq!(header.compression, Compression::Zstd);
    }

    #[tokio::test]
    async fn stream_round_trip_raw_png() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i * 37 % 256) as u8).collect();
        let (header, _) = round_trip("image.png", &data).await;
        assert_eq!(header.compression, Compression::None);
    }

    #[tokio::test]
    async fn rejects_path_traversal_in_header() {
        let dst = tempfile::tempdir().unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::File(FileStreamHeader {
                transfer_id: "t-1".into(),
                filename: "../../etc/evil.txt".into(),
                mime_type: "text/plain".into(),
                total_bytes: 5,
                auto_open: false,
                compression: Compression::None,
            });
            write_frame(&mut writer, &header).await.unwrap();
            write_chunk(&mut writer, b"hello").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let received = read_file_stream(&mut reader, dst.path()).await.unwrap();
        assert_eq!(received.local_path, dst.path().join("evil.txt"));
        assert_eq!(
            tokio::fs::read(&received.local_path).await.unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn rejects_truncated_transfer_and_cleans_up() {
        let dst = tempfile::tempdir().unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::File(FileStreamHeader {
                transfer_id: "t-2".into(),
                filename: "short.txt".into(),
                mime_type: "text/plain".into(),
                total_bytes: 10,
                auto_open: false,
                compression: Compression::None,
            });
            write_frame(&mut writer, &header).await.unwrap();
            write_chunk(&mut writer, b"short").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let err = read_file_stream(&mut reader, dst.path()).await.unwrap_err();
        assert!(matches!(err, NetError::Transfer(_)));
        let mut entries = tokio::fs::read_dir(dst.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn generic_file_reader_rejects_clipboard_file_streams() {
        let dst = tempfile::tempdir().unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::ClipboardFile(ClipboardFileHeader {
                offer_id: "offer-1".into(),
                file_index: 0,
                file_count: 1,
                filename: "image.png".into(),
                mime_type: "image/png".into(),
                total_bytes: 0,
                compression: Compression::None,
            });
            write_frame(&mut writer, &header).await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let err = read_file_stream(&mut reader, dst.path()).await.unwrap_err();
        assert!(matches!(err, NetError::Transfer(_)));
    }

    #[tokio::test]
    async fn unique_destination_avoids_overwrite() {
        let dst = tempfile::tempdir().unwrap();
        tokio::fs::write(dst.path().join("shot.png"), b"one")
            .await
            .unwrap();
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let header = DataStreamHeader::File(FileStreamHeader {
                transfer_id: "t-3".into(),
                filename: "shot.png".into(),
                mime_type: "image/png".into(),
                total_bytes: 3,
                auto_open: false,
                compression: Compression::None,
            });
            write_frame(&mut writer, &header).await.unwrap();
            write_chunk(&mut writer, b"two").await.unwrap();
            writer.shutdown().await.unwrap();
        });
        let received = read_file_stream(&mut reader, dst.path()).await.unwrap();
        assert_eq!(received.local_path, dst.path().join("shot (1).png"));
        assert_eq!(
            tokio::fs::read(dst.path().join("shot.png")).await.unwrap(),
            b"one"
        );
        assert_eq!(tokio::fs::read(&received.local_path).await.unwrap(), b"two");
    }
}

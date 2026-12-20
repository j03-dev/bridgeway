//! Local clipboard integration for Bridgeway's Universal Clipboard.
//!
//! Four backends are provided:
//!
//! - **Portal** (`org.freedesktop.portal.Clipboard` on a RemoteDesktop session):
//!   the native GNOME path. It follows the lazy model from the spec: an
//!   incoming [`ClipboardOffer`][bridgeway_proto::Frame::ClipboardOffer] is
//!   claimed with `SetSelection`, and the payload is only requested from the
//!   peer when a local app actually pastes (`SelectionTransfer` →
//!   `SelectionWrite` → `SelectionWriteDone`). Local changes arrive via
//!   `SelectionOwnerChanged` and are read with `SelectionRead`.
//! - **xclip** (`xclip` over X11/XWayland): preferred when `DISPLAY` is set.
//!   It avoids the transient `xdg_toplevel` window that `wl-paste` creates on
//!   GNOME (which shows up as a blinking `wl-clipboard` app in the dock).
//! - **wl-clipboard** (`wl-paste`/`wl-copy`): works on GNOME and niri Wayland
//!   without a portal permission dialog. Local changes are watched with
//!   `wl-paste --watch` when the compositor supports `data-control` (niri, sway),
//!   and fall back to polling on compositors that do not (GNOME/Mutter).
//! - **File store**: last-resort fallback with no external tools. A snapshot is
//!   stored under `~/.local/share/bridgeway/clipboard/` (override with
//!   `BRIDGEWAY_CLIPBOARD_DIR`) and watched for changes. Useful for headless
//!   tests and minimal niri setups.
//!
//! Backend selection: `BRIDGEWAY_CLIPBOARD_BACKEND=auto|xclip|wl|portal|file`
//! (default `auto`: xclip if `DISPLAY` is set, then wl-clipboard, then portal,
//! then file store).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use bridgeway_proto::MAX_CLIPBOARD_BYTES;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

mod file;
mod portal;
mod wl;
mod x11;

pub use file::resolve_clipboard_dir;

/// Canonical MIME types Bridgeway advertises for clipboard offers.
pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub const MIME_HTML: &str = "text/html";
pub const MIME_PNG: &str = "image/png";
pub const MIME_JPEG: &str = "image/jpeg";
/// File-manager file list (RFC 2483); `x-special/gnome-copied-files` maps to
/// the same canonical type.
pub const MIME_URI_LIST: &str = "text/uri-list";

/// Preference order used to pick the primary MIME type of a snapshot. Image
/// payloads win over HTML/text fallbacks so copying an image from a browser
/// transfers the image itself rather than its HTML/path representation.
pub const SUPPORTED_MIME_TYPES: [&str; 5] =
    [MIME_PNG, MIME_JPEG, MIME_TEXT, MIME_HTML, MIME_URI_LIST];

/// Errors from a local clipboard backend.
#[derive(Debug, thiserror::Error)]
pub enum ClipboardError {
    #[error("clipboard I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("clipboard backend unavailable: {0}")]
    Unavailable(String),
    #[error("clipboard portal error: {0}")]
    Portal(String),
    #[error("unsupported clipboard operation: {0}")]
    Unsupported(String),
}

/// Events emitted by a running clipboard backend.
#[derive(Debug, Clone)]
pub enum ClipboardEvent {
    /// The local clipboard selection changed and holds supported content.
    LocalChanged(ClipboardSnapshot),
    /// Portal backend only: a local app wants clipboard content for this MIME
    /// type (it is pasting something we claimed with `SetSelection`).
    TransferRequest { mime_type: String },
}

/// A normalized local clipboard snapshot (supported MIME types only).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardSnapshot {
    /// Payloads in [`SUPPORTED_MIME_TYPES`] preference order.
    pub payloads: Vec<(String, Vec<u8>)>,
}

impl ClipboardSnapshot {
    /// Normalize, deduplicate and order payloads by canonical MIME type.
    /// Empty or oversized payloads and unsupported MIME types are dropped.
    pub fn new(payloads: impl IntoIterator<Item = (String, Vec<u8>)>) -> Self {
        let mut by_mime: HashMap<&'static str, Vec<u8>> = HashMap::new();
        for (mime, data) in payloads {
            let Some(canonical) = canonical_mime(&mime) else {
                continue;
            };
            if data.is_empty() || data.len() > MAX_CLIPBOARD_BYTES {
                continue;
            }
            by_mime.entry(canonical).or_insert(data);
        }
        let ordered = SUPPORTED_MIME_TYPES
            .iter()
            .filter_map(|canonical| {
                by_mime
                    .remove(canonical)
                    .map(|data| ((*canonical).to_string(), data))
            })
            .collect();
        Self { payloads: ordered }
    }

    pub fn is_empty(&self) -> bool {
        self.payloads.is_empty()
    }

    /// Canonical MIME types in preference order.
    pub fn mime_types(&self) -> Vec<String> {
        self.payloads.iter().map(|(mime, _)| mime.clone()).collect()
    }

    /// Payload for `mime_type`, matched canonically.
    pub fn get(&self, mime_type: &str) -> Option<&[u8]> {
        let canonical = canonical_mime(mime_type)?;
        self.payloads
            .iter()
            .find(|(mime, _)| mime == canonical)
            .map(|(_, data)| data.as_slice())
    }

    /// Existing local files referenced by a `text/uri-list` payload, in
    /// clipboard order. Empty if the selection is not a file list.
    pub fn file_paths(&self) -> Vec<PathBuf> {
        let Some(data) = self.get(MIME_URI_LIST) else {
            return Vec::new();
        };
        parse_file_uri_list(data)
            .into_iter()
            .filter(|path| path.is_file())
            .collect()
    }

    /// Remove a canonical MIME type from the snapshot.
    pub fn remove_mime(&mut self, mime_type: &str) {
        if let Some(canonical) = canonical_mime(mime_type) {
            self.payloads.retain(|(mime, _)| mime != canonical);
        }
    }

    /// The primary payload (first in preference order).
    pub fn primary(&self) -> Option<(&str, &[u8])> {
        self.payloads
            .first()
            .map(|(mime, data)| (mime.as_str(), data.as_slice()))
    }

    pub fn primary_sha256(&self) -> Option<String> {
        self.primary().map(|(_, data)| sha256_hex(data))
    }

    pub fn byte_size(&self) -> u64 {
        self.primary()
            .map(|(_, data)| data.len() as u64)
            .unwrap_or(0)
    }

    pub fn into_payload_map(self) -> HashMap<String, Vec<u8>> {
        self.payloads.into_iter().collect()
    }

    /// Signature used for change detection (order + hashes of every payload).
    pub fn signature(&self) -> Vec<(String, String)> {
        self.payloads
            .iter()
            .map(|(mime, data)| (mime.clone(), sha256_hex(data)))
            .collect()
    }
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    hex::encode(digest)
}

/// Map platform-specific clipboard MIME names to Bridgeway's canonical set.
pub fn canonical_mime(mime: &str) -> Option<&'static str> {
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    let lower = essence.to_ascii_lowercase();
    match lower.as_str() {
        "text/plain" => Some(MIME_TEXT),
        "text/html" => Some(MIME_HTML),
        "image/png" => Some(MIME_PNG),
        "image/jpeg" => Some(MIME_JPEG),
        "text/uri-list" | "x-special/gnome-copied-files" => Some(MIME_URI_LIST),
        _ => match essence {
            "UTF8_STRING" | "STRING" | "TEXT" | "text" => Some(MIME_TEXT),
            _ => None,
        },
    }
}

/// Parse a `text/uri-list` (or `x-special/gnome-copied-files`) payload into
/// local file paths. Non-file URIs, comments and the GNOME `copy`/`cut` header
/// are ignored; percent-encoding (e.g. `%20`) is decoded.
pub fn parse_file_uri_list(data: &[u8]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw in String::from_utf8_lossy(data).lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with('#')
            || matches!(
                line.to_ascii_lowercase().as_str(),
                "copy" | "cut" | "binary"
            )
        {
            continue;
        }
        let Ok(url) = url::Url::parse(line) else {
            continue;
        };
        if url.scheme() != "file" {
            continue;
        }
        if let Ok(path) = url.to_file_path() {
            paths.push(path);
        }
    }
    paths
}

/// Encode local file paths as a `text/uri-list` payload (CRLF-terminated).
pub fn format_file_uri_list(paths: &[PathBuf]) -> Result<Vec<u8>, ClipboardError> {
    if paths.is_empty() {
        return Err(ClipboardError::Unsupported(
            "file clipboard list is empty".to_string(),
        ));
    }
    let mut lines = Vec::with_capacity(paths.len());
    for path in paths {
        let absolute = std::path::absolute(path)?;
        let url = url::Url::from_file_path(&absolute).map_err(|_| {
            ClipboardError::Unsupported(format!("cannot build file URI for {}", path.display()))
        })?;
        lines.push(url.to_string());
    }
    Ok(format!("{}\r\n", lines.join("\r\n")).into_bytes())
}

/// Pick the preferred supported MIME type from a list of advertised types.
pub fn preferred_mime(mimes: &[String]) -> Option<String> {
    for canonical in SUPPORTED_MIME_TYPES {
        if mimes
            .iter()
            .any(|mime| canonical_mime(mime) == Some(canonical))
        {
            return Some(canonical.to_string());
        }
    }
    None
}

/// Backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardBackendKind {
    #[default]
    Auto,
    X11,
    WlClipboard,
    Portal,
    File,
}

impl ClipboardBackendKind {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "xclip" | "x11" => Self::X11,
            "wl" | "wl-clipboard" | "clipboard" => Self::WlClipboard,
            "portal" => Self::Portal,
            "file" | "file-store" => Self::File,
            _ => Self::Auto,
        }
    }
}

/// Clipboard backend configuration.
#[derive(Debug, Clone, Default)]
pub struct ClipboardConfig {
    pub backend: ClipboardBackendKind,
    /// Exact directory for the file-store fallback.
    pub file_dir: Option<PathBuf>,
}

impl ClipboardConfig {
    /// Read `BRIDGEWAY_CLIPBOARD_BACKEND` (default `auto`). `file_dir` uses
    /// `BRIDGEWAY_CLIPBOARD_DIR` when present.
    pub fn from_env() -> Self {
        let backend = std::env::var("BRIDGEWAY_CLIPBOARD_BACKEND")
            .ok()
            .map(|value| ClipboardBackendKind::parse(&value))
            .unwrap_or_default();
        let file_dir = std::env::var("BRIDGEWAY_CLIPBOARD_DIR")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self { backend, file_dir }
    }
}

/// Which backend is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardKind {
    X11,
    WlClipboard,
    Portal,
    File,
}

impl std::fmt::Display for ClipboardKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::X11 => f.write_str("xclip"),
            Self::WlClipboard => f.write_str("wl-clipboard"),
            Self::Portal => f.write_str("portal"),
            Self::File => f.write_str("file-store"),
        }
    }
}

enum Backend {
    X11(x11::X11Backend),
    Wl(wl::WlBackend),
    Portal(Arc<portal::PortalBackend>),
    File(file::FileBackend),
}

/// Handle to the running local clipboard integration.
#[derive(Clone)]
pub struct Clipboard {
    inner: Arc<Backend>,
}

impl Clipboard {
    /// Start a clipboard backend and return a handle plus its event stream.
    pub async fn start(
        config: ClipboardConfig,
    ) -> Result<(Self, mpsc::Receiver<ClipboardEvent>), ClipboardError> {
        let (tx, rx) = mpsc::channel(32);
        let backend = match config.backend {
            ClipboardBackendKind::Auto => Self::start_auto(tx, config.file_dir).await?,
            ClipboardBackendKind::X11 => x11::start(tx).await?,
            ClipboardBackendKind::WlClipboard => wl::start(tx).await?,
            ClipboardBackendKind::Portal => {
                Backend::Portal(portal::PortalBackend::start(tx).await?)
            }
            ClipboardBackendKind::File => {
                Backend::File(file::FileBackend::start(tx, config.file_dir).await?)
            }
        };
        Ok((
            Self {
                inner: Arc::new(backend),
            },
            rx,
        ))
    }

    /// Auto selection: xclip (via XWayland), then wl-clipboard, then the
    /// portal, then the file store. Each failure is logged so a degraded
    /// session stays explainable.
    async fn start_auto(
        tx: mpsc::Sender<ClipboardEvent>,
        file_dir: Option<PathBuf>,
    ) -> Result<Backend, ClipboardError> {
        if x11::available().await {
            match x11::start(tx.clone()).await {
                Ok(backend) => return Ok(backend),
                Err(err) => tracing::warn!("xclip clipboard backend failed: {err}"),
            }
        } else {
            tracing::debug!("xclip not available; trying wl-clipboard");
        }
        if wl::available().await {
            match wl::start(tx.clone()).await {
                Ok(backend) => return Ok(backend),
                Err(err) => tracing::warn!("wl-clipboard backend failed: {err}"),
            }
        } else {
            tracing::debug!("wl-clipboard not available; trying portal clipboard");
        }
        match portal::PortalBackend::start(tx.clone()).await {
            Ok(backend) => return Ok(Backend::Portal(backend)),
            Err(err) => {
                tracing::warn!("clipboard portal unavailable ({err}); falling back to file store")
            }
        }
        Ok(Backend::File(file::FileBackend::start(tx, file_dir).await?))
    }

    pub fn kind(&self) -> ClipboardKind {
        match self.inner.as_ref() {
            Backend::X11(_) => ClipboardKind::X11,
            Backend::Wl(_) => ClipboardKind::WlClipboard,
            Backend::Portal(_) => ClipboardKind::Portal,
            Backend::File(_) => ClipboardKind::File,
        }
    }

    /// True for the portal backend, where an incoming offer is claimed first
    /// and its payload is fetched only when a local app pastes.
    pub fn uses_lazy_ownership(&self) -> bool {
        matches!(self.inner.as_ref(), Backend::Portal(_))
    }

    /// Overwrite the local clipboard with `data` for `mime_type`.
    pub async fn write_local(&self, mime_type: &str, data: &[u8]) -> Result<(), ClipboardError> {
        if data.len() > MAX_CLIPBOARD_BYTES {
            return Err(ClipboardError::Unsupported(format!(
                "clipboard payload of {} bytes exceeds limit of {MAX_CLIPBOARD_BYTES}",
                data.len()
            )));
        }
        match self.inner.as_ref() {
            Backend::X11(backend) => backend.write_local(mime_type, data).await,
            Backend::Wl(backend) => backend.write_local(mime_type, data).await,
            Backend::Portal(backend) => backend.write_local(mime_type, data).await,
            Backend::File(backend) => backend.write_local(mime_type, data).await,
        }
    }

    /// Portal backend: payload written by [`write_local`] that should be
    /// served when a local app pastes (`SelectionTransfer`).
    pub async fn local_payload(&self, mime_type: &str) -> Option<Vec<u8>> {
        match self.inner.as_ref() {
            Backend::Portal(backend) => backend.local_payload(mime_type).await,
            _ => None,
        }
    }

    /// Portal path: claim the local selection for a remote clipboard offer.
    pub async fn claim_remote_offer(&self, mime_types: &[String]) -> Result<(), ClipboardError> {
        match self.inner.as_ref() {
            Backend::Portal(backend) => backend.claim_remote_offer(mime_types).await,
            _ => Ok(()),
        }
    }

    /// Portal path: serve a pending `SelectionTransfer` request with `data`.
    pub async fn complete_transfer(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        match self.inner.as_ref() {
            Backend::Portal(backend) => backend.complete_transfer(mime_type, data).await,
            _ => Ok(()),
        }
    }

    /// Portal path: reject a pending `SelectionTransfer` request.
    pub async fn fail_transfer(&self, mime_type: &str) -> Result<(), ClipboardError> {
        match self.inner.as_ref() {
            Backend::Portal(backend) => backend.fail_transfer(mime_type).await,
            _ => Ok(()),
        }
    }

    /// Close any long-lived portal session.
    pub async fn shutdown(&self) {
        if let Backend::Portal(backend) = self.inner.as_ref() {
            backend.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_mime_aliases() {
        assert_eq!(canonical_mime("text/plain"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("text/plain;charset=utf-8"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("TEXT/PLAIN; charset=UTF-8"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("UTF8_STRING"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("text/html"), Some(MIME_HTML));
        assert_eq!(canonical_mime("image/png"), Some(MIME_PNG));
        assert_eq!(canonical_mime("image/jpeg"), Some(MIME_JPEG));
        assert_eq!(canonical_mime("text/uri-list"), Some(MIME_URI_LIST));
        assert_eq!(
            canonical_mime("x-special/gnome-copied-files"),
            Some(MIME_URI_LIST)
        );
        assert_eq!(canonical_mime("application/octet-stream"), None);
    }

    #[test]
    fn snapshot_orders_and_filters_payloads() {
        let snapshot = ClipboardSnapshot::new([
            ("image/png".to_string(), vec![1, 2, 3]),
            ("text/plain".to_string(), b"hello".to_vec()),
            ("application/pdf".to_string(), vec![9]),
            ("text/html".to_string(), Vec::new()),
        ]);
        assert_eq!(
            snapshot.mime_types(),
            vec![MIME_PNG.to_string(), MIME_TEXT.to_string()]
        );
        assert_eq!(snapshot.primary(), Some((MIME_PNG, &[1, 2, 3][..])));
        assert_eq!(snapshot.byte_size(), 3);
        assert_eq!(
            snapshot.primary_sha256().unwrap(),
            sha256_hex(&[1, 2, 3]).to_string()
        );
    }

    #[test]
    fn parses_backend_override_names() {
        assert_eq!(
            ClipboardBackendKind::parse("xclip"),
            ClipboardBackendKind::X11
        );
        assert_eq!(
            ClipboardBackendKind::parse("x11"),
            ClipboardBackendKind::X11
        );
        assert_eq!(
            ClipboardBackendKind::parse("wl"),
            ClipboardBackendKind::WlClipboard
        );
        assert_eq!(
            ClipboardBackendKind::parse("portal"),
            ClipboardBackendKind::Portal
        );
        assert_eq!(
            ClipboardBackendKind::parse("file"),
            ClipboardBackendKind::File
        );
        assert_eq!(
            ClipboardBackendKind::parse("auto"),
            ClipboardBackendKind::Auto
        );
        assert_eq!(
            ClipboardBackendKind::parse("bogus"),
            ClipboardBackendKind::Auto
        );
    }

    #[test]
    fn preferred_mime_uses_priority_order() {
        let mimes = vec![
            "image/png".to_string(),
            "text/html".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(preferred_mime(&mimes).as_deref(), Some(MIME_PNG));
        let images = vec!["image/jpeg".to_string(), "image/png".to_string()];
        assert_eq!(preferred_mime(&images).as_deref(), Some(MIME_PNG));
        assert!(preferred_mime(&["application/pdf".to_string()]).is_none());
    }

    #[test]
    fn parses_and_formats_file_uri_lists() {
        let parsed = parse_file_uri_list(
            b"copy\r\n# comment\r\nfile:///tmp/my%20image.png\r\nhttps://example.com/x\r\nfile:///tmp/a.txt\r\n",
        );
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/tmp/my image.png"),
                PathBuf::from("/tmp/a.txt")
            ]
        );
        let encoded = format_file_uri_list(&[PathBuf::from("/tmp/my image.png")]).unwrap();
        assert_eq!(
            String::from_utf8(encoded.clone()).unwrap(),
            "file:///tmp/my%20image.png\r\n"
        );
        assert_eq!(
            parse_file_uri_list(&encoded),
            vec![PathBuf::from("/tmp/my image.png")]
        );
    }
}

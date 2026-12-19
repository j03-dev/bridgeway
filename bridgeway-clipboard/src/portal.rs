//! XDG desktop portal clipboard backend (`org.freedesktop.portal.Clipboard`
//! on a `RemoteDesktop` session).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use ashpd::desktop::clipboard::{
    Clipboard as PortalClipboard, RequestClipboardOptions, SetSelectionOptions,
};
use ashpd::desktop::remote_desktop::{RemoteDesktop, SelectDevicesOptions, StartOptions};
use ashpd::desktop::{CreateSessionOptions, Session};
use bridgeway_proto::MAX_CLIPBOARD_BYTES;
use futures_util::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use zbus::wire::OwnedFd as ZbusOwnedFd;

use crate::{
    ClipboardError, ClipboardEvent, ClipboardSnapshot, SUPPORTED_MIME_TYPES, canonical_mime,
};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);
const FD_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct PortalBackend {
    clipboard: PortalClipboard,
    session: Session<RemoteDesktop>,
    /// `(canonical_mime, serial)` for pending `SelectionTransfer` requests.
    pending: Mutex<VecDeque<(String, u32)>>,
    /// Payload written locally with [`Self::write_local`] (e.g. received
    /// clipboard files) to serve on `SelectionTransfer`.
    owned_payload: Mutex<Option<(String, Vec<u8>)>>,
}

fn portal_error(err: ashpd::Error) -> ClipboardError {
    ClipboardError::Portal(err.to_string())
}

impl PortalBackend {
    pub(crate) async fn start(
        tx: mpsc::Sender<ClipboardEvent>,
    ) -> Result<Arc<Self>, ClipboardError> {
        let remote = RemoteDesktop::new().await.map_err(portal_error)?;
        let session = remote
            .create_session(CreateSessionOptions::default())
            .await
            .map_err(portal_error)?;
        let clipboard = PortalClipboard::new().await.map_err(portal_error)?;
        // RequestClipboard must be made before the session starts.
        clipboard
            .request(&session, RequestClipboardOptions::default())
            .await
            .map_err(portal_error)?;
        // RemoteDesktop requires SelectDevices before Start. We do not select
        // keyboard/pointer devices: Bridgeway only needs clipboard access.
        remote
            .select_devices(&session, SelectDevicesOptions::default())
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        let selected = remote
            .start(&session, None, StartOptions::default())
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        if !selected.is_clipboard_enabled() {
            let _ = session.close().await;
            return Err(ClipboardError::Unavailable(
                "clipboard portal did not grant clipboard access".to_string(),
            ));
        }

        let backend = Arc::new(Self {
            clipboard,
            session,
            pending: Mutex::new(VecDeque::new()),
            owned_payload: Mutex::new(None),
        });
        {
            let backend = backend.clone();
            let tx = tx.clone();
            tokio::spawn(async move {
                run_owner_changes(backend, tx).await;
            });
        }
        {
            let backend = backend.clone();
            tokio::spawn(async move {
                run_transfers(backend, tx).await;
            });
        }
        Ok(backend)
    }

    /// Overwrite the local selection with one canonical MIME payload and keep
    /// it so a local paste can be served through `SelectionTransfer`.
    pub(crate) async fn write_local(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).ok_or_else(|| {
            ClipboardError::Unsupported(format!("unsupported clipboard MIME type: {mime_type}"))
        })?;
        *self.owned_payload.lock().await = Some((canonical.to_string(), data.to_vec()));
        self.clipboard
            .set_selection(
                &self.session,
                SetSelectionOptions::default().set_mime_types(&[canonical]),
            )
            .await
            .map_err(portal_error)
    }

    pub(crate) async fn local_payload(&self, mime_type: &str) -> Option<Vec<u8>> {
        let canonical = canonical_mime(mime_type)?;
        let owned = self.owned_payload.lock().await;
        owned
            .as_ref()
            .filter(|(mime, _)| mime == canonical)
            .map(|(_, data)| data.clone())
    }

    /// Claim the local clipboard selection for the offered MIME types. Data is
    /// served later, only when a local app pastes.
    pub(crate) async fn claim_remote_offer(
        &self,
        mime_types: &[String],
    ) -> Result<(), ClipboardError> {
        let supported: Vec<&str> = SUPPORTED_MIME_TYPES
            .iter()
            .copied()
            .filter(|canonical| {
                mime_types
                    .iter()
                    .any(|mime| canonical_mime(mime) == Some(*canonical))
            })
            .collect();
        if supported.is_empty() {
            return Err(ClipboardError::Unsupported(
                "remote clipboard offer has no supported MIME types".to_string(),
            ));
        }
        *self.owned_payload.lock().await = None;
        self.clipboard
            .set_selection(
                &self.session,
                SetSelectionOptions::default().set_mime_types(&supported),
            )
            .await
            .map_err(portal_error)
    }

    /// Answer the oldest pending `SelectionTransfer` for `mime_type` with
    /// `data`. Portal's `SelectionWrite` returns a writable fd; once written we
    /// confirm with `SelectionWriteDone(serial, true)`.
    pub(crate) async fn complete_transfer(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).unwrap_or(mime_type).to_string();
        let serial = {
            let mut pending = self.pending.lock().await;
            let Some(position) = pending.iter().position(|(mime, _)| mime == &canonical) else {
                return Err(ClipboardError::Unavailable(format!(
                    "no pending portal clipboard transfer for {canonical}"
                )));
            };
            pending
                .remove(position)
                .map(|(_, serial)| serial)
                .expect("position was just checked")
        };
        let outcome = async {
            let fd = self
                .clipboard
                .selection_write(&self.session, serial)
                .await
                .map_err(portal_error)?;
            write_fd(fd, data).await
        }
        .await;
        match outcome {
            Ok(()) => {
                self.clipboard
                    .selection_write_done(&self.session, serial, true)
                    .await
                    .map_err(portal_error)?;
                Ok(())
            }
            Err(err) => {
                let _ = self
                    .clipboard
                    .selection_write_done(&self.session, serial, false)
                    .await;
                Err(err)
            }
        }
    }

    /// Reject the oldest pending `SelectionTransfer` for `mime_type`.
    pub(crate) async fn fail_transfer(&self, mime_type: &str) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).unwrap_or(mime_type).to_string();
        let serial = {
            let mut pending = self.pending.lock().await;
            pending
                .iter()
                .position(|(mime, _)| mime == &canonical)
                .and_then(|position| pending.remove(position))
                .map(|(_, serial)| serial)
        };
        if let Some(serial) = serial {
            let _ = self
                .clipboard
                .selection_write_done(&self.session, serial, false)
                .await;
        }
        Ok(())
    }

    /// Watchdog: reject a specific pending transfer if it was not completed
    /// within [`TRANSFER_TIMEOUT`], without touching newer requests of the
    /// same MIME type.
    async fn expire_transfer(&self, canonical: &str, serial: u32) {
        let expired = {
            let mut pending = self.pending.lock().await;
            pending
                .iter()
                .position(|(mime, pending_serial)| mime == canonical && *pending_serial == serial)
                .map(|position| pending.remove(position))
                .is_some()
        };
        if expired {
            tracing::debug!(
                "portal clipboard transfer for {canonical} (serial {serial}) timed out"
            );
            let _ = self
                .clipboard
                .selection_write_done(&self.session, serial, false)
                .await;
        }
    }

    pub(crate) async fn shutdown(&self) {
        let _ = self.session.close().await;
    }
}

async fn run_owner_changes(backend: Arc<PortalBackend>, tx: mpsc::Sender<ClipboardEvent>) {
    let stream = match backend
        .clipboard
        .receive_selection_owner_changed::<RemoteDesktop>()
        .await
    {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!("portal SelectionOwnerChanged subscription failed: {err}");
            return;
        }
    };
    futures_util::pin_mut!(stream);
    while let Some((session, change)) = stream.next().await {
        if change.session_is_owner() == Some(true) {
            // We claimed the selection from a remote offer; do not echo it.
            continue;
        }
        let offered: Vec<String> = change.mime_types().to_vec();
        let mut payloads = Vec::new();
        for canonical in SUPPORTED_MIME_TYPES {
            let Some(actual) = offered
                .iter()
                .find(|mime| canonical_mime(mime) == Some(canonical))
            else {
                continue;
            };
            match backend.clipboard.selection_read(&session, actual).await {
                Ok(fd) => match read_fd_limited(fd, MAX_CLIPBOARD_BYTES).await {
                    Ok(data) if !data.is_empty() => {
                        payloads.push((canonical.to_string(), data));
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!("portal SelectionRead {actual} failed: {err}");
                    }
                },
                Err(err) => {
                    tracing::debug!("portal SelectionRead {actual} request failed: {err}");
                }
            }
        }
        let snapshot = ClipboardSnapshot::new(payloads);
        if snapshot.is_empty() {
            continue;
        }
        if tx
            .send(ClipboardEvent::LocalChanged(snapshot))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn run_transfers(backend: Arc<PortalBackend>, tx: mpsc::Sender<ClipboardEvent>) {
    let stream = match backend
        .clipboard
        .receive_selection_transfer::<RemoteDesktop>()
        .await
    {
        Ok(stream) => stream,
        Err(err) => {
            tracing::warn!("portal SelectionTransfer subscription failed: {err}");
            return;
        }
    };
    futures_util::pin_mut!(stream);
    while let Some((session, mime_type, serial)) = stream.next().await {
        let Some(canonical) = canonical_mime(&mime_type) else {
            let _ = backend
                .clipboard
                .selection_write_done(&session, serial, false)
                .await;
            continue;
        };
        backend
            .pending
            .lock()
            .await
            .push_back((canonical.to_string(), serial));
        {
            let backend = backend.clone();
            let canonical = canonical.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(TRANSFER_TIMEOUT).await;
                backend.expire_transfer(&canonical, serial).await;
            });
        }
        if tx
            .send(ClipboardEvent::TransferRequest {
                mime_type: canonical.to_string(),
            })
            .await
            .is_err()
        {
            let _ = backend
                .clipboard
                .selection_write_done(&session, serial, false)
                .await;
            break;
        }
    }
}

async fn read_fd_limited(fd: ZbusOwnedFd, limit: usize) -> Result<Vec<u8>, ClipboardError> {
    let std_fd: std::os::fd::OwnedFd = fd.into();
    let file = std::fs::File::from(std_fd);
    let async_file = tokio::fs::File::from_std(file);
    let read = async {
        let mut buffer = Vec::new();
        let mut limited = async_file.take((limit as u64).saturating_add(1));
        limited.read_to_end(&mut buffer).await?;
        if buffer.len() > limit {
            return Err(ClipboardError::Unavailable(format!(
                "portal clipboard selection exceeds limit of {limit} bytes"
            )));
        }
        Ok(buffer)
    };
    tokio::time::timeout(FD_TIMEOUT, read)
        .await
        .map_err(|_| ClipboardError::Unavailable("portal SelectionRead timed out".to_string()))?
}

async fn write_fd(fd: ZbusOwnedFd, data: &[u8]) -> Result<(), ClipboardError> {
    let std_fd: std::os::fd::OwnedFd = fd.into();
    let file = std::fs::File::from(std_fd);
    let mut async_file = tokio::fs::File::from_std(file);
    let write = async {
        async_file.write_all(data).await?;
        async_file.flush().await?;
        Ok::<(), ClipboardError>(())
    };
    tokio::time::timeout(FD_TIMEOUT, write)
        .await
        .map_err(|_| ClipboardError::Unavailable("portal SelectionWrite timed out".to_string()))?
}

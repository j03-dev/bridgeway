//! Daemon-side clipboard coordinator: bridges local clipboard events and
//! mesh clipboard frames for the Universal Clipboard.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bridgeway_clipboard::{
    Clipboard, ClipboardConfig, ClipboardEvent, ClipboardSnapshot, canonical_mime, sha256_hex,
};
use bridgeway_daemon::ClipboardStatus;
use bridgeway_net::{IncomingClipboardOffer, IncomingClipboardPayload, Mesh};
use bridgeway_proto::MAX_CLIPBOARD_BYTES;
use tokio::sync::{RwLock, mpsc, oneshot};

const MAX_REMOTE_OFFERS: usize = 16;
const REMOTE_APPLY_SUPPRESSION: Duration = Duration::from_secs(10);

static OFFER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Clipboard-related mesh events forwarded to the coordinator task.
pub enum ClipboardMeshEvent {
    Offer(IncomingClipboardOffer),
    Payload(IncomingClipboardPayload),
}

fn new_offer_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let seq = OFFER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("clip-{now:016x}{seq:08x}")
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Debug, Clone)]
struct RemoteOffer {
    from_device: String,
    offer_id: String,
    mime_types: Vec<String>,
    byte_size: u64,
    sha256: String,
}

struct Suppressed {
    mime: String,
    sha256: String,
    at: Instant,
}

struct Coordinator {
    offers: HashMap<String, RemoteOffer>,
    order: VecDeque<String>,
    current_offer: Option<String>,
    pending_eager: Option<(String, String)>,
    suppressed: Option<Suppressed>,
    status: Arc<RwLock<ClipboardStatus>>,
}

impl Coordinator {
    fn new(status: Arc<RwLock<ClipboardStatus>>) -> Self {
        Self {
            offers: HashMap::new(),
            order: VecDeque::new(),
            current_offer: None,
            pending_eager: None,
            suppressed: None,
            status,
        }
    }

    fn store_offer(&mut self, offer: RemoteOffer) {
        let offer_id = offer.offer_id.clone();
        if self.offers.insert(offer_id.clone(), offer).is_none() {
            self.order.push_back(offer_id);
        }
        while self.order.len() > MAX_REMOTE_OFFERS {
            if let Some(oldest) = self.order.pop_front() {
                self.offers.remove(&oldest);
            }
        }
    }

    async fn handle_mesh_event(
        &mut self,
        event: ClipboardMeshEvent,
        mesh: &Arc<Mesh>,
        clipboard: Option<&Clipboard>,
    ) {
        match event {
            ClipboardMeshEvent::Offer(offer) => {
                self.handle_remote_offer(offer, mesh, clipboard).await
            }
            ClipboardMeshEvent::Payload(payload) => {
                self.handle_remote_payload(payload, clipboard).await
            }
        }
    }

    async fn handle_remote_offer(
        &mut self,
        offer: IncomingClipboardOffer,
        mesh: &Arc<Mesh>,
        clipboard: Option<&Clipboard>,
    ) {
        if offer.byte_size > MAX_CLIPBOARD_BYTES as u64 || !valid_sha256(&offer.sha256) {
            tracing::warn!(
                "ignoring clipboard offer {} from {} with invalid size/hash",
                offer.offer_id,
                offer.from_device
            );
            return;
        }
        let mut mime_types: Vec<String> = Vec::new();
        for mime in &offer.mime_types {
            if let Some(canonical) = canonical_mime(mime) {
                if !mime_types.iter().any(|existing| existing == canonical) {
                    mime_types.push(canonical.to_string());
                }
            }
        }
        if mime_types.is_empty() {
            tracing::debug!(
                "ignoring clipboard offer {} from {} with no supported MIME types",
                offer.offer_id,
                offer.from_device
            );
            return;
        }
        let remote = RemoteOffer {
            from_device: offer.from_device,
            offer_id: offer.offer_id,
            mime_types,
            byte_size: offer.byte_size,
            sha256: offer.sha256.to_ascii_lowercase(),
        };
        tracing::info!(
            "remote clipboard offer {} from {} ({})",
            remote.offer_id,
            remote.from_device,
            remote.mime_types.join(", ")
        );
        self.current_offer = Some(remote.offer_id.clone());
        self.pending_eager = None;
        {
            let mut status = self.status.write().await;
            status.remote_offer = remote.offer_id.clone();
            status.last_mime = remote.mime_types.first().cloned().unwrap_or_default();
        }
        self.store_offer(remote.clone());
        if let Some(clipboard) = clipboard {
            self.begin_remote_offer(&remote, mesh, clipboard).await;
        }
    }

    async fn on_clipboard_ready(&mut self, mesh: &Arc<Mesh>, clipboard: &Clipboard) {
        let Some(current_id) = self.current_offer.clone() else {
            return;
        };
        let Some(remote) = self.offers.get(&current_id).cloned() else {
            return;
        };
        self.begin_remote_offer(&remote, mesh, clipboard).await;
    }

    async fn begin_remote_offer(
        &mut self,
        remote: &RemoteOffer,
        mesh: &Arc<Mesh>,
        clipboard: &Clipboard,
    ) {
        if clipboard.uses_lazy_ownership() {
            match clipboard.claim_remote_offer(&remote.mime_types).await {
                Ok(()) => {
                    tracing::debug!(
                        "claimed local clipboard selection for offer {}",
                        remote.offer_id
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        "cannot claim local clipboard for offer {}: {err}",
                        remote.offer_id
                    );
                }
            }
            return;
        }
        let Some(mime) = remote.mime_types.first().cloned() else {
            return;
        };
        match mesh
            .request_clipboard(&remote.from_device, &remote.offer_id, &mime)
            .await
        {
            Ok(()) => {
                tracing::debug!(
                    "requested clipboard payload {} for offer {} from {}",
                    mime,
                    remote.offer_id,
                    remote.from_device
                );
                self.pending_eager = Some((remote.offer_id.clone(), mime));
            }
            Err(err) => {
                tracing::warn!(
                    "cannot request clipboard payload {} from {}: {err}",
                    mime,
                    remote.from_device
                );
            }
        }
    }

    async fn handle_remote_payload(
        &mut self,
        payload: IncomingClipboardPayload,
        clipboard: Option<&Clipboard>,
    ) {
        let Some(offer) = self.offers.get(&payload.offer_id).cloned() else {
            tracing::warn!(
                "ignoring clipboard payload for unknown offer {}",
                payload.offer_id
            );
            return;
        };
        if offer.from_device != payload.from_device {
            tracing::warn!(
                "ignoring clipboard payload for offer {} from unexpected device {}",
                payload.offer_id,
                payload.from_device
            );
            return;
        }
        if payload.data.len() > MAX_CLIPBOARD_BYTES
            || payload.data.len() as u64 != payload.total_bytes
        {
            tracing::warn!(
                "ignoring clipboard payload for offer {} with invalid size",
                payload.offer_id
            );
            return;
        }
        let Some(canonical) = canonical_mime(&payload.mime_type) else {
            tracing::warn!(
                "ignoring clipboard payload for unsupported MIME type {}",
                payload.mime_type
            );
            return;
        };
        if !offer.mime_types.iter().any(|mime| mime == canonical) {
            tracing::warn!(
                "ignoring clipboard payload {} not advertised by offer {}",
                canonical,
                offer.offer_id
            );
            return;
        }
        if canonical == offer.mime_types[0] {
            let actual_sha = sha256_hex(&payload.data);
            if payload.data.len() as u64 != offer.byte_size || actual_sha != offer.sha256 {
                tracing::warn!(
                    "ignoring clipboard payload for offer {}: size/hash mismatch",
                    offer.offer_id
                );
                if let Some(clipboard) = clipboard {
                    if clipboard.uses_lazy_ownership() {
                        let _ = clipboard.fail_transfer(canonical).await;
                    }
                }
                return;
            }
        }
        let Some(clipboard) = clipboard else {
            tracing::warn!(
                "receiving clipboard payload for offer {} but clipboard backend is unavailable",
                offer.offer_id
            );
            return;
        };
        if clipboard.uses_lazy_ownership() {
            match clipboard.complete_transfer(canonical, &payload.data).await {
                Ok(()) => {
                    tracing::info!(
                        "served clipboard {} ({} bytes) from {} to local paste",
                        canonical,
                        payload.data.len(),
                        offer.from_device
                    );
                    self.status.write().await.last_mime = canonical.to_string();
                }
                Err(err) => {
                    tracing::warn!("cannot complete clipboard transfer: {err}");
                    let _ = clipboard.fail_transfer(canonical).await;
                }
            }
            return;
        }
        let is_pending = self
            .pending_eager
            .as_ref()
            .is_some_and(|(offer_id, mime)| offer_id == &offer.offer_id && mime == canonical);
        if !is_pending {
            tracing::debug!(
                "ignoring stale clipboard payload for offer {} ({canonical})",
                offer.offer_id
            );
            return;
        }
        self.pending_eager = None;
        match clipboard.write_local(canonical, &payload.data).await {
            Ok(()) => {
                tracing::info!(
                    "applied remote clipboard {} ({} bytes) from {}",
                    canonical,
                    payload.data.len(),
                    offer.from_device
                );
                self.status.write().await.last_mime = canonical.to_string();
                self.suppressed = Some(Suppressed {
                    mime: canonical.to_string(),
                    sha256: sha256_hex(&payload.data),
                    at: Instant::now(),
                });
            }
            Err(err) => {
                tracing::warn!("cannot apply remote clipboard locally: {err}");
            }
        }
    }

    async fn handle_clipboard_event(
        &mut self,
        event: ClipboardEvent,
        mesh: &Arc<Mesh>,
        clipboard: &Clipboard,
    ) {
        match event {
            ClipboardEvent::LocalChanged(snapshot) => {
                self.handle_local_snapshot(snapshot, mesh).await;
            }
            ClipboardEvent::TransferRequest { mime_type } => {
                self.handle_transfer_request(mime_type, mesh, clipboard)
                    .await;
            }
        }
    }

    async fn handle_local_snapshot(&mut self, snapshot: ClipboardSnapshot, mesh: &Arc<Mesh>) {
        let Some((primary_mime, primary_data)) = snapshot.primary() else {
            return;
        };
        let mime = primary_mime.to_string();
        let sha256 = sha256_hex(primary_data);
        let byte_size = primary_data.len() as u64;
        if let Some(suppressed) = &self.suppressed {
            if suppressed.mime == mime
                && suppressed.sha256 == sha256
                && suppressed.at.elapsed() < REMOTE_APPLY_SUPPRESSION
            {
                tracing::debug!("ignoring local clipboard echo of applied remote content");
                return;
            }
        }
        self.suppressed = None;
        let mime_types = snapshot.mime_types();
        let payloads = snapshot.into_payload_map();
        let offer_id = new_offer_id();
        match mesh
            .publish_clipboard_offer(
                offer_id.clone(),
                mime_types.clone(),
                payloads,
                byte_size,
                sha256,
            )
            .await
        {
            Ok(delivered) => {
                tracing::info!(
                    "published clipboard offer {offer_id} ({}) to {delivered} peer(s)",
                    mime_types.join(", ")
                );
                let mut status = self.status.write().await;
                status.local_offer = offer_id;
                status.last_mime = mime;
            }
            Err(err) => tracing::warn!("cannot publish clipboard offer: {err}"),
        }
    }

    async fn handle_transfer_request(
        &mut self,
        mime_type: String,
        mesh: &Arc<Mesh>,
        clipboard: &Clipboard,
    ) {
        let canonical = canonical_mime(&mime_type)
            .map(str::to_string)
            .unwrap_or_else(|| mime_type.to_string());
        let Some(current_id) = self.current_offer.clone() else {
            tracing::warn!("local paste requested {canonical} but no remote offer is active");
            let _ = clipboard.fail_transfer(&canonical).await;
            return;
        };
        let Some(remote) = self.offers.get(&current_id).cloned() else {
            let _ = clipboard.fail_transfer(&canonical).await;
            return;
        };
        if !remote.mime_types.iter().any(|mime| mime == &canonical) {
            tracing::warn!(
                "local paste requested {canonical} but offer {} only has {}",
                remote.offer_id,
                remote.mime_types.join(", ")
            );
            let _ = clipboard.fail_transfer(&canonical).await;
            return;
        }
        match mesh
            .request_clipboard(&remote.from_device, &remote.offer_id, &canonical)
            .await
        {
            Ok(()) => {
                tracing::debug!(
                    "requested clipboard payload {} for offer {} from {}",
                    canonical,
                    remote.offer_id,
                    remote.from_device
                );
            }
            Err(err) => {
                tracing::warn!("cannot request clipboard payload {canonical}: {err}");
                let _ = clipboard.fail_transfer(&canonical).await;
            }
        }
    }
}

/// Spawn the clipboard coordinator task. Clipboard startup runs in the
/// background so a slow portal permission dialog never blocks the daemon.
pub fn spawn(
    mesh: Arc<Mesh>,
    mut mesh_rx: mpsc::Receiver<ClipboardMeshEvent>,
    status: Arc<RwLock<ClipboardStatus>>,
) {
    tokio::spawn(async move {
        let (ready_tx, mut ready_rx) = oneshot::channel();
        tokio::spawn(async move {
            match Clipboard::start(ClipboardConfig::from_env()).await {
                Ok((clipboard, events)) => {
                    let _ = ready_tx.send(Ok((clipboard, events)));
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                }
            }
        });
        let mut ready_pending = true;
        let mut clipboard: Option<Clipboard> = None;
        let mut clip_events: Option<mpsc::Receiver<ClipboardEvent>> = None;
        let mut coordinator = Coordinator::new(status.clone());
        loop {
            tokio::select! {
                ready = &mut ready_rx, if ready_pending => {
                    ready_pending = false;
                    match ready {
                        Ok(Ok((clip, events))) => {
                            tracing::info!("clipboard backend active: {}", clip.kind());
                            status.write().await.backend = clip.kind().to_string();
                            clipboard = Some(clip.clone());
                            clip_events = Some(events);
                            coordinator.on_clipboard_ready(&mesh, &clip).await;
                        }
                        Ok(Err(err)) => {
                            tracing::warn!("clipboard disabled: {err}");
                            status.write().await.backend = "unavailable".to_string();
                        }
                        Err(_) => {
                            tracing::warn!("clipboard startup task failed");
                            status.write().await.backend = "unavailable".to_string();
                        }
                    }
                }
                Some(event) = next_clipboard_event(&mut clip_events) => {
                    if let Some(clip) = clipboard.as_ref() {
                        coordinator.handle_clipboard_event(event, &mesh, clip).await;
                    }
                }
                Some(event) = mesh_rx.recv() => {
                    coordinator
                        .handle_mesh_event(event, &mesh, clipboard.as_ref())
                        .await;
                }
                else => break,
            }
        }
        if let Some(clip) = clipboard.as_ref() {
            clip.shutdown().await;
        }
    });
}

async fn next_clipboard_event(
    rx: &mut Option<mpsc::Receiver<ClipboardEvent>>,
) -> Option<ClipboardEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

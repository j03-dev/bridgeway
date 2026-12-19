//! Daemon-side clipboard coordinator: bridges local clipboard events and
//! mesh clipboard frames for the Universal Clipboard.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bridgeway_clipboard::{
    Clipboard, ClipboardConfig, ClipboardEvent, ClipboardSnapshot, MIME_URI_LIST, canonical_mime,
    format_file_uri_list, sha256_hex,
};
use bridgeway_daemon::ClipboardStatus;
use bridgeway_net::{
    IncomingClipboardFile, IncomingClipboardFilesOffer, IncomingClipboardOffer,
    IncomingClipboardPayload, Mesh,
};
use bridgeway_proto::{ClipboardFileInfo, MAX_CLIPBOARD_BYTES, MAX_CLIPBOARD_FILES};
use tokio::sync::{RwLock, mpsc, oneshot};

const MAX_REMOTE_OFFERS: usize = 16;
const MAX_PENDING_FILE_BATCHES: usize = 16;
const REMOTE_APPLY_SUPPRESSION: Duration = Duration::from_secs(10);

static OFFER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Clipboard-related mesh events forwarded to the coordinator task.
pub enum ClipboardMeshEvent {
    Offer(IncomingClipboardOffer),
    FilesOffer(IncomingClipboardFilesOffer),
    Payload(IncomingClipboardPayload),
    File(IncomingClipboardFile),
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

#[derive(Debug, Clone)]
struct RemoteFileOffer {
    from_device: String,
    offer_id: String,
    files: Vec<ClipboardFileInfo>,
}

impl RemoteFileOffer {
    fn key(&self) -> (String, String) {
        (self.from_device.clone(), self.offer_id.clone())
    }
}

struct ClipboardFileBatch {
    file_count: u32,
    files: Vec<Option<PathBuf>>,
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
    file_offers: HashMap<(String, String), RemoteFileOffer>,
    file_offer_order: VecDeque<(String, String)>,
    current_file_offer: Option<(String, String)>,
    requested_file_offers: HashSet<(String, String)>,
    pending_file_requests: HashMap<(String, String), usize>,
    completed_file_lists: HashMap<(String, String), Vec<u8>>,
    completed_file_order: VecDeque<(String, String)>,
    pending_eager: Option<(String, String)>,
    file_batches: HashMap<(String, String), ClipboardFileBatch>,
    file_batch_order: VecDeque<(String, String)>,
    pending_file_clipboards: VecDeque<(String, String, Vec<PathBuf>)>,
    suppressed: Option<Suppressed>,
    status: Arc<RwLock<ClipboardStatus>>,
}

impl Coordinator {
    fn new(status: Arc<RwLock<ClipboardStatus>>) -> Self {
        Self {
            offers: HashMap::new(),
            order: VecDeque::new(),
            current_offer: None,
            file_offers: HashMap::new(),
            file_offer_order: VecDeque::new(),
            current_file_offer: None,
            requested_file_offers: HashSet::new(),
            pending_file_requests: HashMap::new(),
            completed_file_lists: HashMap::new(),
            completed_file_order: VecDeque::new(),
            pending_eager: None,
            file_batches: HashMap::new(),
            file_batch_order: VecDeque::new(),
            pending_file_clipboards: VecDeque::new(),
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
            ClipboardMeshEvent::FilesOffer(offer) => {
                self.handle_remote_files_offer(offer, mesh, clipboard).await
            }
            ClipboardMeshEvent::Payload(payload) => {
                self.handle_remote_payload(payload, clipboard).await
            }
            ClipboardMeshEvent::File(file) => self.handle_remote_file(file, clipboard).await,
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
        self.current_file_offer = None;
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

    async fn handle_remote_files_offer(
        &mut self,
        offer: IncomingClipboardFilesOffer,
        mesh: &Arc<Mesh>,
        clipboard: Option<&Clipboard>,
    ) {
        if offer.from_device.trim().is_empty()
            || offer.offer_id.trim().is_empty()
            || offer.offer_id.len() > 128
            || offer.files.is_empty()
            || offer.files.len() > MAX_CLIPBOARD_FILES
            || offer.files.iter().any(|file| {
                file.filename.trim().is_empty()
                    || file.filename.len() > 255
                    || file.mime_type.trim().is_empty()
                    || file.mime_type.len() > 128
            })
        {
            tracing::warn!(
                "ignoring invalid clipboard file offer {} from {}",
                offer.offer_id,
                offer.from_device
            );
            return;
        }
        let remote = RemoteFileOffer {
            from_device: offer.from_device,
            offer_id: offer.offer_id,
            files: offer.files,
        };
        let key = remote.key();
        if !self.file_offers.contains_key(&key) {
            self.file_offer_order.push_back(key.clone());
        }
        self.file_offers.insert(key.clone(), remote.clone());
        while self.file_offer_order.len() > MAX_REMOTE_OFFERS {
            if let Some(oldest) = self.file_offer_order.pop_front() {
                self.file_offers.remove(&oldest);
                self.requested_file_offers.remove(&oldest);
                self.pending_file_requests.remove(&oldest);
                self.completed_file_lists.remove(&oldest);
                self.remove_file_batch(&oldest);
            }
        }
        self.current_offer = None;
        self.current_file_offer = Some(key);
        self.pending_eager = None;
        {
            let mut status = self.status.write().await;
            status.remote_offer = remote.offer_id.clone();
            status.last_mime = MIME_URI_LIST.to_string();
        }
        tracing::info!(
            "remote clipboard file offer {} from {} ({} file(s))",
            remote.offer_id,
            remote.from_device,
            remote.files.len()
        );
        if let Some(clipboard) = clipboard {
            self.begin_remote_files_offer(&remote, mesh, clipboard)
                .await;
        }
    }

    async fn begin_remote_files_offer(
        &mut self,
        remote: &RemoteFileOffer,
        mesh: &Arc<Mesh>,
        clipboard: &Clipboard,
    ) {
        if clipboard.uses_lazy_ownership() {
            match clipboard
                .claim_remote_offer(&[MIME_URI_LIST.to_string()])
                .await
            {
                Ok(()) => tracing::debug!(
                    "claimed local file-list clipboard offer {} without transferring file bytes",
                    remote.offer_id
                ),
                Err(err) => tracing::warn!(
                    "cannot claim local clipboard for file offer {}: {err}",
                    remote.offer_id
                ),
            }
        } else if let Err(err) = self.request_remote_files(remote, mesh).await {
            tracing::warn!(
                "cannot request clipboard files from {}: {err}",
                remote.from_device
            );
        }
    }

    async fn request_remote_files(
        &mut self,
        remote: &RemoteFileOffer,
        mesh: &Arc<Mesh>,
    ) -> Result<(), String> {
        let key = remote.key();
        if !self.requested_file_offers.insert(key.clone()) {
            return Ok(());
        }
        if let Err(err) = mesh
            .request_clipboard_files(&remote.from_device, &remote.offer_id)
            .await
        {
            self.requested_file_offers.remove(&key);
            return Err(err.to_string());
        }
        Ok(())
    }

    async fn on_clipboard_ready(&mut self, mesh: &Arc<Mesh>, clipboard: &Clipboard) {
        if let Some(remote) = self
            .current_offer
            .as_ref()
            .and_then(|current_id| self.offers.get(current_id))
            .cloned()
        {
            self.begin_remote_offer(&remote, mesh, clipboard).await;
        }
        if let Some(remote) = self
            .current_file_offer
            .as_ref()
            .and_then(|key| self.file_offers.get(key))
            .cloned()
        {
            self.begin_remote_files_offer(&remote, mesh, clipboard)
                .await;
        }
        while let Some((from_device, offer_id, paths)) = self.pending_file_clipboards.pop_front() {
            self.apply_remote_file_list(from_device, offer_id, paths, clipboard)
                .await;
        }
    }

    fn remove_file_batch(&mut self, key: &(String, String)) {
        self.file_batches.remove(key);
        self.file_batch_order.retain(|candidate| candidate != key);
    }

    async fn fail_pending_file_requests(
        &mut self,
        key: &(String, String),
        clipboard: Option<&Clipboard>,
    ) {
        self.requested_file_offers.remove(key);
        let pending = self.pending_file_requests.remove(key).unwrap_or_default();
        if let Some(clipboard) = clipboard {
            for _ in 0..pending {
                let _ = clipboard.fail_transfer(MIME_URI_LIST).await;
            }
        }
    }

    fn collect_clipboard_file(
        &mut self,
        file: IncomingClipboardFile,
    ) -> Result<Option<(String, String, Vec<PathBuf>)>, String> {
        if file.from_device.trim().is_empty()
            || file.offer_id.trim().is_empty()
            || file.offer_id.len() > 128
            || file.file_count == 0
            || file.file_count as usize > MAX_CLIPBOARD_FILES
            || file.file_index >= file.file_count
        {
            return Err("invalid clipboard file metadata".to_string());
        }
        let key = (file.from_device.clone(), file.offer_id.clone());
        if !self.file_batches.contains_key(&key) {
            if self.file_batches.len() >= MAX_PENDING_FILE_BATCHES {
                if let Some(oldest) = self.file_batch_order.pop_front() {
                    self.file_batches.remove(&oldest);
                }
            }
            self.file_batch_order.push_back(key.clone());
            self.file_batches.insert(
                key.clone(),
                ClipboardFileBatch {
                    file_count: file.file_count,
                    files: vec![None; file.file_count as usize],
                },
            );
        }
        let invalid = self.file_batches.get(&key).is_some_and(|batch| {
            batch.file_count != file.file_count || batch.files[file.file_index as usize].is_some()
        });
        if invalid {
            self.remove_file_batch(&key);
            return Err("conflicting or duplicate clipboard file".to_string());
        }
        let batch = self
            .file_batches
            .get_mut(&key)
            .expect("clipboard file batch was inserted");
        batch.files[file.file_index as usize] = Some(file.local_path);
        if !batch.files.iter().all(Option::is_some) {
            return Ok(None);
        }
        let batch = self
            .file_batches
            .remove(&key)
            .expect("complete clipboard file batch exists");
        self.file_batch_order.retain(|candidate| candidate != &key);
        let paths = batch
            .files
            .into_iter()
            .map(|path| path.expect("complete clipboard file batch has no gaps"))
            .collect();
        Ok(Some((key.0, key.1, paths)))
    }

    async fn handle_remote_file(
        &mut self,
        file: IncomingClipboardFile,
        clipboard: Option<&Clipboard>,
    ) {
        let sender = file.from_device.clone();
        let offer_id = file.offer_id.clone();
        let key = (sender.clone(), offer_id.clone());
        if !self.requested_file_offers.contains(&key) {
            tracing::warn!("ignoring unsolicited clipboard file {offer_id} from {sender}");
            return;
        }
        let Some(offer) = self.file_offers.get(&key) else {
            tracing::warn!("ignoring clipboard file {offer_id} from unknown offer by {sender}");
            return;
        };
        let matches_offer = offer
            .files
            .get(file.file_index as usize)
            .is_some_and(|info| {
                file.file_count as usize == offer.files.len()
                    && info.filename == file.filename
                    && info.mime_type == file.mime_type
                    && info.total_bytes == file.total_bytes
            });
        if !matches_offer {
            self.remove_file_batch(&key);
            self.fail_pending_file_requests(&key, clipboard).await;
            tracing::warn!("ignoring clipboard file {offer_id} from {sender}: metadata mismatch");
            return;
        }
        if !file.local_path.is_file() {
            self.fail_pending_file_requests(&key, clipboard).await;
            tracing::warn!(
                "ignoring clipboard file {} from {sender}: local file is missing",
                file.local_path.display()
            );
            return;
        }
        let (from_device, offer_id, paths) = match self.collect_clipboard_file(file) {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(err) => {
                self.fail_pending_file_requests(&key, clipboard).await;
                tracing::warn!("ignoring clipboard file {offer_id} from {sender}: {err}");
                return;
            }
        };
        if let Some(clipboard) = clipboard {
            self.apply_remote_file_list(from_device, offer_id, paths, clipboard)
                .await;
        } else {
            if self.pending_file_clipboards.len() >= MAX_REMOTE_OFFERS {
                self.pending_file_clipboards.pop_front();
            }
            self.pending_file_clipboards
                .push_back((from_device, offer_id, paths));
        }
    }

    async fn apply_remote_file_list(
        &mut self,
        from_device: String,
        offer_id: String,
        paths: Vec<PathBuf>,
        clipboard: &Clipboard,
    ) {
        let key = (from_device.clone(), offer_id.clone());
        let data = match format_file_uri_list(&paths) {
            Ok(data) => data,
            Err(err) => {
                self.fail_pending_file_requests(&key, Some(clipboard)).await;
                tracing::warn!("cannot format clipboard file list {offer_id}: {err}");
                return;
            }
        };
        let sha256 = sha256_hex(&data);
        let pending_requests = self.pending_file_requests.remove(&key).unwrap_or_default();
        self.requested_file_offers.remove(&key);
        self.suppressed = Some(Suppressed {
            mime: MIME_URI_LIST.to_string(),
            sha256: sha256.clone(),
            at: Instant::now(),
        });
        let result = if clipboard.uses_lazy_ownership() && pending_requests > 0 {
            let mut result = Ok(());
            for _ in 0..pending_requests {
                if let Err(err) = clipboard.complete_transfer(MIME_URI_LIST, &data).await {
                    result = Err(err);
                    break;
                }
            }
            result
        } else {
            clipboard.write_local(MIME_URI_LIST, &data).await
        };
        match result {
            Ok(()) => {
                self.current_offer = None;
                self.pending_eager = None;
                if !self.completed_file_lists.contains_key(&key) {
                    self.completed_file_order.push_back(key.clone());
                }
                self.completed_file_lists.insert(key.clone(), data);
                while self.completed_file_order.len() > MAX_REMOTE_OFFERS {
                    if let Some(oldest) = self.completed_file_order.pop_front() {
                        self.completed_file_lists.remove(&oldest);
                    }
                }
                let mut status = self.status.write().await;
                status.remote_offer = offer_id.clone();
                status.last_mime = MIME_URI_LIST.to_string();
                tracing::info!(
                    "provided clipboard file list {offer_id} with {} file(s) from {from_device}",
                    paths.len()
                );
            }
            Err(err) => {
                self.suppressed = None;
                for _ in 0..pending_requests {
                    let _ = clipboard.fail_transfer(MIME_URI_LIST).await;
                }
                tracing::warn!("cannot apply clipboard file list {offer_id}: {err}");
            }
        }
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
        let file_paths = snapshot.file_paths();
        if !file_paths.is_empty() {
            let Some(data) = snapshot.get(MIME_URI_LIST) else {
                return;
            };
            let sha256 = sha256_hex(data);
            if self.is_suppressed(MIME_URI_LIST, &sha256) {
                tracing::debug!("ignoring local clipboard echo of received files");
                return;
            }
            self.suppressed = None;
            let offer_id = new_offer_id();
            match mesh
                .publish_clipboard_files(offer_id.clone(), file_paths.clone())
                .await
            {
                Ok(delivered) => {
                    tracing::info!(
                        "published clipboard file offer {offer_id} with {} file(s) to {delivered} peer(s)",
                        file_paths.len()
                    );
                    let mut status = self.status.write().await;
                    status.local_offer = offer_id;
                    status.last_mime = MIME_URI_LIST.to_string();
                }
                Err(err) => tracing::warn!("cannot publish clipboard file list: {err}"),
            }
            return;
        }
        let Some((primary_mime, primary_data)) = snapshot.primary() else {
            return;
        };
        let mime = primary_mime.to_string();
        let sha256 = sha256_hex(primary_data);
        let byte_size = primary_data.len() as u64;
        if self.is_suppressed(&mime, &sha256) {
            tracing::debug!("ignoring local clipboard echo of applied remote content");
            return;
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

    fn is_suppressed(&self, mime: &str, sha256: &str) -> bool {
        self.suppressed.as_ref().is_some_and(|suppressed| {
            suppressed.mime == mime
                && suppressed.sha256 == sha256
                && suppressed.at.elapsed() < REMOTE_APPLY_SUPPRESSION
        })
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
        if canonical == MIME_URI_LIST
            && let Some(key) = self.current_file_offer.clone()
        {
            if let Some(data) = self.completed_file_lists.get(&key).cloned() {
                if let Err(err) = clipboard.complete_transfer(MIME_URI_LIST, &data).await {
                    tracing::warn!("cannot serve cached clipboard file list: {err}");
                    let _ = clipboard.fail_transfer(MIME_URI_LIST).await;
                }
                return;
            }
            let Some(remote) = self.file_offers.get(&key).cloned() else {
                let _ = clipboard.fail_transfer(MIME_URI_LIST).await;
                return;
            };
            *self.pending_file_requests.entry(key.clone()).or_default() += 1;
            if self.requested_file_offers.contains(&key) {
                return;
            }
            self.requested_file_offers.insert(key.clone());
            match mesh
                .request_clipboard_files(&remote.from_device, &remote.offer_id)
                .await
            {
                Ok(()) => tracing::debug!(
                    "requested clipboard file bytes for offer {} from {} after paste",
                    remote.offer_id,
                    remote.from_device
                ),
                Err(err) => {
                    self.requested_file_offers.remove(&key);
                    let pending = self.pending_file_requests.remove(&key).unwrap_or(1);
                    tracing::warn!("cannot request clipboard file list: {err}");
                    for _ in 0..pending {
                        let _ = clipboard.fail_transfer(MIME_URI_LIST).await;
                    }
                }
            }
            return;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn coordinator() -> Coordinator {
        Coordinator::new(Arc::new(RwLock::new(ClipboardStatus::default())))
    }

    fn incoming_file(index: u32, count: u32, path: &str) -> IncomingClipboardFile {
        IncomingClipboardFile {
            from_device: "peer-a".to_string(),
            offer_id: "offer-a".to_string(),
            file_index: index,
            file_count: count,
            filename: format!("file-{index}.png"),
            local_path: PathBuf::from(path),
            mime_type: "image/png".to_string(),
            total_bytes: 1,
        }
    }

    #[test]
    fn assembles_clipboard_files_in_advertised_order() {
        let mut coordinator = coordinator();
        assert!(
            coordinator
                .collect_clipboard_file(incoming_file(1, 2, "/tmp/second.png"))
                .unwrap()
                .is_none()
        );
        let (device, offer, paths) = coordinator
            .collect_clipboard_file(incoming_file(0, 2, "/tmp/first.png"))
            .unwrap()
            .unwrap();

        assert_eq!(device, "peer-a");
        assert_eq!(offer, "offer-a");
        assert_eq!(
            paths,
            vec![
                PathBuf::from("/tmp/first.png"),
                PathBuf::from("/tmp/second.png")
            ]
        );
        assert!(coordinator.file_batches.is_empty());
    }

    #[test]
    fn discards_clipboard_file_batch_on_duplicate_index() {
        let mut coordinator = coordinator();
        assert!(
            coordinator
                .collect_clipboard_file(incoming_file(0, 2, "/tmp/first.png"))
                .unwrap()
                .is_none()
        );
        assert!(
            coordinator
                .collect_clipboard_file(incoming_file(0, 2, "/tmp/duplicate.png"))
                .is_err()
        );
        assert!(coordinator.file_batches.is_empty());
        assert!(coordinator.file_batch_order.is_empty());
    }
}

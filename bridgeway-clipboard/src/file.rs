//! File-store clipboard fallback.
//!
//! The current selection is stored as `selection.json` plus payload files in
//! `~/.local/share/bridgeway/clipboard/` (override with
//! `BRIDGEWAY_CLIPBOARD_DIR`). A polling watcher turns changes into
//! [`ClipboardEvent::LocalChanged`] events; writes from remote peers update the
//! same store.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::{Mutex, mpsc};

use crate::{ClipboardError, ClipboardEvent, ClipboardSnapshot, canonical_mime};

const STATE_FILE: &str = "selection.json";
const POLL_INTERVAL: Duration = Duration::from_millis(300);

static FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Resolve the directory used by the file-store backend.
pub fn resolve_clipboard_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if let Ok(dir) = std::env::var("BRIDGEWAY_CLIPBOARD_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    dirs::data_local_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("bridgeway")
        .join("clipboard")
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct SelectionState {
    #[serde(default)]
    entries: Vec<SelectionEntry>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct SelectionEntry {
    mime_type: String,
    file: String,
}

pub(crate) struct FileBackend {
    dir: PathBuf,
    write_lock: Mutex<()>,
}

impl FileBackend {
    pub(crate) async fn start(
        tx: mpsc::Sender<ClipboardEvent>,
        override_dir: Option<PathBuf>,
    ) -> Result<Self, ClipboardError> {
        let dir = resolve_clipboard_dir(override_dir.as_deref());
        fs::create_dir_all(&dir).await?;
        let watch_dir = dir.clone();
        tokio::spawn(watch_loop(watch_dir, tx));
        Ok(Self {
            dir,
            write_lock: Mutex::new(()),
        })
    }

    pub(crate) async fn write_local(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).ok_or_else(|| {
            ClipboardError::Unsupported(format!("unsupported clipboard MIME type: {mime_type}"))
        })?;
        let _guard = self.write_lock.lock().await;
        fs::create_dir_all(&self.dir).await?;
        let old = read_state(&self.dir).await.unwrap_or_default();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let filename = format!("payload-{timestamp:032x}-{seq:08x}.bin");
        fs::write(self.dir.join(&filename), data).await?;
        let state = SelectionState {
            entries: vec![SelectionEntry {
                mime_type: canonical.to_string(),
                file: filename.clone(),
            }],
        };
        let json = serde_json::to_vec_pretty(&state).map_err(|err| {
            ClipboardError::Unavailable(format!("serialize clipboard state: {err}"))
        })?;
        let tmp_path = self.dir.join(format!(".{STATE_FILE}.{seq}.tmp"));
        fs::write(&tmp_path, json).await?;
        fs::rename(&tmp_path, self.dir.join(STATE_FILE)).await?;
        for old_entry in old.entries {
            if old_entry.file != filename {
                if let Some(name) = safe_file_name(&old_entry.file) {
                    let _ = fs::remove_file(self.dir.join(name)).await;
                }
            }
        }
        Ok(())
    }
}

fn safe_file_name(raw: &str) -> Option<&str> {
    let path = Path::new(raw);
    let mut components = path.components();
    let first = components.next()?;
    if components.next().is_some() {
        return None;
    }
    match first {
        std::path::Component::Normal(name) => name.to_str(),
        _ => None,
    }
}

async fn read_state(dir: &Path) -> Option<SelectionState> {
    let bytes = fs::read(dir.join(STATE_FILE)).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn snapshot_from_state(dir: &Path, raw: &[u8]) -> ClipboardSnapshot {
    let Ok(state) = serde_json::from_slice::<SelectionState>(raw) else {
        return ClipboardSnapshot::default();
    };
    let mut payloads = Vec::new();
    for entry in state.entries {
        let Some(canonical) = canonical_mime(&entry.mime_type) else {
            continue;
        };
        let Some(name) = safe_file_name(&entry.file) else {
            continue;
        };
        match fs::read(dir.join(name)).await {
            Ok(data) => payloads.push((canonical.to_string(), data)),
            Err(err) => {
                tracing::debug!("cannot read clipboard payload file {name}: {err}");
            }
        }
    }
    ClipboardSnapshot::new(payloads)
}

async fn watch_loop(dir: PathBuf, tx: mpsc::Sender<ClipboardEvent>) {
    let mut last_raw: Option<Option<Vec<u8>>> = None;
    let mut last_signature: Option<Vec<(String, String)>> = None;
    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let raw = fs::read(dir.join(STATE_FILE)).await.ok();
        if last_raw.as_ref() == Some(&raw) {
            continue;
        }
        last_raw = Some(raw.clone());
        let snapshot = match raw {
            Some(bytes) => snapshot_from_state(&dir, &bytes).await,
            None => ClipboardSnapshot::default(),
        };
        if snapshot.is_empty() {
            last_signature = None;
            continue;
        }
        let signature = snapshot.signature();
        if last_signature.as_ref() == Some(&signature) {
            continue;
        }
        last_signature = Some(signature);
        if tx
            .send(ClipboardEvent::LocalChanged(snapshot))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MIME_PNG, MIME_TEXT};
    use tokio::time::timeout;

    #[tokio::test]
    async fn file_store_round_trip_and_watch() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let backend = FileBackend::start(tx, Some(dir.path().to_path_buf()))
            .await
            .unwrap();

        backend
            .write_local(MIME_TEXT, b"hello file clipboard")
            .await
            .unwrap();
        let event = timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ClipboardEvent::LocalChanged(snapshot) = event else {
            panic!("expected LocalChanged");
        };
        assert_eq!(snapshot.mime_types(), vec![MIME_TEXT.to_string()]);
        assert_eq!(snapshot.primary().unwrap().1, b"hello file clipboard");

        backend.write_local(MIME_PNG, &[1, 2, 3, 4]).await.unwrap();
        let changed = loop {
            let event = timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let ClipboardEvent::LocalChanged(snapshot) = event {
                if snapshot.mime_types() == vec![MIME_PNG.to_string()] {
                    break snapshot;
                }
            }
        };
        assert_eq!(changed.primary().unwrap().1, &[1, 2, 3, 4]);
    }

    #[test]
    fn rejects_path_escape_in_state_file() {
        assert_eq!(safe_file_name("payload.bin"), Some("payload.bin"));
        assert_eq!(safe_file_name("../etc/passwd"), None);
        assert_eq!(safe_file_name("/etc/passwd"), None);
    }
}

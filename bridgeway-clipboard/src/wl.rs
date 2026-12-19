//! `wl-clipboard` (`wl-paste` / `wl-copy`) backend.

use std::time::Duration;

use bridgeway_proto::MAX_CLIPBOARD_BYTES;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::{
    ClipboardError, ClipboardEvent, ClipboardSnapshot, SUPPORTED_MIME_TYPES, canonical_mime,
};

const LIST_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(750);
const WATCH_MARKER: &str = "__bridgeway_clipboard_changed__";

pub(crate) struct WlBackend;

impl WlBackend {
    pub(crate) async fn write_local(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).ok_or_else(|| {
            ClipboardError::Unsupported(format!("unsupported clipboard MIME type: {mime_type}"))
        })?;
        let mut child = Command::new("wl-copy")
            .arg("--type")
            .arg(canonical)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ClipboardError::Unavailable(format!("cannot launch wl-copy: {err}")))?;
        let mut stdin = child.stdin.take().ok_or_else(|| {
            ClipboardError::Unavailable("wl-copy did not expose stdin".to_string())
        })?;
        let write_result = async move {
            stdin.write_all(data).await?;
            stdin.shutdown().await?;
            Ok::<(), std::io::Error>(())
        }
        .await;
        if let Err(err) = write_result {
            let _ = child.kill().await;
            return Err(ClipboardError::Io(err));
        }
        let status = tokio::time::timeout(WRITE_TIMEOUT, child.wait())
            .await
            .map_err(|_| ClipboardError::Unavailable("wl-copy timed out".to_string()))?
            .map_err(ClipboardError::Io)?;
        if !status.success() {
            return Err(ClipboardError::Unavailable(format!(
                "wl-copy exited with {status}"
            )));
        }
        Ok(())
    }
}

pub(crate) async fn available() -> bool {
    let wayland_display = std::env::var("WAYLAND_DISPLAY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let wayland_socket = std::env::var("WAYLAND_SOCKET")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !wayland_display && !wayland_socket {
        return false;
    }
    program_exists("wl-paste").await && program_exists("wl-copy").await
}

async fn program_exists(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok()
}

pub(crate) async fn start(
    tx: mpsc::Sender<ClipboardEvent>,
) -> Result<crate::Backend, ClipboardError> {
    if !available().await {
        return Err(ClipboardError::Unavailable(
            "wl-clipboard (wl-paste/wl-copy) is not available on this session".to_string(),
        ));
    }
    tokio::spawn(watch_loop(tx));
    Ok(crate::Backend::Wl(WlBackend))
}

async fn watch_loop(tx: mpsc::Sender<ClipboardEvent>) {
    let mut last: Option<Vec<(String, String)>> = None;
    if !check_and_emit(&tx, &mut last).await {
        return;
    }

    // On compositors supporting wlroots data-control (niri, sway) wl-paste
    // --watch reacts immediately to selection changes. GNOME/Mutter rejects
    // it ("Watch mode requires a compositor that supports the data-control
    // protocol"), in which case we fall back to polling below.
    run_watch_mode(&tx, &mut last).await;

    let mut interval = tokio::time::interval(POLL_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        interval.tick().await;
        if !check_and_emit(&tx, &mut last).await {
            break;
        }
    }
}

async fn run_watch_mode(
    tx: &mpsc::Sender<ClipboardEvent>,
    last: &mut Option<Vec<(String, String)>>,
) {
    let child = Command::new("wl-paste")
        .args(["--watch", "echo", WATCH_MARKER])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            tracing::debug!("cannot launch wl-paste --watch: {err}");
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else {
        return;
    };
    let mut lines = BufReader::new(stdout).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(_)) => {
                        // Let the compositor finish publishing all MIME types.
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        if !check_and_emit(tx, last).await {
                            return;
                        }
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            status = child.wait() => {
                tracing::debug!("wl-paste --watch exited: {status:?}");
                break;
            }
        }
    }
    let _ = child.kill().await;
}

async fn check_and_emit(
    tx: &mpsc::Sender<ClipboardEvent>,
    last: &mut Option<Vec<(String, String)>>,
) -> bool {
    let snapshot = match read_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::debug!("cannot read Wayland clipboard: {err}");
            return true;
        }
    };
    if snapshot.is_empty() {
        *last = None;
        return true;
    }
    let signature = snapshot.signature();
    if last.as_ref() == Some(&signature) {
        return true;
    }
    *last = Some(signature);
    if tx
        .send(ClipboardEvent::LocalChanged(snapshot))
        .await
        .is_err()
    {
        return false;
    }
    true
}

async fn read_snapshot() -> Result<ClipboardSnapshot, ClipboardError> {
    let mut list_cmd = Command::new("wl-paste");
    list_cmd.arg("--list-types");
    let types_output = match run_capture(list_cmd, LIST_TIMEOUT, 64 * 1024).await {
        Ok(output) => output,
        Err(err) => {
            // `wl-paste --list-types` exits non-zero when the selection is
            // empty ("Nothing is copied"). Treat that as an empty snapshot so
            // the change-signature resets and re-copying the same data later
            // still produces a new offer.
            tracing::debug!("no Wayland clipboard selection: {err}");
            return Ok(ClipboardSnapshot::default());
        }
    };
    let offered: Vec<String> = String::from_utf8_lossy(&types_output)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let mut payloads = Vec::new();
    for canonical in SUPPORTED_MIME_TYPES {
        let Some(actual) = offered
            .iter()
            .find(|mime| canonical_mime(mime) == Some(canonical))
        else {
            continue;
        };
        let mut read_cmd = Command::new("wl-paste");
        read_cmd.args(["--no-newline", "--type", actual.as_str()]);
        match run_capture(read_cmd, READ_TIMEOUT, MAX_CLIPBOARD_BYTES + 1).await {
            Ok(data) if !data.is_empty() && data.len() <= MAX_CLIPBOARD_BYTES => {
                payloads.push((canonical.to_string(), data));
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!("wl-paste --type {actual} failed: {err}");
            }
        }
    }
    Ok(ClipboardSnapshot::new(payloads))
}

async fn run_capture(
    mut command: Command,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>, ClipboardError> {
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let future = async {
        let mut child: Child = command
            .spawn()
            .map_err(|err| ClipboardError::Unavailable(format!("cannot launch wl-paste: {err}")))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ClipboardError::Unavailable("wl-paste did not expose stdout".to_string())
        })?;
        let mut buffer = Vec::new();
        let mut limited = stdout.take((limit as u64).saturating_add(1));
        let read = limited.read_to_end(&mut buffer).await;
        if let Err(err) = read {
            let _ = child.kill().await;
            return Err(ClipboardError::Io(err));
        }
        if buffer.len() > limit {
            let _ = child.kill().await;
            return Err(ClipboardError::Unavailable(format!(
                "wl-paste output exceeds limit of {limit} bytes"
            )));
        }
        let status = child.wait().await.map_err(ClipboardError::Io)?;
        if !status.success() {
            return Err(ClipboardError::Unavailable(format!(
                "wl-paste exited with {status}"
            )));
        }
        Ok(buffer)
    };
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ClipboardError::Unavailable("wl-paste timed out".to_string()))?
}

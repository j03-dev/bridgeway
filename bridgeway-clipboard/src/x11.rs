//! X11/XWayland clipboard backend using `xclip`.
//!
//! On GNOME, `wl-paste`/`wl-copy` fall back to the standard Wayland data
//! device protocol, which requires creating a short-lived 1×1 `xdg_toplevel`
//! window. GNOME Shell surfaces that window as a blinking `wl-clipboard` app
//! in the dock when wl-clipboard is spawned repeatedly (polling / applying
//! remote payloads). `xclip` talks to the XWayland clipboard bridge instead
//! and does not create a Wayland toplevel, so it is preferred on GNOME when
//! available.

use std::time::Duration;

use bridgeway_proto::MAX_CLIPBOARD_BYTES;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::{
    ClipboardError, ClipboardEvent, ClipboardSnapshot, SUPPORTED_MIME_TYPES, canonical_mime,
};

const LIST_TIMEOUT: Duration = Duration::from_secs(3);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(750);
const CLIPBOARD_SELECTION: &str = "clipboard";

pub(crate) struct X11Backend;

impl X11Backend {
    pub(crate) async fn write_local(
        &self,
        mime_type: &str,
        data: &[u8],
    ) -> Result<(), ClipboardError> {
        let canonical = canonical_mime(mime_type).ok_or_else(|| {
            ClipboardError::Unsupported(format!("unsupported clipboard MIME type: {mime_type}"))
        })?;
        let mut child = Command::new("xclip")
            .args([
                "-selection",
                CLIPBOARD_SELECTION,
                "-target",
                canonical,
                "-in",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| ClipboardError::Unavailable(format!("cannot launch xclip: {err}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ClipboardError::Unavailable("xclip did not expose stdin".to_string()))?;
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
            .map_err(|_| ClipboardError::Unavailable("xclip timed out".to_string()))?
            .map_err(ClipboardError::Io)?;
        if !status.success() {
            return Err(ClipboardError::Unavailable(format!(
                "xclip exited with {status}"
            )));
        }
        Ok(())
    }
}

pub(crate) async fn available() -> bool {
    let display = std::env::var("DISPLAY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !display {
        return false;
    }
    program_exists("xclip").await
}

async fn program_exists(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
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
            "xclip is not available (needs an X11/XWayland DISPLAY)".to_string(),
        ));
    }
    tokio::spawn(watch_loop(tx));
    Ok(crate::Backend::X11(X11Backend))
}

pub(crate) async fn watch_loop(tx: mpsc::Sender<ClipboardEvent>) {
    let mut last: Option<Vec<(String, String)>> = None;
    if !check_and_emit(&tx, &mut last).await {
        return;
    }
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

async fn check_and_emit(
    tx: &mpsc::Sender<ClipboardEvent>,
    last: &mut Option<Vec<(String, String)>>,
) -> bool {
    let snapshot = match read_snapshot().await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::debug!("cannot read X11 clipboard: {err}");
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
    let mut targets_cmd = Command::new("xclip");
    targets_cmd.args([
        "-selection",
        CLIPBOARD_SELECTION,
        "-target",
        "TARGETS",
        "-out",
    ]);
    let targets_output = match run_capture(targets_cmd, LIST_TIMEOUT, 64 * 1024).await {
        Ok(output) => output,
        Err(err) => {
            // No X11 selection owner (or nothing copied yet). Treat it as an
            // empty snapshot so polling can pick up the next copy.
            tracing::debug!("no X11 clipboard selection: {err}");
            return Ok(ClipboardSnapshot::default());
        }
    };
    let offered: Vec<String> = String::from_utf8_lossy(&targets_output)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let mut payloads = Vec::new();
    for canonical in SUPPORTED_MIME_TYPES {
        let Some(actual) = offered
            .iter()
            .find(|target| canonical_mime(target) == Some(canonical))
        else {
            continue;
        };
        let mut read_cmd = Command::new("xclip");
        read_cmd.args([
            "-selection",
            CLIPBOARD_SELECTION,
            "-target",
            actual.as_str(),
            "-out",
        ]);
        match run_capture(read_cmd, READ_TIMEOUT, MAX_CLIPBOARD_BYTES + 1).await {
            Ok(data) if !data.is_empty() && data.len() <= MAX_CLIPBOARD_BYTES => {
                payloads.push((canonical.to_string(), data));
            }
            Ok(_) => {}
            Err(err) => {
                tracing::debug!("xclip -target {actual} failed: {err}");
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
            .map_err(|err| ClipboardError::Unavailable(format!("cannot launch xclip: {err}")))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ClipboardError::Unavailable("xclip did not expose stdout".to_string())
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
                "xclip output exceeds limit of {limit} bytes"
            )));
        }
        let status = child.wait().await.map_err(ClipboardError::Io)?;
        if !status.success() {
            return Err(ClipboardError::Unavailable(format!(
                "xclip exited with {status}"
            )));
        }
        Ok(buffer)
    };
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| ClipboardError::Unavailable("xclip timed out".to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MIME_TEXT;

    #[tokio::test]
    #[ignore = "writes to the real X11 clipboard"]
    async fn x11_clipboard_round_trip() {
        if !available().await {
            return;
        }
        let backend = X11Backend;
        let data = b"bridgeway-xclip-probe";
        backend.write_local(MIME_TEXT, data).await.unwrap();
        let snapshot = read_snapshot().await.unwrap();
        assert_eq!(
            snapshot.primary(),
            Some((MIME_TEXT, &data[..])),
            "snapshot was {:?}",
            snapshot.mime_types()
        );
    }
}

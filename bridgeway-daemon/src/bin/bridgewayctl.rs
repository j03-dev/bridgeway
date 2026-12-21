//! `bridgewayctl` — inspect the Bridgeway daemon over session D-Bus.
//! Primary desktop target is GNOME Shell; this CLI is also the headless
//! fallback for niri and any other Wayland compositor without Shell integration.

use std::path::PathBuf;

use bridgeway_daemon::{BUS_NAME, INTERFACE, OBJECT_PATH};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "bridgewayctl", about = "Bridgeway daemon control")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show active account fingerprint and known peers.
    Status,
    /// List known devices with online/nearby state.
    Devices,
    /// Revoke a trusted device by ID.
    Revoke { device_id: String },
    /// Sync the trusted-devices cache with the account cloud folder.
    Sync,
    /// Show the Universal Clipboard backend and last offers.
    Clipboard,
    /// Send a file to a trusted online device.
    Send {
        /// Target device ID or hostname.
        #[arg(long)]
        to: String,
        /// Auto-open the file on the receiver (mpv for video, Loupe for images).
        #[arg(long)]
        show: bool,
        /// File path or file:// URI to send.
        file: String,
    },
    /// Share a selected window with a trusted online device.
    Cast {
        /// Target device ID or hostname.
        #[arg(long)]
        to: String,
        /// Title displayed to the receiver for the selected window.
        #[arg(long, default_value = "Shared window")]
        title: String,
    },
    /// Stop an active window cast by session ID.
    Stop { session_id: String },
    /// Universal Control: enable, disable, show status, release, or assign edges.
    Uc {
        #[command(subcommand)]
        command: UcCommand,
    },
}

#[derive(Subcommand)]
enum UcCommand {
    /// Show the Universal Control state.
    Status,
    /// Enable Universal Control on this PC.
    Enable,
    /// Disable Universal Control on this PC.
    Disable,
    /// Release the active input session (or a specific session ID).
    Release {
        #[arg(default_value = "")]
        session_id: String,
    },
    /// Assign a local screen edge to a device (left|right|top|bottom|none).
    Edge { device: String, edge: String },
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("bridgewayctl: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let conn = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(&conn, BUS_NAME, OBJECT_PATH, INTERFACE).await?;

    match cli.command.unwrap_or(Command::Status) {
        Command::Status => {
            let reply = proxy.call_method("GetActiveAccount", &()).await?;
            let (available, provider, fingerprint): (bool, String, String) =
                reply.body().deserialize()?;
            if available {
                println!("account: {provider}");
                println!("fingerprint: {fingerprint}");
            } else {
                println!("account: none");
            }
            print_devices(&proxy).await?;
            print_clipboard_summary(&proxy).await?;
            print_input_control_summary(&proxy).await?;
        }
        Command::Devices => print_devices(&proxy).await?,
        Command::Clipboard => print_clipboard_details(&proxy).await?,
        Command::Revoke { device_id } => {
            let reply = proxy
                .call_method("RevokeDevice", &(device_id.as_str(),))
                .await?;
            let removed: bool = reply.body().deserialize()?;
            if removed {
                println!("revoked {device_id}");
            } else {
                println!("device {device_id} was not trusted");
            }
        }
        Command::Sync => {
            let reply = proxy.call_method("SyncAccountDevices", &()).await?;
            let count: u32 = reply.body().deserialize()?;
            println!("synced: {count} trusted device(s)");
        }
        Command::Send { to, show, file } => {
            let (device_id, name) = resolve_target(&proxy, &to).await?;
            let path = resolve_input_path(&file)?;
            let absolute = std::fs::canonicalize(&path)?;
            let file_uri = url::Url::from_file_path(&absolute)
                .map_err(|_| format!("cannot build file URI for {}", absolute.display()))?
                .to_string();
            let reply = proxy
                .call_method("SendFile", &(device_id.as_str(), file_uri.as_str(), show))
                .await?;
            let transfer_id: String = reply.body().deserialize()?;
            println!(
                "sending {} to {name} ({device_id}) as transfer {transfer_id}",
                absolute.display()
            );
        }
        Command::Cast { to, title } => {
            let (device_id, name) = resolve_target(&proxy, &to).await?;
            let reply = proxy
                .call_method("CastWindow", &(device_id.as_str(), title.as_str()))
                .await?;
            let session_id: String = reply.body().deserialize()?;
            println!("sharing a window with {name} ({device_id}) as session {session_id}");
        }
        Command::Stop { session_id } => {
            proxy
                .call_method("StopSession", &(session_id.as_str(),))
                .await?;
            println!("stopped cast session {session_id}");
        }
        Command::Uc { command } => match command {
            UcCommand::Status => print_input_control_details(&proxy).await?,
            UcCommand::Enable | UcCommand::Disable => {
                let enabled = matches!(command, UcCommand::Enable);
                let reply = proxy
                    .call_method("SetInputControlEnabled", &(enabled,))
                    .await?;
                let is_enabled: bool = reply.body().deserialize()?;
                if is_enabled {
                    println!("Universal Control enabled on this PC");
                } else if enabled {
                    println!(
                        "Universal Control could not be enabled; check `bridgewayctl uc status`"
                    );
                } else {
                    println!("Universal Control disabled on this PC");
                }
            }
            UcCommand::Release { session_id } => {
                let reply = proxy
                    .call_method("ReleaseInputSession", &(session_id.as_str(),))
                    .await?;
                let released: bool = reply.body().deserialize()?;
                if released {
                    if session_id.is_empty() {
                        println!("released active input session");
                    } else {
                        println!("released input session {session_id}");
                    }
                } else {
                    println!("no matching active input session");
                }
            }
            UcCommand::Edge { device, edge } => {
                let (device_id, name) = resolve_known_device(&proxy, &device).await?;
                proxy
                    .call_method("SetDeviceEdge", &(device_id.as_str(), edge.as_str()))
                    .await?;
                if edge == "none" {
                    println!("cleared local edge assignment for {name} ({device_id})");
                } else {
                    println!("assigned local {edge} screen edge to {name} ({device_id})");
                }
            }
        },
    }
    Ok(())
}

fn device_matches(id: &str, name: &str, query: &str) -> bool {
    if id == query {
        return true;
    }
    if name.is_empty() {
        return false;
    }
    name.eq_ignore_ascii_case(query)
        || name
            .split('.')
            .next()
            .is_some_and(|short| short.eq_ignore_ascii_case(query))
}

async fn resolve_target(
    proxy: &zbus::Proxy<'_>,
    query: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let reply = proxy.call_method("GetAccountDevices", &()).await?;
    let devices: Vec<(String, String, bool, bool, String)> = reply.body().deserialize()?;
    if let Some((id, name, true, _, _)) = devices
        .iter()
        .find(|(id, name, online, _, _)| *online && device_matches(id, name, query))
    {
        return Ok((id.clone(), name.clone()));
    }
    if let Some((id, name, false, _, _)) = devices
        .iter()
        .find(|(id, name, _, _, _)| device_matches(id, name, query))
    {
        return Err(format!("device {id} ({name}) is offline").into());
    }
    Err(format!("no known device matches {query:?}; run `bridgewayctl devices`").into())
}

async fn resolve_known_device(
    proxy: &zbus::Proxy<'_>,
    query: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let reply = proxy.call_method("GetAccountDevices", &()).await?;
    let devices: Vec<(String, String, bool, bool, String)> = reply.body().deserialize()?;
    if let Some((id, name, _, _, _)) = devices
        .iter()
        .find(|(id, name, _, _, _)| device_matches(id, name, query))
    {
        return Ok((id.clone(), name.clone()));
    }
    Err(format!("no known device matches {query:?}; run `bridgewayctl devices`").into())
}

fn resolve_input_path(file: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(rest) = file.strip_prefix("file://") {
        let url = url::Url::parse(&format!("file://{rest}"))?;
        url.to_file_path()
            .map_err(|_| format!("invalid file URI: {file}").into())
    } else {
        Ok(PathBuf::from(file))
    }
}

async fn print_clipboard_status(
    proxy: &zbus::Proxy<'_>,
) -> Result<(String, String, String, String), Box<dyn std::error::Error>> {
    let reply = proxy.call_method("GetClipboardStatus", &()).await?;
    let status: (String, String, String, String) = reply.body().deserialize()?;
    Ok(status)
}

async fn print_clipboard_summary(
    proxy: &zbus::Proxy<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (backend, _, _, _) = print_clipboard_status(proxy).await?;
    println!("clipboard: {backend}");
    Ok(())
}

async fn fetch_input_control_status(
    proxy: &zbus::Proxy<'_>,
) -> Result<(String, String, String, String, String), Box<dyn std::error::Error>> {
    let reply = proxy.call_method("GetInputControlStatus", &()).await?;
    let status: (String, String, String, String, String) = reply.body().deserialize()?;
    Ok(status)
}

async fn print_input_control_summary(
    proxy: &zbus::Proxy<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (state, _, _, _, _) = fetch_input_control_status(proxy).await?;
    println!("input control: {state}");
    Ok(())
}

async fn print_input_control_details(
    proxy: &zbus::Proxy<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (state, peer, edge, session_id, detail) = fetch_input_control_status(proxy).await?;
    println!("state: {state}");
    println!("peer: {}", if peer.is_empty() { "none" } else { &peer });
    println!("edge: {}", if edge.is_empty() { "none" } else { &edge });
    println!(
        "session: {}",
        if session_id.is_empty() {
            "none"
        } else {
            &session_id
        }
    );
    println!(
        "detail: {}",
        if detail.is_empty() { "none" } else { &detail }
    );
    Ok(())
}

async fn print_clipboard_details(
    proxy: &zbus::Proxy<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (backend, local_offer, remote_offer, last_mime) = print_clipboard_status(proxy).await?;
    println!("backend: {backend}");
    println!(
        "local offer: {}",
        if local_offer.is_empty() {
            "none"
        } else {
            &local_offer
        }
    );
    println!(
        "remote offer: {}",
        if remote_offer.is_empty() {
            "none"
        } else {
            &remote_offer
        }
    );
    println!(
        "last mime: {}",
        if last_mime.is_empty() {
            "none"
        } else {
            &last_mime
        }
    );
    Ok(())
}

async fn print_devices(proxy: &zbus::Proxy<'_>) -> Result<(), Box<dyn std::error::Error>> {
    let reply = proxy.call_method("GetAccountDevices", &()).await?;
    let devices: Vec<(String, String, bool, bool, String)> = reply.body().deserialize()?;
    if devices.is_empty() {
        println!("devices: none");
        return Ok(());
    }
    for (device_id, name, online, nearby, edge) in devices {
        println!("{device_id}  {name}  online={online}  nearby={nearby}  edge={edge}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Cli, Command};
    use clap::Parser;

    #[test]
    fn parses_cast_and_stop_commands() {
        let cast = Cli::try_parse_from([
            "bridgewayctl",
            "cast",
            "--to",
            "Laptop-B",
            "--title",
            "Editor",
        ])
        .unwrap();
        assert!(matches!(
            cast.command,
            Some(Command::Cast { to, title }) if to == "Laptop-B" && title == "Editor"
        ));

        let stop = Cli::try_parse_from(["bridgewayctl", "stop", "cast-session"]).unwrap();
        assert!(matches!(
            stop.command,
            Some(Command::Stop { session_id }) if session_id == "cast-session"
        ));
    }

    #[test]
    fn matches_edge_targets_by_id_or_complete_hostname_labels() {
        let id = "abc123";
        let hostname = "Workstation.local";
        for query in [id, "WORKSTATION.LOCAL", "workstation"] {
            assert!(super::device_matches(id, hostname, query), "{query}");
        }
        for query in ["ABC123", "work", "workstation.example", ""] {
            assert!(!super::device_matches(id, hostname, query), "{query}");
        }
        assert!(super::device_matches(id, "", id));
        assert!(!super::device_matches(id, "", ""));
    }

    #[test]
    fn parses_release_without_a_session_as_the_active_session_request() {
        let cli = Cli::try_parse_from(["bridgewayctl", "uc", "release"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Uc {
                command: super::UcCommand::Release { session_id }
            }) if session_id.is_empty()
        ));
    }

    #[test]
    fn rejects_an_edge_command_without_the_edge_argument() {
        let error = Cli::try_parse_from(["bridgewayctl", "uc", "edge", "Laptop-B"])
            .err()
            .expect("edge command requires both a device and an edge");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn parses_universal_control_commands() {
        let status = Cli::try_parse_from(["bridgewayctl", "uc", "status"]).unwrap();
        assert!(matches!(
            status.command,
            Some(Command::Uc {
                command: super::UcCommand::Status
            })
        ));
        let enable = Cli::try_parse_from(["bridgewayctl", "uc", "enable"]).unwrap();
        assert!(matches!(
            enable.command,
            Some(Command::Uc {
                command: super::UcCommand::Enable
            })
        ));
        let disable = Cli::try_parse_from(["bridgewayctl", "uc", "disable"]).unwrap();
        assert!(matches!(
            disable.command,
            Some(Command::Uc {
                command: super::UcCommand::Disable
            })
        ));
        let release = Cli::try_parse_from(["bridgewayctl", "uc", "release", "uc-1"]).unwrap();
        assert!(matches!(
            release.command,
            Some(Command::Uc {
                command: super::UcCommand::Release { session_id }
            }) if session_id == "uc-1"
        ));
        let edge =
            Cli::try_parse_from(["bridgewayctl", "uc", "edge", "Laptop-B", "right"]).unwrap();
        assert!(matches!(
            edge.command,
            Some(Command::Uc {
                command: super::UcCommand::Edge { device, edge }
            }) if device == "Laptop-B" && edge == "right"
        ));
    }
}

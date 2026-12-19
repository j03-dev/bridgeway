//! `bridgewayctl` — inspect the Bridgeway daemon over session D-Bus.
//! Works on niri and any other Wayland compositor without GNOME Shell.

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
        }
        Command::Devices => print_devices(&proxy).await?,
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
    }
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

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use lantern_host::{HostOptions, LanternHostService};
use lantern_protocol::identity::set_state_dir_override;
use tracing::info;

#[derive(Parser)]
#[command(name = "lantern-host", about = "Lantern Stream native gaming host (Sunshine-protocol compatible)")]
struct Args {
    #[arg(long, default_value = "0.0.0.0")]
    bind: IpAddr,

    #[arg(long, default_value_t = 47989)]
    port: u16,

    #[arg(long, help = "4-digit pairing PIN to activate immediately")]
    pin: Option<String>,

    #[arg(long, help = "Use synthetic 60/120 FPS test source instead of Portal/PipeWire")]
    synthetic: bool,

    #[arg(long, default_value_t = 20)]
    fec: i32,

    #[arg(long)]
    no_mdns: bool,

    #[arg(long, help = "Override state directory for certificates and paired clients")]
    state_dir: Option<PathBuf>,

    #[arg(long, help = "Optional max run duration in seconds before exiting cleanly")]
    seconds: Option<u64>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    if let Some(dir) = args.state_dir {
        set_state_dir_override(dir);
    }

    let host = LanternHostService::start(HostOptions {
        bind_ip: args.bind,
        base_port: args.port,
        synthetic: args.synthetic,
        fec_percentage: args.fec,
        advertise_mdns: !args.no_mdns,
        capture_source: 0,
    })?;

    if let Some(pin) = args.pin {
        host.set_pin(pin.clone(), 300);
        info!("Pairing PIN active for 300s: {}", pin);
    }

    info!(
        "Lantern Host '{}' ready (HTTP :{}, HTTPS :{}, RTSP :{})",
        host.hostname, host.http_port, host.https_port, host.rtsp_port
    );

    if let Some(secs) = args.seconds {
        std::thread::sleep(Duration::from_secs(secs));
    } else {
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    Ok(())
}

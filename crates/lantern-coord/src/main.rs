use std::net::SocketAddr;

use clap::Parser;
use lantern_coord::{build_coord_service, run_udp_relay_with_auth};
use tokio::net::UdpSocket;
use tracing::info;

#[derive(Parser)]
#[command(name = "lantern-coord", about = "Lightweight 9-digit device code & NAT hole-punch coordinator")]
struct Args {
    #[arg(long, default_value = "0.0.0.0:4180")]
    listen: SocketAddr,
    #[arg(long, default_value = "0.0.0.0:4181")]
    udp_relay: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let (app, relay_grants) = build_coord_service();
    if let Ok(relay_sock) = UdpSocket::bind(args.udp_relay).await {
        info!("Lantern Zero-Trust UDP relay listening on {}", args.udp_relay);
        tokio::spawn(run_udp_relay_with_auth(relay_sock, Some(relay_grants), None));
    }
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    info!("Lantern coordinator listening on {}", args.listen);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

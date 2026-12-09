use std::net::SocketAddr;

use clap::Parser;
use lantern_coord::build_coord_service;
use tracing::info;

#[derive(Parser)]
#[command(
    name = "lantern-coord",
    about = "Lightweight 9-digit device code, room directory & P2P signaling coordinator (zero media)"
)]
struct Args {
    #[arg(long, default_value = "0.0.0.0:4180")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let (app, _grants) = build_coord_service();
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    info!("Lantern coordinator (zero-media signaling) listening on {}", args.listen);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

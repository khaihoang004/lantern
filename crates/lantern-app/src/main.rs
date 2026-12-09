#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use std::io::ErrorKind;
use std::net::SocketAddr;

use clap::Parser;
use lantern_app::{build_app_router, native_ui, AppState};
use tracing::info;

#[derive(Parser)]
#[command(name = "lantern-app", about = "Lantern Stream unified native desktop app")]
struct Args {
    /// Internal loopback address for native desktop IPC.
    #[arg(long, default_value = "127.0.0.1:4174")]
    listen: SocketAddr,
    /// Run without opening the native desktop window (CLI/daemon mode).
    #[arg(long)]
    headless: bool,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let state = AppState::default();

    let (bound_addr, http_listener) = rt.block_on(async {
        match tokio::net::TcpListener::bind(args.listen).await {
            Ok(l) => Ok((l.local_addr()?, l)),
            Err(e) if e.kind() == ErrorKind::AddrInUse && !args.headless => {
                let fallback = SocketAddr::new(args.listen.ip(), 0);
                let l = tokio::net::TcpListener::bind(fallback).await?;
                Ok((l.local_addr()?, l))
            }
            Err(e) => Err(anyhow::Error::from(e)),
        }
    })?;

    info!("Lantern App loopback IPC: http://{}", bound_addr);
    let app_router = build_app_router(state.clone());

    let server_handle = rt.spawn(async move {
        let _ = axum::serve(http_listener, app_router).await;
    });

    if args.headless {
        rt.block_on(async move {
            let _ = server_handle.await;
        });
        return Ok(());
    }

    // 100% self-contained Native Desktop Window (zero web viewer, zero browser)
    native_ui::run_native_app(state, rt.handle().clone(), format!("http://{bound_addr}"))
}

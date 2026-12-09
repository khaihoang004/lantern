#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use std::io::ErrorKind;
use std::net::SocketAddr;

use clap::Parser;
use lantern_app::{build_app_router, build_viewer_router, native_ui, tls::TlsListener, AppState};
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "lantern-app", about = "Lantern Stream unified native desktop app")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:4174")]
    listen: SocketAddr,
    #[arg(long, default_value = "0.0.0.0:4175")]
    tls_listen: SocketAddr,
    /// Run without opening the native desktop window (server/CLI mode).
    #[arg(long)]
    headless: bool,
    /// Open the legacy browser console (--app mode) when running headless.
    #[arg(long)]
    open: bool,
    /// Compatibility flag (no-op for native window).
    #[arg(long)]
    no_open: bool,
}

fn spawn_legacy_browser_window(url: &str) {
    let url = url.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let app_arg = format!("--app={url}");
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            for browser in ["msedge", "chrome"] {
                if std::process::Command::new(browser).arg(&app_arg).spawn().is_ok() {
                    return;
                }
            }
            let _ = std::process::Command::new("cmd")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["/C", "start", "", &url])
                .spawn();
            return;
        }
        #[cfg(not(target_os = "windows"))]
        {
            for browser in ["google-chrome", "chromium", "chromium-browser", "microsoft-edge"] {
                if std::process::Command::new(browser).arg(&app_arg).spawn().is_ok() {
                    return;
                }
            }
            let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
        }
    });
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

    info!("Lantern App local API: http://{}", bound_addr);
    let app_router = build_app_router(state.clone());
    let viewer_router = build_viewer_router(state.clone());
    let tls_listen = args.tls_listen;
    let viewer_token = state.viewer_token.clone();

    let server_handle = rt.spawn(async move {
        match tokio::net::TcpListener::bind(tls_listen).await {
            Ok(tls_tcp) => match TlsListener::new(tls_tcp) {
                Ok(tls_listener) => {
                    info!(
                        "Lantern Web Viewer HTTPS (phụ - Mobile/Browser): https://{}/watch?token={}",
                        tls_listen, viewer_token
                    );
                    let http_fut = axum::serve(http_listener, app_router);
                    let https_fut = axum::serve(tls_listener, viewer_router);
                    let _ = tokio::try_join!(http_fut, https_fut);
                    return;
                }
                Err(e) => warn!("HTTPS TLS setup failed ({e}); running HTTP only"),
            },
            Err(e) => warn!("Could not bind secondary Web Viewer HTTPS {} ({e})", tls_listen),
        }
        let _ = axum::serve(http_listener, app_router).await;
    });

    if args.headless {
        if args.open && !args.no_open {
            spawn_legacy_browser_window(&format!("http://{bound_addr}"));
        }
        rt.block_on(async move {
            let _ = server_handle.await;
        });
        return Ok(());
    }

    // Main desktop flow: 100% self-contained Native Desktop Window (zero browser / Chromium)
    let _ = args.no_open;
    let base_url = format!("http://{bound_addr}");
    native_ui::run_native_app(state, rt.handle().clone(), base_url)
}

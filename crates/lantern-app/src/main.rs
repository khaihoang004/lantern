use std::net::SocketAddr;

use clap::Parser;
use lantern_app::{build_app_router, build_viewer_router, tls::TlsListener, AppState};
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "lantern-app", about = "Lantern Stream unified desktop app console")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:4174")]
    listen: SocketAddr,
    #[arg(long, default_value = "0.0.0.0:4175")]
    tls_listen: SocketAddr,
    /// Automatically open the Lantern Stream desktop window (--app mode if available).
    #[arg(long)]
    open: bool,
}

fn spawn_desktop_window(url: &str) {
    let url = url.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let app_arg = format!("--app={url}");
        #[cfg(target_os = "windows")]
        {
            for browser in [
                "msedge",
                "chrome",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            ] {
                if std::process::Command::new(browser).arg(&app_arg).spawn().is_ok() {
                    return;
                }
            }
            let _ = std::process::Command::new("cmd")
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let args = Args::parse();
    let state = AppState::default();
    let app = build_app_router(state.clone());
    let viewer = build_viewer_router(state.clone());

    let http_listener = tokio::net::TcpListener::bind(args.listen).await?;
    info!("Lantern App console: http://{}", args.listen);
    if args.open {
        spawn_desktop_window(&format!("http://{}", args.listen));
    }

    match tokio::net::TcpListener::bind(args.tls_listen).await {
        Ok(tls_tcp) => match TlsListener::new(tls_tcp) {
            Ok(tls_listener) => {
                info!(
                    "Lantern Web Viewer HTTPS (Mobile/Tablet): https://{}/watch?token={}",
                    args.tls_listen, state.viewer_token
                );
                let http_fut = axum::serve(http_listener, app.clone());
                let https_fut = axum::serve(tls_listener, viewer);
                tokio::try_join!(http_fut, https_fut)?;
                return Ok(());
            }
            Err(e) => warn!("HTTPS TLS setup failed ({e}); falling back to HTTP only"),
        },
        Err(e) => warn!("Could not bind HTTPS {} ({e}); falling back to HTTP only", args.tls_listen),
    }

    axum::serve(http_listener, app).await?;
    Ok(())
}

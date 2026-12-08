use std::net::IpAddr;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use lantern_client::{
    launch_query_params, run_stream_session, stop_stream_session, telemetry_snapshot, CodecChoice,
    StreamRequest,
};
use lantern_net::discovery::discover_lan_hosts;
use lantern_net::interfaces::list_ranked_interfaces;
use lantern_net::race::race_tcp_endpoints;
use lantern_net::stun::{probe_stun_v4, DEFAULT_STUN_SERVERS};
use lantern_protocol::identity::{parse_cert_pem, ClientIdentity};
use lantern_protocol::nvhttp::{NvHttpClient, DEFAULT_HTTP_PORT};
use lantern_protocol::pairing::pair_with_pin;
use lantern_protocol::store::{HostBook, PairedHost};
use rand::RngCore;
use serde::Serialize;

#[derive(Parser)]
#[command(name = "lantern", about = "Lantern Stream native game streaming client & network engine")]
struct Cli {
    #[arg(long, global = true, help = "Output structured JSON")]
    json: bool,

    #[arg(long, global = true, help = "Override state directory")]
    state_dir: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect local LAN, Tailscale/ZeroTier/WireGuard, and STUN WAN NAT status
    Net,
    /// Discover Sunshine and Lantern hosts on the local network via mDNS
    Discover {
        #[arg(long, default_value_t = 1500)]
        wait_ms: u64,
    },
    /// Pair with a Sunshine / Lantern host using a 4-digit PIN
    Pair {
        /// Host IP, hostname, or discovered name
        host: String,
        #[arg(long)]
        pin: String,
        #[arg(long, default_value_t = DEFAULT_HTTP_PORT)]
        port: u16,
    },
    /// List available apps/desktop on a paired host
    Apps {
        host: String,
    },
    /// Stream an app or desktop in Lantern's hardware-accelerated window
    Play {
        host: String,
        #[arg(long, default_value = "Desktop")]
        app: String,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 20_000)]
        bitrate: u32,
        #[arg(long, value_enum, default_value_t = CodecArg::Auto)]
        codec: CodecArg,
        #[arg(long)]
        vsync: bool,
        #[arg(long)]
        fullscreen: bool,
        #[arg(long, help = "Optional auto-stop duration in seconds (for benchmarking)")]
        seconds: Option<u64>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Auto,
    H264,
    Hevc,
    Av1,
}

impl From<CodecArg> for CodecChoice {
    fn from(value: CodecArg) -> Self {
        match value {
            CodecArg::Auto => CodecChoice::Auto,
            CodecArg::H264 => CodecChoice::H264,
            CodecArg::Hevc => CodecChoice::Hevc,
            CodecArg::Av1 => CodecChoice::Av1,
        }
    }
}

#[derive(Serialize)]
struct NetReport {
    interfaces: Vec<lantern_net::interfaces::LocalInterface>,
    stun: lantern_net::stun::StunProbeResult,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into()))
        .init();

    let cli = Cli::parse();
    if let Some(dir) = cli.state_dir {
        lantern_protocol::identity::set_state_dir_override(dir);
    }

    match cli.command {
        Commands::Net => {
            let interfaces = list_ranked_interfaces();
            let stun = probe_stun_v4(DEFAULT_STUN_SERVERS, Duration::from_secs(2)).await;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&NetReport { interfaces, stun })?);
            } else {
                println!("Ranked network interfaces:");
                for iface in &interfaces {
                    let vpn = iface
                        .vpn_provider
                        .as_deref()
                        .map(|p| format!(" [{p}]"))
                        .unwrap_or_default();
                    println!("  {:?}{}  {} -> {}", iface.kind, vpn, iface.name, iface.ip);
                }
                println!(
                    "STUN NAT probe (local UDP :{}): mapped={:?}, symmetric_nat={}",
                    stun.local_port, stun.mapped_addrs, stun.symmetric_nat
                );
            }
        }
        Commands::Discover { wait_ms } => {
            let hosts = discover_lan_hosts(Duration::from_millis(wait_ms))?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&hosts)?);
            } else if hosts.is_empty() {
                println!("No Sunshine or Lantern hosts found on LAN.");
            } else {
                for h in hosts {
                    println!("{} ({:?})  {:?} :{}", h.name, h.kind, h.addresses, h.port);
                }
            }
        }
        Commands::Pair { host, pin, port } => {
            let target_ip = resolve_target_ip(&host, port).await?;
            let identity = ClientIdentity::load_or_create()?;
            let mut client = NvHttpClient::new(target_ip, port, identity);
            let info = client.server_info(Duration::from_secs(4))?;

            let cert = pair_with_pin(&mut client, &info.app_version, &pin)?;
            let cert_pem = String::from_utf8(cert.to_pem()?)?;

            let mut book = HostBook::load()?;
            book.upsert(PairedHost {
                id: info.unique_id.clone(),
                name: info.hostname.clone(),
                addresses: vec![target_ip],
                http_port: port,
                https_port: info.https_port,
                server_cert_pem: cert_pem,
            });
            book.save()?;

            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "paired": true,
                        "hostname": info.hostname,
                        "address": target_ip,
                        "httpsPort": info.https_port
                    }))?
                );
            } else {
                println!("Paired successfully with {} ({})", info.hostname, target_ip);
            }
        }
        Commands::Apps { host } => {
            let (client, _entry) = connect_paired_host(&host).await?;
            let apps = client.app_list(Duration::from_secs(5))?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&apps)?);
            } else {
                for app in apps {
                    println!("{}  {}", app.id, app.title);
                }
            }
        }
        Commands::Play {
            host,
            app,
            width,
            height,
            fps,
            bitrate,
            codec,
            vsync,
            fullscreen,
            seconds,
        } => {
            let (mut client, entry) = connect_paired_host(&host).await?;
            let info = client.server_info(Duration::from_secs(5))?;
            if !info.paired {
                bail!("Host {} is not paired yet. Run: lantern pair {} --pin <PIN>", entry.name, entry.addresses[0]);
            }

            let apps = client.app_list(Duration::from_secs(5))?;
            let chosen = apps
                .iter()
                .find(|a| a.title.eq_ignore_ascii_case(&app) || a.id.to_string() == app)
                .with_context(|| format!("App '{app}' not found on host (available: {:?})", apps.iter().map(|a| &a.title).collect::<Vec<_>>()))?;

            let mut ri_key = [0u8; 16];
            let mut ri_iv = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut ri_key);
            // Sunshine uses a 32-bit big-endian key ID in the top 4 bytes of IV.
            let mut id_bytes = [0u8; 4];
            rand::thread_rng().fill_bytes(&mut id_bytes);
            let ri_key_id = i32::from_be_bytes(id_bytes);
            ri_iv[..4].copy_from_slice(&id_bytes);

            let surround_audio_info = (0x3 << 16) | 2; // Stereo
            let rtsp_url = client.start_or_resume_app(
                chosen.id,
                info.current_game,
                width,
                height,
                fps,
                surround_audio_info,
                &hex::encode(ri_key),
                ri_key_id,
                &launch_query_params(),
            )?;

            println!(
                "Streaming '{}' from {} ({}) at {}x{}@{} ({} kbps)...",
                chosen.title, info.hostname, client.host, width, height, fps, bitrate
            );
            println!("Hotkeys: Ctrl+Alt+Shift+M toggle mouse lock · Ctrl+Alt+Shift+Q quit");

            if let Some(secs) = seconds {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(secs));
                    let snap = telemetry_snapshot();
                    eprintln!("Telemetry before stop: {}", serde_json::to_string(&snap).unwrap_or_default());
                    stop_stream_session();
                });
            }

            run_stream_session(&StreamRequest {
                address: client.host.to_string(),
                app_version: info.app_version,
                gfe_version: info.gfe_version,
                rtsp_session_url: rtsp_url,
                server_codec_mode_support: info.server_codec_mode_support,
                width,
                height,
                fps,
                bitrate_kbps: bitrate,
                packet_size: 1024,
                codec: codec.into(),
                vsync,
                fullscreen,
                ri_key,
                ri_iv,
            })?;
        }
    }

    Ok(())
}

async fn resolve_target_ip(query: &str, port: u16) -> Result<IpAddr> {
    if let Ok(ip) = query.parse::<IpAddr>() {
        return Ok(ip);
    }
    let hosts = discover_lan_hosts(Duration::from_millis(1200))?;
    if let Some(found) = hosts.into_iter().find(|h| h.name.eq_ignore_ascii_case(query)) {
        let raced = race_tcp_endpoints(&found.addresses, port, Duration::from_secs(2)).await?;
        return Ok(raced.addr.ip());
    }
    bail!("Could not resolve host '{query}' as IP or mDNS LAN host")
}

async fn connect_paired_host(query: &str) -> Result<(NvHttpClient, PairedHost)> {
    let book = HostBook::load()?;
    let entry = book
        .find(query)
        .cloned()
        .with_context(|| format!("Host '{query}' is not paired yet. Run `lantern pair` first."))?;

    let raced = race_tcp_endpoints(&entry.addresses, entry.http_port, Duration::from_secs(2))
        .await
        .unwrap_or_else(|_| lantern_net::race::RacedEndpoint {
            addr: std::net::SocketAddr::new(entry.addresses[0], entry.http_port),
            rtt_ms: 0,
            route: lantern_net::race::RouteKind::Lan,
            vpn_provider: None,
        });

    let identity = ClientIdentity::load_or_create()?;
    let cert = parse_cert_pem(entry.server_cert_pem.as_bytes())?;
    let client = NvHttpClient::new(raced.addr.ip(), entry.http_port, identity)
        .with_pinned_cert(cert, entry.https_port);

    Ok((client, entry))
}

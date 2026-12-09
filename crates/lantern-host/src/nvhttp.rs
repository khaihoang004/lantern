use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use openssl::ssl::{SslAcceptor, SslMethod, SslVerifyMode};
use rand::RngCore;
use tracing::{debug, error, info, warn};

use crate::identity::{HostIdentity, PairedClientBook};
use crate::pairing::PairingState;

pub const HOST_HTTP_PORT: u16 = 47989;
pub const HOST_HTTPS_PORT: u16 = 47984;
pub const HOST_RTSP_PORT: u16 = 48010;

#[derive(Debug, Clone)]
pub struct LaunchSessionParams {
    pub app_id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub ri_key: [u8; 16],
    pub ri_iv: [u8; 16],
    pub av_ping_payload: [u8; 16],
    pub control_connect_data: u32,
    pub surround_audio_info: u32,
}

pub trait StreamBackend: Send + Sync + 'static {
    fn server_codec_mode_support(&self) -> i32;
    fn current_game(&self) -> u32;
    fn start_session(&self, params: LaunchSessionParams) -> std::result::Result<(), String>;
    fn stop_session(&self);
}

pub struct HostControlServer {
    pub identity: HostIdentity,
    pub pairing: Arc<PairingState>,
    pub book: Arc<Mutex<PairedClientBook>>,
    pub backend: Arc<dyn StreamBackend>,
    pub http_port: u16,
    pub https_port: u16,
    pub rtsp_port: u16,
    shutdown: Arc<AtomicBool>,
    threads: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl HostControlServer {
    pub fn spawn(
        identity: HostIdentity,
        pairing: Arc<PairingState>,
        book: Arc<Mutex<PairedClientBook>>,
        backend: Arc<dyn StreamBackend>,
        bind_ip: IpAddr,
        base_port: u16,
    ) -> std::io::Result<Arc<Self>> {
        let http_port = base_port;
        let https_port = base_port.saturating_sub(5);
        let rtsp_port = base_port.saturating_add(21);

        // Bind both listeners before spawning any accept loops so failures leak zero sockets/threads.
        let http_addr = SocketAddr::new(bind_ip, http_port);
        let http_listener = TcpListener::bind(http_addr)?;
        http_listener.set_nonblocking(true)?;

        let https_addr = SocketAddr::new(bind_ip, https_port);
        let https_listener = TcpListener::bind(https_addr)?;
        https_listener.set_nonblocking(true)?;

        let mut tls_builder = SslAcceptor::mozilla_intermediate(SslMethod::tls())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        tls_builder
            .set_certificate(&identity.cert)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        tls_builder
            .set_private_key(&identity.pkey)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        tls_builder.set_verify_callback(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT, |_, _| true);
        let acceptor = Arc::new(tls_builder.build());

        let shutdown = Arc::new(AtomicBool::new(false));
        let srv = Arc::new(Self {
            identity,
            pairing,
            book,
            backend,
            http_port,
            https_port,
            rtsp_port,
            shutdown: Arc::clone(&shutdown),
            threads: Mutex::new(Vec::new()),
        });

        // HTTP listener (serverinfo + /pair stages 1-4), bounded concurrency + socket timeouts
        let srv_http = Arc::clone(&srv);
        let shutdown_http = Arc::clone(&shutdown);
        let active_http = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let http_handle = thread::spawn(move || {
            info!("Lantern Host HTTP listening on {}", http_addr);
            while !shutdown_http.load(Ordering::Acquire) {
                match http_listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        if active_http.load(Ordering::Acquire) >= 32 {
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                        let s = Arc::clone(&srv_http);
                        let ctr = Arc::clone(&active_http);
                        ctr.fetch_add(1, Ordering::AcqRel);
                        thread::spawn(move || {
                            s.handle_http_conn(stream);
                            ctr.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => {
                        if shutdown_http.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
        });

        // Mutual-TLS HTTPS listener (authenticated serverinfo, pairchallenge, applist, launch, resume, cancel)
        let srv_https = Arc::clone(&srv);
        let shutdown_https = Arc::clone(&shutdown);
        let active_https = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let https_handle = thread::spawn(move || {
            info!("Lantern Host HTTPS listening on {}", https_addr);
            while !shutdown_https.load(Ordering::Acquire) {
                match https_listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        if active_https.load(Ordering::Acquire) >= 32 {
                            drop(tcp);
                            continue;
                        }
                        let _ = tcp.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                        let _ = tcp.set_write_timeout(Some(std::time::Duration::from_secs(5)));
                        let s = Arc::clone(&srv_https);
                        let acc = Arc::clone(&acceptor);
                        let ctr = Arc::clone(&active_https);
                        ctr.fetch_add(1, Ordering::AcqRel);
                        thread::spawn(move || {
                            match acc.accept(tcp) {
                                Ok(tls) => s.handle_https_conn(tls),
                                Err(err) => debug!("HTTPS handshake rejected: {}", err),
                            }
                            ctr.fetch_sub(1, Ordering::AcqRel);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(20));
                    }
                    Err(_) => {
                        if shutdown_https.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
        });

        {
            let mut guards = srv.threads.lock().unwrap();
            guards.push(http_handle);
            guards.push(https_handle);
        }

        Ok(srv)
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }

    fn handle_http_conn(&self, mut stream: TcpStream) {
        let local_ip = stream
            .local_addr()
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        let Some((path, params)) = read_http_request(&mut stream) else {
            return;
        };
        let body = match path.as_str() {
            "/serverinfo" => self.xml_serverinfo(local_ip, false),
            "/pair" => {
                let uid = params.get("uniqueid").cloned().unwrap_or_default();
                self.pairing.handle_http_pair(&uid, &params)
            }
            "/unpair" => r#"<?xml version="1.0" encoding="utf-8"?><root status_code="401" status_message="Unpair requires HTTPS"></root>"#.to_string(),
            _ => r#"<?xml version="1.0" encoding="utf-8"?><root status_code="404"></root>"#.to_string(),
        };
        write_http_xml(&mut stream, 200, &body);
    }

    fn handle_https_conn(&self, mut stream: openssl::ssl::SslStream<TcpStream>) {
        let trusted = stream
            .ssl()
            .peer_certificate()
            .and_then(|c| c.to_der().ok())
            .map(|der| self.book.lock().unwrap().is_trusted_der(&der))
            .unwrap_or(false);

        if !trusted {
            warn!("Rejected untrusted HTTPS client certificate");
            write_http_xml(
                &mut stream,
                401,
                r#"<?xml version="1.0" encoding="utf-8"?><root status_code="401" status_message="Client certificate not paired"></root>"#,
            );
            let _ = stream.shutdown();
            return;
        }

        let local_ip = stream
            .get_ref()
            .local_addr()
            .map(|a| a.ip())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        let Some((path, params)) = read_http_request(&mut stream) else {
            return;
        };

        let body = match path.as_str() {
            "/serverinfo" => self.xml_serverinfo(local_ip, true),
            "/pair" => {
                if params.get("phrase").map(String::as_str) == Some("pairchallenge") {
                    r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>1</paired></root>"#
                        .to_string()
                } else {
                    r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><paired>0</paired></root>"#
                        .to_string()
                }
            }
            "/applist" => {
                r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><App><IsHdrSupported>0</IsHdrSupported><AppTitle>Desktop</AppTitle><ID>1</ID></App></root>"#
                    .to_string()
            }
            "/launch" | "/resume" => self.handle_launch_or_resume(&path, &params, local_ip),
            "/cancel" => {
                self.backend.stop_session();
                r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><cancel>1</cancel></root>"#
                    .to_string()
            }
            _ => r#"<?xml version="1.0" encoding="utf-8"?><root status_code="404"></root>"#.to_string(),
        };
        write_http_xml(&mut stream, 200, &body);
        let _ = stream.shutdown();
    }

    fn xml_serverinfo(&self, local_ip: IpAddr, paired: bool) -> String {
        let current_game = self.backend.current_game();
        let state = if current_game != 0 {
            "SUNSHINE_SERVER_BUSY"
        } else {
            "SUNSHINE_SERVER_FREE"
        };
        let codec_support = self.backend.server_codec_mode_support();
        let local_ip_s = local_ip.to_string();
        format!(
            concat!(
                r#"<?xml version="1.0" encoding="utf-8"?>"#,
                r#"<root status_code="200">"#,
                r#"<hostname>{}</hostname>"#,
                r#"<appversion>7.1.431.0</appversion>"#,
                r#"<GfeVersion>3.23.0.74</GfeVersion>"#,
                r#"<uniqueid>{}</uniqueid>"#,
                r#"<HttpsPort>{}</HttpsPort>"#,
                r#"<ExternalPort>{}</ExternalPort>"#,
                r#"<mac>00:00:00:00:00:00</mac>"#,
                r#"<LocalIP>{}</LocalIP>"#,
                r#"<MaxLumaPixelsHEVC>1869449984</MaxLumaPixelsHEVC>"#,
                r#"<ServerCodecModeSupport>{}</ServerCodecModeSupport>"#,
                r#"<PairStatus>{}</PairStatus>"#,
                r#"<currentgame>{}</currentgame>"#,
                r#"<state>{}</state>"#,
                r#"</root>"#
            ),
            xml_escape(&self.identity.hostname),
            xml_escape(&self.identity.unique_id),
            self.https_port,
            self.http_port,
            local_ip_s,
            codec_support,
            if paired { 1 } else { 0 },
            current_game,
            state,
        )
    }

    fn handle_launch_or_resume(
        &self,
        path: &str,
        params: &HashMap<String, String>,
        local_ip: IpAddr,
    ) -> String {
        let is_resume = path == "/resume";
        let tag = if is_resume { "resume" } else { "gamesession" };

        let app_id: u32 = params
            .get("appid")
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);

        let (width, height, fps) = parse_mode(params.get("mode").map(String::as_str).unwrap_or("1920x1080x60"));

        let mut ri_key = [0u8; 16];
        let valid_rikey = params
            .get("rikey")
            .and_then(|h| hex::decode(h).ok())
            .filter(|d| d.len() == 16 && d.iter().any(|&b| b != 0))
            .map(|d| ri_key.copy_from_slice(&d))
            .is_some();
        if !valid_rikey {
            return format!(
                r#"<?xml version="1.0" encoding="utf-8"?><root status_code="400" status_message="Invalid rikey"><{tag}>0</{tag}></root>"#
            );
        }
        let ri_key_id: i32 = params
            .get("rikeyid")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let mut ri_iv = [0u8; 16];
        ri_iv[..4].copy_from_slice(&ri_key_id.to_be_bytes());

        let surround_audio_info: u32 = params
            .get("surroundAudioInfo")
            .and_then(|s| s.parse().ok())
            .unwrap_or((0x3 << 16) | 2);

        // 16-byte printable ASCII ping payload (expected by moonlight-common-c as X-SS-Ping-Payload)
        let mut av_ping_payload = [0u8; 16];
        let mut rnd = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut rnd);
        let ping_hex = hex::encode(rnd);
        av_ping_payload.copy_from_slice(ping_hex.as_bytes());
        let control_connect_data = rand::random::<u32>() | 1;

        let launch = LaunchSessionParams {
            app_id,
            width,
            height,
            fps,
            ri_key,
            ri_iv,
            av_ping_payload,
            control_connect_data,
            surround_audio_info,
        };

        if let Err(err) = self.backend.start_session(launch) {
            error!("Host failed to start stream session: {}", err);
            return format!(
                r#"<?xml version="1.0" encoding="utf-8"?><root status_code="500" status_message="{}"><{tag}>0</{tag}></root>"#,
                xml_escape(&err)
            );
        }

        let host_for_url = match local_ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            IpAddr::V4(v4) => v4.to_string(),
        };
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><root status_code="200"><{tag}>1</{tag}><sessionUrl0>rtsp://{}:{}</sessionUrl0></root>"#,
            host_for_url, self.rtsp_port
        )
    }
}

fn parse_mode(mode: &str) -> (u32, u32, u32) {
    let mut parts = mode.split('x').filter_map(|p| p.parse::<u32>().ok());
    let w = parts.next().unwrap_or(1920).clamp(320, 7680);
    let h = parts.next().unwrap_or(1080).clamp(240, 4320);
    let fps = parts.next().unwrap_or(60).clamp(15, 240);
    (w, h, fps)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn read_http_request<S: Read>(stream: &mut S) -> Option<(String, HashMap<String, String>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 32768 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next()?;
    let target = first_line.split_whitespace().nth(1)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            params.insert(k.to_string(), v.to_string());
        }
    }
    Some((path.to_string(), params))
}

fn write_http_xml<S: Write>(stream: &mut S, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Unauthorized" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

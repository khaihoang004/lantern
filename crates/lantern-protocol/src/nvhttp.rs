use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

use openssl::ssl::{SslConnector, SslMethod, SslOptions, SslVerifyMode};
use openssl::x509::X509;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::identity::ClientIdentity;
use crate::xml::{parse_app_list, verify_status, xml_tag};
use crate::{ProtocolError, Result};

pub const DEFAULT_HTTP_PORT: u16 = 47989;
pub const DEFAULT_HTTPS_PORT: u16 = 47984;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerInfo {
    pub hostname: String,
    pub app_version: String,
    pub gfe_version: String,
    pub unique_id: String,
    pub https_port: u16,
    pub external_port: u16,
    pub paired: bool,
    pub current_game: u32,
    pub server_codec_mode_support: i32,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteApp {
    pub id: u32,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct NvHttpClient {
    pub host: IpAddr,
    pub http_port: u16,
    pub https_port: u16,
    pub identity: ClientIdentity,
    pub server_cert: Option<X509>,
}

impl NvHttpClient {
    pub fn new(host: IpAddr, http_port: u16, identity: ClientIdentity) -> Self {
        Self {
            host,
            http_port,
            https_port: http_port.saturating_sub(5).max(DEFAULT_HTTPS_PORT),
            identity,
            server_cert: None,
        }
    }

    pub fn with_pinned_cert(mut self, cert: X509, https_port: u16) -> Self {
        self.server_cert = Some(cert);
        self.https_port = https_port;
        self
    }

    pub fn get_http(&self, endpoint: &str, query: &str, timeout: Duration) -> Result<String> {
        let addr = SocketAddr::new(self.host, self.http_port);
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        send_http_get(&mut stream, &self.host_header(self.http_port), endpoint, query, &self.identity.unique_id)
    }

    pub fn get_https(&self, endpoint: &str, query: &str, timeout: Duration) -> Result<String> {
        let expected_der = self
            .server_cert
            .as_ref()
            .ok_or_else(|| ProtocolError::Pairing("Missing pinned host certificate".into()))?
            .to_der()?;

        let mut builder = SslConnector::builder(SslMethod::tls())?;
        builder.set_options(SslOptions::IGNORE_UNEXPECTED_EOF);
        builder.set_certificate(&self.identity.cert)?;
        builder.set_private_key(&self.identity.pkey)?;
        // Self-signed Sunshine/GameStream certs are verified by exact DER pinning below.
        builder.set_verify(SslVerifyMode::NONE);
        let connector = builder.build();

        let addr = SocketAddr::new(self.host, self.https_port);
        let tcp = TcpStream::connect_timeout(&addr, timeout)?;
        tcp.set_read_timeout(Some(timeout))?;
        tcp.set_write_timeout(Some(timeout))?;

        let host_s = self.host.to_string();
        let mut tls = connector
            .connect(&host_s, tcp)
            .map_err(|e| ProtocolError::Tls(e.to_string()))?;

        let peer_cert = tls
            .ssl()
            .peer_certificate()
            .ok_or_else(|| ProtocolError::Tls("Host presented no TLS certificate".into()))?;
        if peer_cert.to_der()? != expected_der {
            return Err(ProtocolError::Tls(
                "Host TLS certificate does not match pinned certificate".into(),
            ));
        }

        send_http_get(&mut tls, &self.host_header(self.https_port), endpoint, query, &self.identity.unique_id)
    }

    pub fn server_info(&mut self, timeout: Duration) -> Result<ServerInfo> {
        let xml = if self.server_cert.is_some() {
            self.get_https("serverinfo", "", timeout)?
        } else {
            self.get_http("serverinfo", "", timeout)?
        };
        verify_status(&xml)?;

        let https_port = xml_tag(&xml, "HttpsPort")
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_HTTPS_PORT);
        self.https_port = https_port;

        let state = xml_tag(&xml, "state").unwrap_or_default();
        let current_game = if state.ends_with("_SERVER_BUSY") {
            xml_tag(&xml, "currentgame")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0)
        } else {
            0
        };

        Ok(ServerInfo {
            hostname: xml_tag(&xml, "hostname").unwrap_or_else(|| self.host.to_string()),
            app_version: xml_tag(&xml, "appversion").unwrap_or_else(|| "7.1.431.0".into()),
            gfe_version: xml_tag(&xml, "GfeVersion").unwrap_or_default(),
            unique_id: xml_tag(&xml, "uniqueid").unwrap_or_default(),
            https_port,
            external_port: xml_tag(&xml, "ExternalPort")
                .and_then(|s| s.parse().ok())
                .unwrap_or(self.http_port),
            paired: xml_tag(&xml, "PairStatus").as_deref() == Some("1"),
            current_game,
            server_codec_mode_support: xml_tag(&xml, "ServerCodecModeSupport")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
            state,
        })
    }

    pub fn app_list(&self, timeout: Duration) -> Result<Vec<RemoteApp>> {
        let xml = self.get_https("applist", "", timeout)?;
        verify_status(&xml)?;
        Ok(parse_app_list(&xml)
            .into_iter()
            .map(|(id, title)| RemoteApp { id, title })
            .collect())
    }

    /// Launch or resume an app session on the host and return its RTSP `sessionUrl0`.
    pub fn start_or_resume_app(
        &self,
        app_id: u32,
        current_game: u32,
        width: u32,
        height: u32,
        fps: u32,
        surround_audio_info: u32,
        ri_key_hex: &str,
        ri_key_id: i32,
        launch_extra_query: &str,
    ) -> Result<String> {
        let endpoint = if current_game == app_id { "resume" } else { "launch" };
        let mode = format!("{width}x{height}x{fps}");
        let mut query = format!(
            "appid={app_id}&mode={mode}&additionalStates=1&sops=0&rikey={ri_key_hex}&rikeyid={ri_key_id}&localAudioPlayMode=0&surroundAudioInfo={surround_audio_info}"
        );
        if !launch_extra_query.is_empty() {
            query.push_str(launch_extra_query);
        }
        let xml = self.get_https(endpoint, &query, Duration::from_secs(30))?;
        verify_status(&xml)?;
        if xml_tag(&xml, if endpoint == "resume" { "resume" } else { "gamesession" }).as_deref() == Some("0") {
            return Err(ProtocolError::HostHttp {
                code: 500,
                message: format!("Host refused {endpoint} request"),
            });
        }
        Ok(xml_tag(&xml, "sessionUrl0").unwrap_or_default())
    }

    pub fn cancel(&self) -> Result<()> {
        let xml = self.get_https("cancel", "", Duration::from_secs(10))?;
        verify_status(&xml)
    }

    fn host_header(&self, port: u16) -> String {
        match self.host {
            IpAddr::V6(v6) => format!("[{v6}]:{port}"),
            IpAddr::V4(v4) => format!("{v4}:{port}"),
        }
    }
}

fn send_http_get<S: Read + Write>(
    stream: &mut S,
    host_header: &str,
    endpoint: &str,
    extra_query: &str,
    unique_id: &str,
) -> Result<String> {
    let mut path = format!("/{endpoint}?uniqueid={unique_id}");
    if !extra_query.is_empty() {
        path.push('&');
        path.push_str(extra_query);
    }
    debug!("HTTP GET http(s)://{host_header}{path}");

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: LanternStream/0.2\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::with_capacity(4096);
    stream.take(2 * 1024 * 1024).read_to_end(&mut raw)?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| ProtocolError::InvalidResponse("Malformed HTTP response".into()))?;

    let header_str = String::from_utf8_lossy(&raw[..split]);
    let status_line = header_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    if status_code != 200 {
        return Err(ProtocolError::HostHttp {
            code: status_code,
            message: status_line.to_string(),
        });
    }

    let body_raw = &raw[split + 4..];
    let is_chunked = header_str
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };

    String::from_utf8(body).map_err(|e| ProtocolError::InvalidResponse(e.to_string()))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = std::str::from_utf8(&input[..crlf])
            .map_err(|e| ProtocolError::InvalidResponse(e.to_string()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let len = usize::from_str_radix(size_line, 16)
            .map_err(|e| ProtocolError::InvalidResponse(e.to_string()))?;
        input = &input[crlf + 2..];
        if len == 0 {
            break;
        }
        if input.len() < len {
            return Err(ProtocolError::InvalidResponse("Truncated chunked body".into()));
        }
        out.extend_from_slice(&input[..len]);
        input = &input[len..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    Ok(out)
}

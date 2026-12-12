use std::io;
use std::pin::Pin;
use std::sync::{Arc, Once, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rand::RngCore;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

static RUSTLS_INIT: Once = Once::new();
static TLS_CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();

fn tls_connector() -> Result<TlsConnector, String> {
    let conn = TLS_CONNECTOR.get_or_init(|| {
        RUSTLS_INIT.call_once(|| {
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        });
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        TlsConnector::from(Arc::new(cfg))
    });
    Ok(conn.clone())
}

#[derive(Debug, Clone)]
pub enum WsMsg {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
}

enum NetStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for NetStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            NetStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            NetStream::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for NetStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            NetStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            NetStream::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            NetStream::Plain(s) => Pin::new(s).poll_flush(cx),
            NetStream::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            NetStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            NetStream::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos < self.prefix.len() {
            let avail = &self.prefix[self.pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub struct WsReader {
    inner: ReadHalf<PrefixedStream<NetStream>>,
}

pub struct WsWriter {
    inner: WriteHalf<PrefixedStream<NetStream>>,
}

struct ParsedUrl {
    tls: bool,
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let trimmed = url.trim();
    let (tls, rest) = if let Some(r) = trimmed.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("ws://") {
        (false, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("Unsupported URL scheme: {trimmed}"));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if authority.starts_with('[') {
        let Some(end_b) = authority.find(']') else {
            return Err("Invalid IPv6 URL host".to_string());
        };
        let h = authority[1..end_b].to_string();
        let tail = &authority[end_b + 1..];
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().map_err(|_| "Invalid port in URL".to_string())?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err("Empty URL host".to_string());
    }
    Ok(ParsedUrl {
        tls,
        host,
        port,
        host_header: authority.to_string(),
        path_and_query,
    })
}

async fn connect_tcp_prefer_ipv4_async(addr: &str) -> Result<TcpStream, String> {
    let resolved = tokio::net::lookup_host(addr)
        .await
        .map_err(|e| format!("DNS lookup ({addr}): {e}"))?;
    let mut addrs: Vec<std::net::SocketAddr> = resolved.collect();
    addrs.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
    if addrs.is_empty() {
        return Err(format!("TCP connect ({addr}): no resolved addresses"));
    }
    let mut set = tokio::task::JoinSet::new();
    for (idx, candidate) in addrs.into_iter().take(6).enumerate() {
        set.spawn(async move {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis((idx as u64) * 150)).await;
            }
            tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(candidate))
                .await
                .map_err(|_| "connect timeout".to_string())?
                .map_err(|e| e.to_string())
        });
    }
    let mut last_err: Option<String> = None;
    while let Some(res) = set.join_next().await {
        match res {
            Ok(Ok(stream)) => {
                set.abort_all();
                return Ok(stream);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(_) => {}
        }
    }
    Err(format!(
        "TCP connect ({addr}): {}",
        last_err.unwrap_or_else(|| "all addresses failed".to_string())
    ))
}

async fn open_stream(parsed: &ParsedUrl) -> Result<NetStream, String> {
    let addr = if parsed.host.contains(':') && !parsed.host.starts_with('[') {
        format!("[{}]:{}", parsed.host, parsed.port)
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };
    let tcp = connect_tcp_prefer_ipv4_async(&addr).await?;
    let _ = tcp.set_nodelay(true);
    if !parsed.tls {
        return Ok(NetStream::Plain(tcp));
    }
    let connector = tls_connector()?;
    let sni = ServerName::try_from(parsed.host.clone())
        .map_err(|e| format!("Invalid TLS SNI {}: {e}", parsed.host))?;
    let tls = connector
        .connect(sni, tcp)
        .await
        .map_err(|e| format!("TLS handshake ({}): {e}", parsed.host))?;
    Ok(NetStream::Tls(Box::new(tls)))
}

fn decode_chunked(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&raw[pos..pos + crlf]);
        let hex_part = line.split(';').next().unwrap_or("").trim();
        let Ok(sz) = usize::from_str_radix(hex_part, 16) else {
            break;
        };
        pos += crlf + 2;
        if sz == 0 {
            break;
        }
        let end = (pos + sz).min(raw.len());
        out.extend_from_slice(&raw[pos..end]);
        pos = (end + 2).min(raw.len());
    }
    out
}

pub async fn http_request(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    http_request_with_headers(method, url, &[], body, timeout).await
}

pub async fn http_request_with_headers(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let parsed = parse_url(url)?;
    tokio::time::timeout(timeout, async move {
        let mut stream = open_stream(&parsed).await?;
        let mut req = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: LanternMobile/0.7\r\nAccept: application/json\r\nConnection: close\r\n",
            parsed.path_and_query, parsed.host_header
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        if let Some(b) = body {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                b.len()
            ));
        } else {
            req.push_str("\r\n");
        }
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("HTTP write header: {e}"))?;
        if let Some(b) = body {
            stream
                .write_all(b)
                .await
                .map_err(|e| format!("HTTP write body: {e}"))?;
        }
        stream.flush().await.map_err(|e| format!("HTTP flush: {e}"))?;

        let mut raw = Vec::with_capacity(4096);
        let mut tmp = [0u8; 4096];
        loop {
            match stream.read(&mut tmp).await {
                Ok(0) => break,
                Ok(n) => {
                    if raw.len() + n > 4 * 1024 * 1024 {
                        return Err("HTTP response too large".to_string());
                    }
                    raw.extend_from_slice(&tmp[..n]);
                }
                Err(e) => return Err(format!("HTTP read: {e}")),
            }
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Err("Malformed HTTP response".to_string());
        };
        let head = String::from_utf8_lossy(&raw[..split]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(502);
        let body_slice = &raw[split + 4..];
        let lower_head = head.to_ascii_lowercase();
        let body_bytes = if lower_head.contains("transfer-encoding: chunked") {
            decode_chunked(body_slice)
        } else {
            body_slice.to_vec()
        };
        Ok((status, body_bytes))
    })
    .await
    .map_err(|_| "HTTP request timeout".to_string())?
}

pub async fn connect_ws(url: &str, timeout: Duration) -> Result<(WsReader, WsWriter), String> {
    let parsed = parse_url(url)?;
    tokio::time::timeout(timeout, async move {
        let mut stream = open_stream(&parsed).await?;
        let mut key_raw = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key_raw);
        let ws_key = B64.encode(key_raw);

        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: LanternMobile/0.7\r\n\r\n",
            parsed.path_and_query, parsed.host_header, ws_key
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("WS handshake write: {e}"))?;
        stream.flush().await.map_err(|e| format!("WS flush: {e}"))?;

        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 1024];
        let hdr_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() >= 16384 {
                return Err("WS handshake headers exceeded 16 KiB".to_string());
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("WS handshake read: {e}"))?;
            if n == 0 {
                return Err("WS closed before HTTP 101".to_string());
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let head = String::from_utf8_lossy(&buf[..hdr_end]);
        let status_line = head.lines().next().unwrap_or("");
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if status_code != 101 {
            return Err(format!("HTTP {status_code} ({status_line})"));
        }

        let leftover = buf[hdr_end + 4..].to_vec();
        let prefixed = PrefixedStream {
            prefix: leftover,
            pos: 0,
            inner: stream,
        };
        let (r, w) = tokio::io::split(prefixed);
        Ok((WsReader { inner: r }, WsWriter { inner: w }))
    })
    .await
    .map_err(|_| "WS connect timeout".to_string())?
}

impl WsWriter {
    async fn write_masked(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut mask = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut mask);

        let mut hdr = [0u8; 14];
        hdr[0] = 0x80 | opcode;
        let mut hlen = if payload.len() <= 125 {
            hdr[1] = 0x80 | (payload.len() as u8);
            2
        } else if payload.len() <= 65535 {
            hdr[1] = 0x80 | 126;
            hdr[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
            4
        } else {
            hdr[1] = 0x80 | 127;
            hdr[2..10].copy_from_slice(&(payload.len() as u64).to_be_bytes());
            10
        };
        hdr[hlen..hlen + 4].copy_from_slice(&mask);
        hlen += 4;

        let mut frame = Vec::with_capacity(hlen + payload.len());
        frame.extend_from_slice(&hdr[..hlen]);
        let base = frame.len();
        frame.extend_from_slice(payload);
        for (i, b) in frame[base..].iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        self.inner.write_all(&frame).await?;
        self.inner.flush().await?;
        Ok(())
    }

    pub async fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.write_masked(0x01, text.as_bytes()).await
    }

    pub async fn send_pong(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_masked(0x0A, data).await
    }

    pub async fn close(&mut self) -> io::Result<()> {
        let _ = self.write_masked(0x08, &[]).await;
        self.inner.shutdown().await
    }
}

impl WsReader {
    pub async fn recv(&mut self) -> io::Result<Option<WsMsg>> {
        loop {
            let mut hdr = [0u8; 2];
            if self.inner.read_exact(&mut hdr).await.is_err() {
                return Ok(None);
            }
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = hdr[1] & 0x7F;
            let len = if len7 <= 125 {
                len7 as usize
            } else if len7 == 126 {
                let mut ext = [0u8; 2];
                self.inner.read_exact(&mut ext).await?;
                u16::from_be_bytes(ext) as usize
            } else {
                let mut ext = [0u8; 8];
                self.inner.read_exact(&mut ext).await?;
                u64::from_be_bytes(ext) as usize
            };
            if len > 8 * 1024 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "WS frame > 8 MiB"));
            }
            let mut mask = [0u8; 4];
            if masked {
                self.inner.read_exact(&mut mask).await?;
            }
            let mut payload = vec![0u8; len];
            if len > 0 {
                self.inner.read_exact(&mut payload).await?;
            }
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x08 => return Ok(None),
                0x09 => return Ok(Some(WsMsg::Ping(payload))),
                0x0A => return Ok(Some(WsMsg::Pong(payload))),
                0x01 => return Ok(Some(WsMsg::Text(String::from_utf8_lossy(&payload).into_owned()))),
                0x02 => return Ok(Some(WsMsg::Binary(payload))),
                _ => continue,
            }
        }
    }
}

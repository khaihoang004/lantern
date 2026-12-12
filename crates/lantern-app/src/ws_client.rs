use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use rand::RngCore;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;

use crate::tls::AsyncTlsStream;

#[derive(Debug, Clone)]
pub enum WsMsg {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
}

enum WsTransport {
    Plain(TcpStream),
    Tls(AsyncTlsStream),
}

impl AsyncRead for WsTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            WsTransport::Plain(s) => Pin::new(s).poll_read(cx, buf),
            WsTransport::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            WsTransport::Plain(s) => Pin::new(s).poll_write(cx, buf),
            WsTransport::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            WsTransport::Plain(s) => Pin::new(s).poll_flush(cx),
            WsTransport::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            WsTransport::Plain(s) => Pin::new(s).poll_shutdown(cx),
            WsTransport::Tls(s) => Pin::new(s).poll_shutdown(cx),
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

pub struct WsClientReader {
    inner: ReadHalf<PrefixedStream<WsTransport>>,
}

pub struct WsClientWriter {
    inner: WriteHalf<PrefixedStream<WsTransport>>,
}

struct ParsedWsUrl {
    tls: bool,
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_ws_url(url: &str) -> Result<ParsedWsUrl, String> {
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
        return Err(format!("Unsupported WebSocket URL scheme: {trimmed}"));
    };

    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if authority.starts_with('[') {
        if let Some(end_bracket) = authority.find(']') {
            let h = authority[1..end_bracket].to_string();
            let tail = &authority[end_bracket + 1..];
            let p = tail
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h, p)
        } else {
            return Err("Invalid IPv6 authority in WS URL".to_string());
        }
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str.parse::<u16>().map_err(|_| "Invalid port in WS URL".to_string())?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err("Empty host in WS URL".to_string());
    }
    Ok(ParsedWsUrl {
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
        return Err(format!("WS TCP connect ({addr}): no resolved addresses"));
    }
    // RFC 8305 Happy Eyeballs: stagger parallel connects by 150ms so one dead IP cannot block for 1.5s.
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
        "WS TCP connect ({addr}): {}",
        last_err.unwrap_or_else(|| "all addresses failed".to_string())
    ))
}

/// Open an outbound RFC 6455 WebSocket connection (`ws://` / `wss://` / `http://` / `https://`).
pub async fn connect_ws(url: &str, timeout: Duration) -> Result<(WsClientReader, WsClientWriter), String> {
    let parsed = parse_ws_url(url)?;
    let addr = if parsed.host.contains(':') && !parsed.host.starts_with('[') {
        format!("[{}]:{}", parsed.host, parsed.port)
    } else {
        format!("{}:{}", parsed.host, parsed.port)
    };

    tokio::time::timeout(timeout, async move {
        let tcp = connect_tcp_prefer_ipv4_async(&addr).await?;
        let _ = tcp.set_nodelay(true);

        let mut transport = if parsed.tls {
            WsTransport::Tls(
                AsyncTlsStream::connect_client(tcp, &parsed.host)
                    .map_err(|e| format!("WS TLS init ({}): {e}", parsed.host))?,
            )
        } else {
            WsTransport::Plain(tcp)
        };

        let mut key_raw = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut key_raw);
        let ws_key = openssl::base64::encode_block(&key_raw);

        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: LanternStream/0.3\r\n\r\n",
            parsed.path_and_query, parsed.host_header, ws_key
        );
        transport
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("WS handshake write: {e}"))?;
        transport
            .flush()
            .await
            .map_err(|e| format!("WS handshake flush: {e}"))?;

        let mut buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 1024];
        let hdr_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() >= 16384 {
                return Err("WS handshake headers exceeded 16 KiB".to_string());
            }
            let n = transport
                .read(&mut tmp)
                .await
                .map_err(|e| format!("WS handshake read: {e}"))?;
            if n == 0 {
                return Err("WS handshake EOF before HTTP response".to_string());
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
            inner: transport,
        };
        let (r, w) = tokio::io::split(prefixed);
        Ok((WsClientReader { inner: r }, WsClientWriter { inner: w }))
    })
    .await
    .map_err(|_| "WS connect timeout".to_string())?
}

impl WsClientWriter {
    async fn write_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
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
        self.write_masked_frame(0x01, text.as_bytes()).await
    }

    pub async fn send_binary(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_masked_frame(0x02, data).await
    }

    pub async fn send_pong(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_masked_frame(0x0A, data).await
    }

    pub async fn close(&mut self) -> io::Result<()> {
        let _ = self.write_masked_frame(0x08, &[]).await;
        self.inner.shutdown().await
    }
}

impl WsClientReader {
    pub async fn recv(&mut self) -> io::Result<Option<WsMsg>> {
        let mut hdr = [0u8; 2];
        if self.inner.read_exact(&mut hdr).await.is_err() {
            return Ok(None);
        }
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = hdr[1] & 0x7F;
        let len: usize = if len7 <= 125 {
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
        if len > 4 * 1024 * 1024 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "WS frame too large"));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.inner.read_exact(&mut mask).await?;
        }
        let mut payload = vec![0u8; len];
        self.inner.read_exact(&mut payload).await?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        match opcode {
            0x01 => Ok(Some(WsMsg::Text(String::from_utf8_lossy(&payload).into_owned()))),
            0x02 => Ok(Some(WsMsg::Binary(payload))),
            0x08 => Ok(None),
            0x09 => Ok(Some(WsMsg::Ping(payload))),
            0x0A => Ok(Some(WsMsg::Pong(payload))),
            _ => Ok(Some(WsMsg::Binary(payload))),
        }
    }
}

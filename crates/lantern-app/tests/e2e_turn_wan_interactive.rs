use std::cmp::Ordering as CmpOrdering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use hyper_util::rt::TokioIo;
use lantern_app::{build_app_router, AppState};
use lantern_client::MemVideoDecoder;
use lantern_net::turn::{hmac_sha1, md5_digest};
use lantern_protocol::identity::set_state_dir_override;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const MSG_ALLOCATE_REQ: u16 = 0x0003;
const MSG_ALLOCATE_RESP: u16 = 0x0103;
const MSG_ALLOCATE_ERR: u16 = 0x0113;
const MSG_REFRESH_REQ: u16 = 0x0004;
const MSG_REFRESH_RESP: u16 = 0x0104;
const MSG_CREATE_PERMISSION_REQ: u16 = 0x0008;
const MSG_CREATE_PERMISSION_RESP: u16 = 0x0108;
const MSG_CHANNEL_BIND_REQ: u16 = 0x0009;
const MSG_CHANNEL_BIND_RESP: u16 = 0x0109;
const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
const ATTR_ERROR_CODE: u16 = 0x0009;
const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
const ATTR_LIFETIME: u16 = 0x000D;
const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
const ATTR_REALM: u16 = 0x0014;
const ATTR_NONCE: u16 = 0x0015;
const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;

#[derive(Clone)]
struct MockTicket {
    host_secret: String,
    device_name: String,
    http_port: u16,
    https_port: u16,
    pin: String,
}

#[derive(Clone, Default)]
struct MockCoordState {
    tickets: Arc<Mutex<HashMap<String, MockTicket>>>,
    host_ws: Arc<Mutex<HashMap<String, mpsc::Sender<(u8, Vec<u8>)>>>>,
    client_ws: Arc<Mutex<HashMap<String, Vec<mpsc::Sender<(u8, Vec<u8>)>>>>>,
    coord_binary_frames: Arc<AtomicUsize>,
}

#[derive(Deserialize)]
struct RegReq {
    device_code: Option<String>,
    host_secret: Option<String>,
    device_name: Option<String>,
    http_port: Option<u16>,
    https_port: Option<u16>,
    access_pin: String,
}

#[derive(Deserialize)]
struct ResReq {
    device_code: String,
    access_pin: String,
}

#[derive(Deserialize)]
struct WsQuery {
    role: Option<String>,
    secret: Option<String>,
    pin: Option<String>,
    blind: Option<String>,
}

#[derive(Serialize)]
struct ResResp {
    device_name: String,
    http_port: u16,
    https_port: u16,
    candidates: Vec<SocketAddr>,
    vpn_ips: Vec<String>,
}

async fn mock_register(
    State(st): State<MockCoordState>,
    Json(req): Json<RegReq>,
) -> Json<serde_json::Value> {
    let code = req
        .device_code
        .filter(|s| s.len() == 9)
        .unwrap_or_else(|| format!("{:09}", rand::thread_rng().gen_range(100_000_000..999_999_999u32)));
    let secret = req.host_secret.unwrap_or_else(|| "sec-mock-turn-123".to_string());
    st.tickets.lock().unwrap().insert(
        code.clone(),
        MockTicket {
            host_secret: secret.clone(),
            device_name: req.device_name.unwrap_or_else(|| "Linux-Host-TURN".to_string()),
            http_port: req.http_port.unwrap_or(47989),
            https_port: req.https_port.unwrap_or(47984),
            pin: req.access_pin,
        },
    );
    Json(serde_json::json!({
        "device_code": code,
        "host_secret": secret,
        "expires_in_secs": 900,
    }))
}

async fn mock_resolve(
    State(st): State<MockCoordState>,
    Json(req): Json<ResReq>,
) -> impl IntoResponse {
    let ticket = st.tickets.lock().unwrap().get(&req.device_code).cloned();
    let Some(t) = ticket else {
        return (StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": "Not found" }))).into_response();
    };
    if t.pin != req.access_pin {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "Invalid PIN" }))).into_response();
    }
    (
        StatusCode::OK,
        Json(ResResp {
            device_name: t.device_name,
            http_port: t.http_port,
            https_port: t.https_port,
            candidates: vec![],
            vpn_ips: vec![],
        }),
    )
        .into_response()
}

async fn write_ws_unmasked<W: AsyncWrite + Unpin>(w: &mut W, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut hdr = [0u8; 10];
    hdr[0] = 0x80 | opcode;
    let hlen = if payload.len() <= 125 {
        hdr[1] = payload.len() as u8;
        2
    } else if payload.len() <= 65535 {
        hdr[1] = 126;
        hdr[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        4
    } else {
        hdr[1] = 127;
        hdr[2..10].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        10
    };
    w.write_all(&hdr[..hlen]).await?;
    w.write_all(payload).await?;
    w.flush().await
}

async fn read_ws_frame_any<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    if r.read_exact(&mut hdr).await.is_err() {
        return Ok(None);
    }
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    let len7 = hdr[1] & 0x7F;
    let len = if len7 <= 125 {
        len7 as usize
    } else if len7 == 126 {
        let mut ext = [0u8; 2];
        r.read_exact(&mut ext).await?;
        u16::from_be_bytes(ext) as usize
    } else {
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext).await?;
        u64::from_be_bytes(ext) as usize
    };
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok(Some((opcode, payload)))
}

async fn mock_coord_ws(
    Path(code): Path<String>,
    Query(q): Query<WsQuery>,
    State(st): State<MockCoordState>,
    req: Request,
) -> impl IntoResponse {
    let ticket = st.tickets.lock().unwrap().get(&code).cloned();
    let Some(t) = ticket else {
        return (StatusCode::NOT_FOUND, "Missing room").into_response();
    };
    let role = q.role.unwrap_or_else(|| "client".to_string());
    if role == "host" {
        if q.secret.as_deref() != Some(&t.host_secret) {
            return (StatusCode::FORBIDDEN, "Bad host secret").into_response();
        }
    } else if q.blind.as_deref() != Some("1") && q.pin.as_deref() != Some(&t.pin) {
        return (StatusCode::UNAUTHORIZED, "Invalid PIN").into_response();
    }

    let Some(key_hdr) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing key").into_response();
    };
    let digest = openssl::sha::sha1(format!("{key_hdr}{WS_GUID}").as_bytes());
    let accept = openssl::base64::encode_block(&digest);
    let accept_val = HeaderValue::from_str(&accept).unwrap();

    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else { return; };
        let (mut r, mut w) = tokio::io::split(TokioIo::new(upgraded));
        let (tx, mut rx) = mpsc::channel::<(u8, Vec<u8>)>(128);
        if role == "host" {
            st.host_ws.lock().unwrap().insert(code.clone(), tx);
        } else {
            st.client_ws.lock().unwrap().entry(code.clone()).or_default().push(tx);
        }

        let writer_task = tokio::spawn(async move {
            while let Some((op, data)) = rx.recv().await {
                if write_ws_unmasked(&mut w, op, &data).await.is_err() {
                    break;
                }
            }
        });

        while let Ok(Some((op, data))) = read_ws_frame_any(&mut r).await {
            if op == 0x08 {
                break;
            }
            if op == 0x09 {
                continue;
            }
            if op == 0x02 {
                st.coord_binary_frames.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            if role == "host" {
                let targets = {
                    let g = st.client_ws.lock().unwrap();
                    g.get(&code).cloned().unwrap_or_default()
                };
                for t in targets {
                    let _ = t.send((op, data.clone())).await;
                }
            } else {
                let h_opt = { st.host_ws.lock().unwrap().get(&code).cloned() };
                if let Some(h) = h_opt {
                    let _ = h.send((op, data)).await;
                }
            }
        }
        if role != "host" {
            let h_opt = { st.host_ws.lock().unwrap().get(&code).cloned() };
            if let Some(h) = h_opt {
                let _ = h.send((0x01, br#"{"type":"client_disconnected"}"#.to_vec())).await;
            }
        }
        writer_task.abort();
    });

    let mut headers = HeaderMap::new();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::HeaderName::from_static("sec-websocket-accept"), accept_val);
    (StatusCode::SWITCHING_PROTOCOLS, headers).into_response()
}

fn build_mock_coord_router(st: MockCoordState) -> Router {
    Router::new()
        .route("/v1/register", post(mock_register))
        .route("/v1/resolve", post(mock_resolve))
        .route("/v1/ws/{code}", get(mock_coord_ws))
        .with_state(st)
}

async fn post_json(addr: SocketAddr, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
    let payload = serde_json::to_vec(&body).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(&payload).await.unwrap();
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = String::from_utf8_lossy(&raw[..split])
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap();
    let json = serde_json::from_slice(&raw[split + 4..]).unwrap();
    (status, json)
}

async fn write_client_ws_text<W: AsyncWrite + Unpin>(stream: &mut W, text: &str) {
    let payload = text.as_bytes();
    let mask = [0x11u8, 0x22, 0x33, 0x44];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81);
    if payload.len() <= 125 {
        frame.push(0x80 | payload.len() as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).await.unwrap();
    stream.flush().await.unwrap();
}

async fn read_server_ws_frame<R: AsyncRead + Unpin>(stream: &mut R) -> Option<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 2];
    if stream.read_exact(&mut hdr).await.is_err() {
        return None;
    }
    let opcode = hdr[0] & 0x0F;
    let len7 = hdr[1] & 0x7F;
    let len = if len7 <= 125 {
        len7 as usize
    } else if len7 == 126 {
        let mut ext = [0u8; 2];
        if stream.read_exact(&mut ext).await.is_err() {
            return None;
        }
        u16::from_be_bytes(ext) as usize
    } else {
        let mut ext = [0u8; 8];
        if stream.read_exact(&mut ext).await.is_err() {
            return None;
        }
        u64::from_be_bytes(ext) as usize
    };
    let mut payload = vec![0u8; len];
    if stream.read_exact(&mut payload).await.is_err() {
        return None;
    }
    Some((opcode, payload))
}

async fn open_local_remote_ws(addr: SocketAddr, session_id: &str) -> TcpStream {
    let mut ws = TcpStream::connect(addr).await.unwrap();
    let hs = format!(
        "GET /ws/remote/{session_id} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(hs.as_bytes()).await.unwrap();
    ws.flush().await.unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        let n = ws.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf).to_ascii_lowercase();
    assert!(head.contains("101 switching protocols"), "unexpected ws reply: {head}");
    ws
}

fn push_attr(buf: &mut Vec<u8>, attr_type: u16, value: &[u8]) {
    buf.extend_from_slice(&attr_type.to_be_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
    buf.extend_from_slice(value);
    let rem = value.len() % 4;
    if rem != 0 {
        buf.extend(std::iter::repeat_n(0u8, 4 - rem));
    }
}

fn encode_xor_addr(addr: SocketAddr) -> Vec<u8> {
    let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
    let xport = addr.port() ^ 0x2112;
    match addr {
        SocketAddr::V4(v4) => {
            let mut v = Vec::with_capacity(8);
            v.push(0);
            v.push(0x01);
            v.extend_from_slice(&xport.to_be_bytes());
            let ip = v4.ip().octets();
            for i in 0..4 {
                v.push(ip[i] ^ cookie[i]);
            }
            v
        }
        SocketAddr::V6(_) => unreachable!("test uses IPv4 TURN mock"),
    }
}

fn decode_xor_addr(val: &[u8]) -> Option<SocketAddr> {
    if val.len() < 8 || val[1] != 0x01 {
        return None;
    }
    let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
    let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
    let ip = Ipv4Addr::new(
        val[4] ^ cookie[0],
        val[5] ^ cookie[1],
        val[6] ^ cookie[2],
        val[7] ^ cookie[3],
    );
    Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
}

fn build_stun_msg(
    msg_type: u16,
    tx_id: &[u8; 12],
    attrs: &[(u16, Vec<u8>)],
    integrity_key: Option<&[u8; 16]>,
) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(128);
    pkt.extend_from_slice(&msg_type.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx_id);
    for (t, v) in attrs {
        push_attr(&mut pkt, *t, v);
    }
    if let Some(key) = integrity_key {
        let len_with_mi = (pkt.len() - 20 + 24) as u16;
        pkt[2..4].copy_from_slice(&len_with_mi.to_be_bytes());
        let hmac = hmac_sha1(key, &pkt);
        push_attr(&mut pkt, ATTR_MESSAGE_INTEGRITY, &hmac);
    } else {
        let body_len = (pkt.len() - 20) as u16;
        pkt[2..4].copy_from_slice(&body_len.to_be_bytes());
    }
    pkt
}

#[derive(Clone, Eq, PartialEq)]
struct DelayedPacket {
    deliver_at: Instant,
    seq: u64,
    to: SocketAddr,
    data: Vec<u8>,
}

impl Ord for DelayedPacket {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        other
            .deliver_at
            .cmp(&self.deliver_at)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for DelayedPacket {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

struct TurnStats {
    relayed: AtomicUsize,
    dropped: AtomicUsize,
}

async fn spawn_impaired_turn_server(
    username: &str,
    credential: &str,
) -> (SocketAddr, Arc<TurnStats>, Arc<AtomicBool>) {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    let realm = "lantern.wan.test".to_string();
    let nonce = "nonce-wan-200ms".to_string();
    let expected_key = md5_digest(format!("{username}:{realm}:{credential}").as_bytes());
    let stats = Arc::new(TurnStats {
        relayed: AtomicUsize::new(0),
        dropped: AtomicUsize::new(0),
    });
    let stop = Arc::new(AtomicBool::new(false));
    let stats_bg = Arc::clone(&stats);
    let stop_bg = Arc::clone(&stop);

    tokio::spawn(async move {
        let mut client_to_relay: HashMap<SocketAddr, SocketAddr> = HashMap::new();
        let mut relay_to_client: HashMap<SocketAddr, SocketAddr> = HashMap::new();
        let mut channels: HashMap<(SocketAddr, u16), SocketAddr> = HashMap::new();
        let mut queue: BinaryHeap<DelayedPacket> = BinaryHeap::new();
        let mut burst_window: VecDeque<Instant> = VecDeque::with_capacity(32);
        let mut next_port = 54001u16;
        let mut prng = 0x9E37_79B9_7F4A_7C15u64;
        let mut seq_counter = 0u64;
        let mut buf = [0u8; 4096];

        while !stop_bg.load(Ordering::Acquire) {
            let now = Instant::now();
            while let Some(top) = queue.peek() {
                if top.deliver_at > now {
                    break;
                }
                let pkt = queue.pop().unwrap();
                let _ = sock.send_to(&pkt.data, pkt.to).await;
            }

            let wait = queue
                .peek()
                .map(|p| p.deliver_at.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|| Duration::from_millis(20))
                .min(Duration::from_millis(20));

            let Ok(Ok((n, from))) = tokio::time::timeout(wait, sock.recv_from(&mut buf)).await else {
                continue;
            };

            let rx_now = Instant::now();
            if n >= 4 && (buf[0] & 0xC0) == 0x40 {
                let ch = u16::from_be_bytes([buf[0], buf[1]]);
                let plen = u16::from_be_bytes([buf[2], buf[3]]) as usize;
                if n >= 4 + plen {
                    if let Some(&peer_rel) = channels.get(&(from, ch)) {
                        if let Some(&peer_client) = relay_to_client.get(&peer_rel) {
                            while let Some(&front) = burst_window.front() {
                                if rx_now.duration_since(front) > Duration::from_millis(1) {
                                    burst_window.pop_front();
                                } else {
                                    break;
                                }
                            }
                            prng ^= prng << 13;
                            prng ^= prng >> 7;
                            prng ^= prng << 17;
                            // 2% random loss + tail-drop if >24 packets arrive in a single 1 ms unpaced burst.
                            let burst_full = burst_window.len() >= 24;
                            let random_drop = (prng % 50) == 0;
                            if burst_full || random_drop {
                                stats_bg.dropped.fetch_add(1, Ordering::Relaxed);
                            } else {
                                burst_window.push_back(rx_now);
                                // Simulate Vietnam <-> France ~200 ms RTT (100 ms one-way) +/- 25 ms jitter.
                                let jitter_ms = (prng % 51) as i64 - 25;
                                let one_way_ms = (100i64 + jitter_ms).max(75) as u64;
                                seq_counter += 1;
                                stats_bg.relayed.fetch_add(1, Ordering::Relaxed);
                                queue.push(DelayedPacket {
                                    deliver_at: rx_now + Duration::from_millis(one_way_ms),
                                    seq: seq_counter,
                                    to: peer_client,
                                    data: buf[..4 + plen].to_vec(),
                                });
                            }
                        }
                    }
                }
                continue;
            }

            if n < 20 || (buf[0] & 0xC0) != 0 {
                continue;
            }
            let msg_type = u16::from_be_bytes([buf[0], buf[1]]);
            let msg_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
            let cookie = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            if cookie != STUN_MAGIC_COOKIE || n < 20 + msg_len {
                continue;
            }
            let mut tx_id = [0u8; 12];
            tx_id.copy_from_slice(&buf[8..20]);

            let mut off = 20usize;
            let end = 20 + msg_len;
            let mut has_nonce = false;
            let mut lifetime = 600u32;
            let mut ch_num = 0u16;
            let mut peer_rel: Option<SocketAddr> = None;
            while off + 4 <= end {
                let at = u16::from_be_bytes([buf[off], buf[off + 1]]);
                let al = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
                if off + 4 + al > end {
                    break;
                }
                let val = &buf[off + 4..off + 4 + al];
                match at {
                    ATTR_NONCE => has_nonce = val == nonce.as_bytes(),
                    ATTR_LIFETIME if al >= 4 => {
                        lifetime = u32::from_be_bytes([val[0], val[1], val[2], val[3]]);
                    }
                    ATTR_CHANNEL_NUMBER if al >= 2 => {
                        ch_num = u16::from_be_bytes([val[0], val[1]]);
                    }
                    ATTR_XOR_PEER_ADDRESS => {
                        peer_rel = decode_xor_addr(val);
                    }
                    _ => {}
                }
                off += 4 + ((al + 3) & !3);
            }

            let resp = match msg_type {
                MSG_ALLOCATE_REQ => {
                    if !has_nonce {
                        let mut err_val = vec![0, 0, 4, 1];
                        err_val.extend_from_slice(b"Unauthorized");
                        build_stun_msg(
                            MSG_ALLOCATE_ERR,
                            &tx_id,
                            &[
                                (ATTR_ERROR_CODE, err_val),
                                (ATTR_REALM, realm.as_bytes().to_vec()),
                                (ATTR_NONCE, nonce.as_bytes().to_vec()),
                            ],
                            None,
                        )
                    } else {
                        let rel = *client_to_relay.entry(from).or_insert_with(|| {
                            let p = next_port;
                            next_port += 1;
                            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p)
                        });
                        relay_to_client.insert(rel, from);
                        build_stun_msg(
                            MSG_ALLOCATE_RESP,
                            &tx_id,
                            &[
                                (ATTR_XOR_RELAYED_ADDRESS, encode_xor_addr(rel)),
                                (ATTR_LIFETIME, 600u32.to_be_bytes().to_vec()),
                            ],
                            Some(&expected_key),
                        )
                    }
                }
                MSG_CREATE_PERMISSION_REQ => {
                    build_stun_msg(MSG_CREATE_PERMISSION_RESP, &tx_id, &[], Some(&expected_key))
                }
                MSG_CHANNEL_BIND_REQ => {
                    if let Some(pr) = peer_rel {
                        channels.insert((from, ch_num), pr);
                    }
                    build_stun_msg(MSG_CHANNEL_BIND_RESP, &tx_id, &[], Some(&expected_key))
                }
                MSG_REFRESH_REQ => build_stun_msg(
                    MSG_REFRESH_RESP,
                    &tx_id,
                    &[(ATTR_LIFETIME, lifetime.to_be_bytes().to_vec())],
                    Some(&expected_key),
                ),
                _ => continue,
            };

            // Add modest TURN control RTT (~50ms one-way = ~100ms control RPC)
            seq_counter += 1;
            queue.push(DelayedPacket {
                deliver_at: rx_now + Duration::from_millis(50),
                seq: seq_counter,
                to: from,
                data: resp,
            });
        }
    });

    (addr, stats, stop)
}

#[tokio::test]
async fn turn_wan_impaired_200ms_rtt_interactive_video_and_ctrl_e2e() {
    let tmp = std::env::temp_dir().join(format!("lantern-turn-wan-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    set_state_dir_override(tmp);

    let (turn_addr, turn_stats, stop_turn) = spawn_impaired_turn_server("u-wan", "p-wan-secret").await;

    let mock_state = MockCoordState::default();
    let mock_state_router = mock_state.clone();
    let coord_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord_addr = coord_listener.local_addr().unwrap();
    let coord_task = tokio::spawn(async move {
        let _ = axum::serve(coord_listener, build_mock_coord_router(mock_state_router)).await;
    });

    let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app_task = tokio::spawn(async move {
        let _ = axum::serve(app_listener, build_app_router(AppState::default())).await;
    });

    let (st, turn_cfg_resp) = post_json(
        app_addr,
        "/api/turn-config",
        serde_json::json!({
            "enabled": true,
            "endpoint": format!("turn:{turn_addr}?transport=udp"),
            "username": "u-wan",
            "secret": "p-wan-secret",
            "turn_max_bitrate_kbps": 2500,
            "smart_probe_enabled": false,
        }),
    )
    .await;
    assert_eq!(st, 200, "turn-config failed: {turn_cfg_resp}");

    let (st, start_json) = post_json(
        app_addr,
        "/api/host/start",
        serde_json::json!({ "synthetic": true, "base_port": 53989, "advertise_mdns": false }),
    )
    .await;
    assert_eq!(st, 200, "host start failed: {start_json}");

    let coord_url = format!("http://{coord_addr}");
    let (st, reg_json) = post_json(
        app_addr,
        "/api/host/register-code",
        serde_json::json!({ "coord_url": coord_url, "probe_stun": false }),
    )
    .await;
    assert_eq!(st, 200, "register-code failed: {reg_json}");
    let device_code = reg_json["deviceCode"].as_str().unwrap().to_string();
    let access_pin = reg_json["accessPin"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(120)).await;

    let t_conn = Instant::now();
    let (st, turn_conn) = post_json(
        app_addr,
        "/api/connect-code",
        serde_json::json!({
            "coord_url": coord_url,
            "device_code": device_code,
            "pin": access_pin,
            "force_wan": true,
            "allow_udp_punch": false,
        }),
    )
    .await;
    let connect_ms = t_conn.elapsed().as_millis();
    assert_eq!(st, 200, "TURN relay connect failed: {turn_conn}");
    assert_eq!(turn_conn["transport"], "turn-relay");
    let initial_rtt_ms = turn_conn["rttMs"].as_u64().unwrap_or(0);
    assert!(initial_rtt_ms >= 150, "expected ~200ms simulated TURN RTT, got {initial_rtt_ms}ms");
    assert!(connect_ms < 4500, "TURN connect too slow: {connect_ms}ms");

    let sid = turn_conn["sessionId"].as_str().unwrap();
    let ws = open_local_remote_ws(app_addr, sid).await;
    let (mut ws_r, mut ws_w) = tokio::io::split(ws);
    let (ws_in_tx, mut ws_in_rx) = mpsc::channel::<(u8, Vec<u8>)>(512);
    let ws_reader_task = tokio::spawn(async move {
        while let Some(frame) = read_server_ws_frame(&mut ws_r).await {
            if ws_in_tx.send(frame).await.is_err() {
                break;
            }
        }
    });
    write_client_ws_text(&mut ws_w, r#"{"t":"start","w":1280,"h":720,"fps":60,"codec":0,"bitrate":6000}"#).await;

    let mut decoder = MemVideoDecoder::new(0).expect("H.264 decoder must initialize");
    let mut rx_video_frames = 0usize;
    let mut decoded_frames = 0usize;
    let mut keyframes = 0usize;
    let mut awaiting_idr = true;
    let mut last_decoded_at: Option<Instant> = None;
    let mut max_video_gap_ms = 0u128;

    let mut clip_step = 0usize;
    let mut clip_roundtrips_ok = 0usize;
    let mut awaiting_clip_tag: Option<(String, Instant)> = None;
    let mut ctrl_rtts_ms: Vec<u128> = Vec::new();
    let mut final_bitrate_kbps = 0u64;

    let workload_start = Instant::now();
    let workload_dur = Duration::from_millis(4500);
    let mut mouse_tick = tokio::time::interval(Duration::from_millis(33));
    let mut ctrl_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(350),
        Duration::from_millis(500),
    );
    let mut ping_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(400),
        Duration::from_millis(500),
    );
    let mut step_x = 0u32;

    while workload_start.elapsed() < workload_dur {
        tokio::select! {
            _ = mouse_tick.tick() => {
                step_x = (step_x + 1200) % 65535;
                let cmd = format!(r#"{{"t":"abs","x":{step_x},"y":24000}}"#);
                write_client_ws_text(&mut ws_w, &cmd).await;
            }
            _ = ctrl_tick.tick() => {
                if clip_step < 8 && awaiting_clip_tag.is_none() {
                    clip_step += 1;
                    let tag = format!("vn-fr-step-{clip_step}");
                    let key_down = r#"{"t":"key","vk":65,"d":true}"#;
                    let key_up = r#"{"t":"key","vk":65,"d":false}"#;
                    let btn_down = r#"{"t":"btn","b":1,"d":true}"#;
                    let btn_up = r#"{"t":"btn","b":1,"d":false}"#;
                    let set_clip = format!(r#"{{"t":"clip","text":"{tag}"}}"#);
                    write_client_ws_text(&mut ws_w, key_down).await;
                    write_client_ws_text(&mut ws_w, key_up).await;
                    write_client_ws_text(&mut ws_w, btn_down).await;
                    write_client_ws_text(&mut ws_w, btn_up).await;
                    write_client_ws_text(&mut ws_w, &set_clip).await;
                    awaiting_clip_tag = Some((tag, Instant::now()));
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    write_client_ws_text(&mut ws_w, r#"{"t":"get_clip"}"#).await;
                }
            }
            _ = ping_tick.tick() => {
                write_client_ws_text(&mut ws_w, r#"{"t":"ping","ts":1234}"#).await;
            }
            maybe_frame = ws_in_rx.recv() => {
                let Some((op, data)) = maybe_frame else { break; };
                if op == 0x02 && data.len() > 12 && data[0] == 1 {
                    let is_key = (data[1] & 1) != 0;
                    let payload = &data[12..];
                    rx_video_frames += 1;
                    if is_key {
                        keyframes += 1;
                        awaiting_idr = false;
                    }
                    if !awaiting_idr {
                        if let Some((w, h, rgba)) = decoder.decode_rgba(payload) {
                            assert_eq!((w, h), (1280, 720));
                            assert_eq!(rgba.len(), 1280 * 720 * 4);
                            decoded_frames += 1;
                            let now = Instant::now();
                            if let Some(prev) = last_decoded_at {
                                let gap = now.duration_since(prev).as_millis();
                                if gap > max_video_gap_ms {
                                    max_video_gap_ms = gap;
                                }
                            }
                            last_decoded_at = Some(now);
                        }
                    }
                } else if op == 0x01 {
                    let txt = String::from_utf8_lossy(&data);
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match v.get("t").and_then(|x| x.as_str()) {
                            Some("pong") => {
                                if let Some(br) = v.get("bitrateKbps").and_then(|x| x.as_u64()) {
                                    final_bitrate_kbps = br;
                                }
                            }
                            Some("clip") => {
                                if let Some((ref exp, t0)) = awaiting_clip_tag {
                                    if v.get("text").and_then(|x| x.as_str()) == Some(exp.as_str()) {
                                        clip_roundtrips_ok += 1;
                                        ctrl_rtts_ms.push(t0.elapsed().as_millis());
                                        awaiting_clip_tag = None;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    // Drain any final in-flight clip response for up to 1000ms
    let drain_deadline = Instant::now() + Duration::from_millis(1000);
    while awaiting_clip_tag.is_some() && Instant::now() < drain_deadline {
        write_client_ws_text(&mut ws_w, r#"{"t":"get_clip"}"#).await;
        if let Ok(Some((0x01, data))) = tokio::time::timeout(Duration::from_millis(200), ws_in_rx.recv()).await {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&data) {
                if v.get("t").and_then(|x| x.as_str()) == Some("clip") {
                    if let Some((ref exp, t0)) = awaiting_clip_tag {
                        if v.get("text").and_then(|x| x.as_str()) == Some(exp.as_str()) {
                            clip_roundtrips_ok += 1;
                            ctrl_rtts_ms.push(t0.elapsed().as_millis());
                            awaiting_clip_tag = None;
                        }
                    }
                }
            }
        }
    }

    let elapsed_s = workload_start.elapsed().as_secs_f64();
    let effective_fps = decoded_frames as f64 / elapsed_s;
    let avg_ctrl_rtt_ms = if ctrl_rtts_ms.is_empty() {
        0
    } else {
        ctrl_rtts_ms.iter().sum::<u128>() / ctrl_rtts_ms.len() as u128
    };
    let relayed = turn_stats.relayed.load(Ordering::Relaxed);
    let dropped = turn_stats.dropped.load(Ordering::Relaxed);
    let coord_bin = mock_state.coord_binary_frames.load(Ordering::SeqCst);

    println!(
        "[TURN WAN E2E 200ms RTT ±25ms jitter 2% loss] connect_ms={connect_ms} initial_rtt_ms={initial_rtt_ms} \
         rx_video_frames={rx_video_frames} decoded_frames={decoded_frames} effective_fps={effective_fps:.1} \
         keyframes={keyframes} max_video_gap_ms={max_video_gap_ms} clip_roundtrips={clip_roundtrips_ok}/8 \
         avg_ctrl_rtt_ms={avg_ctrl_rtt_ms} final_bitrate_kbps={final_bitrate_kbps} \
         turn_relayed={relayed} turn_dropped={dropped} coord_binary_frames={coord_bin}"
    );

    assert_eq!(coord_bin, 0, "Zero binary media frames must traverse coordinator");
    assert!(keyframes >= 1, "Expected >=1 keyframe over impaired TURN");
    assert!(
        decoded_frames >= 100,
        "Expected >=100 decoded 720p frames in 4.5s (>=22 FPS) over impaired 200ms RTT TURN, got {decoded_frames} ({effective_fps:.1} FPS)"
    );
    assert!(
        max_video_gap_ms < 1200,
        "Video freeze gap too high over impaired TURN: {max_video_gap_ms}ms"
    );
    assert_eq!(
        clip_roundtrips_ok, 8,
        "All 8 Mini-ARQ control/clipboard roundtrips must succeed under 2% loss"
    );
    assert!(
        final_bitrate_kbps >= 1000 && final_bitrate_kbps <= 2500,
        "Bitrate should remain clamped <=2500 and not collapse below 1000 kbps under normal 200ms WAN jitter (got {final_bitrate_kbps})"
    );

    ws_reader_task.abort();
    drop(ws_w);
    let _ = post_json(app_addr, "/api/host/stop", serde_json::json!({})).await;
    stop_turn.store(true, Ordering::Release);
    app_task.abort();
    coord_task.abort();
}

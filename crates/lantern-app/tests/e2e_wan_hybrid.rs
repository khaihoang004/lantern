use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use hyper_util::rt::TokioIo;
use lantern_app::{build_app_router, AppState};
use lantern_protocol::identity::set_state_dir_override;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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
    let secret = req.host_secret.unwrap_or_else(|| "sec-mock-host-123".to_string());
    st.tickets.lock().unwrap().insert(
        code.clone(),
        MockTicket {
            host_secret: secret.clone(),
            device_name: req.device_name.unwrap_or_else(|| "Linux-Host".to_string()),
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
                let _ = write_ws_unmasked_pong(&st, &code, &role, data).await;
                continue;
            }
            if op == 0x02 {
                // Zero-Media Coordinator: record and drop any binary frames if sent.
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

async fn write_ws_unmasked_pong(_st: &MockCoordState, _code: &str, _role: &str, _data: Vec<u8>) {}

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

async fn write_client_ws_text(stream: &mut TcpStream, text: &str) {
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

async fn read_server_ws_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await.unwrap();
    let opcode = hdr[0] & 0x0F;
    let len7 = hdr[1] & 0x7F;
    let len = if len7 <= 125 {
        len7 as usize
    } else if len7 == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await.unwrap();
        u16::from_be_bytes(ext) as usize
    } else {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).await.unwrap();
        u64::from_be_bytes(ext) as usize
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.unwrap();
    (opcode, payload)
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

async fn verify_stream_and_ctrl(ws: &mut TcpStream) {
    write_client_ws_text(ws, r#"{"t":"start","w":1280,"h":720,"fps":60,"codec":0,"bitrate":6000}"#).await;

    let mut video_frames = 0usize;
    let mut keyframes = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while video_frames < 4 || keyframes < 1 {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timeout waiting for WAN video frames (got {video_frames}, key={keyframes})");
        let (op, data) = tokio::time::timeout(rem, read_server_ws_frame(ws)).await.expect("ws frame timeout");
        if op == 0x02 && data.len() > 12 && data[0] == 1 {
            let flags = data[1];
            let payload = &data[12..];
            assert!(
                payload.starts_with(&[0, 0, 0, 1]) || payload.starts_with(&[0, 0, 1]),
                "WAN frame must be Annex-B H.264"
            );
            video_frames += 1;
            if (flags & 1) != 0 {
                keyframes += 1;
            }
        }
    }

    write_client_ws_text(ws, r#"{"t":"abr","kbps":3500}"#).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    write_client_ws_text(ws, r#"{"t":"ping","ts":1000}"#).await;

    let mut got_pong = false;
    let pong_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < pong_deadline {
        let rem = pong_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (op, data) = tokio::time::timeout(rem, read_server_ws_frame(ws)).await.expect("pong timeout");
        if op == 0x01 {
            let txt = String::from_utf8_lossy(&data);
            if txt.contains(r#""t":"pong""#) && txt.contains(r#""bitrateKbps":3500"#) {
                got_pong = true;
                break;
            }
        }
    }
    assert!(got_pong, "expected pong with ABR bitrateKbps=3500 over WAN tunnel");

    write_client_ws_text(ws, r#"{"t":"clip","text":"Lantern Hybrid WAN OK"}"#).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    write_client_ws_text(ws, r#"{"t":"get_clip"}"#).await;

    let mut got_clip = false;
    let clip_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < clip_deadline {
        let rem = clip_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (op, data) = tokio::time::timeout(rem, read_server_ws_frame(ws)).await.expect("clip timeout");
        if op == 0x01 {
            let txt = String::from_utf8_lossy(&data);
            if txt.contains("Lantern Hybrid WAN OK") {
                got_clip = true;
                break;
            }
        }
    }
    assert!(got_clip, "expected 2-way clipboard roundtrip over WAN tunnel");
}

#[tokio::test]
async fn wan_hybrid_p2p_udp_and_wss_relay_fallback_e2e() {
    let tmp = std::env::temp_dir().join(format!("lantern-wan-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    set_state_dir_override(tmp);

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

    let coord_url = format!("http://{coord_addr}");

    let (st, start_json) = post_json(
        app_addr,
        "/api/host/start",
        serde_json::json!({ "synthetic": true, "base_port": 52989, "advertise_mdns": false }),
    )
    .await;
    assert_eq!(st, 200, "host start failed: {start_json}");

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

    // 1. Wrong PIN must be rejected with 401
    let wrong_pin = if access_pin == "000000" { "999999" } else { "000000" };
    let (st, _) = post_json(
        app_addr,
        "/api/connect-code",
        serde_json::json!({
            "coord_url": coord_url,
            "device_code": device_code,
            "pin": wrong_pin,
            "force_wan": true,
        }),
    )
    .await;
    assert_eq!(st, 401);

    // 2. Hybrid P2P UDP Hole-Punch + AES-128-GCM Media + Control + Clipboard
    let (st, p2p_json) = post_json(
        app_addr,
        "/api/connect-code",
        serde_json::json!({
            "coord_url": coord_url,
            "device_code": device_code,
            "pin": access_pin,
            "force_wan": true,
            "allow_udp_punch": true,
        }),
    )
    .await;
    assert_eq!(st, 200, "P2P WAN connect failed: {p2p_json}");
    assert_eq!(p2p_json["mode"], "wan");
    assert_eq!(p2p_json["transport"], "p2p-udp");
    let sid_p2p = p2p_json["sessionId"].as_str().unwrap();

    let mut ws_p2p = open_local_remote_ws(app_addr, sid_p2p).await;
    verify_stream_and_ctrl(&mut ws_p2p).await;
    drop(ws_p2p);
    assert_eq!(
        mock_state.coord_binary_frames.load(Ordering::SeqCst),
        0,
        "Zero binary media frames must ever traverse coordinator"
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 3. Strictly refuse media relay through coordinator when P2P UDP punch is disabled/blocked
    let (st, blocked_json) = post_json(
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
    assert_eq!(
        st, 502,
        "Must fail with 502 instead of relaying video/audio via coordinator: {blocked_json}"
    );
    assert_eq!(
        mock_state.coord_binary_frames.load(Ordering::SeqCst),
        0,
        "Zero binary media frames must traverse coordinator even on blocked fallback"
    );

    let _ = post_json(app_addr, "/api/host/stop", serde_json::json!({})).await;
    app_task.abort();
    coord_task.abort();
}

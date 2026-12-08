use std::io::{Read, Write};
use std::time::Duration;

use lantern_app::{build_app_router, tls::TlsListener, AppState};
use lantern_protocol::identity::set_state_dir_override;
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn post_json(
    addr: std::net::SocketAddr,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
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
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap();
    let json = serde_json::from_slice(&raw[split + 4..]).unwrap();
    (status, json)
}

async fn write_client_ws_text(stream: &mut TcpStream, msg: &str) {
    let payload = msg.as_bytes();
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = Vec::with_capacity(14 + payload.len());
    frame.push(0x81);
    if payload.len() <= 125 {
        frame.push(0x80 | (payload.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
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
    let len: usize = if len7 <= 125 {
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

static E2E_WEB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn fresh_test_state_dir(tag: &str) {
    let tmp = std::env::temp_dir().join(format!("lantern-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp state dir");
    set_state_dir_override(tmp);
}

#[tokio::test]
async fn web_viewer_ws_receives_annex_b_video_frames() {
    let _lock = E2E_WEB_LOCK.lock().await;
    fresh_test_state_dir("ws-frames");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, build_app_router(AppState::default())).await;
    });

    // 1. Check /watch HTML and /watch.js load.
    {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(
            format!("GET /watch HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let body = String::from_utf8_lossy(&raw);
        assert!(body.starts_with("HTTP/1.1 200"));
        assert!(body.contains("/watch.js"));
        assert!(body.contains("btn-vpad"));
        assert!(body.contains("lobby-modal"));
        assert!(body.contains("btn-clip"));

        let mut js = TcpStream::connect(addr).await.unwrap();
        js.write_all(
            format!("GET /watch.js HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut js_raw = Vec::new();
        js.read_to_end(&mut js_raw).await.unwrap();
        let js_body = String::from_utf8_lossy(&js_raw);
        assert!(js_body.starts_with("HTTP/1.1 200"));
        assert!(js_body.contains("VideoDecoder"));
        assert!(js_body.contains("createDelay"));
        assert!(js_body.contains("visibilitychange"));
        assert!(js_body.contains("bindVpadStick"));
    }

    // 2. Start synthetic host.
    let (st, start_resp) = post_json(
        addr,
        "/api/host/start",
        serde_json::json!({ "synthetic": true, "advertiseMdns": false, "basePort": 49400 }),
    )
    .await;
    assert_eq!(st, 200, "host start failed: {start_resp}");

    // 3. Upgrade WebSocket to /ws.
    let mut ws = TcpStream::connect(addr).await.unwrap();
    let hs = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    ws.write_all(hs.as_bytes()).await.unwrap();
    ws.flush().await.unwrap();

    let mut resp_buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        let n = ws.read(&mut tmp).await.unwrap();
        assert!(n > 0);
        resp_buf.extend_from_slice(&tmp[..n]);
        if resp_buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let split = resp_buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&resp_buf[..split]).to_ascii_lowercase();
    assert!(head.contains("101 switching protocols"), "unexpected WS response: {head}");
    assert!(
        head.contains("s3pplmbitxaq9kygzzhzrbk+xoo="),
        "missing Sec-WebSocket-Accept: {head}"
    );
    assert_eq!(
        resp_buf.len(),
        split + 4,
        "unexpected trailing bytes before start command"
    );

    // 4. Start 720p60 H.264 WebCodecs stream and send mouse input.
    write_client_ws_text(
        &mut ws,
        r#"{"t":"start","w":1280,"h":720,"fps":60,"codec":0,"bitrate":6000}"#,
    )
    .await;
    write_client_ws_text(&mut ws, r#"{"t":"abs","x":16384,"y":16384}"#).await;

    // 5. Collect keyframes + delta video frames within timeout.
    let mut video_frames = 0usize;
    let mut keyframes = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while video_frames < 6 || keyframes < 1 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for WebSocket video frames (got {video_frames}, key={keyframes})");
        let (opcode, data) = tokio::time::timeout(remaining, read_server_ws_frame(&mut ws))
            .await
            .expect("WS read timeout");
        if opcode != 0x02 || data.len() <= 12 {
            continue;
        }
        let kind = data[0];
        let flags = data[1];
        let codec = data[2];
        if kind == 1 {
            assert_eq!(codec, 0);
            let payload = &data[12..];
            assert!(
                payload.starts_with(&[0, 0, 0, 1]) || payload.starts_with(&[0, 0, 1]),
                "H.264 frame must be Annex-B NAL unit"
            );
            video_frames += 1;
            if (flags & 1) != 0 {
                keyframes += 1;
            }
        }
    }

    // 6. Verify live WS ping->pong RTT telemetry and dynamic ABR bitrate update without reconnect.
    write_client_ws_text(&mut ws, r#"{"t":"abr","kbps":3500}"#).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    write_client_ws_text(&mut ws, r#"{"t":"ping","ts":1234.5}"#).await;
    let mut got_pong_abr = false;
    let pong_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < pong_deadline {
        let rem = pong_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (op, data) = tokio::time::timeout(rem, read_server_ws_frame(&mut ws))
            .await
            .expect("pong timeout");
        if op == 0x01 {
            let txt = String::from_utf8_lossy(&data);
            if txt.contains(r#""t":"pong""#) && txt.contains(r#""bitrateKbps":3500"#) {
                got_pong_abr = true;
                break;
            }
        }
    }
    assert!(got_pong_abr, "expected pong with live ABR bitrateKbps=3500");

    let _ = post_json(addr, "/api/host/stop", serde_json::json!({})).await;
    server.abort();
}


#[tokio::test]
async fn https_tls_listener_serves_watch_page() {
    let _lock = E2E_WEB_LOCK.lock().await;
    fresh_test_state_dir("https-tls");
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_addr = tcp.local_addr().unwrap();
    let tls_listener = TlsListener::new(tcp).expect("create self-signed TLS listener");
    let server = tokio::spawn(async move {
        let _ = axum::serve(tls_listener, build_app_router(AppState::default())).await;
    });

    let body = tokio::task::spawn_blocking(move || {
        let mut conn = SslConnector::builder(SslMethod::tls()).unwrap();
        conn.set_verify(SslVerifyMode::NONE);
        let connector = conn.build();
        let tcp = std::net::TcpStream::connect(tls_addr).unwrap();
        let mut ssl = connector.connect("localhost", tcp).unwrap();
        ssl.write_all(
            format!("GET /watch HTTP/1.1\r\nHost: {tls_addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
        ssl.flush().unwrap();
        let mut raw = Vec::new();
        let _ = ssl.read_to_end(&mut raw);
        String::from_utf8_lossy(&raw).to_string()
    })
    .await
    .unwrap();

    assert!(body.starts_with("HTTP/1.1 200"), "unexpected HTTPS response: {body}");
    assert!(body.contains("Lantern Stream"));
    server.abort();
}

#[tokio::test]
async fn viewer_router_blocks_admin_api_cswsh_and_requires_token() {
    use lantern_app::build_viewer_router;
    let _lock = E2E_WEB_LOCK.lock().await;
    fresh_test_state_dir("cswsh");

    async fn read_http_head(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let n = stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for HTTP response headers");
        String::from_utf8_lossy(&buf).into_owned()
    }

    let state = AppState::default();
    *state.policy.lock().unwrap() = lantern_app::SecurityPolicy::default();
    let token = state.viewer_token.as_ref().clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, build_viewer_router(state)).await;
    });

    // 1. Admin /api/state must NOT exist on the external viewer router (404).
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("GET /api/state HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let head = read_http_head(&mut s).await;
    assert!(head.starts_with("HTTP/1.1 404"), "expected 404 on /api/state, got: {head}");

    // 2. /ws without token must be rejected with 401.
    let mut ws1 = TcpStream::connect(addr).await.unwrap();
    ws1.write_all(
        format!(
            "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let h1 = read_http_head(&mut ws1).await;
    assert!(h1.starts_with("HTTP/1.1 401"), "expected 401 on missing token, got: {h1}");

    // 3. /ws with valid token but mismatched Origin must be rejected with 403 (CSWSH protection).
    let mut ws2 = TcpStream::connect(addr).await.unwrap();
    ws2.write_all(
        format!(
            "GET /ws?token={token} HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let h2 = read_http_head(&mut ws2).await;
    assert!(h2.starts_with("HTTP/1.1 403"), "expected 403 on CSWSH origin, got: {h2}");

    // 4. /ws with valid token and matching Origin must upgrade 101.
    let mut ws3 = TcpStream::connect(addr).await.unwrap();
    ws3.write_all(
        format!(
            "GET /ws?token={token} HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://{addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let h3 = read_http_head(&mut ws3).await.to_ascii_lowercase();
    assert!(h3.contains("101 switching protocols"), "expected 101 upgrade, got: {h3}");

    server.abort();
}

#[tokio::test]
async fn strict_policy_enforces_view_only_host_accept_and_signed_updater() {
    use lantern_app::build_viewer_router;
    use lantern_app::updater::{
        canonical_asset_message, current_platform_key, generate_ed25519_keypair_hex,
        sign_ed25519_hex, ReleaseManifest, ReleasePlatformAsset,
    };
    use std::collections::HashMap;

    async fn get_json(addr: std::net::SocketAddr, path: &str) -> (u16, serde_json::Value) {
        let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&raw[..split]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap();
        let json = serde_json::from_slice(&raw[split + 4..]).unwrap();
        (status, json)
    }

    async fn read_http_head(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 512];
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let n = stream.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        })
        .await
        .expect("http head timeout");
        String::from_utf8_lossy(&buf).into_owned()
    }

    let _lock = E2E_WEB_LOCK.lock().await;
    fresh_test_state_dir("strict-policy");

    let shared_state = AppState::default();
    let shared_default_tok = shared_state.viewer_token.as_ref().clone();
    let admin_l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_l2.local_addr().unwrap();
    let admin_srv = tokio::spawn({
        let s = shared_state.clone();
        async move {
            let _ = axum::serve(admin_l2, build_app_router(s)).await;
        }
    });
    let viewer_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let viewer_addr = viewer_l.local_addr().unwrap();
    let viewer_srv = tokio::spawn({
        let s = shared_state.clone();
        async move {
            let _ = axum::serve(viewer_l, build_viewer_router(s)).await;
        }
    });

    // 1. Quick-share starts Host and returns ?token= inviteUrl cleanly even without Coordinator
    let (st, qs) = post_json(
        admin_addr,
        "/api/host/quick-share",
        serde_json::json!({ "synthetic": true, "base_port": 54989, "advertise_mdns": false }),
    )
    .await;
    assert_eq!(st, 200, "quick-share failed: {qs}");
    assert_eq!(qs["running"], true);
    assert!(qs["inviteUrl"].as_str().unwrap().contains("?token="));

    // 2. Enable Strict Host Accept policy
    let (st, pol) = post_json(
        admin_addr,
        "/api/policy",
        serde_json::json!({
            "strict_mode": true,
            "host_accept_required": true,
            "allow_clipboard": true,
            "allow_input": true,
            "allow_gamepad": true,
            "allow_audio": true,
            "block_public_relay": false
        }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(pol["host_accept_required"], true);

    // 3. Unapproved default token must be blocked (403) when host_accept_required=true
    let mut ws_unapproved = TcpStream::connect(viewer_addr).await.unwrap();
    ws_unapproved
        .write_all(
            format!(
                "GET /ws?token={shared_default_tok} HTTP/1.1\r\nHost: {viewer_addr}\r\nOrigin: https://{viewer_addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let h_block = read_http_head(&mut ws_unapproved).await;
    assert!(h_block.starts_with("HTTP/1.1 403"), "expected 403 before host accept, got: {h_block}");

    // 4. Guest knocks on viewer router, Host sees pending_guests in /api/state and approves view_only=true
    let (st, knock) = post_json(
        viewer_addr,
        "/api/guest/knock",
        serde_json::json!({ "client_name": "Guest Pixel Tablet" }),
    )
    .await;
    assert_eq!(st, 200);
    let req_id = knock["requestId"].as_str().unwrap().to_string();
    assert_eq!(knock["status"], "pending");

    let (st, state_json) = get_json(admin_addr, "/api/state").await;
    assert_eq!(st, 200);
    assert_eq!(state_json["pending_guests"].as_array().unwrap().len(), 1);

    let (st, dec) = post_json(
        admin_addr,
        "/api/host/guest-decide",
        serde_json::json!({ "request_id": req_id, "approve": true, "view_only": true }),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(dec["status"], "approved");

    let (st, poll) = get_json(viewer_addr, &format!("/api/guest/poll?id={req_id}")).await;
    assert_eq!(st, 200);
    assert_eq!(poll["status"], "approved");
    assert_eq!(poll["viewOnly"], true);
    let guest_tok = poll["guestToken"].as_str().unwrap();

    // 5. Approved guestToken upgrades WS to 101 Switching Protocols
    let mut ws_ok = TcpStream::connect(viewer_addr).await.unwrap();
    ws_ok
        .write_all(
            format!(
                "GET /ws?token={guest_tok} HTTP/1.1\r\nHost: {viewer_addr}\r\nOrigin: https://{viewer_addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let h_ok = read_http_head(&mut ws_ok).await.to_ascii_lowercase();
    assert!(h_ok.contains("101 switching protocols"), "expected 101 for approved guest, got: {h_ok}");

    // 6. Clipboard sync API & /api/guest/info on viewer router
    let (st, ginfo) = get_json(viewer_addr, "/api/guest/info").await;
    assert_eq!(st, 200);
    assert_eq!(ginfo["hostAcceptRequired"], true);

    let (st, _) = post_json(admin_addr, "/api/clipboard", serde_json::json!({ "text": "Lantern D1 Clipboard" })).await;
    assert_eq!(st, 200);
    let (st, clip_get) = get_json(admin_addr, "/api/clipboard").await;
    assert_eq!(st, 200);
    assert_eq!(clip_get["text"], "Lantern D1 Clipboard");

    // Verify view-only guest cannot overwrite Host clipboard via WS `clip`, while `get_clip` pulls Host clipboard
    write_client_ws_text(&mut ws_ok, r#"{"t":"clip","text":"BlockedViewOnlyClip"}"#).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    write_client_ws_text(&mut ws_ok, r#"{"t":"get_clip"}"#).await;
    let mut got_clip_ws = false;
    let clip_dl = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < clip_dl {
        let rem = clip_dl.saturating_duration_since(tokio::time::Instant::now());
        if let Ok((0x01, data)) = tokio::time::timeout(rem, read_server_ws_frame(&mut ws_ok)).await {
            let txt = String::from_utf8_lossy(&data);
            if txt.contains(r#""t":"clip""#) && txt.contains("Lantern D1 Clipboard") {
                got_clip_ws = true;
                break;
            }
        } else {
            break;
        }
    }
    assert!(got_clip_ws, "expected WS get_clip frame returning Host clipboard without view_only overwrite");

    // 7. Signed GitHub Releases updater endpoint check
    let (priv_hex, pub_hex) = generate_ed25519_keypair_hex().unwrap();
    let asset_url = "https://github.com/lantern-stream/lantern-stream/releases/download/v8.8.8/lantern.tar.gz";
    let sig = sign_ed25519_hex(&priv_hex, &canonical_asset_message("8.8.8", asset_url, "abcd")).unwrap();
    let mut platforms = HashMap::new();
    platforms.insert(
        current_platform_key().to_string(),
        ReleasePlatformAsset {
            url: asset_url.to_string(),
            signature: sig,
            sha256: "abcd".to_string(),
        },
    );
    let manifest_bytes = serde_json::to_vec(&ReleaseManifest {
        version: "8.8.8".to_string(),
        notes: "Public D2 Release".to_string(),
        pub_date: "2026-12-08T00:00:00Z".to_string(),
        platforms,
    })
    .unwrap();
    let upd_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upd_addr = upd_l.local_addr().unwrap();
    let upd_srv = tokio::spawn(async move {
        let (mut s, _) = upd_l.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf).await;
        let mut resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            manifest_bytes.len()
        )
        .into_bytes();
        resp.extend_from_slice(&manifest_bytes);
        s.write_all(&resp).await.unwrap();
    });
    let (st, upd_res) = post_json(
        admin_addr,
        "/api/update/check",
        serde_json::json!({
            "manifest_url": format!("http://{upd_addr}/latest.json"),
            "pubkey_hex": pub_hex,
        }),
    )
    .await;
    assert_eq!(st, 200, "update check failed: {upd_res}");
    assert_eq!(upd_res["updateAvailable"], true);
    assert_eq!(upd_res["signatureVerified"], true);
    assert_eq!(upd_res["latestVersion"], "8.8.8");

    let _ = post_json(admin_addr, "/api/policy", serde_json::json!({})).await;
    let _ = post_json(admin_addr, "/api/host/stop", serde_json::json!({})).await;
    upd_srv.await.unwrap();
    viewer_srv.abort();
    admin_srv.abort();
}

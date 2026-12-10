use std::net::SocketAddr;

use lantern_app::{build_app_router, AppState};
use lantern_coord::{build_coord_service, derive_pin_auth_secret, run_udp_relay_with_auth};
use lantern_net::relay::MediaRelayBridge;
use lantern_protocol::identity::set_state_dir_override;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

async fn test_post_json(addr: SocketAddr, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
    let payload = serde_json::to_vec(&body).unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut stream = TcpStream::connect(addr).await.expect("connect test http server");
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

#[tokio::test]
async fn coordinator_9_digit_register_wrong_pin_and_connect_pair() {
    let tmp = std::env::temp_dir().join(format!("lantern-coord-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp state dir");
    set_state_dir_override(tmp);

    let coord_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord_addr = coord_listener.local_addr().unwrap();
    let (coord_router, relay_grants) = build_coord_service();
    let relay_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_sock.local_addr().unwrap();
    let relay_task = tokio::spawn(run_udp_relay_with_auth(relay_sock, Some(relay_grants), None));
    let coord_task = tokio::spawn(async move {
        let _ = axum::serve(
            coord_listener,
            coord_router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let app_task = tokio::spawn(async move {
        let _ = axum::serve(app_listener, build_app_router(AppState::default())).await;
    });

    let coord_url = format!("http://{coord_addr}");

    let (st, start_json) = test_post_json(
        app_addr,
        "/api/host/start",
        serde_json::json!({
            "synthetic": true,
            "base_port": 51989,
            "advertise_mdns": false,
        }),
    )
    .await;
    assert_eq!(st, 200, "host start failed: {start_json}");
    assert_eq!(start_json["running"], true);

    let (st, reg_json) = test_post_json(
        app_addr,
        "/api/host/register-code",
        serde_json::json!({
            "coord_url": coord_url,
            "probe_stun": false,
        }),
    )
    .await;
    assert_eq!(st, 200, "register-code failed: {reg_json}");
    let device_code = reg_json["deviceCode"].as_str().unwrap().to_string();
    let access_pin = reg_json["accessPin"].as_str().unwrap().to_string();
    assert_eq!(device_code.len(), 9);
    assert!(device_code.chars().all(|c| c.is_ascii_digit()));
    assert_eq!(access_pin.len(), 6);

    let wrong_pin = if access_pin == "000000" { "999999" } else { "000000" };
    let (st, err_json) = test_post_json(
        app_addr,
        "/api/connect-code",
        serde_json::json!({
            "coord_url": coord_url,
            "device_code": device_code,
            "pin": wrong_pin,
        }),
    )
    .await;
    assert_eq!(st, 401, "expected 401 on wrong PIN, got {err_json}");

    let (st, conn_json) = test_post_json(
        app_addr,
        "/api/connect-code",
        serde_json::json!({
            "coord_url": coord_url,
            "device_code": device_code,
            "pin": access_pin,
        }),
    )
    .await;
    assert_eq!(st, 200, "connect-code failed: {conn_json}");
    assert_eq!(conn_json["httpPort"], 51989);
    let hostname = conn_json["hostname"].as_str().unwrap().to_string();
    assert!(!hostname.is_empty());

    let (st, apps_json) = test_post_json(
        app_addr,
        "/api/apps",
        serde_json::json!({ "host": hostname }),
    )
    .await;
    assert_eq!(st, 200, "apps lookup failed: {apps_json}");
    let apps = apps_json.as_array().unwrap();
    assert!(apps.iter().any(|a| a["title"] == "Desktop"));

    // Verify Coordinator /v1/punch + Zero-Trust Authenticated UDP Relay end-to-end
    let session_token = [0x5Au8; 16];

    // Directly post punch offer to Coordinator (grants per-channel relay tokens tied to pin_hash)
    let punch_payload = serde_json::json!({
        "device_code": device_code,
        "access_pin": access_pin,
        "from_role": "client",
        "candidates": [format!("127.0.0.1:47998")],
        "session_token_hex": hex::encode(session_token),
    });
    let payload_bytes = serde_json::to_vec(&punch_payload).unwrap();
    let req = format!(
        "POST /v1/punch HTTP/1.1\r\nHost: {coord_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload_bytes.len()
    );
    let mut s = TcpStream::connect(coord_addr).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    s.write_all(&payload_bytes).await.unwrap();
    let mut resp_raw = Vec::new();
    s.read_to_end(&mut resp_raw).await.unwrap();
    assert!(String::from_utf8_lossy(&resp_raw).contains("204"), "expected 204 from /v1/punch");

    let auth_secret = derive_pin_auth_secret(&device_code, &access_pin);

    let host_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let host_port = host_udp.local_addr().unwrap().port();
    let client_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let _host_bridge = MediaRelayBridge::start_host(
        relay_addr,
        session_token,
        auth_secret.clone(),
        host_port,
        host_port,
        host_port,
    )
    .await
    .unwrap();
    let client_bridge = MediaRelayBridge::start_client(relay_addr, session_token, auth_secret)
        .await
        .unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    client_udp
        .send_to(b"COORD_RELAY_PING", SocketAddr::from(([127, 0, 0, 1], client_bridge.local_video_port)))
        .await
        .unwrap();
    let mut rx_buf = [0u8; 64];
    let (n, reply_addr) = tokio::time::timeout(std::time::Duration::from_secs(1), host_udp.recv_from(&mut rx_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&rx_buf[..n], b"COORD_RELAY_PING");
    host_udp.send_to(b"COORD_RELAY_FRAME", reply_addr).await.unwrap();
    let (n2, _) = tokio::time::timeout(std::time::Duration::from_secs(1), client_udp.recv_from(&mut rx_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&rx_buf[..n2], b"COORD_RELAY_FRAME");

    let (st, _) = test_post_json(app_addr, "/api/host/stop", serde_json::json!({})).await;
    assert_eq!(st, 200);

    relay_task.abort();
    coord_task.abort();
    app_task.abort();
}

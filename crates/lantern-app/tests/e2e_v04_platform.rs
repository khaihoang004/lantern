use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use lantern_app::auto_settings::recommend_settings;
use lantern_app::tailscale::{parse_tailscale_api_devices_json, parse_tailscale_status_json};
use lantern_app::updater::{
    canonical_asset_message, current_platform_key, generate_ed25519_keypair_hex,
    sign_ed25519_hex, ReleaseManifest, ReleasePlatformAsset,
};
use lantern_app::ws_client::{connect_ws, WsMsg};
use lantern_app::{build_app_router, AppState};
use lantern_net::interfaces::{InterfaceKind, LocalInterface};
use lantern_protocol::identity::set_state_dir_override;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn http_req_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let url = format!("http://{addr}{path}");
    let payload = body.map(|b| serde_json::to_vec(&b).unwrap());
    let (status, raw) = lantern_app::updater::http_fetch_raw(
        method,
        &url,
        payload.as_deref(),
        Duration::from_secs(6),
    )
    .await
    .unwrap();
    let v = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
    (status, v)
}

#[tokio::test]
async fn v04_guest_meeting_room_accounts_tailscale_and_verified_updater_e2e() {
    let dir = std::env::temp_dir().join(format!("lantern-v04-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    set_state_dir_override(dir.clone());

    // 1. Start real local lantern_coord server (mirrors Cloudflare Worker logic)
    let coord_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coord_addr = coord_listener.local_addr().unwrap();
    let coord_url = format!("http://{coord_addr}");
    tokio::spawn(async move {
        let _ = axum::serve(coord_listener, lantern_coord::build_coord_router()).await;
    });

    // 2. Spin up two app consoles (Owner/Viewer-B app and Presenter-A app)
    let app_b_state = AppState::default();
    let app_b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_b_addr = app_b_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(app_b_listener, build_app_router(app_b_state)).await;
    });

    let app_a_state = AppState::default();
    let app_a_host_handle = app_a_state.clone();
    let app_a_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_a_addr = app_a_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(app_a_listener, build_app_router(app_a_state)).await;
    });

    // ---------- Scenario A: Guest Zero-Login + Multi-Mode Meeting Room + View-Only Enforcement ----------
    let (st, created) = http_req_json(
        app_b_addr,
        "POST",
        "/api/rooms/create",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "title": "Team Review Weekly",
            "room_mode": "meeting",
            "allow_anyone_share": true,
            "display_name": "Chủ phòng"
        })),
    )
    .await;
    assert_eq!(st, 200, "create room failed: {created}");
    let room_code = created["roomCode"].as_str().unwrap().to_string();
    let owner_sess = created["sessionId"].as_str().unwrap().to_string();

    // Connect Owner WS to /ws/room/{owner_sess}
    let (mut owner_ws_r, _owner_ws_w) = connect_ws(
        &format!("ws://{app_b_addr}/ws/room/{owner_sess}"),
        Duration::from_secs(4),
    )
    .await
    .unwrap();
    // Consume initial state
    let _ = owner_ws_r.recv().await.unwrap();

    // Viewer A smart-joins with ONLY 9-digit code (Guest mode, zero login, no PIN needed)
    let (st_a, join_a) = http_req_json(
        app_a_addr,
        "POST",
        "/api/smart-join",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "device_code": room_code,
            "pin": "",
            "display_name": "Trình bày A",
            "synthetic": true
        })),
    )
    .await;
    assert_eq!(st_a, 200, "smart-join A failed: {join_a}");
    assert_eq!(join_a["mode"], "room");
    let sess_a = join_a["sessionId"].as_str().unwrap().to_string();
    let (mut a_ws_r, mut a_ws_w) = connect_ws(
        &format!("ws://{app_a_addr}/ws/room/{sess_a}"),
        Duration::from_secs(4),
    )
    .await
    .unwrap();
    let a_welcome = match a_ws_r.recv().await.unwrap().unwrap() {
        WsMsg::Text(t) => serde_json::from_str::<serde_json::Value>(&t).unwrap(),
        other => panic!("expected welcome text, got {other:?}"),
    };
    let a_member_id = a_welcome["member_id"].as_str().unwrap().to_string();

    // Viewer B also smart-joins on app_b_addr (same guest flow)
    let (st_b, join_b) = http_req_json(
        app_b_addr,
        "POST",
        "/api/smart-join",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "device_code": room_code,
            "pin": "",
            "display_name": "Người xem B"
        })),
    )
    .await;
    assert_eq!(st_b, 200);
    let sess_b = join_b["sessionId"].as_str().unwrap().to_string();
    let (mut b_ws_r, mut b_ws_w) = connect_ws(
        &format!("ws://{app_b_addr}/ws/room/{sess_b}"),
        Duration::from_secs(4),
    )
    .await
    .unwrap();
    let b_welcome = match b_ws_r.recv().await.unwrap().unwrap() {
        WsMsg::Text(t) => serde_json::from_str::<serde_json::Value>(&t).unwrap(),
        other => panic!("expected welcome text for B, got {other:?}"),
    };
    let b_member_id = b_welcome["member_id"].as_str().unwrap().to_string();

    // Presenter A clicks "Start Share" inside the meeting room
    a_ws_w
        .send_text(r#"{"type":"start_share"}"#)
        .await
        .unwrap();

    // Wait until Viewer B observes active_presenter_id == a_member_id
    let mut got_presenter = false;
    for _ in 0..20 {
        if let Ok(Ok(Some(WsMsg::Text(t)))) =
            tokio::time::timeout(Duration::from_millis(500), b_ws_r.recv()).await
        {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                if v.get("active_presenter_id").and_then(|x| x.as_str()) == Some(a_member_id.as_str()) {
                    got_presenter = true;
                    break;
                }
            }
        }
    }
    assert!(got_presenter, "Viewer B should see Presenter A active");

    // Viewer B starts receiving real synthetic H.264 frames over the meeting room
    b_ws_w
        .send_text(r#"{"t":"start","w":640,"h":360,"fps":30,"bitrate":3000,"codec":0}"#)
        .await
        .unwrap();

    let mut got_video = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(Duration::from_millis(400), b_ws_r.recv()).await {
            if let WsMsg::Binary(bin) = msg {
                if bin.len() > 12 && bin[0] == 1 {
                    got_video = true;
                    break;
                }
            }
        }
    }
    assert!(got_video, "Viewer B should receive H.264 video frames from Presenter A");

    // Verify Server-Enforced View-Only in default "meeting" room:
    // Viewer B attempts to overwrite Presenter A's clipboard — MUST be blocked!
    b_ws_w
        .send_text(r#"{"t":"clip","text":"blocked-in-view-only"}"#)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (clip_before, _) = {
        let g = app_a_host_handle.host.lock().unwrap();
        g.as_ref().unwrap().get_clipboard()
    };
    assert_ne!(clip_before, "blocked-in-view-only", "Meeting room must block ungranted control/clip");

    // Presenter A grants Remote Assist control specifically to Viewer B
    a_ws_w
        .send_text(&serde_json::json!({ "type": "grant_control", "member_id": b_member_id }).to_string())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    b_ws_w
        .send_text(r#"{"t":"clip","text":"allowed-with-assist"}"#)
        .await
        .unwrap();
    let mut assist_applied = false;
    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let cur = {
            let g = app_a_host_handle.host.lock().unwrap();
            g.as_ref().unwrap().get_clipboard().0
        };
        if cur == "allowed-with-assist" {
            assist_applied = true;
            break;
        }
    }
    assert!(assist_applied, "Remote Assist grant must allow Viewer B control");

    // Room Chat verification
    a_ws_w
        .send_text(r#"{"type":"room_chat","text":"Chào cả phòng họp!"}"#)
        .await
        .unwrap();
    let mut got_chat = false;
    let chat_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < chat_deadline {
        if let Ok(Ok(Some(msg))) = tokio::time::timeout(Duration::from_millis(300), b_ws_r.recv()).await {
            if let WsMsg::Text(t) = msg {
                if t.contains("Chào cả phòng họp!") {
                    got_chat = true;
                    break;
                }
            }
        }
    }
    assert!(got_chat, "Room chat should fan out to participants");

    // Stop synthetic host cleanly
    {
        let mut g = app_a_host_handle.host.lock().unwrap();
        if let Some(h) = g.as_ref() {
            h.set_frame_callback(None, std::ptr::null_mut());
        }
        *g = None;
    }

    // ---------- Scenario B: Multi-Account Register / Login / Switch / Cloud Device Sync ----------
    let (st_reg1, acc1) = http_req_json(
        app_b_addr,
        "POST",
        "/api/accounts/register",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "username": "alice.dev",
            "display_name": "Alice",
            "password": "password123"
        })),
    )
    .await;
    assert_eq!(st_reg1, 200, "alice register failed: {acc1}");
    assert_eq!(acc1["active_username"], "alice.dev");
    // Security check: token must never be exposed in account API response
    assert!(acc1.to_string().contains("token") == false);

    // Upsert a saved device for Alice (syncs to coord)
    let (st_up, up_res) = http_req_json(
        app_b_addr,
        "POST",
        "/api/devices/upsert",
        Some(serde_json::json!({
            "device_id": "alice-workstation",
            "name": "Alice Linux GPU",
            "os": "linux",
            "lan_ips": ["192.168.10.25"],
            "tailscale_ip": "100.70.1.2"
        })),
    )
    .await;
    assert_eq!(st_up, 200);
    assert_eq!(up_res["devices"].as_array().unwrap().len(), 1);

    // Register second account Bob -> wrong password check first
    let (st_bad, _) = http_req_json(
        app_b_addr,
        "POST",
        "/api/accounts/login",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "username": "alice.dev",
            "password": "wrong-password"
        })),
    )
    .await;
    assert_eq!(st_bad, 401);

    let (st_reg2, _) = http_req_json(
        app_b_addr,
        "POST",
        "/api/accounts/register",
        Some(serde_json::json!({
            "coord_url": coord_url,
            "username": "bob.ops",
            "display_name": "Bob",
            "password": "bobpassword"
        })),
    )
    .await;
    assert_eq!(st_reg2, 200);
    // Bob sees 0 devices
    let (_, bob_devs) = http_req_json(app_b_addr, "GET", "/api/devices", None).await;
    assert_eq!(bob_devs["devices"].as_array().unwrap().len(), 0);

    // Switch back to Guest (zero login), then switch back to Alice and sync from cloud
    let (_, guest_snap) = http_req_json(
        app_b_addr,
        "POST",
        "/api/accounts/switch",
        Some(serde_json::json!({ "username": null })),
    )
    .await;
    assert_eq!(guest_snap["is_guest"], true);

    let (_, alice_back) = http_req_json(
        app_b_addr,
        "POST",
        "/api/accounts/switch",
        Some(serde_json::json!({ "username": "alice.dev" })),
    )
    .await;
    assert_eq!(alice_back["active_username"], "alice.dev");
    let (st_sync, sync_devs) = http_req_json(
        app_b_addr,
        "POST",
        "/api/devices/sync",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(st_sync, 200);
    assert_eq!(sync_devs["devices"][0]["name"], "Alice Linux GPU");

    // ---------- Scenario C: Tailscale Parsing + Auto-Settings + Ed25519 Verified Update Download ----------
    let ts_parsed = parse_tailscale_status_json(
        r#"{"BackendState":"Running","Self":{"HostName":"dev","DNSName":"dev.ts.net.","TailscaleIPs":["100.64.1.5"]},"Peer":{"p1":{"HostName":"win","TailscaleIPs":["100.64.1.9"],"OS":"windows","Online":true}}}"#,
    )
    .unwrap();
    assert!(ts_parsed.connected);
    let ts_api = parse_tailscale_api_devices_json(
        r#"{"devices":[{"nodeId":"x","hostname":"office","addresses":["100.64.1.20"],"os":"linux","connectedToControl":true}]}"#,
    )
    .unwrap();
    assert_eq!(ts_api.len(), 1);

    let rec = recommend_settings(
        "present",
        &[LocalInterface {
            name: "tailscale0".into(),
            ip: "100.64.1.5".parse().unwrap(),
            kind: InterfaceKind::OverlayVpn,
            vpn_provider: Some("Tailscale".into()),
        }],
        true,
        "tailscale",
    );
    assert!(rec.view_only);
    assert_eq!(rec.width, 1920);

    // Local Ed25519 signed update server
    let (priv_hex, pub_hex) = generate_ed25519_keypair_hex().unwrap();
    let payload_bytes = b"lantern-verified-installer-binary-v9.9.9".to_vec();
    let sha_hex = hex::encode(openssl::sha::sha256(&payload_bytes));

    let upd_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upd_addr = upd_listener.local_addr().unwrap();
    let asset_url = format!("http://{upd_addr}/Lantern-Stream-9.9.9-setup.bin");
    let sig_hex = sign_ed25519_hex(&priv_hex, &canonical_asset_message("9.9.9", &asset_url, &sha_hex)).unwrap();
    let mut plats = HashMap::new();
    plats.insert(
        current_platform_key().to_string(),
        ReleasePlatformAsset {
            url: asset_url,
            signature: sig_hex,
            sha256: sha_hex.clone(),
        },
    );
    let manifest_bytes = serde_json::to_vec(&ReleaseManifest {
        version: "9.9.9".into(),
        notes: "Test verified install".into(),
        pub_date: "2026-12-09T00:00:00Z".into(),
        platforms: plats,
    })
    .unwrap();

    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut s, _) = upd_listener.accept().await.unwrap();
            let mut req_buf = [0u8; 2048];
            let n = s.read(&mut req_buf).await.unwrap();
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req_str.starts_with("GET /latest.json") {
                &manifest_bytes
            } else {
                &payload_bytes
            };
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(hdr.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            s.flush().await.unwrap();
        }
    });

    let (st_upd, upd_res) = http_req_json(
        app_b_addr,
        "POST",
        "/api/update/install",
        Some(serde_json::json!({
            "manifest_url": format!("http://{upd_addr}/latest.json"),
            "pubkey_hex": pub_hex,
            "launch_installer": false
        })),
    )
    .await;
    assert_eq!(st_upd, 200, "verified update install failed: {upd_res}");
    assert_eq!(upd_res["sha256"], sha_hex);
    let saved = upd_res["savedPath"].as_str().unwrap();
    assert!(std::path::Path::new(saved).is_file());

    // ---------- Scenario D: Strict External Consent Enforcement ----------
    let (st_c0, c0) = http_req_json(app_b_addr, "GET", "/api/consent", None).await;
    assert_eq!(st_c0, 200);
    assert_eq!(c0["tailscale_local"], false);
    assert_eq!(c0["tailscale_api"], false);
    assert_eq!(c0["public_stun"], true);
    assert_eq!(c0["router_portmap"], false);
    assert_eq!(c0["other_vpn_overlays"], false);
    assert_eq!(c0["github_updates"], false);

    // Unlinked Tailscale MUST return linked: false and block import with 403
    let (st_ts0, ts0) = http_req_json(app_b_addr, "GET", "/api/tailscale/status", None).await;
    assert_eq!(st_ts0, 200);
    assert_eq!(ts0["linked"], false);
    assert_eq!(ts0["peers"].as_array().unwrap().len(), 0);

    let (st_imp, _) = http_req_json(app_b_addr, "POST", "/api/tailscale/import", Some(serde_json::json!({}))).await;
    assert_eq!(st_imp, 403, "import without Tailscale consent must be rejected");

    let (st_lnk0, _) = http_req_json(
        app_b_addr,
        "POST",
        "/api/tailscale/link",
        Some(serde_json::json!({ "confirm_consent": false, "mode": "local" })),
    )
    .await;
    assert_eq!(st_lnk0, 403, "link with confirm_consent=false must be rejected");

    // External GitHub updates URL without github_updates consent MUST return 403
    let (st_gh, gh_err) = http_req_json(
        app_b_addr,
        "POST",
        "/api/update/check",
        Some(serde_json::json!({
            "manifest_url": "https://github.com/khaihoang004/lantern/releases/latest/download/latest.json"
        })),
    )
    .await;
    assert_eq!(st_gh, 403);
    assert_eq!(gh_err["consentRequired"], "github_updates");

    // Grant local Tailscale consent explicitly -> verify consent + unlink clears it cleanly
    let (st_lnk1, lnk1) = http_req_json(
        app_b_addr,
        "POST",
        "/api/tailscale/link",
        Some(serde_json::json!({ "confirm_consent": true, "mode": "local" })),
    )
    .await;
    assert_eq!(st_lnk1, 200);
    assert_eq!(lnk1["linked"], true);
    assert_eq!(lnk1["local_consented"], true);

    let (_, c1) = http_req_json(app_b_addr, "GET", "/api/consent", None).await;
    assert_eq!(c1["tailscale_local"], true);

    let (st_un, un) = http_req_json(app_b_addr, "POST", "/api/tailscale/unlink", Some(serde_json::json!({}))).await;
    assert_eq!(st_un, 200);
    assert_eq!(un["linked"], false);

    let (st_c2, c2) = http_req_json(
        app_b_addr,
        "POST",
        "/api/consent",
        Some(serde_json::json!({
            "tailscale_local": false,
            "tailscale_api": false,
            "public_stun": false,
            "router_portmap": true,
            "other_vpn_overlays": false,
            "github_updates": false
        })),
    )
    .await;
    assert_eq!(st_c2, 200);
    assert_eq!(c2["public_stun"], false);
    assert_eq!(c2["router_portmap"], true);
    assert_eq!(c2["tailscale_local"], false);

    let _ = std::fs::remove_dir_all(&dir);
}

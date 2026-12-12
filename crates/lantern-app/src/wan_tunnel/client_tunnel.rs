use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use lantern_net::punch::{punch_dual_stack_candidates, PunchSockets};
use lantern_net::turn::{
    probe_udp_path, should_prefer_turn, TurnAllocation, SMART_PROBE_RTT_THRESHOLD_MS,
};
use rand::RngCore;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};

use super::{
    bind_and_verify_turn_relay, build_coord_ws_url, build_lp_packet, clamp_ctrl_json_bitrate,
    ct_eq_32, decrypt_ice_candidates, decrypt_udp_packet, derive_x25519_shared, derive_zk_material,
    encrypt_ice_candidates, encrypt_udp_packet, fetch_turn_credentials, gather_udp_candidates,
    generate_x25519_ephemeral, is_local_coord, spawn_ws_reader_chan, turn_allowed_for_coord,
    RemoteWanSession, RemoteWsMsg, UdpFrameReassembler, WanConnectResult, WanReadyMsg,
    ZkChallengeMsg, ZkHelloMsg, ZkIceOfferMsg, ZkTurnOfferMsg, ZkVerifyIceMsg,
    DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, LP_MAGIC, PKT_CTRL, PKT_CTRL_ACK,
    PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};
use crate::ws_client::{connect_ws, WsMsg};
use crate::AppState;

fn map_ws_connect_err(err: String) -> (StatusCode, String) {
    if err.contains("HTTP 401") {
        (StatusCode::UNAUTHORIZED, "Mã PIN không đúng hoặc bị từ chối.".to_string())
    } else if err.contains("HTTP 403") {
        (StatusCode::FORBIDDEN, "Không được phép vào phòng.".to_string())
    } else if err.contains("HTTP 404") {
        (StatusCode::NOT_FOUND, "Mã phòng 9 số không tồn tại hoặc đã hết hạn.".to_string())
    } else if err.contains("HTTP 429") {
        (StatusCode::TOO_MANY_REQUESTS, "Thử sai PIN quá nhiều lần, vui lòng chờ 5 phút.".to_string())
    } else {
        (StatusCode::BAD_GATEWAY, format!("Không kết nối được Coordinator WSS: {err}"))
    }
}

/// Establish a Hybrid WAN session (P2P AES-128-GCM UDP first, authenticated WSS relay fallback)
/// and expose it at `/ws/remote/{session_id}` on the local `lantern-app` server.
pub async fn connect_wan_hybrid(
    state: &AppState,
    coord_url: &str,
    code: &str,
    pin: &str,
    allow_udp_punch: bool,
) -> Result<WanConnectResult, (StatusCode, String)> {
    // Blind Relay upgrade: zero PIN in URL, zero host IP pre-published
    let ws_url = build_coord_ws_url(coord_url, code, "role=client&blind=1");
    let (reader, mut writer) = connect_ws(&ws_url, Duration::from_secs(5))
        .await
        .map_err(map_ws_connect_err)?;
    let mut ws_in_rx = spawn_ws_reader_chan(reader);

    let (c_priv, c_pub) = generate_x25519_ephemeral()
        .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "Không tạo được khóa X25519".to_string()))?;
    let mut c_nonce = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut c_nonce);
    let auth_mode = if pin.starts_with("ot:") { "ticket" } else { "pin" };

    let hello = ZkHelloMsg {
        kind: "zk_hello".to_string(),
        c_pub: hex::encode(c_pub),
        c_nonce: hex::encode(c_nonce),
        auth_mode: Some(auth_mode.to_string()),
    };
    let hello_json = serde_json::to_string(&hello).unwrap();
    writer
        .send_text(&hello_json)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("ZK hello send failed: {e}")))?;

    let local_only = is_local_coord(coord_url);
    let consent = state.consent.lock().unwrap().clone();
    // Bind UDP sockets and gather local/STUN candidates in parallel while waiting for Host zk_challenge.
    // Client candidates are NEVER transmitted until Host proof verifies (preserving Zero-Knowledge privacy).
    let pre_gather = tokio::spawn(async move {
        let sockets = PunchSockets::bind(local_only)
            .await
            .map_err(|e| format!("UDP bind failed: {e}"))?;
        let cands = if allow_udp_punch {
            gather_udp_candidates(&sockets, local_only, &consent).await
        } else {
            Vec::new()
        };
        Ok::<(PunchSockets, Vec<SocketAddr>), String>((sockets, cands))
    });

    let mut challenge_opt: Option<ZkChallengeMsg> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    let retry_schedule = [
        Instant::now() + Duration::from_millis(700),
        Instant::now() + Duration::from_millis(1800),
        Instant::now() + Duration::from_millis(3400),
    ];
    let mut retry_idx = 0usize;
    while Instant::now() < deadline {
        while retry_idx < retry_schedule.len() && Instant::now() >= retry_schedule[retry_idx] {
            retry_idx += 1;
            let _ = writer.send_text(&hello_json).await;
        }
        let next_tick = if retry_idx < retry_schedule.len() && retry_schedule[retry_idx] < deadline {
            retry_schedule[retry_idx]
        } else {
            deadline
        };
        let rem = next_tick.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("zk_auth_failed") {
                        pre_gather.abort();
                        return Err((
                            StatusCode::UNAUTHORIZED,
                            if auth_mode == "ticket" {
                                "Vé mời không hợp lệ hoặc đã hết hạn.".to_string()
                            } else {
                                "Mã PIN không đúng hoặc bị từ chối.".to_string()
                            },
                        ));
                    }
                }
                if let Ok(ch) = serde_json::from_str::<ZkChallengeMsg>(&txt) {
                    if ch.kind == "zk_challenge" {
                        challenge_opt = Some(ch);
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                pre_gather.abort();
                return Err((StatusCode::BAD_GATEWAY, "Coordinator WS đóng kết nối trước zk_challenge".to_string()));
            }
            Err(_) => {
                if retry_idx < retry_schedule.len() && Instant::now() >= retry_schedule[retry_idx] {
                    retry_idx += 1;
                    let _ = writer.send_text(&hello_json).await;
                } else {
                    break;
                }
            }
        }
    }

    let Some(ch) = challenge_opt else {
        pre_gather.abort();
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            "Máy phát chưa bật sẵn sàng nhận kết nối từ xa (hết thời gian chờ zk_challenge).".to_string(),
        ));
    };

    let h_pub: [u8; 32] = hex::decode(&ch.h_pub)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| (StatusCode::BAD_GATEWAY, "Khoá X25519 từ Host không hợp lệ".to_string()))?;
    let h_nonce: [u8; 16] = hex::decode(&ch.h_nonce)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| (StatusCode::BAD_GATEWAY, "Nonce từ Host không hợp lệ".to_string()))?;
    let rx_host_proof: [u8; 32] = hex::decode(&ch.host_proof)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| (StatusCode::BAD_GATEWAY, "Host proof không hợp lệ".to_string()))?;

    let shared = derive_x25519_shared(&c_priv, &h_pub)
        .ok_or_else(|| (StatusCode::BAD_GATEWAY, "Trao đổi khóa X25519 thất bại".to_string()))?;
    let zk = derive_zk_material(&shared, code, pin, &c_nonce, &h_nonce);

    // Step 3b: Verify Host key-confirmation BEFORE revealing any Client IP!
    if !ct_eq_32(&zk.host_proof, &rx_host_proof) {
        pre_gather.abort();
        let _ = writer.send_text(r#"{"type":"zk_auth_abort"}"#).await;
        let _ = writer.close().await;
        return Err((
            StatusCode::UNAUTHORIZED,
            if auth_mode == "ticket" {
                "Vé mời không hợp lệ hoặc đã được sử dụng / hết hạn.".to_string()
            } else {
                "Mã PIN không đúng hoặc bị từ chối.".to_string()
            },
        ));
    }

    let (sockets, udp_candidates) = pre_gather
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("UDP gather join failed: {e}")))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let enc_ice_hex = encrypt_ice_candidates(&zk.session_key, DIR_CLIENT_TO_HOST, &udp_candidates)
        .ok_or_else(|| (StatusCode::INTERNAL_SERVER_ERROR, "Không mã hóa được ICE".to_string()))?;
    let verify_msg = ZkVerifyIceMsg {
        kind: "zk_verify_ice".to_string(),
        client_proof: hex::encode(zk.client_proof),
        enc_ice_hex,
    };
    let verify_json = serde_json::to_string(&verify_msg).unwrap();
    writer
        .send_text(&verify_json)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("ZK verify send failed: {e}")))?;

    let mut host_cands_opt: Option<Vec<SocketAddr>> = None;
    let ice_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < ice_deadline {
        let rem = ice_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("zk_auth_failed") {
                        let _ = writer.close().await;
                        return Err((
                            StatusCode::UNAUTHORIZED,
                            if auth_mode == "ticket" {
                                "Vé mời không hợp lệ hoặc đã được sử dụng.".to_string()
                            } else {
                                "Mã PIN không đúng hoặc bị từ chối.".to_string()
                            },
                        ));
                    }
                }
                if let Ok(offer) = serde_json::from_str::<ZkIceOfferMsg>(&txt) {
                    if offer.kind == "zk_ice_offer" {
                        if let Some(cands) = decrypt_ice_candidates(
                            &zk.session_key,
                            DIR_HOST_TO_CLIENT,
                            &offer.enc_ice_hex,
                        ) {
                            host_cands_opt = Some(cands);
                            break;
                        }
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err((StatusCode::UNAUTHORIZED, "Mã PIN không đúng hoặc phiên đã bị ngắt.".to_string()));
            }
            Err(_) => break,
        }
    }

    let Some(host_cands) = host_cands_opt else {
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            "Hết thời gian chờ danh sách P2P đã mã hóa từ Host.".to_string(),
        ));
    };

    let punch_res = if allow_udp_punch && !host_cands.is_empty() {
        punch_dual_stack_candidates(
            sockets,
            &host_cands,
            &zk.punch_token,
            Duration::from_millis(3500),
            !local_only,
        )
        .await
        .ok()
    } else {
        None
    };

    let turn_cfg = state.turn_config.lock().unwrap().clone();
    let turn_allowed = turn_allowed_for_coord(local_only, &turn_cfg);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut active_transport = "p2p-udp".to_string();
    let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
    let (sock, mut peer_addr, rtt_ms) = if let Some(punch) = punch_res {
        let mut chosen_sock = punch.socket;
        let mut chosen_addr = punch.peer_addr;
        let mut chosen_rtt = punch.rtt_ms;

        if turn_allowed
            && turn_cfg.smart_probe_enabled
            && punch.rtt_ms >= SMART_PROBE_RTT_THRESHOLD_MS
        {
            let _ = writer.send_text(r#"{"type":"zk_probe_start"}"#).await;
            let mut turn_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
            let mut sent_turn_offer = false;
            if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                if let Ok(alloc) = TurnAllocation::allocate(
                    &creds.udp_urls,
                    &creds.username,
                    &creds.credential,
                    Duration::from_secs(3),
                )
                .await
                {
                    if let Some(enc_addr_hex) = encrypt_ice_candidates(
                        &zk.session_key,
                        DIR_CLIENT_TO_HOST,
                        &[alloc.relayed_addr],
                    ) {
                        let offer = ZkTurnOfferMsg {
                            kind: "zk_turn_offer".to_string(),
                            enc_addr_hex,
                        };
                        let _ = writer.send_text(&serde_json::to_string(&offer).unwrap()).await;
                        sent_turn_offer = true;
                        let mut host_relayed: Option<SocketAddr> = None;
                        let td = Instant::now() + Duration::from_secs(5);
                        while Instant::now() < td {
                            let rem = td.saturating_duration_since(Instant::now());
                            match tokio::time::timeout(rem, ws_in_rx.recv()).await {
                                Ok(Some(WsMsg::Ping(p))) => {
                                    let _ = writer.send_pong(&p).await;
                                }
                                Ok(Some(WsMsg::Text(txt))) => {
                                    if txt.contains("zk_probe_abort") {
                                        break;
                                    }
                                    if let Ok(tmsg) = serde_json::from_str::<ZkTurnOfferMsg>(&txt) {
                                        if tmsg.kind == "zk_turn_offer" {
                                            if let Some(addrs) = decrypt_ice_candidates(
                                                &zk.session_key,
                                                DIR_HOST_TO_CLIENT,
                                                &tmsg.enc_addr_hex,
                                            ) {
                                                host_relayed = addrs.into_iter().next();
                                                break;
                                            }
                                        }
                                    }
                                }
                                Ok(Some(_)) => {}
                                _ => break,
                            }
                        }
                        if let Some(pr) = host_relayed {
                            let tc = Arc::new(AtomicBool::new(false));
                            if let Some((ts, ta, _)) = bind_and_verify_turn_relay(
                                alloc,
                                pr,
                                &zk.punch_token,
                                Arc::clone(&tc),
                            )
                            .await
                            {
                                turn_opt = Some((ts, ta, tc));
                            }
                        }
                    }
                }
            }
            if !sent_turn_offer {
                let _ = writer.send_text(r#"{"type":"zk_probe_abort"}"#).await;
            }
            if let Some((turn_sock, turn_addr, turn_cancel)) = turn_opt {
                let (p2p_stats, turn_stats) = tokio::join!(
                    probe_udp_path(
                        &chosen_sock,
                        chosen_addr,
                        &zk.punch_token,
                        5,
                        Duration::from_millis(60),
                        Duration::from_millis(420),
                    ),
                    probe_udp_path(
                        &turn_sock,
                        turn_addr,
                        &zk.punch_token,
                        5,
                        Duration::from_millis(60),
                        Duration::from_millis(420),
                    ),
                );
                if should_prefer_turn(&p2p_stats, &turn_stats) {
                    active_transport = "turn-relay".to_string();
                    chosen_sock = turn_sock;
                    chosen_addr = turn_addr;
                    chosen_rtt = turn_stats.avg_rtt_ms;
                    active_turn_cancel = Some(turn_cancel);
                } else {
                    turn_cancel.store(true, Ordering::Release);
                    if p2p_stats.received > 0 {
                        chosen_rtt = p2p_stats.avg_rtt_ms.max(1);
                    }
                }
            }
        }
        (chosen_sock, chosen_addr, chosen_rtt)
    } else {
        let mut turn_connected: Option<(Arc<UdpSocket>, SocketAddr, u32)> = None;
        if turn_allowed {
            if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                if let Ok(alloc) = TurnAllocation::allocate(
                    &creds.udp_urls,
                    &creds.username,
                    &creds.credential,
                    Duration::from_secs(3),
                )
                .await
                {
                    if let Some(enc_addr_hex) = encrypt_ice_candidates(
                        &zk.session_key,
                        DIR_CLIENT_TO_HOST,
                        &[alloc.relayed_addr],
                    ) {
                        let offer = ZkTurnOfferMsg {
                            kind: "zk_turn_offer".to_string(),
                            enc_addr_hex,
                        };
                        let _ = writer.send_text(&serde_json::to_string(&offer).unwrap()).await;
                        let mut host_relayed: Option<SocketAddr> = None;
                        let td = Instant::now() + Duration::from_secs(6);
                        while Instant::now() < td {
                            let rem = td.saturating_duration_since(Instant::now());
                            match tokio::time::timeout(rem, ws_in_rx.recv()).await {
                                Ok(Some(WsMsg::Ping(p))) => {
                                    let _ = writer.send_pong(&p).await;
                                }
                                Ok(Some(WsMsg::Text(txt))) => {
                                    if let Ok(tmsg) = serde_json::from_str::<ZkTurnOfferMsg>(&txt) {
                                        if tmsg.kind == "zk_turn_offer" {
                                            if let Some(addrs) = decrypt_ice_candidates(
                                                &zk.session_key,
                                                DIR_HOST_TO_CLIENT,
                                                &tmsg.enc_addr_hex,
                                            ) {
                                                host_relayed = addrs.into_iter().next();
                                                break;
                                            }
                                        }
                                    }
                                }
                                Ok(Some(_)) => {}
                                _ => break,
                            }
                        }
                        if let Some(pr) = host_relayed {
                            turn_connected = bind_and_verify_turn_relay(
                                alloc,
                                pr,
                                &zk.punch_token,
                                Arc::clone(&cancel),
                            )
                            .await;
                        }
                    }
                }
            }
        }
        if let Some(tc) = turn_connected {
            active_transport = "turn-relay".to_string();
            tc
        } else {
            let fail = serde_json::json!({
                "type": "wan_p2p_failed",
                "error": turn_cfg.connection_failure_message()
            });
            let _ = writer.send_text(&fail.to_string()).await;
            let _ = writer.close().await;
            return Err((
                StatusCode::BAD_GATEWAY,
                turn_cfg.connection_failure_message().to_string(),
            ));
        }
    };
    let key = zk.session_key;

    let mut sid_raw = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut sid_raw);
    let session_id = hex::encode(sid_raw);

    let (from_remote_tx, _) = broadcast::channel::<RemoteWsMsg>(512);
    let (to_remote_tx, mut to_remote_rx) = mpsc::channel::<String>(64);

    let ready = WanReadyMsg {
        kind: "wan_ready".to_string(),
        transport: active_transport.clone(),
        rtt_ms,
    };
    if let Ok(txt) = serde_json::to_string(&ready) {
        let _ = writer.send_text(&txt).await;
    }
    // Wait briefly for host's wan_ready so host has exited punch_udp_candidates, then close Cloudflare WS!
    let ready_deadline = Instant::now() + Duration::from_millis(450);
    while Instant::now() < ready_deadline {
        let rem = ready_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(r) = serde_json::from_str::<WanReadyMsg>(&txt) {
                    if r.kind == "wan_ready" {
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let _ = writer.close().await;
    drop(ws_in_rx);

    let turn_bitrate_cap = if active_transport == "turn-relay" {
        Some(turn_cfg.effective_turn_bitrate_cap())
    } else {
        None
    };

    let from_tx = from_remote_tx.clone();
    let cancel_bg = Arc::clone(&cancel);
    tokio::spawn(async move {
        let mut reasm = UdpFrameReassembler::new();
        let mut abr = lantern_net::abr::AbrController::new(turn_bitrate_cap.unwrap_or(6_000));
        let mut ctrl_tx = lantern_net::ctrl_arq::CtrlArqSender::new();
        let mut ctrl_rx = lantern_net::ctrl_arq::CtrlArqReceiver::new();
        if rtt_ms > 0 {
            ctrl_tx.update_rtt(rtt_ms);
            ctrl_rx.update_rtt(rtt_ms);
        }
        let ping_base = Instant::now();
        let mut pending_ping: Option<(u64, Instant)> = None;
        let mut seq = 1u64;
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));
        let mut arq_tick = tokio::time::interval(Duration::from_millis(20));
        let mut ping_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(200),
            Duration::from_millis(200),
        );
        let mut abr_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_millis(500),
        );
        let mut last_rx = Instant::now();
        while !cancel_bg.load(Ordering::Acquire) {
            tokio::select! {
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let pkt = &buf[..n];
                    if n >= 25 && &pkt[..8] == b"LNTPUNCH" {
                        if pkt[8] == 0x01 {
                            let mut ack = pkt[..n.min(29)].to_vec();
                            ack[8] = 0x02;
                            let _ = sock.send_to(&ack, from).await;
                        }
                        continue;
                    }
                    if let Some(pt) = decrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, pkt) {
                        last_rx = Instant::now();
                        if peer_addr != from {
                            peer_addr = from;
                        }
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC {
                            match pt[2] {
                                PKT_MEDIA => {
                                    if let Some(frame_bytes) = reasm.push_media_chunk_wire(&pt) {
                                        let _ = from_tx.send(RemoteWsMsg::Binary(frame_bytes));
                                    }
                                }
                                PKT_FEC => {
                                    if let Some(frame_bytes) = reasm.push_fec_chunk_wire(&pt) {
                                        let _ = from_tx.send(RemoteWsMsg::Binary(frame_bytes));
                                    }
                                }
                                PKT_CTRL => {
                                    let cseq = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
                                    if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                        let (delivered, (cum_ack, sack_mask)) =
                                            ctrl_rx.on_packet(cseq, txt.to_string(), Instant::now());
                                        if cseq > 0 {
                                            let lp_ack = build_lp_packet(
                                                PKT_CTRL_ACK,
                                                0,
                                                cum_ack,
                                                0,
                                                1,
                                                0,
                                                0,
                                                sack_mask,
                                                &[],
                                            );
                                            if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp_ack) {
                                                seq += 1;
                                                let _ = sock.send_to(&enc, peer_addr).await;
                                            }
                                        }
                                        let mut bye = false;
                                        for item in delivered {
                                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&item) {
                                                match v.get("t").and_then(|x| x.as_str()) {
                                                    Some("bye") => {
                                                        bye = true;
                                                        break;
                                                    }
                                                    Some("pong") => {
                                                        if let Some(ts) = v.get("ts").and_then(|x| {
                                                            x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                                        }) {
                                                            if let Some((exp_ts, sent_at)) = pending_ping {
                                                                if ts == exp_ts {
                                                                    let now = Instant::now();
                                                                    let rtt_ms = sent_at.elapsed().as_millis() as u32;
                                                                    abr.on_rtt_sample(rtt_ms, now);
                                                                    ctrl_tx.update_rtt(rtt_ms);
                                                                    ctrl_rx.update_rtt(rtt_ms);
                                                                    pending_ping = None;
                                                                }
                                                            }
                                                        }
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            let _ = from_tx.send(RemoteWsMsg::Text(item));
                                        }
                                        if bye {
                                            break;
                                        }
                                    }
                                }
                                PKT_CTRL_ACK => {
                                    let cum_ack = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
                                    let sack_mask = u64::from_le_bytes(
                                        pt[14..22].try_into().unwrap_or([0u8; 8]),
                                    );
                                    ctrl_tx.on_ack(cum_ack, sack_mask);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                maybe_cmd = to_remote_rx.recv() => {
                    let Some(raw_txt) = maybe_cmd else { break; };
                    let txt = match turn_bitrate_cap {
                        Some(cap) => clamp_ctrl_json_bitrate(&raw_txt, cap),
                        None => raw_txt,
                    };
                    if txt.contains("\"start\"") {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            if v.get("t").and_then(|x| x.as_str()) == Some("start") {
                                if let Some(br) = v.get("bitrate").and_then(|x| x.as_u64()) {
                                    abr.set_user_cap(br as u32);
                                }
                            }
                        }
                    }
                    let cseq = if lantern_net::ctrl_arq::is_reliable_ctrl_json(&txt) {
                        ctrl_tx.enqueue(txt.clone(), Instant::now())
                    } else {
                        0
                    };
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, txt.as_bytes());
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
                _ = arq_tick.tick() => {
                    let now = Instant::now();
                    for (cseq, payload) in ctrl_tx.poll_retransmits(now) {
                        let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, payload.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                    for item in ctrl_rx.flush_stale_gap(now) {
                        let _ = from_tx.send(RemoteWsMsg::Text(item));
                    }
                }
                _ = ping_tick.tick() => {
                    if pending_ping.as_ref().map(|(_, t)| t.elapsed() >= Duration::from_millis(800)).unwrap_or(true) {
                        let now = Instant::now();
                        let ts = ping_base.elapsed().as_millis() as u64;
                        let ping_txt = format!(r#"{{"t":"ping","ts":{ts}}}"#);
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, ping_txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            if sock.send_to(&enc, peer_addr).await.is_ok() {
                                pending_ping = Some((ts, now));
                            }
                        }
                    }
                }
                _ = abr_tick.tick() => {
                    let now = Instant::now();
                    let dec = abr.on_interval(reasm.take_loss_snapshot(), now);
                    if let Some(kbps) = dec.new_bitrate_kbps {
                        let eff_kbps = lantern_net::abr::AbrController::video_kbps_for_fec(kbps, dec.fec_pct);
                        let abr_txt = format!(r#"{{"t":"abr","kbps":{eff_kbps}}}"#);
                        let cseq = ctrl_tx.enqueue(abr_txt.clone(), now);
                        let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, abr_txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                    if dec.request_idr {
                        let idr_txt = r#"{"t":"idr"}"#;
                        let cseq = ctrl_tx.enqueue(idr_txt.to_string(), now);
                        let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, idr_txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                    if let Some(fec_pct) = dec.new_fec_pct {
                        let fec_txt = format!(r#"{{"t":"fec","pct":{fec_pct}}}"#);
                        let cseq = ctrl_tx.enqueue(fec_txt.clone(), now);
                        let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, fec_txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                }
                _ = keepalive.tick() => {
                    if last_rx.elapsed() >= Duration::from_secs(12) {
                        break;
                    }
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
            }
        }
        cancel_bg.store(true, Ordering::Release);
        if let Some(tc) = active_turn_cancel {
            tc.store(true, Ordering::Release);
        }
        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, br#"{"t":"bye"}"#);
        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
            let _ = sock.send_to(&enc, peer_addr).await;
        }
    });

    let transport = active_transport;

    state.remote_sessions.lock().unwrap().insert(
        session_id.clone(),
        RemoteWanSession {
            transport: transport.clone(),
            rtt_ms,
            from_remote_tx,
            to_remote_tx,
            cancel,
        },
    );

    Ok(WanConnectResult {
        session_id,
        transport,
        rtt_ms,
    })
}

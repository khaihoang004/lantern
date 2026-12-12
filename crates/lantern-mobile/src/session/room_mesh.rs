use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lantern_net::punch::{punch_dual_stack_candidates, DualPunchSuccess, PunchSockets};
use lantern_net::turn::{
    probe_udp_path, should_prefer_turn, TurnAllocation, TurnConfig, SMART_PROBE_RTT_THRESHOLD_MS,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{
    build_ws_base, emit_err, fetch_turn_credentials, map_ws_err, pct_encode, peer_id_tag,
    spawn_ws_reader_chan, OutboundMediaFrame, SessionCallback,
};
use crate::net_io::{connect_ws, WsMsg};
use crate::p2p_proto::{
    bind_and_verify_turn_relay, build_lp_packet, derive_room_p2p_key, gather_udp_candidates,
    is_local_coord, UdpCipher, UdpFrameReassembler, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT,
    LP_HEADER_LEN, LP_MAGIC, MAX_UDP_CHUNK_PAYLOAD,
    PKT_CTRL, PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};


#[derive(Serialize, Deserialize)]
struct RoomP2pTurn {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    relayed_addr: String,
}



#[derive(Serialize, Deserialize)]
struct RoomP2pHello {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pOffer {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pReady {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    transport: String,
    rtt_ms: u32,
}

fn extract_room_member_id(m: &Value) -> Option<&str> {
    m.get("id")
        .or_else(|| m.get("member_id"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
}

#[derive(Default)]
struct MobileSignalSlot {
    buffered: VecDeque<String>,
    tx: Option<mpsc::UnboundedSender<String>>,
}

type MobilePendingOffers = Arc<Mutex<HashMap<String, (String, oneshot::Sender<RoomP2pOffer>)>>>;
type MobileSignalMap = Arc<Mutex<HashMap<(String, String), MobileSignalSlot>>>;
type MobileMeshPeersMap = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

fn push_mobile_signal(map: &MobileSignalMap, peer_id: String, tok: String, val: String) {
    let mut guard = map.lock().unwrap();
    let slot = guard.entry((peer_id, tok)).or_default();
    if let Some(ref tx) = slot.tx {
        if tx.send(val.clone()).is_ok() {
            return;
        }
        slot.tx = None;
    }
    if slot.buffered.len() < 16 {
        slot.buffered.push_back(val);
    }
}

fn subscribe_mobile_signal(
    map: &MobileSignalMap,
    peer_id: &str,
    tok: &str,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut guard = map.lock().unwrap();
    let slot = guard
        .entry((peer_id.to_string(), tok.to_string()))
        .or_default();
    while let Some(v) = slot.buffered.pop_front() {
        let _ = tx.send(v);
    }
    slot.tx = Some(tx);
    rx
}

#[allow(clippy::too_many_arguments)]
fn spawn_mobile_room_mesh_peer(
    coord_url: String,
    room_code: String,
    peer_id: String,
    incoming_hello: Option<RoomP2pHello>,
    public_stun: bool,
    req_w: u32,
    req_h: u32,
    req_fps: u32,
    req_bitrate: u32,
    turn_cfg: TurnConfig,
    to_peer_tx: mpsc::Sender<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    pending_offers: &MobilePendingOffers,
    turn_signals: &MobileSignalMap,
    ready_signals: &MobileSignalMap,
    mesh_peers: &MobileMeshPeersMap,
    mesh_rtts: Arc<Mutex<HashMap<String, u32>>>,
    active_presenter: Arc<Mutex<Option<String>>>,
    session_cancel: Arc<AtomicBool>,
    cb: Arc<dyn SessionCallback>,
) {
    let is_initiator = incoming_hello.is_none();
    let peer_cancel = Arc::new(AtomicBool::new(false));
    {
        let mut peers = mesh_peers.lock().unwrap();
        if let Some(prev) = peers.remove(&peer_id) {
            prev.store(true, Ordering::Release);
        }
        if peers.len() >= 12 {
            return;
        }
        peers.insert(peer_id.clone(), Arc::clone(&peer_cancel));
    }

    let peer_cancel_bg = Arc::clone(&peer_cancel);
    let local_only = is_local_coord(&coord_url);
    let pending_owned = Arc::clone(pending_offers);
    let turn_sigs_owned = Arc::clone(turn_signals);
    let ready_sigs_owned = Arc::clone(ready_signals);
    let peers_map = Arc::clone(mesh_peers);

    tokio::spawn(async move {
        let cleanup_peer = |tok_opt: Option<&str>, tc_opt: Option<Arc<AtomicBool>>| {
            if let Some(tc) = tc_opt {
                tc.store(true, Ordering::Release);
            }
            if let Some(tok) = tok_opt {
                let k = (peer_id.clone(), tok.to_string());
                turn_sigs_owned.lock().unwrap().remove(&k);
                ready_sigs_owned.lock().unwrap().remove(&k);
            }
            let mut peers = peers_map.lock().unwrap();
            if peers.get(&peer_id).is_some_and(|c| Arc::ptr_eq(c, &peer_cancel_bg)) {
                peers.remove(&peer_id);
            }
        };

        if mesh_rtts.lock().unwrap().is_empty() {
            cb.on_event_json(
                &serde_json::json!({
                    "type": "room_media_transport",
                    "transport": "p2p-connecting",
                    "peer_id": peer_id,
                })
                .to_string(),
            );
        }

        let mut connected: Option<(Arc<UdpSocket>, String, u32, SocketAddr)> = None;
        let mut used_turn = false;
        let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
        let mut turn_token_hex: Option<String> = None;
        let mut last_err = "Không kết nối được P2P UDP trực tiếp trong phòng (NAT/tường lửa chặn).".to_string();

        if let Some(hello) = incoming_hello {
            let Ok(tb) = hex::decode(&hello.session_token_hex) else {
                cleanup_peer(None, None);
                return;
            };
            if tb.len() != 16 {
                cleanup_peer(None, None);
                return;
            }
            let mut tok = [0u8; 16];
            tok.copy_from_slice(&tb);
            let sockets = match PunchSockets::bind(local_only).await {
                Ok(s) => s,
                Err(e) => {
                    last_err = format!("Không mở được UDP P2P: {e}");
                    if mesh_rtts.lock().unwrap().is_empty() {
                        cb.on_event_json(
                            &serde_json::json!({
                                "type": "room_media_transport",
                                "transport": "p2p-failed",
                                "error": last_err,
                            })
                            .to_string(),
                        );
                    }
                    cleanup_peer(None, None);
                    return;
                }
            };
            let cands = if hello.udp_candidates.is_empty() {
                Vec::new()
            } else {
                gather_udp_candidates(&sockets, local_only, public_stun).await
            };
            let offer = RoomP2pOffer {
                kind: "room_mesh_offer".to_string(),
                target_id: peer_id.clone(),
                from_id: None,
                session_token_hex: hello.session_token_hex.clone(),
                udp_candidates: cands,
            };
            if let Ok(txt) = serde_json::to_string(&offer) {
                let _ = to_peer_tx.send(txt).await;
            }
            if !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
                if let Ok(DualPunchSuccess { socket, peer_addr, rtt_ms }) = punch_dual_stack_candidates(
                    sockets,
                    &hello.udp_candidates,
                    &tok,
                    Duration::from_millis(3500),
                    !local_only,
                )
                .await
                {
                    connected = Some((socket, hello.session_token_hex, rtt_ms, peer_addr));
                } else {
                    turn_token_hex = Some(hello.session_token_hex);
                }
            }
        } else {
            let sockets = match PunchSockets::bind(local_only).await {
                Ok(s) => Some(s),
                Err(e) => {
                    last_err = format!("Không mở được UDP P2P: {e}");
                    None
                }
            };
            if let Some(sockets) = sockets {
                let udp_candidates = gather_udp_candidates(&sockets, local_only, public_stun).await;
                let mut token = [0u8; 16];
                rand::thread_rng().fill_bytes(&mut token);
                let token_hex = hex::encode(token);

                let (offer_tx, offer_rx) = oneshot::channel::<RoomP2pOffer>();
                pending_owned
                    .lock()
                    .unwrap()
                    .insert(peer_id.clone(), (token_hex.clone(), offer_tx));

                let hello = RoomP2pHello {
                    kind: "room_mesh_hello".to_string(),
                    target_id: peer_id.clone(),
                    from_id: None,
                    session_token_hex: token_hex.clone(),
                    udp_candidates,
                };
                if to_peer_tx
                    .send(serde_json::to_string(&hello).unwrap())
                    .await
                    .is_err()
                {
                    pending_owned.lock().unwrap().remove(&peer_id);
                    cleanup_peer(Some(&token_hex), None);
                    return;
                }

                match tokio::time::timeout(Duration::from_secs(7), offer_rx).await {
                    Ok(Ok(offer)) => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        if peer_cancel_bg.load(Ordering::Acquire) || session_cancel.load(Ordering::Acquire) {
                            cleanup_peer(Some(&token_hex), None);
                            return;
                        }
                        if let Ok(DualPunchSuccess { socket, peer_addr, rtt_ms }) = punch_dual_stack_candidates(
                            sockets,
                            &offer.udp_candidates,
                            &token,
                            Duration::from_millis(3500),
                            !local_only,
                        )
                        .await
                        {
                            connected = Some((socket, token_hex, rtt_ms, peer_addr));
                        } else {
                            turn_token_hex = Some(token_hex);
                        }
                    }
                    _ => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        last_err = "Hết thời gian chờ ứng viên P2P từ thành viên trong phòng.".to_string();
                    }
                }
            }
        }

        if connected.is_none()
            && !local_only
            && turn_cfg.relay_enabled()
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Some(tok_hex) = turn_token_hex.take() {
                if let Ok(tb) = hex::decode(&tok_hex) {
                    if tb.len() == 16 {
                        let mut tok = [0u8; 16];
                        tok.copy_from_slice(&tb);
                        if turn_cfg.relay_enabled() && mesh_rtts.lock().unwrap().is_empty() {
                            cb.on_event_json(
                                &serde_json::json!({
                                    "type": "room_media_transport",
                                    "transport": "turn-connecting",
                                    "peer_id": peer_id,
                                })
                                .to_string(),
                            );
                        }
                        let mut turn_rx = subscribe_mobile_signal(&turn_sigs_owned, &peer_id, &tok_hex);
                        if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                            if let Ok(alloc) = TurnAllocation::allocate(
                                &creds.udp_urls,
                                &creds.username,
                                &creds.credential,
                                Duration::from_secs(3),
                            )
                            .await
                            {
                                let turn_msg = RoomP2pTurn {
                                    kind: "room_mesh_turn".to_string(),
                                    target_id: peer_id.clone(),
                                    from_id: None,
                                    session_token_hex: tok_hex.clone(),
                                    relayed_addr: alloc.relayed_addr.to_string(),
                                };
                                let _ = to_peer_tx.send(serde_json::to_string(&turn_msg).unwrap()).await;
                                let mut peer_relayed: Option<SocketAddr> = None;
                                let td = Instant::now() + Duration::from_secs(6);
                                while Instant::now() < td && !peer_cancel_bg.load(Ordering::Acquire) {
                                    let rem = td.saturating_duration_since(Instant::now());
                                    match tokio::time::timeout(rem, turn_rx.recv()).await {
                                        Ok(Some(msg)) => {
                                            if let Ok(addr) = msg.parse::<SocketAddr>() {
                                                peer_relayed = Some(addr);
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                if let Some(pr) = peer_relayed {
                                    let tc = Arc::new(AtomicBool::new(false));
                                    if let Some((sock, bridge_addr, rtt_ms)) = bind_and_verify_turn_relay(
                                        alloc,
                                        pr,
                                        &tok,
                                        Arc::clone(&tc),
                                    )
                                    .await
                                    {
                                        connected = Some((sock, tok_hex.clone(), rtt_ms, bridge_addr));
                                        used_turn = true;
                                        active_turn_cancel = Some(tc);
                                    } else {
                                        last_err = "Kết nối TURN Relay thất bại.".to_string();
                                    }
                                } else {
                                    last_err = "Không nhận được địa chỉ TURN Relay từ thành viên.".to_string();
                                }
                            } else {
                                last_err = "Không khởi tạo được UDP relay qua TURN của bạn.".to_string();
                            }
                        } else {
                            last_err = turn_cfg.connection_failure_message().to_string();
                        }
                        if connected.is_none() {
                            cleanup_peer(Some(&tok_hex), active_turn_cancel.take());
                            if mesh_rtts.lock().unwrap().is_empty() {
                                cb.on_event_json(
                                    &serde_json::json!({
                                        "type": "room_media_transport",
                                        "transport": "p2p-failed",
                                        "error": last_err,
                                    })
                                    .to_string(),
                                );
                            }
                            return;
                        }
                    }
                }
            }
        }

        let Some((mut sock, token_hex, mut rtt_ms, mut peer_addr)) = connected else {
            if mesh_rtts.lock().unwrap().is_empty() {
                cb.on_event_json(
                    &serde_json::json!({
                        "type": "room_media_transport",
                        "transport": "p2p-failed",
                        "error": last_err,
                    })
                    .to_string(),
                );
            }
            cleanup_peer(None, active_turn_cancel.take());
            return;
        };

        if !used_turn
            && !local_only
            && turn_cfg.relay_enabled()
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Ok(tb) = hex::decode(&token_hex) {
                if tb.len() == 16 {
                    let mut tok = [0u8; 16];
                    tok.copy_from_slice(&tb);
                    let mut turn_rx = subscribe_mobile_signal(&turn_sigs_owned, &peer_id, &token_hex);
                    let mut ready_rx = subscribe_mobile_signal(&ready_sigs_owned, &peer_id, &token_hex);

                    let should_probe = if is_initiator {
                        if turn_cfg.relay_enabled()
                            && turn_cfg.smart_probe_enabled
                            && rtt_ms >= SMART_PROBE_RTT_THRESHOLD_MS
                        {
                            let start_msg = RoomP2pTurn {
                                kind: "room_mesh_turn".to_string(),
                                target_id: peer_id.clone(),
                                from_id: None,
                                session_token_hex: token_hex.clone(),
                                relayed_addr: "probe_start".to_string(),
                            };
                            let _ = to_peer_tx.send(serde_json::to_string(&start_msg).unwrap()).await;
                            true
                        } else {
                            false
                        }
                    } else {
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
                        let mut got_start = false;
                        while tokio::time::Instant::now() < deadline {
                            tokio::select! {
                                m = turn_rx.recv() => {
                                    if matches!(m.as_deref(), Some("probe_start")) {
                                        got_start = true;
                                        break;
                                    } else if m.is_none() {
                                        break;
                                    }
                                }
                                _ = ready_rx.recv() => break,
                                _ = tokio::time::sleep_until(deadline) => break,
                            }
                        }
                        got_start
                    };

                    if should_probe {
                        let mut turn_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
                        if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                            if let Ok(alloc) = TurnAllocation::allocate(
                                &creds.udp_urls,
                                &creds.username,
                                &creds.credential,
                                Duration::from_secs(3),
                            )
                            .await
                            {
                                let turn_msg = RoomP2pTurn {
                                    kind: "room_mesh_turn".to_string(),
                                    target_id: peer_id.clone(),
                                    from_id: None,
                                    session_token_hex: token_hex.clone(),
                                    relayed_addr: alloc.relayed_addr.to_string(),
                                };
                                let _ = to_peer_tx.send(serde_json::to_string(&turn_msg).unwrap()).await;
                                let mut peer_relayed: Option<SocketAddr> = None;
                                let td = Instant::now() + Duration::from_secs(5);
                                while Instant::now() < td && !peer_cancel_bg.load(Ordering::Acquire) {
                                    let rem = td.saturating_duration_since(Instant::now());
                                    match tokio::time::timeout(rem, turn_rx.recv()).await {
                                        Ok(Some(msg)) => {
                                            if msg == "probe_abort" {
                                                break;
                                            }
                                            if let Ok(addr) = msg.parse::<SocketAddr>() {
                                                peer_relayed = Some(addr);
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                if let Some(pr) = peer_relayed {
                                    let tc = Arc::new(AtomicBool::new(false));
                                    if let Some((ts, ta, _)) = bind_and_verify_turn_relay(
                                        alloc,
                                        pr,
                                        &tok,
                                        Arc::clone(&tc),
                                    )
                                    .await
                                    {
                                        turn_opt = Some((ts, ta, tc));
                                    }
                                }
                            }
                        } else {
                            let abort_msg = RoomP2pTurn {
                                kind: "room_mesh_turn".to_string(),
                                target_id: peer_id.clone(),
                                from_id: None,
                                session_token_hex: token_hex.clone(),
                                relayed_addr: "probe_abort".to_string(),
                            };
                            let _ = to_peer_tx.send(serde_json::to_string(&abort_msg).unwrap()).await;
                        }

                        if let Some((turn_sock, turn_addr, turn_cancel)) = turn_opt {
                            let (p2p_stats, turn_stats) = tokio::join!(
                                probe_udp_path(
                                    &sock,
                                    peer_addr,
                                    &tok,
                                    5,
                                    Duration::from_millis(60),
                                    Duration::from_millis(420),
                                ),
                                probe_udp_path(
                                    &turn_sock,
                                    turn_addr,
                                    &tok,
                                    5,
                                    Duration::from_millis(60),
                                    Duration::from_millis(420),
                                ),
                            );
                            let switch_to_turn = if is_initiator {
                                should_prefer_turn(&p2p_stats, &turn_stats)
                            } else {
                                matches!(
                                    tokio::time::timeout(Duration::from_secs(3), ready_rx.recv()).await,
                                    Ok(Some(ref chosen)) if chosen == "turn-relay"
                                )
                            };
                            if switch_to_turn {
                                sock = turn_sock;
                                peer_addr = turn_addr;
                                rtt_ms = if turn_stats.received > 0 {
                                    turn_stats.avg_rtt_ms
                                } else {
                                    rtt_ms
                                };
                                used_turn = true;
                                active_turn_cancel = Some(turn_cancel);
                            } else {
                                turn_cancel.store(true, Ordering::Release);
                                if p2p_stats.received > 0 {
                                    rtt_ms = p2p_stats.avg_rtt_ms.max(1);
                                }
                            }
                        }
                    }
                }
            }
        }

        if peer_cancel_bg.load(Ordering::Acquire) || session_cancel.load(Ordering::Acquire) {
            cleanup_peer(Some(&token_hex), active_turn_cancel.take());
            return;
        }

        let tr_name = if used_turn { "turn-relay" } else { "p2p-udp" };
        let key = derive_room_p2p_key(&format!("mesh:{room_code}"), &token_hex);
        mesh_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);

        let ready = RoomP2pReady {
            kind: "room_mesh_ready".to_string(),
            target_id: peer_id.clone(),
            from_id: None,
            session_token_hex: token_hex.clone(),
            transport: tr_name.to_string(),
            rtt_ms,
        };
        let _ = to_peer_tx.send(serde_json::to_string(&ready).unwrap()).await;
        cb.on_event_json(
            &serde_json::json!({
                "type": "room_media_transport",
                "transport": tr_name,
                "rtt_ms": rtt_ms,
                "peer_id": peer_id,
            })
            .to_string(),
        );

        let eff_bitrate = if used_turn {
            req_bitrate.min(turn_cfg.effective_turn_bitrate_cap())
        } else {
            req_bitrate
        }
        .clamp(500, 50_000);

        let is_active_pres = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
        if is_active_pres {
            let _ = to_peer_tx
                .send(
                    serde_json::json!({
                        "t": "start",
                        "w": req_w.clamp(320, 3840),
                        "h": req_h.clamp(240, 2160),
                        "fps": req_fps.clamp(15, 120),
                        "bitrate": eff_bitrate,
                        "codec": 0
                    })
                    .to_string(),
                )
                .await;
            let _ = to_peer_tx.send(r#"{"t":"idr"}"#.to_string()).await;
        }

        let (send_dir, recv_dir) = if is_initiator {
            (DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT)
        } else {
            (DIR_HOST_TO_CLIENT, DIR_CLIENT_TO_HOST)
        };
        let Some(cipher) = UdpCipher::new(&key) else {
            cleanup_peer(Some(&token_hex), active_turn_cancel);
            return;
        };
        let mut reasm = UdpFrameReassembler::new();
        let mut abr = lantern_net::abr::AbrController::new(eff_bitrate);
        let mut was_pres = is_active_pres;
        let ping_base = Instant::now();
        let mut pending_ping: Option<(u64, Instant)> = None;
        let mut peer_fec_pct = 0u8;
        let mut out_rx = local_media_tx.subscribe();
        let mut out_frame_ids = [1u32; 8];
        let mut seq = 1u64;
        let mut last_rx = Instant::now();
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(3));
        let mut abr_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_millis(500),
        );
        while !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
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
                    if let Some(pt) = cipher.decrypt(recv_dir, pkt) {
                        last_rx = Instant::now();
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && pt[2] == PKT_CTRL {
                            if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                if let Ok(v) = serde_json::from_str::<Value>(txt) {
                                    match v.get("t").and_then(|x| x.as_str()) {
                                        Some("ping") => {
                                            if let Some(ts) = v.get("ts").and_then(|x| {
                                                x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                            }) {
                                                let pong = format!(r#"{{"t":"pong","ts":{ts}}}"#);
                                                let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, pong.as_bytes());
                                                if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                                    seq += 1;
                                                    let _ = sock.send_to(&enc, peer_addr).await;
                                                }
                                            }
                                        }
                                        Some("pong") => {
                                            if let Some(ts) = v.get("ts").and_then(|x| {
                                                x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                            }) {
                                                if let Some((exp_ts, sent_at)) = pending_ping {
                                                    if ts == exp_ts {
                                                        let rtt_ms = sent_at.elapsed().as_millis() as u32;
                                                        abr.on_rtt_sample(rtt_ms, Instant::now());
                                                        mesh_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);
                                                        pending_ping = None;
                                                    }
                                                }
                                            }
                                        }
                                        Some("fec") => {
                                            if let Some(pct) = v.get("pct").and_then(|x| x.as_u64()) {
                                                peer_fec_pct = pct.min(35) as u8;
                                            }
                                        }
                                        Some("abr") | Some("idr") => {
                                            // Forward P2P ABR/IDR directly to Kotlin capturers for immediate reaction.
                                            cb.on_event_json(txt);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        } else if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && (pt[2] == PKT_MEDIA || pt[2] == PKT_FEC) {
                            let frame_opt = if pt[2] == PKT_MEDIA {
                                reasm.push_media_chunk(&pt)
                            } else {
                                reasm.push_fec_chunk(&pt)
                            };
                            if let Some(frame) = frame_opt {
                                let peer_tag = peer_id_tag(&peer_id);
                                if frame.kind == 1 || frame.kind == 2 {
                                    let pres_match = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
                                    if pres_match {
                                        cb.on_media_frame(
                                            peer_tag,
                                            frame.kind,
                                            frame.flags,
                                            frame.codec,
                                            frame.ts_us,
                                            &frame.payload,
                                        );
                                    }
                                } else if frame.kind == 3 || frame.kind == 4 {
                                    cb.on_media_frame(
                                        peer_tag,
                                        frame.kind,
                                        frame.flags,
                                        frame.codec,
                                        frame.ts_us,
                                        &frame.payload,
                                    );
                                }
                            }
                        }
                    }
                }
                out_res = out_rx.recv() => match out_res {
                    Ok(frame) => {
                        let slot = (frame.kind as usize).min(out_frame_ids.len() - 1);
                        let fid = out_frame_ids[slot];
                        out_frame_ids[slot] = out_frame_ids[slot].wrapping_add(1).max(1);
                        let chunks: Vec<&[u8]> = frame.data.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
                        let total = chunks.len().max(1) as u16;
                        let timed_pace = frame.kind == 1 && (used_turn || chunks.len() > 16);
                        let yield_pace = frame.kind == 1 && !timed_pace && chunks.len() > 8;
                        for (idx, chunk) in chunks.iter().enumerate() {
                            let lp = build_lp_packet(
                                PKT_MEDIA,
                                frame.flags,
                                fid,
                                idx as u16,
                                total,
                                frame.kind,
                                frame.codec,
                                frame.ts_us,
                                chunk,
                            );
                            if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                            if idx + 1 < chunks.len() {
                                if timed_pace && (idx % 6) == 5 {
                                    tokio::time::sleep(Duration::from_micros(450)).await;
                                } else if yield_pace && (idx & 7) == 7 {
                                    tokio::task::yield_now().await;
                                }
                            }
                        }
                        if peer_fec_pct > 0 && frame.kind == 1 {
                            let m = lantern_net::fec::parity_count_for_frame(
                                chunks.len(),
                                peer_fec_pct,
                                (frame.flags & 1) != 0,
                                false,
                            );
                            if m > 0 {
                                let shard_len = chunks.iter().map(|c| c.len()).max().unwrap_or(0);
                                let parities = lantern_net::fec::rs_encode_parity(&chunks, shard_len, m);
                                let orig_len_le = (frame.data.len() as u32).to_le_bytes();
                                let parity_len = parities.len();
                                for (p_idx, parity) in parities.into_iter().enumerate() {
                                    let mut fec_pl = Vec::with_capacity(
                                        lantern_net::fec::FEC_SUBHDR_LEN + parity.len(),
                                    );
                                    fec_pl.push(m as u8);
                                    fec_pl.push(0);
                                    fec_pl.extend_from_slice(&orig_len_le);
                                    fec_pl.extend_from_slice(&parity);
                                    let lp = build_lp_packet(
                                        PKT_FEC,
                                        frame.flags,
                                        fid,
                                        p_idx as u16,
                                        total,
                                        frame.kind,
                                        frame.codec,
                                        frame.ts_us,
                                        &fec_pl,
                                    );
                                    if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                        seq += 1;
                                        let _ = sock.send_to(&enc, peer_addr).await;
                                    }
                                    if used_turn && parity_len > 4 && (p_idx & 3) == 3 && p_idx + 1 < parity_len {
                                        tokio::time::sleep(Duration::from_micros(450)).await;
                                    }
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = abr_tick.tick() => {
                    let snap = reasm.take_loss_snapshot();
                    let is_pres_now = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
                    if is_pres_now {
                        if !was_pres && used_turn {
                            let abr_txt = format!(r#"{{"t":"abr","kbps":{eff_bitrate}}}"#);
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, abr_txt.as_bytes());
                            if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                        let now = Instant::now();
                        let ts = ping_base.elapsed().as_millis() as u64;
                        let ping_txt = format!(r#"{{"t":"ping","ts":{ts}}}"#);
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, ping_txt.as_bytes());
                        if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                            seq += 1;
                            if sock.send_to(&enc, peer_addr).await.is_ok() {
                                pending_ping = Some((ts, now));
                            }
                        }
                        let dec = abr.on_interval(snap, now);
                        if let Some(kbps) = dec.new_bitrate_kbps {
                            let capped = if used_turn { kbps.min(eff_bitrate) } else { kbps };
                            let eff = lantern_net::abr::AbrController::video_kbps_for_fec(capped, dec.fec_pct);
                            let abr_txt = format!(r#"{{"t":"abr","kbps":{eff}}}"#);
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, abr_txt.as_bytes());
                            if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                        if dec.request_idr {
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, br#"{"t":"idr"}"#);
                            if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                        if let Some(fec_pct) = dec.new_fec_pct {
                            let fec_txt = format!(r#"{{"t":"fec","pct":{fec_pct}}}"#);
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, fec_txt.as_bytes());
                            if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                    }
                    was_pres = is_pres_now;
                }
                _ = keepalive.tick() => {
                    if last_rx.elapsed() >= Duration::from_secs(25) {
                        break;
                    }
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    if let Some(enc) = cipher.encrypt(send_dir, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
            }
        }

        mesh_rtts.lock().unwrap().remove(&peer_id);
        cleanup_peer(Some(&token_hex), active_turn_cancel);
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_room_client(
    coord_url: &str,
    room_code: &str,
    pin: &str,
    owner_secret: Option<&str>,
    display_name: &str,
    public_stun: bool,
    req_w: u32,
    req_h: u32,
    req_fps: u32,
    req_bitrate: u32,
    turn_cfg: TurnConfig,
    cancel: Arc<AtomicBool>,
    to_peer_tx: mpsc::Sender<String>,
    mut to_peer_rx: mpsc::Receiver<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    cb: Arc<dyn SessionCallback>,
) {
    let name = if display_name.trim().is_empty() {
        "Android"
    } else {
        display_name.trim()
    };
    let mut q = vec![format!("name={}", pct_encode(name))];
    if !pin.trim().is_empty() {
        q.push(format!("pin={}", pct_encode(pin.trim())));
    }
    if let Some(sec) = owner_secret {
        if !sec.is_empty() {
            q.push(format!("owner_secret={}", pct_encode(sec)));
        }
    }
    let ws_url = format!(
        "{}/v1/rooms/{room_code}/ws?{}",
        build_ws_base(coord_url),
        q.join("&")
    );
    let (reader, mut writer) = match connect_ws(&ws_url, Duration::from_secs(6)).await {
        Ok(c) => c,
        Err(e) => {
            emit_err(&*cb, &map_ws_err(&e));
            return;
        }
    };
    let mut ws_in_rx = spawn_ws_reader_chan(reader);

    let mut my_id: Option<String> = None;
    let mut approved = true;
    let mut started_presenter: Option<String> = None;
    let active_presenter: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mesh_peers: MobileMeshPeersMap = Arc::new(Mutex::new(HashMap::new()));
    let mesh_rtts: Arc<Mutex<HashMap<String, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let pending_mesh_offers: MobilePendingOffers = Arc::new(Mutex::new(HashMap::new()));
    let mesh_turn_signals: MobileSignalMap = Arc::new(Mutex::new(HashMap::new()));
    let mesh_ready_signals: MobileSignalMap = Arc::new(Mutex::new(HashMap::new()));
    let mut ping_iv = tokio::time::interval(Duration::from_secs(20));

    while !cancel.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            maybe_out = to_peer_rx.recv() => {
                let Some(txt) = maybe_out else { break; };
                if writer.send_text(&txt).await.is_err() {
                    break;
                }
            }
            ws_evt = ws_in_rx.recv() => match ws_evt {
                Some(WsMsg::Ping(p)) => {
                    let _ = writer.send_pong(&p).await;
                }
                Some(WsMsg::Binary(_)) => {}
                Some(WsMsg::Text(txt)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        let tp = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        if tp == "room_mesh_hello" {
                            if approved {
                                if let Ok(hello) = serde_json::from_value::<RoomP2pHello>(v) {
                                    if let Some(peer_id) = hello.from_id.clone() {
                                        spawn_mobile_room_mesh_peer(
                                            coord_url.to_string(),
                                            room_code.to_string(),
                                            peer_id,
                                            Some(hello),
                                            public_stun,
                                            req_w,
                                            req_h,
                                            req_fps,
                                            req_bitrate,
                                            turn_cfg.clone(),
                                            to_peer_tx.clone(),
                                            local_media_tx.clone(),
                                            &pending_mesh_offers,
                                            &mesh_turn_signals,
                                            &mesh_ready_signals,
                                            &mesh_peers,
                                            Arc::clone(&mesh_rtts),
                                            Arc::clone(&active_presenter),
                                            Arc::clone(&cancel),
                                            Arc::clone(&cb),
                                        );
                                    }
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_offer" {
                            if let Ok(offer) = serde_json::from_value::<RoomP2pOffer>(v) {
                                if let Some(peer_id) = offer.from_id.clone() {
                                    let mut g = pending_mesh_offers.lock().unwrap();
                                    if let Some((expected, tx)) = g.remove(&peer_id) {
                                        if expected == offer.session_token_hex {
                                            let _ = tx.send(offer);
                                        } else {
                                            g.insert(peer_id, (expected, tx));
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_turn" {
                            if let Ok(tmsg) = serde_json::from_value::<RoomP2pTurn>(v) {
                                if let Some(peer_id) = tmsg.from_id {
                                    push_mobile_signal(
                                        &mesh_turn_signals,
                                        peer_id,
                                        tmsg.session_token_hex,
                                        tmsg.relayed_addr,
                                    );
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_ready" {
                            if let Ok(r) = serde_json::from_value::<RoomP2pReady>(v) {
                                if let Some(peer_id) = r.from_id {
                                    push_mobile_signal(
                                        &mesh_ready_signals,
                                        peer_id,
                                        r.session_token_hex,
                                        r.transport,
                                    );
                                }
                            }
                            continue;
                        }
                        if tp == "room_closed" {
                            cb.on_event_json(&txt);
                            break;
                        }
                        if matches!(
                            tp,
                            "room_p2p_hello"
                                | "room_p2p_offer"
                                | "room_p2p_ready"
                                | "room_p2p_failed"
                                | "room_mesh_failed"
                        ) {
                            continue;
                        }
                        if matches!(tp, "room_welcome" | "room_state" | "room_approved") {
                            if tp == "room_welcome" {
                                my_id = v.get("member_id").and_then(|x| x.as_str()).map(str::to_string);
                                approved = v.get("approved").and_then(|x| x.as_bool()).unwrap_or(true);
                            } else if tp == "room_approved" {
                                approved = true;
                            }
                            let room_obj = v.get("room").unwrap_or(&v);
                            let presenter = room_obj.get("active_presenter_id").and_then(|x| x.as_str());
                            *active_presenter.lock().unwrap() = presenter.map(str::to_string);

                            if approved {
                                if let (Some(mid), Some(arr)) = (
                                    my_id.as_deref(),
                                    room_obj.get("members").and_then(|x| x.as_array()),
                                ) {
                                    let active_approved: HashSet<String> = arr
                                        .iter()
                                        .filter(|m| m.get("approved").and_then(|x| x.as_bool()).unwrap_or(true))
                                        .filter_map(extract_room_member_id)
                                        .map(str::to_string)
                                        .collect();
                                    {
                                        let mut mp = mesh_peers.lock().unwrap();
                                        let mut rtts = mesh_rtts.lock().unwrap();
                                        mp.retain(|pid, p_cancel| {
                                            let keep = active_approved.contains(pid);
                                            if !keep {
                                                p_cancel.store(true, Ordering::Release);
                                                rtts.remove(pid);
                                            }
                                            keep
                                        });
                                    }
                                    for pid in &active_approved {
                                        if pid != mid && mid < pid.as_str() {
                                            let need_spawn = {
                                                let mp = mesh_peers.lock().unwrap();
                                                mp.get(pid).map(|c| c.load(Ordering::Acquire)).unwrap_or(true)
                                            };
                                            if need_spawn {
                                                spawn_mobile_room_mesh_peer(
                                                    coord_url.to_string(),
                                                    room_code.to_string(),
                                                    pid.clone(),
                                                    None,
                                                    public_stun,
                                                    req_w,
                                                    req_h,
                                                    req_fps,
                                                    req_bitrate,
                                                    turn_cfg.clone(),
                                                    to_peer_tx.clone(),
                                                    local_media_tx.clone(),
                                                    &pending_mesh_offers,
                                                    &mesh_turn_signals,
                                                    &mesh_ready_signals,
                                                    &mesh_peers,
                                                    Arc::clone(&mesh_rtts),
                                                    Arc::clone(&active_presenter),
                                                    Arc::clone(&cancel),
                                                    Arc::clone(&cb),
                                                );
                                            }
                                        }
                                    }
                                }
                            }

                            if approved && matches!(presenter, Some(pid) if Some(pid) != my_id.as_deref()) {
                                if let Some(pid) = presenter {
                                    if started_presenter.as_deref() != Some(pid) {
                                        started_presenter = Some(pid.to_string());
                                        let rtt_opt = mesh_rtts.lock().unwrap().get(pid).copied();
                                        if let Some(rtt_ms) = rtt_opt {
                                            let _ = to_peer_tx
                                                .send(
                                                    serde_json::json!({
                                                        "t": "start",
                                                        "w": req_w.clamp(320, 3840),
                                                        "h": req_h.clamp(240, 2160),
                                                        "fps": req_fps.clamp(15, 120),
                                                        "bitrate": req_bitrate.clamp(500, 50_000),
                                                        "codec": 0
                                                    })
                                                    .to_string(),
                                                )
                                                .await;
                                            let _ = to_peer_tx.send(r#"{"t":"idr"}"#.to_string()).await;
                                            cb.on_event_json(
                                                &serde_json::json!({
                                                    "type": "room_media_transport",
                                                    "transport": "p2p-udp",
                                                    "rtt_ms": rtt_ms,
                                                    "presenter_id": pid,
                                                })
                                                .to_string(),
                                            );
                                        }
                                    }
                                }
                            } else {
                                started_presenter = None;
                            }
                        }
                    }
                    cb.on_event_json(&txt);
                }
                Some(WsMsg::Pong(_)) => {}
                None => break,
            },
            _ = ping_iv.tick() => {
                let _ = writer.send_text(r#"{"type":"keepalive"}"#).await;
            }
        }
    }

    {
        let mut mp = mesh_peers.lock().unwrap();
        for (_, p_cancel) in mp.drain() {
            p_cancel.store(true, Ordering::Release);
        }
    }
    let _ = writer.close().await;
    cb.on_event_json(r#"{"type":"disconnected"}"#);
}

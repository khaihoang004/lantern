use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use lantern_net::interfaces::{list_ranked_interfaces, InterfaceKind};
use lantern_net::portmap::try_map_udp_port;
use lantern_net::punch::punch_udp_candidates;
use lantern_net::stun::{probe_stun_on_socket, DEFAULT_STUN_SERVERS};
use openssl::sha::sha256;
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};

use crate::consent::ExternalConsent;
use crate::ws::{self, WebMediaFrame};
use crate::ws_client::{connect_ws, WsClientReader, WsClientWriter, WsMsg};
use crate::AppState;

const LP_MAGIC: &[u8; 2] = b"LP";
const PKT_MEDIA: u8 = 1;
const PKT_CTRL: u8 = 2;
const PKT_KEEPALIVE: u8 = 3;
const LP_HEADER_LEN: usize = 22;
const MAX_UDP_CHUNK_PAYLOAD: usize = 1160;
const DIR_HOST_TO_CLIENT: u32 = 1;
const DIR_CLIENT_TO_HOST: u32 = 2;

#[derive(Clone, Debug)]
pub enum RemoteWsMsg {
    Binary(Vec<u8>),
    Text(String),
}

#[derive(Clone)]
pub struct RemoteWanSession {
    pub transport: String,
    pub rtt_ms: u32,
    pub from_remote_tx: broadcast::Sender<RemoteWsMsg>,
    pub to_remote_tx: mpsc::Sender<String>,
    pub cancel: Arc<AtomicBool>,
}

pub struct WanConnectResult {
    pub session_id: String,
    pub transport: String,
    pub rtt_ms: u32,
}

#[derive(Serialize, Deserialize)]
struct WanHelloMsg {
    #[serde(rename = "type")]
    kind: String,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct WanOfferMsg {
    #[serde(rename = "type")]
    kind: String,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct WanReadyMsg {
    #[serde(rename = "type")]
    kind: String,
    transport: String,
    rtt_ms: u32,
}

fn is_local_coord(coord_url: &str) -> bool {
    let lower = coord_url.to_ascii_lowercase();
    lower.contains("://127.0.0.1") || lower.contains("://localhost") || lower.contains("://[::1]")
}

fn build_coord_ws_url(coord_url: &str, code: &str, query: &str) -> String {
    let base = coord_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_string()
    } else {
        format!("wss://{base}")
    };
    format!("{ws_base}/v1/ws/{code}?{query}")
}

fn derive_wan_key(code: &str, pin: &str, token_hex: &str) -> [u8; 16] {
    let digest = sha256(format!("lantern-wan-p2p-v1:{code}:{pin}:{token_hex}").as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

fn encrypt_udp_packet(key: &[u8; 16], dir: u32, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&dir.to_be_bytes());
    nonce[4..12].copy_from_slice(&seq.to_be_bytes());
    let mut tag = [0u8; 16];
    let ct = encrypt_aead(Cipher::aes_128_gcm(), key, Some(&nonce), &[], plaintext, &mut tag).ok()?;
    let mut out = Vec::with_capacity(12 + ct.len() + 16);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&tag);
    Some(out)
}

fn decrypt_udp_packet(key: &[u8; 16], expected_dir: u32, raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 28 {
        return None;
    }
    let dir = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if dir != expected_dir {
        return None;
    }
    let nonce = &raw[..12];
    let ct = &raw[12..raw.len() - 16];
    let tag = &raw[raw.len() - 16..];
    decrypt_aead(Cipher::aes_128_gcm(), key, Some(nonce), &[], ct, tag).ok()
}

fn build_lp_packet(
    pkt_type: u8,
    flags: u8,
    frame_id: u32,
    chunk_idx: u16,
    total_chunks: u16,
    kind: u8,
    codec: u8,
    ts_us: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(LP_HEADER_LEN + payload.len());
    out.extend_from_slice(LP_MAGIC);
    out.push(pkt_type);
    out.push(flags);
    out.extend_from_slice(&frame_id.to_be_bytes());
    out.extend_from_slice(&chunk_idx.to_be_bytes());
    out.extend_from_slice(&total_chunks.to_be_bytes());
    out.push(kind);
    out.push(codec);
    out.extend_from_slice(&ts_us.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

struct PartialFrame {
    flags: u8,
    kind: u8,
    codec: u8,
    ts_us: u64,
    total_chunks: u16,
    received: u16,
    chunks: Vec<Option<Vec<u8>>>,
}

struct UdpFrameReassembler {
    frames: BTreeMap<u32, PartialFrame>,
    newest_id: u32,
}

impl UdpFrameReassembler {
    fn new() -> Self {
        Self {
            frames: BTreeMap::new(),
            newest_id: 0,
        }
    }

    fn push_media_chunk(&mut self, pt: &[u8]) -> Option<Vec<u8>> {
        if pt.len() < LP_HEADER_LEN || &pt[..2] != LP_MAGIC || pt[2] != PKT_MEDIA {
            return None;
        }
        let flags = pt[3];
        let frame_id = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
        let chunk_idx = u16::from_be_bytes([pt[8], pt[9]]);
        let total_chunks = u16::from_be_bytes([pt[10], pt[11]]);
        let kind = pt[12];
        let codec = pt[13];
        let ts_us = u64::from_le_bytes([
            pt[14], pt[15], pt[16], pt[17], pt[18], pt[19], pt[20], pt[21],
        ]);
        let payload = &pt[LP_HEADER_LEN..];

        if total_chunks == 0 || total_chunks > 1024 || chunk_idx >= total_chunks {
            return None;
        }
        if frame_id > self.newest_id {
            self.newest_id = frame_id;
        }
        if frame_id.saturating_add(4) < self.newest_id {
            return None;
        }
        let newest = self.newest_id;
        self.frames.retain(|&fid, _| fid.saturating_add(4) >= newest);

        if total_chunks == 1 {
            let mut pkt = Vec::with_capacity(12 + payload.len());
            pkt.push(kind);
            pkt.push(flags);
            pkt.push(codec);
            pkt.push(0);
            pkt.extend_from_slice(&ts_us.to_le_bytes());
            pkt.extend_from_slice(payload);
            return Some(pkt);
        }

        let entry = self.frames.entry(frame_id).or_insert_with(|| PartialFrame {
            flags,
            kind,
            codec,
            ts_us,
            total_chunks,
            received: 0,
            chunks: vec![None; total_chunks as usize],
        });
        if entry.total_chunks != total_chunks {
            return None;
        }
        let idx = chunk_idx as usize;
        if entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload.to_vec());
            entry.received += 1;
        }
        if entry.received == entry.total_chunks {
            let done = self.frames.remove(&frame_id)?;
            let total_len: usize = done.chunks.iter().flatten().map(|c| c.len()).sum();
            let mut pkt = Vec::with_capacity(12 + total_len);
            pkt.push(done.kind);
            pkt.push(done.flags);
            pkt.push(done.codec);
            pkt.push(0);
            pkt.extend_from_slice(&done.ts_us.to_le_bytes());
            for ch in done.chunks.into_iter().flatten() {
                pkt.extend_from_slice(&ch);
            }
            return Some(pkt);
        }
        None
    }
}

async fn gather_udp_candidates(
    sock: &UdpSocket,
    local_only: bool,
    consent: &ExternalConsent,
) -> Vec<SocketAddr> {
    let Ok(local_addr) = sock.local_addr() else {
        return Vec::new();
    };
    let port = local_addr.port();
    let mut cands = Vec::new();
    if local_only {
        cands.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        return cands;
    }
    for iface in list_ranked_interfaces() {
        let allowed_iface = match iface.kind {
            InterfaceKind::PhysicalLan => true,
            InterfaceKind::OverlayVpn => consent.allows_vpn_provider(iface.vpn_provider.as_deref()),
            _ => false,
        };
        if allowed_iface {
            if let IpAddr::V4(v4) = iface.ip {
                let sa = SocketAddr::new(IpAddr::V4(v4), port);
                if !cands.contains(&sa) {
                    cands.push(sa);
                }
            }
        }
    }
    if consent.public_stun {
        let stun = probe_stun_on_socket(sock, DEFAULT_STUN_SERVERS, Duration::from_millis(700)).await;
        for sa in stun.mapped_addrs {
            if !cands.contains(&sa) {
                cands.push(sa);
            }
        }
    }
    if consent.router_portmap {
        if let Some(pm) = try_map_udp_port(port, 300, Duration::from_millis(250)).await {
            let sa = SocketAddr::new(pm.external_ip, pm.external_port);
            if !cands.contains(&sa) {
                cands.push(sa);
            }
        }
    }
    cands
}

fn spawn_ws_reader_chan(mut reader: WsClientReader) -> mpsc::Receiver<WsMsg> {
    let (tx, rx) = mpsc::channel(128);
    tokio::spawn(async move {
        while let Ok(Some(msg)) = reader.recv().await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    rx
}

enum WsOut {
    Text(String),
    Binary(Vec<u8>),
    Pong(Vec<u8>),
}

async fn run_ws_writer_task(mut writer: WsClientWriter, mut rx: mpsc::Receiver<WsOut>) {
    while let Some(msg) = rx.recv().await {
        let res = match msg {
            WsOut::Text(s) => tokio::time::timeout(Duration::from_millis(450), writer.send_text(&s)).await,
            WsOut::Binary(b) => tokio::time::timeout(Duration::from_millis(450), writer.send_binary(&b)).await,
            WsOut::Pong(p) => tokio::time::timeout(Duration::from_millis(450), writer.send_pong(&p)).await,
        };
        if !matches!(res, Ok(Ok(()))) {
            break;
        }
    }
}

fn encode_web_frame(packet_buf: &mut Vec<u8>, frame: &WebMediaFrame) {
    packet_buf.clear();
    packet_buf.push(frame.kind);
    packet_buf.push(frame.flags);
    packet_buf.push(frame.codec);
    packet_buf.push(0);
    packet_buf.extend_from_slice(&frame.ts_us.to_le_bytes());
    packet_buf.extend_from_slice(&frame.data);
}

fn spawn_host_media_wss_pump(
    state: AppState,
    ws_tx: mpsc::Sender<WsOut>,
    session_cancel: Arc<AtomicBool>,
) {
    if let Some(host) = state.host.lock().unwrap().as_ref() {
        if host.telemetry().session_active {
            host.request_idr();
        }
    }
    tokio::spawn(async move {
        let mut rx = state.web_tx.subscribe();
        let mut packet_buf = Vec::with_capacity(65536);
        let mut pending_video: Vec<WebMediaFrame> = Vec::with_capacity(16);
        let mut pending_audio: Vec<WebMediaFrame> = Vec::with_capacity(8);
        let mut last_idr_req = tokio::time::Instant::now() - Duration::from_secs(5);
        let mut awaiting_idr = true;
        while !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = rx.recv() => match res {
                    Ok(frame) => {
                        if frame.kind == 1 {
                            pending_video.clear();
                            pending_audio.clear();
                            pending_video.push(frame);
                            let audio_ok = state.policy.lock().unwrap().allow_audio;
                            while let Ok(newer) = rx.try_recv() {
                                if newer.kind == 2 && audio_ok {
                                    pending_audio.push(newer);
                                } else if newer.kind == 1 {
                                    pending_video.push(newer);
                                }
                            }
                            for af in pending_audio.drain(..) {
                                encode_web_frame(&mut packet_buf, &af);
                                if ws_tx.send(WsOut::Binary(packet_buf.clone())).await.is_err() {
                                    return;
                                }
                            }
                            let latest_idr_pos = pending_video.iter().rposition(|vf| (vf.flags & 1) != 0);
                            let start_idx = if let Some(pos) = latest_idr_pos {
                                awaiting_idr = false;
                                pos
                            } else if awaiting_idr {
                                pending_video.len()
                            } else {
                                0
                            };
                            for vf in pending_video.drain(start_idx..) {
                                encode_web_frame(&mut packet_buf, &vf);
                                if ws_tx.send(WsOut::Binary(packet_buf.clone())).await.is_err() {
                                    return;
                                }
                            }
                        } else {
                            if frame.kind == 2 && !state.policy.lock().unwrap().allow_audio {
                                continue;
                            }
                            encode_web_frame(&mut packet_buf, &frame);
                            if ws_tx.send(WsOut::Binary(packet_buf.clone())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        awaiting_idr = true;
                        if last_idr_req.elapsed() >= Duration::from_millis(400) {
                            last_idr_req = tokio::time::Instant::now();
                            if let Some(host) = state.host.lock().unwrap().as_ref() {
                                host.request_idr();
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_host_p2p_udp_pump(
    state: AppState,
    sock: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    key: [u8; 16],
    session_cancel: Arc<AtomicBool>,
) {
    if let Some(host) = state.host.lock().unwrap().as_ref() {
        if host.telemetry().session_active {
            host.request_idr();
        }
    }
    let tx_seq = Arc::new(AtomicU64::new(1));
    let (reply_tx, mut reply_rx) = mpsc::channel::<String>(32);

    // Control receiver + UDP keepalive + reply sender
    let st_rx = state.clone();
    let sock_rx = Arc::clone(&sock);
    let seq_rx = Arc::clone(&tx_seq);
    let cancel_rx = Arc::clone(&session_cancel);
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));
        while !cancel_rx.load(Ordering::Acquire) {
            tokio::select! {
                res = sock_rx.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let pkt = &buf[..n];
                    if n >= 25 && &pkt[..8] == b"LNTPUNCH" {
                        if pkt[8] == 0x01 {
                            let mut ack = pkt[..n.min(29)].to_vec();
                            ack[8] = 0x02;
                            let _ = sock_rx.send_to(&ack, from).await;
                        }
                        continue;
                    }
                    if let Some(pt) = decrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, pkt) {
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && pt[2] == PKT_CTRL {
                            if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                let view_only = st_rx.policy.lock().unwrap().strict_mode;
                                ws::handle_browser_cmd(&st_rx, txt, &reply_tx, view_only);
                            }
                        }
                    }
                }
                maybe_rep = reply_rx.recv() => {
                    let Some(txt) = maybe_rep else { break; };
                    let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, txt.as_bytes());
                    let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                        let _ = sock_rx.send_to(&enc, peer_addr).await;
                    }
                }
                _ = keepalive.tick() => {
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                        let _ = sock_rx.send_to(&enc, peer_addr).await;
                    }
                }
            }
        }
    });

    // Media sender over AES-128-GCM chunked UDP
    tokio::spawn(async move {
        let mut rx = state.web_tx.subscribe();
        let mut frame_id = 1u32;
        let mut last_idr_req = tokio::time::Instant::now() - Duration::from_secs(5);
        while !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = rx.recv() => match res {
                    Ok(frame) => {
                        if frame.kind == 2 && !state.policy.lock().unwrap().allow_audio {
                            continue;
                        }
                        let fid = frame_id;
                        frame_id = frame_id.wrapping_add(1);
                        let chunks: Vec<&[u8]> = frame.data.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
                        let total = chunks.len().max(1) as u16;
                        for (idx, chunk) in chunks.into_iter().enumerate() {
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
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if last_idr_req.elapsed() >= Duration::from_millis(400) {
                            last_idr_req = tokio::time::Instant::now();
                            if let Some(host) = state.host.lock().unwrap().as_ref() {
                                host.request_idr();
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    });
}

async fn handle_host_wan_hello(
    state: AppState,
    coord_url: String,
    code: String,
    pin: String,
    hello: WanHelloMsg,
    ws_tx: mpsc::Sender<WsOut>,
    session_cancel: Arc<AtomicBool>,
    use_wss_relay: Arc<AtomicBool>,
) {
    let token_bytes = match hex::decode(&hello.session_token_hex) {
        Ok(b) if b.len() == 16 => b,
        _ => return,
    };
    let mut token = [0u8; 16];
    token.copy_from_slice(&token_bytes);
    let key = derive_wan_key(&code, &pin, &hello.session_token_hex);

    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(_) => return,
    };
    let local_only = is_local_coord(&coord_url);
    let consent = state.consent.lock().unwrap().clone();
    let udp_candidates = if hello.udp_candidates.is_empty() {
        Vec::new()
    } else {
        gather_udp_candidates(&sock, local_only, &consent).await
    };

    let offer = WanOfferMsg {
        kind: "wan_offer".to_string(),
        session_token_hex: hello.session_token_hex.clone(),
        udp_candidates,
    };
    if let Ok(txt) = serde_json::to_string(&offer) {
        let _ = ws_tx.send(WsOut::Text(txt)).await;
    }

    let punch_res = if !hello.udp_candidates.is_empty() && !session_cancel.load(Ordering::Acquire) {
        punch_udp_candidates(&sock, &hello.udp_candidates, &token, Duration::from_millis(2200))
            .await
            .ok()
    } else {
        None
    };

    if session_cancel.load(Ordering::Acquire) {
        return;
    }

    if let Some(punch) = punch_res {
        use_wss_relay.store(false, Ordering::Release);
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: "p2p-udp".to_string(),
            rtt_ms: punch.rtt_ms,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_tx.send(WsOut::Text(txt)).await;
        }
        spawn_host_p2p_udp_pump(state, sock, punch.peer_addr, key, session_cancel);
    } else {
        use_wss_relay.store(true, Ordering::Release);
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: "wss-relay".to_string(),
            rtt_ms: 0,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_tx.send(WsOut::Text(txt)).await;
        }
        spawn_host_media_wss_pump(state, ws_tx, session_cancel);
    }
}

/// Spawn persistent outbound Host WAN agent connected to Coordinator `/v1/ws/{code}`.
pub fn spawn_host_wan_agent(
    state: AppState,
    coord_url: String,
    code: String,
    host_secret: String,
    pin: String,
) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);
    let ws_url = build_coord_ws_url(&coord_url, &code, &format!("role=host&secret={host_secret}"));

    tokio::spawn(async move {
        let mut active_session: Option<Arc<AtomicBool>> = None;
        while !cancel_bg.load(Ordering::Acquire) {
            if state.host.lock().unwrap().is_none() {
                break;
            }
            let Ok((reader, writer)) = connect_ws(&ws_url, Duration::from_secs(5)).await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let mut ws_in_rx = spawn_ws_reader_chan(reader);
            let (ws_tx, ws_rx) = mpsc::channel::<WsOut>(128);
            let writer_task = tokio::spawn(run_ws_writer_task(writer, ws_rx));
            let use_wss_relay = Arc::new(AtomicBool::new(false));
            let (ctrl_reply_tx, mut ctrl_reply_rx) = mpsc::channel::<String>(32);

            let ws_tx_ctrl = ws_tx.clone();
            let reply_fwd = tokio::spawn(async move {
                while let Some(txt) = ctrl_reply_rx.recv().await {
                    if ws_tx_ctrl.send(WsOut::Text(txt)).await.is_err() {
                        break;
                    }
                }
            });

            while !cancel_bg.load(Ordering::Acquire) {
                tokio::select! {
                    maybe_msg = ws_in_rx.recv() => match maybe_msg {
                        Some(WsMsg::Ping(p)) => {
                            let _ = ws_tx.try_send(WsOut::Pong(p));
                        }
                        Some(WsMsg::Text(txt)) => {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                                if let Some(kind) = val.get("type").and_then(|v| v.as_str()) {
                                    if kind == "wan_hello" {
                                        if let Ok(hello) = serde_json::from_value::<WanHelloMsg>(val) {
                                            if let Some(prev) = active_session.take() {
                                                prev.store(true, Ordering::Release);
                                            }
                                            let sc = Arc::new(AtomicBool::new(false));
                                            active_session = Some(Arc::clone(&sc));
                                            tokio::spawn(handle_host_wan_hello(
                                                state.clone(),
                                                coord_url.clone(),
                                                code.clone(),
                                                pin.clone(),
                                                hello,
                                                ws_tx.clone(),
                                                sc,
                                                Arc::clone(&use_wss_relay),
                                            ));
                                        }
                                        continue;
                                    } else if kind == "client_disconnected" {
                                        if let Some(prev) = active_session.take() {
                                            prev.store(true, Ordering::Release);
                                        }
                                        continue;
                                    } else if kind == "wan_ready" {
                                        if val.get("transport").and_then(|v| v.as_str()) == Some("wss-relay")
                                            && !use_wss_relay.swap(true, Ordering::AcqRel)
                                        {
                                            if let Some(prev) = active_session.take() {
                                                prev.store(true, Ordering::Release);
                                            }
                                            let sc = Arc::new(AtomicBool::new(false));
                                            active_session = Some(Arc::clone(&sc));
                                            spawn_host_media_wss_pump(state.clone(), ws_tx.clone(), sc);
                                        }
                                        continue;
                                    }
                                }
                                if val.get("t").is_some() {
                                    let view_only = state.policy.lock().unwrap().strict_mode;
                                    ws::handle_browser_cmd(&state, &txt, &ctrl_reply_tx, view_only);
                                }
                            }
                        }
                        None => break,
                        _ => {}
                    },
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                }
            }

            if let Some(prev) = active_session.take() {
                prev.store(true, Ordering::Release);
            }
            reply_fwd.abort();
            writer_task.abort();
            if cancel_bg.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    cancel
}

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
    let ws_url = build_coord_ws_url(coord_url, code, &format!("role=client&pin={pin}"));
    let (reader, mut writer) = connect_ws(&ws_url, Duration::from_secs(5))
        .await
        .map_err(map_ws_connect_err)?;
    let mut ws_in_rx = spawn_ws_reader_chan(reader);

    let mut token = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut token);
    let token_hex = hex::encode(token);
    let key = derive_wan_key(code, pin, &token_hex);

    let sock = Arc::new(
        UdpSocket::bind("0.0.0.0:0")
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("UDP bind failed: {e}")))?,
    );
    let local_only = is_local_coord(coord_url);
    let consent = state.consent.lock().unwrap().clone();
    let udp_candidates = if allow_udp_punch {
        gather_udp_candidates(&sock, local_only, &consent).await
    } else {
        Vec::new()
    };

    let hello = WanHelloMsg {
        kind: "wan_hello".to_string(),
        session_token_hex: token_hex.clone(),
        udp_candidates,
    };
    let hello_json = serde_json::to_string(&hello).unwrap();
    writer
        .send_text(&hello_json)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("WAN hello send failed: {e}")))?;

    let mut host_offer: Option<WanOfferMsg> = None;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(offer) = serde_json::from_str::<WanOfferMsg>(&txt) {
                    if offer.kind == "wan_offer" && offer.session_token_hex == token_hex {
                        host_offer = Some(offer);
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err((StatusCode::BAD_GATEWAY, "Coordinator WS đóng kết nối trước wan_offer".to_string()));
            }
            Err(_) => break,
        }
    }

    let Some(offer) = host_offer else {
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            "Máy phát chưa bật sẵn sàng nhận kết nối từ xa (hết thời gian chờ wan_offer).".to_string(),
        ));
    };

    let punch_res = if allow_udp_punch && !offer.udp_candidates.is_empty() {
        punch_udp_candidates(&sock, &offer.udp_candidates, &token, Duration::from_millis(2200))
            .await
            .ok()
    } else {
        None
    };

    let mut sid_raw = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut sid_raw);
    let session_id = hex::encode(sid_raw);

    let (from_remote_tx, _) = broadcast::channel::<RemoteWsMsg>(256);
    let (to_remote_tx, mut to_remote_rx) = mpsc::channel::<String>(64);
    let cancel = Arc::new(AtomicBool::new(false));

    let (transport, rtt_ms) = if let Some(punch) = punch_res {
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: "p2p-udp".to_string(),
            rtt_ms: punch.rtt_ms,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = writer.send_text(&txt).await;
        }
        // Wait briefly for host's wan_ready so host has exited punch_udp_candidates before first UDP media/ctrl packet
        let ready_deadline = Instant::now() + Duration::from_millis(1200);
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

        let from_tx = from_remote_tx.clone();
        let cancel_bg = Arc::clone(&cancel);
        let peer_addr = punch.peer_addr;
        tokio::spawn(async move {
            let mut reasm = UdpFrameReassembler::new();
            let mut seq = 1u64;
            let mut buf = [0u8; 4096];
            let mut keepalive = tokio::time::interval(Duration::from_secs(2));
            let mut last_ws_ping = Instant::now();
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
                            if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC {
                                match pt[2] {
                                    PKT_MEDIA => {
                                        if let Some(frame_bytes) = reasm.push_media_chunk(&pt) {
                                            let _ = from_tx.send(RemoteWsMsg::Binary(frame_bytes));
                                        }
                                    }
                                    PKT_CTRL => {
                                        if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                            let _ = from_tx.send(RemoteWsMsg::Text(txt.to_string()));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    maybe_cmd = to_remote_rx.recv() => {
                        let Some(txt) = maybe_cmd else { break; };
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                    ws_evt = ws_in_rx.recv() => match ws_evt {
                        Some(WsMsg::Ping(p)) => {
                            let _ = writer.send_pong(&p).await;
                        }
                        None => break,
                        _ => {}
                    },
                    _ = keepalive.tick() => {
                        let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                            seq += 1;
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                        if last_ws_ping.elapsed() >= Duration::from_secs(20) {
                            last_ws_ping = Instant::now();
                            let _ = writer.send_text(r#"{"type":"keepalive"}"#).await;
                        }
                    }
                }
            }
            cancel_bg.store(true, Ordering::Release);
            let _ = writer.close().await;
        });

        ("p2p-udp".to_string(), punch.rtt_ms)
    } else {
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: "wss-relay".to_string(),
            rtt_ms: 0,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = writer.send_text(&txt).await;
        }

        let from_tx = from_remote_tx.clone();
        let cancel_bg = Arc::clone(&cancel);
        tokio::spawn(async move {
            while !cancel_bg.load(Ordering::Acquire) {
                tokio::select! {
                    msg = ws_in_rx.recv() => match msg {
                        Some(WsMsg::Binary(b)) => {
                            let _ = from_tx.send(RemoteWsMsg::Binary(b));
                        }
                        Some(WsMsg::Text(t)) => {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                                if v.get("t").is_some() {
                                    let _ = from_tx.send(RemoteWsMsg::Text(t));
                                }
                            }
                        }
                        Some(WsMsg::Ping(p)) => {
                            let _ = writer.send_pong(&p).await;
                        }
                        None => break,
                        _ => {}
                    },
                    maybe_cmd = to_remote_rx.recv() => {
                        let Some(txt) = maybe_cmd else { break; };
                        if writer.send_text(&txt).await.is_err() {
                            break;
                        }
                    }
                }
            }
            cancel_bg.store(true, Ordering::Release);
            let _ = writer.close().await;
        });

        ("wss-relay".to_string(), 0)
    };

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

pub fn cleanup_remote_sessions(map: &Arc<Mutex<HashMap<String, RemoteWanSession>>>) {
    let mut guard = map.lock().unwrap();
    guard.retain(|_, s| !s.cancel.load(Ordering::Acquire));
}

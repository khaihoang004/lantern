use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use lantern_net::interfaces::{list_ranked_interfaces, InterfaceKind};
use lantern_net::portmap::try_map_udp_port;
use lantern_net::punch::{punch_dual_stack_candidates, punch_udp_candidates, PunchSockets};
use lantern_net::stun::{probe_stun_on_socket, DEFAULT_STUN_SERVERS};
use lantern_net::turn::{
    probe_udp_path, should_prefer_turn, spawn_turn_udp_bridge, TurnAllocation, TurnConfig,
    TurnCredentials, SMART_PROBE_RTT_THRESHOLD_MS,
};
use openssl::derive::Deriver;
use openssl::pkey::{Id, PKey, Private};
use openssl::sha::sha256;
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};

use crate::consent::ExternalConsent;
use crate::ws;
use crate::ws_client::{connect_ws, WsClientReader, WsClientWriter, WsMsg};
use crate::AppState;

pub(crate) const LP_MAGIC: &[u8; 2] = b"LP";
pub(crate) const PKT_MEDIA: u8 = 1;
pub(crate) const PKT_CTRL: u8 = 2;
pub(crate) const PKT_KEEPALIVE: u8 = 3;
pub(crate) const PKT_CTRL_ACK: u8 = 4;
pub(crate) const PKT_FEC: u8 = 5;
pub(crate) const LP_HEADER_LEN: usize = 22;
pub(crate) const MAX_UDP_CHUNK_PAYLOAD: usize = 1160;
pub(crate) const DIR_HOST_TO_CLIENT: u32 = 1;
pub(crate) const DIR_CLIENT_TO_HOST: u32 = 2;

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

#[derive(Serialize, Deserialize)]
pub(crate) struct ZkHelloMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub c_pub: String,
    pub c_nonce: String,
    #[serde(default)]
    pub auth_mode: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ZkChallengeMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub h_pub: String,
    pub h_nonce: String,
    pub host_proof: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ZkVerifyIceMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub client_proof: String,
    pub enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ZkIceOfferMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ZkTurnOfferMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub enc_addr_hex: String,
}

pub(crate) fn clamp_ctrl_json_bitrate(txt: &str, cap_kbps: u32) -> String {
    let Ok(mut v) = serde_json::from_str::<serde_json::Value>(txt) else {
        return txt.to_string();
    };
    let mut changed = false;
    match v.get("t").and_then(|x| x.as_str()) {
        Some("start") => {
            if let Some(br) = v.get("bitrate").and_then(|x| x.as_u64()) {
                if br > cap_kbps as u64 {
                    v["bitrate"] = serde_json::json!(cap_kbps);
                    changed = true;
                }
            }
        }
        Some("abr") => {
            if let Some(kbps) = v.get("kbps").and_then(|x| x.as_u64()) {
                if kbps > cap_kbps as u64 {
                    v["kbps"] = serde_json::json!(cap_kbps);
                    changed = true;
                }
            }
        }
        _ => {}
    }
    if changed {
        v.to_string()
    } else {
        txt.to_string()
    }
}

pub(crate) async fn fetch_turn_credentials(
    coord_url: &str,
    cfg: &TurnConfig,
) -> Option<TurnCredentials> {
    if let Some(cf_url) = cfg.cf_generate_url() {
        let auth = format!("Bearer {}", cfg.cf_api_token.trim());
        if let Ok((st, raw)) = crate::updater::http_fetch_with_headers(
            "POST",
            &cf_url,
            &[("Authorization", &auth)],
            Some(br#"{"ttl":3600}"#),
            Duration::from_secs(4),
        )
        .await
        {
            if (200..300).contains(&st) {
                if let Some(parsed) = TurnConfig::parse_cf_ice_servers_json(&raw) {
                    return Some(parsed);
                }
            }
        }
    }
    if let Some(custom) = cfg.custom_turn_credentials() {
        return Some(custom);
    }
    let creds = tokio::time::timeout(
        Duration::from_secs(4),
        crate::http_post_json::<serde_json::Value, TurnCredentials>(
            coord_url,
            "/v1/turn/credentials",
            &serde_json::json!({}),
        ),
    )
    .await
    .ok()?
    .ok()?;
    if creds.available && !creds.udp_urls.is_empty() && !creds.username.is_empty() {
        Some(creds)
    } else {
        None
    }
}

pub(crate) async fn bind_and_verify_turn_relay(
    mut alloc: TurnAllocation,
    peer_relayed: SocketAddr,
    punch_token: &[u8; 16],
    cancel: Arc<AtomicBool>,
) -> Option<(Arc<UdpSocket>, SocketAddr, u32)> {
    if alloc
        .bind_peer_channel(peer_relayed, 0x4000, Duration::from_secs(3))
        .await
        .is_err()
    {
        return None;
    }
    let bridge = spawn_turn_udp_bridge(alloc, peer_relayed, 0x4000, cancel).await.ok()?;
    let cands = [bridge.bridge_addr];
    let res = punch_udp_candidates(&bridge.app_sock, &cands, punch_token, Duration::from_secs(4))
        .await
        .ok()?;
    Some((bridge.app_sock, bridge.bridge_addr, res.rtt_ms))
}

#[derive(Serialize, Deserialize)]
struct EncryptedIcePayload {
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ZkMaterial {
    pub session_key: [u8; 16],
    pub punch_token: [u8; 16],
    pub host_proof: [u8; 32],
    pub client_proof: [u8; 32],
}

pub(crate) fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub(crate) fn generate_x25519_ephemeral() -> Option<(PKey<Private>, [u8; 32])> {
    let priv_key = PKey::generate_x25519().ok()?;
    let raw = priv_key.raw_public_key().ok()?;
    let pub_arr: [u8; 32] = raw.try_into().ok()?;
    Some((priv_key, pub_arr))
}

pub(crate) fn derive_x25519_shared(priv_key: &PKey<Private>, peer_pub: &[u8; 32]) -> Option<[u8; 32]> {
    let peer = PKey::public_key_from_raw_bytes(peer_pub, Id::X25519).ok()?;
    let mut deriver = Deriver::new(priv_key).ok()?;
    deriver.set_peer(&peer).ok()?;
    let shared = deriver.derive_to_vec().ok()?;
    shared.try_into().ok()
}

pub(crate) fn derive_zk_material(
    shared: &[u8; 32],
    code: &str,
    secret: &str,
    c_nonce: &[u8; 16],
    h_nonce: &[u8; 16],
) -> ZkMaterial {
    let mut master_in = Vec::with_capacity(64 + code.len() + secret.len());
    master_in.extend_from_slice(b"lantern-zk-v1:");
    master_in.extend_from_slice(shared);
    master_in.extend_from_slice(code.as_bytes());
    master_in.push(b':');
    master_in.extend_from_slice(secret.as_bytes());
    master_in.extend_from_slice(c_nonce);
    master_in.extend_from_slice(h_nonce);
    let master = sha256(&master_in);

    let sub = |label: &[u8]| -> [u8; 32] {
        let mut buf = Vec::with_capacity(label.len() + 32);
        buf.extend_from_slice(label);
        buf.extend_from_slice(&master);
        sha256(&buf)
    };
    let aes_full = sub(b"lantern-zk-aes:");
    let punch_full = sub(b"lantern-zk-punch:");
    let mut session_key = [0u8; 16];
    let mut punch_token = [0u8; 16];
    session_key.copy_from_slice(&aes_full[..16]);
    punch_token.copy_from_slice(&punch_full[..16]);
    ZkMaterial {
        session_key,
        punch_token,
        host_proof: sub(b"lantern-zk-host-proof:"),
        client_proof: sub(b"lantern-zk-client-proof:"),
    }
}

pub(crate) fn encrypt_ice_candidates(key: &[u8; 16], dir: u32, cands: &[SocketAddr]) -> Option<String> {
    let raw = serde_json::to_vec(&EncryptedIcePayload {
        udp_candidates: cands.to_vec(),
    })
    .ok()?;
    encrypt_udp_packet(key, dir, 0, &raw).map(hex::encode)
}

pub(crate) fn decrypt_ice_candidates(
    key: &[u8; 16],
    dir: u32,
    enc_hex: &str,
) -> Option<Vec<SocketAddr>> {
    let raw = hex::decode(enc_hex.trim()).ok()?;
    let pt = decrypt_udp_packet(key, dir, &raw)?;
    let parsed: EncryptedIcePayload = serde_json::from_slice(&pt).ok()?;
    Some(parsed.udp_candidates)
}

pub(crate) fn is_local_coord(coord_url: &str) -> bool {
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

pub(crate) fn derive_room_p2p_key(room_code: &str, token_hex: &str) -> [u8; 16] {
    let digest = sha256(format!("lantern-room-p2p-v1:{room_code}:{token_hex}").as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

pub(crate) fn encrypt_udp_packet(key: &[u8; 16], dir: u32, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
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

pub(crate) fn decrypt_udp_packet(key: &[u8; 16], expected_dir: u32, raw: &[u8]) -> Option<Vec<u8>> {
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

pub(crate) fn build_lp_packet(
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
    fec_m: u8,
    orig_len: Option<u32>,
    parity_received: u16,
    parity_chunks: Vec<Option<Vec<u8>>>,
}

pub(crate) struct UdpFrameReassembler {
    frames: BTreeMap<u32, PartialFrame>,
    completed_frames: BTreeSet<u32>,
    newest_id: u32,
    chunks_received: u32,
    chunks_lost: u32,
    video_frames_completed: u32,
    video_frames_dropped: u32,
}

impl UdpFrameReassembler {
    pub(crate) fn new() -> Self {
        Self {
            frames: BTreeMap::new(),
            completed_frames: BTreeSet::new(),
            newest_id: 0,
            chunks_received: 0,
            chunks_lost: 0,
            video_frames_completed: 0,
            video_frames_dropped: 0,
        }
    }

    pub(crate) fn take_loss_snapshot(&mut self) -> lantern_net::abr::FrameLossSnapshot {
        let snap = lantern_net::abr::FrameLossSnapshot {
            chunks_received: self.chunks_received,
            chunks_lost: self.chunks_lost,
            video_frames_completed: self.video_frames_completed,
            video_frames_dropped: self.video_frames_dropped,
        };
        self.chunks_received = 0;
        self.chunks_lost = 0;
        self.video_frames_completed = 0;
        self.video_frames_dropped = 0;
        snap
    }

    fn accept_frame_id(&mut self, frame_id: u32, kind: u8) -> bool {
        if frame_id > self.newest_id {
            if self.newest_id > 0 && frame_id > self.newest_id + 1 {
                let skipped = (frame_id - self.newest_id - 1).min(32);
                self.chunks_lost = self.chunks_lost.saturating_add(skipped);
                if kind == 1 {
                    self.video_frames_dropped = self.video_frames_dropped.saturating_add(skipped);
                }
            }
            self.newest_id = frame_id;
        }
        if self.completed_frames.contains(&frame_id) || frame_id.saturating_add(4) < self.newest_id {
            return false;
        }
        let newest = self.newest_id;
        let mut evicted_lost = 0u32;
        let mut evicted_vdrop = 0u32;
        self.frames.retain(|&fid, pf| {
            if fid.saturating_add(4) >= newest {
                true
            } else {
                let missing = pf.total_chunks.saturating_sub(pf.received) as u32;
                evicted_lost = evicted_lost.saturating_add(missing.max(1));
                if pf.kind == 1 {
                    evicted_vdrop = evicted_vdrop.saturating_add(1);
                }
                false
            }
        });
        self.chunks_lost = self.chunks_lost.saturating_add(evicted_lost);
        self.video_frames_dropped = self.video_frames_dropped.saturating_add(evicted_vdrop);
        self.completed_frames
            .retain(|&fid| fid.saturating_add(16) >= newest);
        true
    }

    fn try_finish_partial(&mut self, frame_id: u32) -> Option<Vec<u8>> {
        let can_complete = self
            .frames
            .get(&frame_id)
            .map(|e| {
                e.received == e.total_chunks
                    || (e.orig_len.is_some()
                        && e.received.saturating_add(e.parity_received) >= e.total_chunks)
            })
            .unwrap_or(false);
        if !can_complete {
            return None;
        }
        let done = self.frames.remove(&frame_id)?;
        let merged = if done.received == done.total_chunks {
            let total_len: usize = done.chunks.iter().flatten().map(|c| c.len()).sum();
            let mut m = Vec::with_capacity(total_len);
            for ch in done.chunks.into_iter().flatten() {
                m.extend_from_slice(&ch);
            }
            m
        } else {
            let orig_len = done.orig_len? as usize;
            let k = done.total_chunks as usize;
            let m = done.fec_m as usize;
            let recovered = lantern_net::fec::rs_recover_frame(
                &done.chunks,
                &done.parity_chunks,
                k,
                m,
                orig_len,
            )?;
            let lost_data = done.total_chunks.saturating_sub(done.received) as u32;
            self.chunks_lost = self.chunks_lost.saturating_add(lost_data);
            recovered
        };

        self.completed_frames.insert(frame_id);
        if done.kind == 1 {
            self.video_frames_completed = self.video_frames_completed.saturating_add(1);
        }
        let mut pkt = Vec::with_capacity(12 + merged.len());
        pkt.push(done.kind);
        pkt.push(done.flags);
        pkt.push(done.codec);
        pkt.push(0);
        pkt.extend_from_slice(&done.ts_us.to_le_bytes());
        pkt.extend_from_slice(&merged);
        Some(pkt)
    }

    pub(crate) fn push_media_chunk(&mut self, pt: &[u8]) -> Option<Vec<u8>> {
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

        if total_chunks == 0 || total_chunks > 2048 || chunk_idx >= total_chunks {
            return None;
        }
        if !self.accept_frame_id(frame_id, kind) {
            return None;
        }
        self.chunks_received = self.chunks_received.saturating_add(1);

        if total_chunks == 1 {
            self.frames.remove(&frame_id);
            self.completed_frames.insert(frame_id);
            if kind == 1 {
                self.video_frames_completed = self.video_frames_completed.saturating_add(1);
            }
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
            fec_m: 0,
            orig_len: None,
            parity_received: 0,
            parity_chunks: Vec::new(),
        });
        if entry.total_chunks != total_chunks {
            return None;
        }
        let idx = chunk_idx as usize;
        if entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload.to_vec());
            entry.received += 1;
        }
        self.try_finish_partial(frame_id)
    }

    pub(crate) fn push_fec_chunk(&mut self, pt: &[u8]) -> Option<Vec<u8>> {
        if pt.len() < LP_HEADER_LEN + lantern_net::fec::FEC_SUBHDR_LEN
            || &pt[..2] != LP_MAGIC
            || pt[2] != PKT_FEC
        {
            return None;
        }
        let flags = pt[3];
        let frame_id = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
        let parity_idx = u16::from_be_bytes([pt[8], pt[9]]);
        let k = u16::from_be_bytes([pt[10], pt[11]]);
        let kind = pt[12];
        let codec = pt[13];
        let ts_us = u64::from_le_bytes([
            pt[14], pt[15], pt[16], pt[17], pt[18], pt[19], pt[20], pt[21],
        ]);
        let sub = &pt[LP_HEADER_LEN..];
        let m = sub[0];
        let orig_len = u32::from_le_bytes([sub[2], sub[3], sub[4], sub[5]]);
        let parity_payload = &sub[lantern_net::fec::FEC_SUBHDR_LEN..];

        if k == 0
            || k as usize > lantern_net::fec::MAX_DATA_SHARDS
            || m == 0
            || m as usize > lantern_net::fec::MAX_PARITY_SHARDS
            || parity_idx >= m as u16
            || orig_len == 0
            || parity_payload.is_empty()
        {
            return None;
        }
        if !self.accept_frame_id(frame_id, kind) {
            return None;
        }
        self.chunks_received = self.chunks_received.saturating_add(1);

        let entry = self.frames.entry(frame_id).or_insert_with(|| PartialFrame {
            flags,
            kind,
            codec,
            ts_us,
            total_chunks: k,
            received: 0,
            chunks: vec![None; k as usize],
            fec_m: m,
            orig_len: Some(orig_len),
            parity_received: 0,
            parity_chunks: vec![None; m as usize],
        });
        if entry.total_chunks != k {
            return None;
        }
        if entry.fec_m == 0 {
            entry.fec_m = m;
            entry.orig_len = Some(orig_len);
            entry.parity_chunks = vec![None; m as usize];
        } else if entry.fec_m != m {
            return None;
        }
        let pidx = parity_idx as usize;
        if entry.parity_chunks[pidx].is_none() {
            entry.parity_chunks[pidx] = Some(parity_payload.to_vec());
            entry.parity_received += 1;
        }
        self.try_finish_partial(frame_id)
    }
}

pub(crate) async fn gather_udp_candidates(
    sockets: &PunchSockets,
    local_only: bool,
    consent: &ExternalConsent,
) -> Vec<SocketAddr> {
    let Ok(local_v4) = sockets.v4.local_addr() else {
        return Vec::new();
    };
    let port_v4 = local_v4.port();
    let port_v6 = sockets.v6.as_ref().and_then(|s| s.local_addr().ok()).map(|a| a.port());
    let mut cands = Vec::new();
    if local_only {
        cands.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_v4));
        return cands;
    }
    for iface in list_ranked_interfaces() {
        let allowed_iface = match iface.kind {
            InterfaceKind::PhysicalLan | InterfaceKind::PublicIpv4 | InterfaceKind::GlobalIpv6 => true,
            InterfaceKind::OverlayVpn => consent.allows_vpn_provider(iface.vpn_provider.as_deref()),
            InterfaceKind::VirtualPrivate => false,
        };
        if !allowed_iface {
            continue;
        }
        match iface.ip {
            IpAddr::V4(v4) => {
                let sa = SocketAddr::new(IpAddr::V4(v4), port_v4);
                if !cands.contains(&sa) {
                    cands.push(sa);
                }
            }
            IpAddr::V6(v6) => {
                if let Some(p6) = port_v6 {
                    let sa = SocketAddr::new(IpAddr::V6(v6), p6);
                    if !cands.contains(&sa) {
                        cands.push(sa);
                    }
                }
            }
        }
    }
    if consent.public_stun {
        let stun = probe_stun_on_socket(&sockets.v4, DEFAULT_STUN_SERVERS, Duration::from_millis(800)).await;
        for sa in stun.predicted_candidates() {
            if !cands.contains(&sa) {
                cands.push(sa);
            }
        }
    }
    if consent.router_portmap {
        if let Some(pm) = try_map_udp_port(port_v4, 300, Duration::from_millis(250)).await {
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
    Pong(Vec<u8>),
}

async fn run_ws_writer_task(mut writer: WsClientWriter, mut rx: mpsc::Receiver<WsOut>) {
    while let Some(msg) = rx.recv().await {
        let res = match msg {
            WsOut::Text(s) => tokio::time::timeout(Duration::from_millis(450), writer.send_text(&s)).await,
            WsOut::Pong(p) => tokio::time::timeout(Duration::from_millis(450), writer.send_pong(&p)).await,
        };
        if !matches!(res, Ok(Ok(()))) {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_host_p2p_udp_pump(
    state: AppState,
    sock: Arc<UdpSocket>,
    peer_addr: SocketAddr,
    key: [u8; 16],
    session_cancel: Arc<AtomicBool>,
    turn_bitrate_cap_kbps: Option<u32>,
) {
    if let Some(host) = state.host.lock().unwrap().as_ref() {
        if let Some(cap) = turn_bitrate_cap_kbps {
            host.set_web_bitrate(cap);
        }
        if host.telemetry().session_active {
            host.request_idr();
        }
    }
    let tx_seq = Arc::new(AtomicU64::new(1));
    let (reply_tx, mut reply_rx) = mpsc::channel::<String>(32);
    let peer_addr_shared = Arc::new(Mutex::new(peer_addr));
    let fec_pct_shared = Arc::new(AtomicU8::new(0));

    // Control receiver + Selective Mini-ARQ + AEAD-verified roaming + UDP keepalive + reply sender
    let st_rx = state.clone();
    let sock_rx = Arc::clone(&sock);
    let seq_rx = Arc::clone(&tx_seq);
    let cancel_rx = Arc::clone(&session_cancel);
    let peer_addr_rx = Arc::clone(&peer_addr_shared);
    let fec_pct_rx = Arc::clone(&fec_pct_shared);
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));
        let mut arq_tick = tokio::time::interval(Duration::from_millis(25));
        let mut ctrl_rx = lantern_net::ctrl_arq::CtrlArqReceiver::new();
        let mut ctrl_tx = lantern_net::ctrl_arq::CtrlArqSender::new();
        let mut last_rx = Instant::now();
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
                        last_rx = Instant::now();
                        {
                            let mut cur = peer_addr_rx.lock().unwrap();
                            if *cur != from {
                                *cur = from;
                            }
                        }
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC {
                            match pt[2] {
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
                                            let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                                            if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp_ack) {
                                                let _ = sock_rx.send_to(&enc, from).await;
                                            }
                                        }
                                        let view_only = st_rx.policy.lock().unwrap().strict_mode;
                                        let mut bye = false;
                                        for item in delivered {
                                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&item) {
                                                match v.get("t").and_then(|x| x.as_str()) {
                                                    Some("bye") => {
                                                        bye = true;
                                                        break;
                                                    }
                                                    Some("fec") => {
                                                        if let Some(pct) = v.get("pct").and_then(|x| x.as_u64()) {
                                                            fec_pct_rx.store(pct.min(35) as u8, Ordering::Release);
                                                        }
                                                        continue;
                                                    }
                                                    _ => {}
                                                }
                                            }
                                            let cmd_item = match turn_bitrate_cap_kbps {
                                                Some(cap) => clamp_ctrl_json_bitrate(&item, cap),
                                                None => item,
                                            };
                                            ws::handle_browser_cmd(&st_rx, &cmd_item, &reply_tx, view_only);
                                        }
                                        if bye {
                                            cancel_rx.store(true, Ordering::Release);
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
                maybe_rep = reply_rx.recv() => {
                    let Some(txt) = maybe_rep else { break; };
                    let now = Instant::now();
                    let cseq = if lantern_net::ctrl_arq::is_reliable_ctrl_json(&txt) {
                        ctrl_tx.enqueue(txt.clone(), now)
                    } else {
                        0
                    };
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, txt.as_bytes());
                    let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                    let cur_peer = *peer_addr_rx.lock().unwrap();
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                        let _ = sock_rx.send_to(&enc, cur_peer).await;
                    }
                }
                _ = arq_tick.tick() => {
                    let now = Instant::now();
                    let cur_peer = *peer_addr_rx.lock().unwrap();
                    for (cseq, payload) in ctrl_tx.poll_retransmits(now) {
                        let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, payload.as_bytes());
                        let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                        if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                            let _ = sock_rx.send_to(&enc, cur_peer).await;
                        }
                    }
                    let flushed = ctrl_rx.flush_stale_gap(now);
                    if !flushed.is_empty() {
                        let view_only = st_rx.policy.lock().unwrap().strict_mode;
                        for item in flushed {
                            let cmd_item = match turn_bitrate_cap_kbps {
                                Some(cap) => clamp_ctrl_json_bitrate(&item, cap),
                                None => item,
                            };
                            ws::handle_browser_cmd(&st_rx, &cmd_item, &reply_tx, view_only);
                        }
                    }
                }
                _ = keepalive.tick() => {
                    if last_rx.elapsed() >= Duration::from_secs(12) {
                        cancel_rx.store(true, Ordering::Release);
                        break;
                    }
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
                    let cur_peer = *peer_addr_rx.lock().unwrap();
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                        let _ = sock_rx.send_to(&enc, cur_peer).await;
                    }
                }
            }
        }
        // Best-effort goodbye packet on exit so remote peer stops cleanly without waiting 12s
        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, br#"{"t":"bye"}"#);
        let seq = seq_rx.fetch_add(1, Ordering::Relaxed);
        let cur_peer = *peer_addr_rx.lock().unwrap();
        if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
            let _ = sock_rx.send_to(&enc, cur_peer).await;
        }
        cancel_rx.store(true, Ordering::Release);
    });

    // Media sender over AES-128-GCM chunked UDP + Adaptive RS FEC
    let peer_addr_tx = Arc::clone(&peer_addr_shared);
    let fec_pct_tx = Arc::clone(&fec_pct_shared);
    tokio::spawn(async move {
        let mut rx = state.web_tx.subscribe();
        let mut frame_id = 1u32;
        let mut awaiting_idr = true;
        let mut last_idr_req = tokio::time::Instant::now() - Duration::from_secs(5);
        while !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = rx.recv() => match res {
                    Ok(frame) => {
                        if frame.kind == 2 && !state.policy.lock().unwrap().allow_audio {
                            continue;
                        }
                        if frame.kind == 1 {
                            if (frame.flags & 1) != 0 {
                                awaiting_idr = false;
                            } else if awaiting_idr {
                                continue;
                            }
                        }
                        let fid = frame_id;
                        frame_id = frame_id.wrapping_add(1);
                        let chunks: Vec<&[u8]> = frame.data.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
                        let total = chunks.len().max(1) as u16;
                        let cur_peer = *peer_addr_tx.lock().unwrap();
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
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                                let _ = sock.send_to(&enc, cur_peer).await;
                            }
                        }
                        let fec_pct = fec_pct_tx.load(Ordering::Acquire);
                        let m = lantern_net::fec::parity_count_for_frame(
                            chunks.len(),
                            fec_pct,
                            frame.kind == 1 && (frame.flags & 1) != 0,
                            frame.kind == 2,
                        );
                        if m > 0 {
                            let shard_len = chunks.iter().map(|c| c.len()).max().unwrap_or(0);
                            let parities = lantern_net::fec::rs_encode_parity(&chunks, shard_len, m);
                            let orig_len_le = (frame.data.len() as u32).to_le_bytes();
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
                                let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                                if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                                    let _ = sock.send_to(&enc, cur_peer).await;
                                }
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
        session_cancel.store(true, Ordering::Release);
    });
}

struct PendingZkAuth {
    zk: ZkMaterial,
    auth_mode: String,
    created_at: Instant,
}

enum HostPeerSignal {
    ProbeStart,
    TurnAddr(SocketAddr),
    WanReady(String),
}

fn link_turn_cancel_to_session(turn_cancel: Arc<AtomicBool>, session_cancel: Arc<AtomicBool>) {
    tokio::spawn(async move {
        while !session_cancel.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        turn_cancel.store(true, Ordering::Release);
    });
}

async fn handle_host_zk_verified(
    state: AppState,
    coord_url: String,
    zk: ZkMaterial,
    client_cands: Vec<SocketAddr>,
    ws_tx: mpsc::Sender<WsOut>,
    mut peer_sig_rx: mpsc::Receiver<HostPeerSignal>,
    session_cancel: Arc<AtomicBool>,
    p2p_established: Arc<AtomicBool>,
) {
    let local_only = is_local_coord(&coord_url);
    let sockets = match PunchSockets::bind(local_only).await {
        Ok(s) => s,
        Err(_) => return,
    };
    let consent = state.consent.lock().unwrap().clone();
    let udp_candidates = if client_cands.is_empty() {
        Vec::new()
    } else {
        gather_udp_candidates(&sockets, local_only, &consent).await
    };

    let Some(enc_ice_hex) = encrypt_ice_candidates(&zk.session_key, DIR_HOST_TO_CLIENT, &udp_candidates) else {
        return;
    };
    let offer = ZkIceOfferMsg {
        kind: "zk_ice_offer".to_string(),
        enc_ice_hex,
    };
    if let Ok(txt) = serde_json::to_string(&offer) {
        let _ = ws_tx.send(WsOut::Text(txt)).await;
    }

    let punch_res = if !client_cands.is_empty() && !session_cancel.load(Ordering::Acquire) {
        punch_dual_stack_candidates(
            sockets,
            &client_cands,
            &zk.punch_token,
            Duration::from_millis(3500),
            !local_only,
        )
        .await
        .ok()
    } else {
        None
    };

    if session_cancel.load(Ordering::Acquire) {
        return;
    }

    let turn_cfg = state.turn_config.lock().unwrap().clone();
    if let Some(punch) = punch_res {
        let mut final_sock = punch.socket;
        let mut final_addr = punch.peer_addr;
        let mut final_transport = "p2p-udp".to_string();
        let final_rtt = punch.rtt_ms;
        let mut winning_turn_cancel: Option<Arc<AtomicBool>> = None;

        // Wait briefly for client signal: WanReady (domestic <60ms) or ProbeStart (cross-region).
        if !local_only && consent.public_stun {
            if let Ok(Some(HostPeerSignal::ProbeStart)) =
                tokio::time::timeout(Duration::from_millis(450), peer_sig_rx.recv()).await
            {
                let mut turn_bridge_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
                if let Some(creds) = fetch_turn_credentials(&coord_url, &turn_cfg).await {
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
                            DIR_HOST_TO_CLIENT,
                            &[alloc.relayed_addr],
                        ) {
                            let msg = ZkTurnOfferMsg {
                                kind: "zk_turn_offer".to_string(),
                                enc_addr_hex,
                            };
                            if let Ok(txt) = serde_json::to_string(&msg) {
                                let _ = ws_tx.send(WsOut::Text(txt)).await;
                            }
                            let td = Instant::now() + Duration::from_secs(5);
                            let mut client_relayed: Option<SocketAddr> = None;
                            while Instant::now() < td && !session_cancel.load(Ordering::Acquire) {
                                let rem = td.saturating_duration_since(Instant::now());
                                match tokio::time::timeout(rem, peer_sig_rx.recv()).await {
                                    Ok(Some(HostPeerSignal::TurnAddr(addr))) => {
                                        client_relayed = Some(addr);
                                        break;
                                    }
                                    Ok(Some(HostPeerSignal::WanReady(_))) | Ok(None) => break,
                                    _ => break,
                                }
                            }
                            if let Some(cr) = client_relayed {
                                let tc = Arc::new(AtomicBool::new(false));
                                if let Some((ts, ta, _)) = bind_and_verify_turn_relay(
                                    alloc,
                                    cr,
                                    &zk.punch_token,
                                    Arc::clone(&tc),
                                )
                                .await
                                {
                                    turn_bridge_opt = Some((ts, ta, tc));
                                }
                            }
                        }
                    }
                }
                if let Some((turn_sock, turn_addr, turn_cancel)) = turn_bridge_opt {
                    let _ = tokio::join!(
                        probe_udp_path(
                            &final_sock,
                            final_addr,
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
                    if let Ok(Some(HostPeerSignal::WanReady(chosen))) =
                        tokio::time::timeout(Duration::from_secs(3), peer_sig_rx.recv()).await
                    {
                        if chosen == "turn-relay" {
                            final_sock = turn_sock;
                            final_addr = turn_addr;
                            final_transport = "turn-relay".to_string();
                            winning_turn_cancel = Some(turn_cancel);
                        } else {
                            turn_cancel.store(true, Ordering::Release);
                        }
                    } else {
                        turn_cancel.store(true, Ordering::Release);
                    }
                } else {
                    let _ = ws_tx
                        .send(WsOut::Text(r#"{"type":"zk_probe_abort"}"#.to_string()))
                        .await;
                }
            }
        }

        if session_cancel.load(Ordering::Acquire) {
            if let Some(tc) = winning_turn_cancel {
                tc.store(true, Ordering::Release);
            }
            return;
        }
        if let Some(tc) = winning_turn_cancel {
            link_turn_cancel_to_session(tc, Arc::clone(&session_cancel));
        }

        let turn_cap = if final_transport == "turn-relay" {
            Some(turn_cfg.effective_turn_bitrate_cap())
        } else {
            None
        };
        p2p_established.store(true, Ordering::Release);
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: final_transport,
            rtt_ms: final_rtt,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_tx.send(WsOut::Text(txt)).await;
        }
        spawn_host_p2p_udp_pump(
            state,
            final_sock,
            final_addr,
            zk.session_key,
            session_cancel,
            turn_cap,
        );
        return;
    }

    // Direct P2P UDP blocked by Symmetric/Multi-IP NAT — fallback automatically to TURN Relay if configured.
    if !local_only && consent.public_stun && !session_cancel.load(Ordering::Acquire) {
        if let Some(creds) = fetch_turn_credentials(&coord_url, &turn_cfg).await {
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
                    DIR_HOST_TO_CLIENT,
                    &[alloc.relayed_addr],
                ) {
                    let msg = ZkTurnOfferMsg {
                        kind: "zk_turn_offer".to_string(),
                        enc_addr_hex,
                    };
                    if let Ok(txt) = serde_json::to_string(&msg) {
                        let _ = ws_tx.send(WsOut::Text(txt)).await;
                    }
                    let mut peer_relayed: Option<SocketAddr> = None;
                    let td = Instant::now() + Duration::from_secs(6);
                    while Instant::now() < td && !session_cancel.load(Ordering::Acquire) {
                        let rem = td.saturating_duration_since(Instant::now());
                        match tokio::time::timeout(rem, peer_sig_rx.recv()).await {
                            Ok(Some(HostPeerSignal::TurnAddr(addr))) => {
                                peer_relayed = Some(addr);
                                break;
                            }
                            Ok(Some(_)) => continue,
                            _ => break,
                        }
                    }
                    if let Some(pr) = peer_relayed {
                        if let Some((sock, bridge_addr, rtt_ms)) = bind_and_verify_turn_relay(
                            alloc,
                            pr,
                            &zk.punch_token,
                            Arc::clone(&session_cancel),
                        )
                        .await
                        {
                            if !session_cancel.load(Ordering::Acquire) {
                                p2p_established.store(true, Ordering::Release);
                                let ready = WanReadyMsg {
                                    kind: "wan_ready".to_string(),
                                    transport: "turn-relay".to_string(),
                                    rtt_ms,
                                };
                                if let Ok(txt) = serde_json::to_string(&ready) {
                                    let _ = ws_tx.send(WsOut::Text(txt)).await;
                                }
                                spawn_host_p2p_udp_pump(
                                    state,
                                    sock,
                                    bridge_addr,
                                    zk.session_key,
                                    session_cancel,
                                    Some(turn_cfg.effective_turn_bitrate_cap()),
                                );
                                return;
                            }
                        }
                    }
                }
            }
        }
    }

    let fail = serde_json::json!({
        "type": "wan_p2p_failed",
        "error": "Không đục lỗ P2P UDP trực tiếp được (NAT chặn). Video/Audio không đi qua Coordinator."
    })
    .to_string();
    let _ = ws_tx.send(WsOut::Text(fail)).await;
}

async fn handle_host_wan_hello(
    state: AppState,
    coord_url: String,
    code: String,
    pin: String,
    hello: WanHelloMsg,
    ws_tx: mpsc::Sender<WsOut>,
    session_cancel: Arc<AtomicBool>,
    p2p_established: Arc<AtomicBool>,
) {
    let token_bytes = match hex::decode(&hello.session_token_hex) {
        Ok(b) if b.len() == 16 => b,
        _ => return,
    };
    let mut token = [0u8; 16];
    token.copy_from_slice(&token_bytes);
    let key = derive_wan_key(&code, &pin, &hello.session_token_hex);

    let local_only = is_local_coord(&coord_url);
    let sockets = match PunchSockets::bind(local_only).await {
        Ok(s) => s,
        Err(_) => return,
    };
    let consent = state.consent.lock().unwrap().clone();
    let udp_candidates = if hello.udp_candidates.is_empty() {
        Vec::new()
    } else {
        gather_udp_candidates(&sockets, local_only, &consent).await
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
        punch_dual_stack_candidates(
            sockets,
            &hello.udp_candidates,
            &token,
            Duration::from_millis(5500),
            !local_only,
        )
        .await
        .ok()
    } else {
        None
    };

    if session_cancel.load(Ordering::Acquire) {
        return;
    }

    if let Some(punch) = punch_res {
        p2p_established.store(true, Ordering::Release);
        let ready = WanReadyMsg {
            kind: "wan_ready".to_string(),
            transport: "p2p-udp".to_string(),
            rtt_ms: punch.rtt_ms,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_tx.send(WsOut::Text(txt)).await;
        }
        spawn_host_p2p_udp_pump(state, punch.socket, punch.peer_addr, key, session_cancel, None);
    } else {
        let fail = serde_json::json!({
            "type": "wan_p2p_failed",
            "error": "Không đục lỗ P2P UDP trực tiếp được (NAT chặn). Video/Audio không đi qua Coordinator."
        })
        .to_string();
        let _ = ws_tx.send(WsOut::Text(fail)).await;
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
        let p2p_established = Arc::new(AtomicBool::new(false));
        let mut pending_zk: Option<PendingZkAuth> = None;
        let mut pending_sig_peer: Option<([u8; 16], mpsc::Sender<HostPeerSignal>)> = None;
        while !cancel_bg.load(Ordering::Acquire) {
            if state.host.lock().unwrap().is_none() {
                break;
            }
            let (reader, writer) = match connect_ws(&ws_url, Duration::from_secs(5)).await {
                Ok(pair) => pair,
                Err(e) => {
                    tracing::warn!("WAN host agent WS connect failed: {e}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
            };
            let mut ws_in_rx = spawn_ws_reader_chan(reader);
            let (ws_tx, ws_rx) = mpsc::channel::<WsOut>(128);
            let writer_task = tokio::spawn(run_ws_writer_task(writer, ws_rx));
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
                                    if kind == "zk_hello" {
                                        if let Ok(hello) = serde_json::from_value::<ZkHelloMsg>(val) {
                                            if let (Ok(cp_vec), Ok(cn_vec)) = (hex::decode(&hello.c_pub), hex::decode(&hello.c_nonce)) {
                                                if cp_vec.len() == 32 && cn_vec.len() == 16 {
                                                    let mut c_pub = [0u8; 32];
                                                    let mut c_nonce = [0u8; 16];
                                                    c_pub.copy_from_slice(&cp_vec);
                                                    c_nonce.copy_from_slice(&cn_vec);
                                                    let auth_mode = hello.auth_mode.unwrap_or_else(|| "pin".to_string());
                                                    let secret = if auth_mode == "ticket" {
                                                        let t_guard = state.host_one_time_ticket.lock().unwrap();
                                                        if let Some((ref t, created)) = *t_guard {
                                                            if created.elapsed() < Duration::from_secs(300) {
                                                                format!("ot:{t}")
                                                            } else {
                                                                "ot:expired-invalid".to_string()
                                                            }
                                                        } else {
                                                            "ot:missing-invalid".to_string()
                                                        }
                                                    } else {
                                                        state.host_pin.lock().unwrap().clone().unwrap_or_else(|| pin.clone())
                                                    };
                                                    if let Some((h_priv, h_pub)) = generate_x25519_ephemeral() {
                                                        if let Some(shared) = derive_x25519_shared(&h_priv, &c_pub) {
                                                            let mut h_nonce = [0u8; 16];
                                                            rand::thread_rng().fill_bytes(&mut h_nonce);
                                                            let zk = derive_zk_material(&shared, &code, &secret, &c_nonce, &h_nonce);
                                                            pending_zk = Some(PendingZkAuth {
                                                                zk: zk.clone(),
                                                                auth_mode,
                                                                created_at: Instant::now(),
                                                            });
                                                            let ch = ZkChallengeMsg {
                                                                kind: "zk_challenge".to_string(),
                                                                h_pub: hex::encode(h_pub),
                                                                h_nonce: hex::encode(h_nonce),
                                                                host_proof: hex::encode(zk.host_proof),
                                                            };
                                                            if let Ok(ch_txt) = serde_json::to_string(&ch) {
                                                                let _ = ws_tx.send(WsOut::Text(ch_txt)).await;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    } else if kind == "zk_auth_abort" {
                                        pending_zk = None;
                                        pending_sig_peer = None;
                                        let _ = ws_tx.send(WsOut::Text(r#"{"type":"zk_auth_failed","reason":"Proof aborted"}"#.to_string())).await;
                                        continue;
                                    } else if kind == "zk_verify_ice" {
                                        let mut verified = None;
                                        if let (Ok(vmsg), Some(pending)) = (serde_json::from_value::<ZkVerifyIceMsg>(val), pending_zk.take()) {
                                            if pending.created_at.elapsed() <= Duration::from_secs(10) {
                                                if let Ok(cp) = hex::decode(&vmsg.client_proof) {
                                                    if cp.len() == 32 {
                                                        let mut rx_proof = [0u8; 32];
                                                        rx_proof.copy_from_slice(&cp);
                                                        if ct_eq_32(&pending.zk.client_proof, &rx_proof) {
                                                            if let Some(cands) = decrypt_ice_candidates(&pending.zk.session_key, DIR_CLIENT_TO_HOST, &vmsg.enc_ice_hex) {
                                                                verified = Some((pending, cands));
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let Some((pending, client_cands)) = verified {
                                            if pending.auth_mode == "ticket" {
                                                *state.host_one_time_ticket.lock().unwrap() = None;
                                            }
                                            if let Some(prev) = active_session.take() {
                                                prev.store(true, Ordering::Release);
                                            }
                                            p2p_established.store(false, Ordering::Release);
                                            let sc = Arc::new(AtomicBool::new(false));
                                            active_session = Some(Arc::clone(&sc));
                                            let (sig_tx, sig_rx) = mpsc::channel::<HostPeerSignal>(8);
                                            pending_sig_peer = Some((pending.zk.session_key, sig_tx));
                                            tokio::spawn(handle_host_zk_verified(
                                                state.clone(),
                                                coord_url.clone(),
                                                pending.zk,
                                                client_cands,
                                                ws_tx.clone(),
                                                sig_rx,
                                                sc,
                                                Arc::clone(&p2p_established),
                                            ));
                                        } else {
                                            let _ = ws_tx.send(WsOut::Text(r#"{"type":"zk_auth_failed","reason":"Invalid PIN or invite proof"}"#.to_string())).await;
                                        }
                                        continue;
                                    } else if kind == "zk_probe_start" {
                                        if let Some((_, ref tx)) = pending_sig_peer {
                                            let _ = tx.try_send(HostPeerSignal::ProbeStart);
                                        }
                                        continue;
                                    } else if kind == "zk_turn_offer" {
                                        if let Ok(tmsg) = serde_json::from_value::<ZkTurnOfferMsg>(val) {
                                            if let Some((sess_key, ref tx)) = pending_sig_peer {
                                                if let Some(addrs) = decrypt_ice_candidates(
                                                    &sess_key,
                                                    DIR_CLIENT_TO_HOST,
                                                    &tmsg.enc_addr_hex,
                                                ) {
                                                    if let Some(&addr) = addrs.first() {
                                                        let _ = tx.try_send(HostPeerSignal::TurnAddr(addr));
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    } else if kind == "wan_ready" {
                                        if let Ok(rmsg) = serde_json::from_value::<WanReadyMsg>(val) {
                                            if let Some((_, ref tx)) = pending_sig_peer {
                                                let _ = tx.try_send(HostPeerSignal::WanReady(rmsg.transport));
                                            }
                                        }
                                        continue;
                                    } else if kind == "wan_hello" {
                                        if let Ok(hello) = serde_json::from_value::<WanHelloMsg>(val) {
                                            if let Some(prev) = active_session.take() {
                                                prev.store(true, Ordering::Release);
                                            }
                                            p2p_established.store(false, Ordering::Release);
                                            let sc = Arc::new(AtomicBool::new(false));
                                            active_session = Some(Arc::clone(&sc));
                                            let active_pin = state.host_pin.lock().unwrap().clone().unwrap_or_else(|| pin.clone());
                                            tokio::spawn(handle_host_wan_hello(
                                                state.clone(),
                                                coord_url.clone(),
                                                code.clone(),
                                                active_pin,
                                                hello,
                                                ws_tx.clone(),
                                                sc,
                                                Arc::clone(&p2p_established),
                                            ));
                                        }
                                        continue;
                                    } else if kind == "client_disconnected" {
                                        pending_zk = None;
                                        pending_sig_peer = None;
                                        if !p2p_established.load(Ordering::Acquire) {
                                            if let Some(prev) = active_session.take() {
                                                prev.store(true, Ordering::Release);
                                            }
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
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        if let Some(ref pending) = pending_zk {
                            if pending.created_at.elapsed() >= Duration::from_secs(7) {
                                pending_zk = None;
                                let _ = ws_tx.send(WsOut::Text(r#"{"type":"zk_auth_failed","reason":"Verification timed out"}"#.to_string())).await;
                            }
                        }
                    }
                }
            }

            pending_zk = None;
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

    let mut challenge_opt: Option<ZkChallengeMsg> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    let retry_at = Instant::now() + Duration::from_millis(3500);
    let mut resent_hello = false;
    while Instant::now() < deadline {
        if !resent_hello && Instant::now() >= retry_at {
            resent_hello = true;
            let _ = writer.send_text(&hello_json).await;
        }
        let next_tick = if !resent_hello && retry_at < deadline {
            retry_at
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
                return Err((StatusCode::BAD_GATEWAY, "Coordinator WS đóng kết nối trước zk_challenge".to_string()));
            }
            Err(_) => {
                if !resent_hello && Instant::now() >= retry_at {
                    resent_hello = true;
                    let _ = writer.send_text(&hello_json).await;
                } else {
                    break;
                }
            }
        }
    }

    let Some(ch) = challenge_opt else {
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

    // Step 3b: Verify Host key-confirmation BEFORE gathering or revealing any Client IP!
    if !ct_eq_32(&zk.host_proof, &rx_host_proof) {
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

    let local_only = is_local_coord(coord_url);
    let sockets = PunchSockets::bind(local_only)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("UDP bind failed: {e}")))?;
    let consent = state.consent.lock().unwrap().clone();
    let udp_candidates = if allow_udp_punch {
        gather_udp_candidates(&sockets, local_only, &consent).await
    } else {
        Vec::new()
    };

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
    let cancel = Arc::new(AtomicBool::new(false));
    let mut active_transport = "p2p-udp".to_string();
    let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
    let (sock, mut peer_addr, rtt_ms) = if let Some(punch) = punch_res {
        let mut chosen_sock = punch.socket;
        let mut chosen_addr = punch.peer_addr;
        let mut chosen_rtt = punch.rtt_ms;

        if turn_cfg.smart_probe_enabled
            && punch.rtt_ms >= SMART_PROBE_RTT_THRESHOLD_MS
            && !local_only
            && consent.public_stun
        {
            let _ = writer.send_text(r#"{"type":"zk_probe_start"}"#).await;
            let mut turn_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
            if let Some(creds) = fetch_turn_credentials(coord_url, &turn_cfg).await {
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
        if !local_only && consent.public_stun {
            if let Some(creds) = fetch_turn_credentials(coord_url, &turn_cfg).await {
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
            let _ = writer
                .send_text(
                    r#"{"type":"wan_p2p_failed","error":"Không đục lỗ P2P UDP trực tiếp được (NAT chặn). Video/Audio không đi qua Coordinator."}"#,
                )
                .await;
            let _ = writer.close().await;
            return Err((
                StatusCode::BAD_GATEWAY,
                "Không thể thiết lập P2P UDP trực tiếp hoặc TURN Relay (NAT/Tường lửa chặn). Hãy cấu hình Cloudflare TURN trên Coordinator hoặc dùng cùng mạng LAN / Tailscale.".to_string(),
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
        let ping_base = Instant::now();
        let mut pending_ping: Option<(u64, Instant)> = None;
        let mut seq = 1u64;
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));
        let mut arq_tick = tokio::time::interval(Duration::from_millis(25));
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
                                    if let Some(frame_bytes) = reasm.push_media_chunk(&pt) {
                                        let _ = from_tx.send(RemoteWsMsg::Binary(frame_bytes));
                                    }
                                }
                                PKT_FEC => {
                                    if let Some(frame_bytes) = reasm.push_fec_chunk(&pt) {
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
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if v.get("t").and_then(|x| x.as_str()) == Some("start") {
                            if let Some(br) = v.get("bitrate").and_then(|x| x.as_u64()) {
                                abr.set_user_cap(br as u32);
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
                _ = abr_tick.tick() => {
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
                    let dec = abr.on_interval(reasm.take_loss_snapshot(), now);
                    if let Some(kbps) = dec.new_bitrate_kbps {
                        let abr_txt = format!(r#"{{"t":"abr","kbps":{kbps}}}"#);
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

pub fn cleanup_remote_sessions(map: &Arc<Mutex<HashMap<String, RemoteWanSession>>>) {
    let mut guard = map.lock().unwrap();
    guard.retain(|_, s| !s.cancel.load(Ordering::Acquire));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc7748_x25519_shared_secret_and_zk_derivation_vectors() {
        let alice_priv = hex::decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").unwrap();
        let alice_pub = hex::decode("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a").unwrap();
        let bob_priv = hex::decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb").unwrap();
        let bob_pub = hex::decode("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f").unwrap();
        let expected_shared: [u8; 32] = hex::decode("4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742")
            .unwrap()
            .try_into()
            .unwrap();

        let a_sk = PKey::private_key_from_raw_bytes(&alice_priv, Id::X25519).unwrap();
        let b_sk = PKey::private_key_from_raw_bytes(&bob_priv, Id::X25519).unwrap();
        assert_eq!(a_sk.raw_public_key().unwrap(), alice_pub);
        assert_eq!(b_sk.raw_public_key().unwrap(), bob_pub);

        let a_pk_arr: [u8; 32] = alice_pub.try_into().unwrap();
        let b_pk_arr: [u8; 32] = bob_pub.try_into().unwrap();
        let s1 = derive_x25519_shared(&a_sk, &b_pk_arr).unwrap();
        let s2 = derive_x25519_shared(&b_sk, &a_pk_arr).unwrap();
        assert_eq!(s1, expected_shared);
        assert_eq!(s2, expected_shared);

        let c_nonce = [0x11u8; 16];
        let h_nonce = [0x22u8; 16];
        let zk = derive_zk_material(&s1, "515737209", "482910", &c_nonce, &h_nonce);
        assert!(ct_eq_32(&zk.host_proof, &zk.host_proof));
        assert!(!ct_eq_32(&zk.host_proof, &zk.client_proof));

        let cands = vec!["127.0.0.1:50000".parse().unwrap()];
        let enc = encrypt_ice_candidates(&zk.session_key, DIR_HOST_TO_CLIENT, &cands).unwrap();
        assert_eq!(decrypt_ice_candidates(&zk.session_key, DIR_HOST_TO_CLIENT, &enc).unwrap(), cands);
        assert!(decrypt_ice_candidates(&zk.session_key, DIR_CLIENT_TO_HOST, &enc).is_none());

        let wrong_zk = derive_zk_material(&s1, "515737209", "482911", &c_nonce, &h_nonce);
        assert!(decrypt_ice_candidates(&wrong_zk.session_key, DIR_HOST_TO_CLIENT, &enc).is_none());
    }

    #[test]
    fn udp_reassembler_recovers_dropped_chunk_via_rs_fec_without_duplicate() {
        let payload: Vec<u8> = (0..5000).map(|i| ((i * 29 + 3) % 251) as u8).collect();
        let chunks: Vec<&[u8]> = payload.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
        let k = chunks.len() as u16;
        assert_eq!(k, 5);
        let m = lantern_net::fec::parity_count_for_frame(chunks.len(), 25, true, false);
        assert_eq!(m, 2);
        let parities = lantern_net::fec::rs_encode_parity(&chunks, MAX_UDP_CHUNK_PAYLOAD, m);
        let orig_len_le = (payload.len() as u32).to_le_bytes();

        let mut reasm = UdpFrameReassembler::new();
        // Drop data chunks 1 and 4 (last short chunk), feed remaining chunks 0, 2, 3
        for idx in [0usize, 2, 3] {
            let pkt = build_lp_packet(PKT_MEDIA, 1, 42, idx as u16, k, 1, 0, 99_000, chunks[idx]);
            assert!(reasm.push_media_chunk(&pkt).is_none());
        }
        // First parity shard is enough to cover 1 missing? No, 2 missing -> still None after p=0
        let mut p0 = vec![m as u8, 0];
        p0.extend_from_slice(&orig_len_le);
        p0.extend_from_slice(&parities[0]);
        assert!(reasm
            .push_fec_chunk(&build_lp_packet(PKT_FEC, 1, 42, 0, k, 1, 0, 99_000, &p0))
            .is_none());

        // Second parity shard p=1 triggers immediate 0-RTT recovery
        let mut p1 = vec![m as u8, 0];
        p1.extend_from_slice(&orig_len_le);
        p1.extend_from_slice(&parities[1]);
        let recovered = reasm
            .push_fec_chunk(&build_lp_packet(PKT_FEC, 1, 42, 1, k, 1, 0, 99_000, &p1))
            .expect("should recover frame 42 via RS FEC");
        assert_eq!(recovered[0], 1);
        assert_eq!(&recovered[12..], payload.as_slice());

        // Trailing late data chunk 1 must be ignored without emitting a duplicate frame
        let late = build_lp_packet(PKT_MEDIA, 1, 42, 1, k, 1, 0, 99_000, chunks[1]);
        assert!(reasm.push_media_chunk(&late).is_none());

        let snap = reasm.take_loss_snapshot();
        assert_eq!(snap.video_frames_completed, 1);
        assert_eq!(snap.video_frames_dropped, 0);
        assert_eq!(snap.chunks_lost, 2);
    }
}

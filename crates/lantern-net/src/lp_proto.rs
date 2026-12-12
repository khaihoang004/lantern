use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;

use crate::abr::FrameLossSnapshot;
use crate::fec::{rs_recover_frame, FEC_SUBHDR_LEN, MAX_DATA_SHARDS, MAX_PARITY_SHARDS};
use crate::interfaces::{list_ranked_interfaces, InterfaceKind};
use crate::portmap::try_map_udp_port;
use crate::punch::{punch_udp_candidates, PunchSockets};
use crate::stun::{probe_stun_on_socket, DEFAULT_STUN_SERVERS};
use crate::turn::{spawn_turn_udp_bridge, TurnAllocation};

pub const LP_MAGIC: &[u8; 2] = b"LP";
pub const PKT_MEDIA: u8 = 1;
pub const PKT_CTRL: u8 = 2;
pub const PKT_KEEPALIVE: u8 = 3;
pub const PKT_CTRL_ACK: u8 = 4;
pub const PKT_FEC: u8 = 5;
pub const LP_HEADER_LEN: usize = 22;
pub const MAX_UDP_CHUNK_PAYLOAD: usize = 1160;
pub const DIR_HOST_TO_CLIENT: u32 = 1;
pub const DIR_CLIENT_TO_HOST: u32 = 2;

#[derive(Serialize, Deserialize)]
pub struct WanHelloMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub session_token_hex: String,
    pub udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
pub struct WanOfferMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub session_token_hex: String,
    pub udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
pub struct WanReadyMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub transport: String,
    pub rtt_ms: u32,
}

#[derive(Serialize, Deserialize)]
pub struct ZkHelloMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub c_pub: String,
    pub c_nonce: String,
    #[serde(default)]
    pub auth_mode: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct ZkChallengeMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub h_pub: String,
    pub h_nonce: String,
    pub host_proof: String,
}

#[derive(Serialize, Deserialize)]
pub struct ZkVerifyIceMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub client_proof: String,
    pub enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
pub struct ZkIceOfferMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
pub struct ZkTurnOfferMsg {
    #[serde(rename = "type")]
    pub kind: String,
    pub enc_addr_hex: String,
}

#[derive(Serialize, Deserialize)]
pub struct EncryptedIcePayload {
    pub udp_candidates: Vec<SocketAddr>,
}

pub fn is_local_coord(coord_url: &str) -> bool {
    let lower = coord_url.to_ascii_lowercase();
    lower.contains("://127.0.0.1") || lower.contains("://localhost") || lower.contains("://[::1]")
}

pub fn build_coord_ws_url(coord_url: &str, code: &str, query: &str) -> String {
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

pub fn derive_wan_key(code: &str, pin: &str, token_hex: &str) -> [u8; 16] {
    let digest = Sha256::digest(format!("lantern-wan-p2p-v1:{code}:{pin}:{token_hex}").as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

pub fn derive_room_p2p_key(room_code: &str, token_hex: &str) -> [u8; 16] {
    let digest = Sha256::digest(format!("lantern-room-p2p-v1:{room_code}:{token_hex}").as_bytes());
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZkMaterial {
    pub session_key: [u8; 16],
    pub punch_token: [u8; 16],
    pub host_proof: [u8; 32],
    pub client_proof: [u8; 32],
}

pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

pub fn derive_zk_material(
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
    let master: [u8; 32] = Sha256::digest(&master_in).into();

    let sub = |label: &[u8]| -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(label);
        h.update(master);
        h.finalize().into()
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

#[allow(clippy::too_many_arguments)]
pub fn build_lp_packet(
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedMediaFrame {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub ts_us: u64,
    pub payload: Vec<u8>,
}

impl DecodedMediaFrame {
    pub fn into_wire_packet(self) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(12 + self.payload.len());
        pkt.push(self.kind);
        pkt.push(self.flags);
        pkt.push(self.codec);
        pkt.push(0);
        pkt.extend_from_slice(&self.ts_us.to_le_bytes());
        pkt.extend_from_slice(&self.payload);
        pkt
    }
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
    created_at: Instant,
}

#[derive(Default)]
struct KindReassembler {
    frames: BTreeMap<u32, PartialFrame>,
    completed_frames: BTreeSet<u32>,
    newest_id: u32,
}

pub struct UdpFrameReassembler {
    by_kind: BTreeMap<u8, KindReassembler>,
    chunks_received: u32,
    chunks_lost: u32,
    video_frames_completed: u32,
    video_frames_dropped: u32,
}

impl Default for UdpFrameReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl UdpFrameReassembler {
    pub fn new() -> Self {
        Self {
            by_kind: BTreeMap::new(),
            chunks_received: 0,
            chunks_lost: 0,
            video_frames_completed: 0,
            video_frames_dropped: 0,
        }
    }

    pub fn take_loss_snapshot(&mut self) -> FrameLossSnapshot {
        let snap = FrameLossSnapshot {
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
        let window: u32 = if kind == 1 || kind == 3 { 8 } else { 12 };
        let hard_window: u32 = window.saturating_mul(2);
        let now = Instant::now();
        let kr = self.by_kind.entry(kind).or_default();

        if frame_id > kr.newest_id {
            // Only count large unrecoverable jumps (beyond reorder window) immediately;
            // smaller out-of-order jumps are resolved accurately when frames complete or evict.
            if kr.newest_id > 0 && frame_id > kr.newest_id.saturating_add(window) {
                let skipped = (frame_id - kr.newest_id - window).min(32);
                self.chunks_lost = self.chunks_lost.saturating_add(skipped);
                if kind == 1 {
                    self.video_frames_dropped = self.video_frames_dropped.saturating_add(skipped);
                }
            }
            kr.newest_id = frame_id;
        }
        if kr.completed_frames.contains(&frame_id)
            || frame_id.saturating_add(hard_window) < kr.newest_id
        {
            return false;
        }
        let newest = kr.newest_id;
        let mut evicted_lost = 0u32;
        let mut evicted_vdrop = 0u32;
        kr.frames.retain(|&fid, pf| {
            let within_window = fid.saturating_add(window) >= newest;
            let within_grace = fid.saturating_add(hard_window) >= newest
                && now.duration_since(pf.created_at) < Duration::from_millis(120);
            if within_window || within_grace {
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
        kr.completed_frames
            .retain(|&fid| fid.saturating_add(32) >= newest);
        true
    }

    fn try_finish_partial(&mut self, kind: u8, frame_id: u32) -> Option<DecodedMediaFrame> {
        let kr = self.by_kind.get_mut(&kind)?;
        let can_complete = kr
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
        let done = kr.frames.remove(&frame_id)?;
        let mut lost_data = 0u32;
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
            let recovered =
                rs_recover_frame(&done.chunks, &done.parity_chunks, k, m, orig_len)?;
            lost_data = done.total_chunks.saturating_sub(done.received) as u32;
            recovered
        };

        kr.completed_frames.insert(frame_id);
        if lost_data > 0 {
            self.chunks_lost = self.chunks_lost.saturating_add(lost_data);
        }
        if done.kind == 1 {
            self.video_frames_completed = self.video_frames_completed.saturating_add(1);
        }
        Some(DecodedMediaFrame {
            kind: done.kind,
            flags: done.flags,
            codec: done.codec,
            ts_us: done.ts_us,
            payload: merged,
        })
    }

    pub fn push_media_chunk(&mut self, pt: &[u8]) -> Option<DecodedMediaFrame> {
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

        let kr = self.by_kind.entry(kind).or_default();
        if total_chunks == 1 {
            kr.frames.remove(&frame_id);
            kr.completed_frames.insert(frame_id);
            if kind == 1 {
                self.video_frames_completed = self.video_frames_completed.saturating_add(1);
            }
            return Some(DecodedMediaFrame {
                kind,
                flags,
                codec,
                ts_us,
                payload: payload.to_vec(),
            });
        }

        let entry = kr.frames.entry(frame_id).or_insert_with(|| PartialFrame {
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
            created_at: Instant::now(),
        });
        if entry.total_chunks != total_chunks {
            return None;
        }
        let idx = chunk_idx as usize;
        if entry.chunks[idx].is_none() {
            entry.chunks[idx] = Some(payload.to_vec());
            entry.received += 1;
        }
        self.try_finish_partial(kind, frame_id)
    }

    pub fn push_fec_chunk(&mut self, pt: &[u8]) -> Option<DecodedMediaFrame> {
        if pt.len() < LP_HEADER_LEN + FEC_SUBHDR_LEN || &pt[..2] != LP_MAGIC || pt[2] != PKT_FEC {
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
        let parity_payload = &sub[FEC_SUBHDR_LEN..];

        if k == 0
            || k as usize > MAX_DATA_SHARDS
            || m == 0
            || m as usize > MAX_PARITY_SHARDS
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

        let kr = self.by_kind.entry(kind).or_default();
        let entry = kr.frames.entry(frame_id).or_insert_with(|| PartialFrame {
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
            created_at: Instant::now(),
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
        self.try_finish_partial(kind, frame_id)
    }

    pub fn push_media_chunk_wire(&mut self, pt: &[u8]) -> Option<Vec<u8>> {
        self.push_media_chunk(pt).map(DecodedMediaFrame::into_wire_packet)
    }

    pub fn push_fec_chunk_wire(&mut self, pt: &[u8]) -> Option<Vec<u8>> {
        self.push_fec_chunk(pt).map(DecodedMediaFrame::into_wire_packet)
    }
}

pub fn clamp_ctrl_json_bitrate(txt: &str, cap_kbps: u32) -> String {
    if !txt.contains("\"start\"") && !txt.contains("\"abr\"") {
        return txt.to_string();
    }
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

pub async fn bind_and_verify_turn_relay(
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

#[derive(Clone, Copy, Debug)]
pub struct GatherCandidatesOptions {
    pub local_only: bool,
    pub public_stun: bool,
    pub stun_timeout_ms: u64,
    pub router_portmap: bool,
}

pub async fn gather_udp_candidates_with_filter<F>(
    sockets: &PunchSockets,
    opts: GatherCandidatesOptions,
    allow_vpn: F,
) -> Vec<SocketAddr>
where
    F: Fn(Option<&str>) -> bool,
{
    let Ok(local_v4) = sockets.v4.local_addr() else {
        return Vec::new();
    };
    let port_v4 = local_v4.port();
    let port_v6 = sockets.v6.as_ref().and_then(|s| s.local_addr().ok()).map(|a| a.port());
    let mut cands = Vec::new();
    if opts.local_only {
        cands.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_v4));
        return cands;
    }
    for iface in list_ranked_interfaces() {
        let allowed_iface = match iface.kind {
            InterfaceKind::PhysicalLan | InterfaceKind::PublicIpv4 | InterfaceKind::GlobalIpv6 => {
                true
            }
            InterfaceKind::OverlayVpn => allow_vpn(iface.vpn_provider.as_deref()),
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
    let stun_fut = async {
        if opts.public_stun {
            Some(
                probe_stun_on_socket(
                    &sockets.v4,
                    DEFAULT_STUN_SERVERS,
                    Duration::from_millis(opts.stun_timeout_ms),
                )
                .await,
            )
        } else {
            None
        }
    };
    let portmap_fut = async {
        if opts.router_portmap {
            try_map_udp_port(port_v4, 300, Duration::from_millis(250)).await
        } else {
            None
        }
    };
    let (stun_opt, pm_opt) = tokio::join!(stun_fut, portmap_fut);
    if let Some(stun) = stun_opt {
        for sa in stun.predicted_candidates() {
            if !cands.contains(&sa) {
                cands.push(sa);
            }
        }
    }
    if let Some(pm) = pm_opt {
        let sa = SocketAddr::new(pm.external_ip, pm.external_port);
        if !cands.contains(&sa) {
            cands.push(sa);
        }
    }
    cands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fec::rs_encode_parity;

    #[test]
    fn zk_material_deterministic_and_ct_eq() {
        let shared = [0x42u8; 32];
        let c_nonce = [0x11u8; 16];
        let h_nonce = [0x22u8; 16];
        let m1 = derive_zk_material(&shared, "123456789", "654321", &c_nonce, &h_nonce);
        let m2 = derive_zk_material(&shared, "123456789", "654321", &c_nonce, &h_nonce);
        let m3 = derive_zk_material(&shared, "123456789", "000000", &c_nonce, &h_nonce);
        assert_eq!(m1, m2);
        assert_ne!(m1, m3);
        assert!(ct_eq_32(&m1.host_proof, &m2.host_proof));
        assert!(!ct_eq_32(&m1.host_proof, &m3.host_proof));

        let k1 = derive_wan_key("123456789", "654321", "deadbeef");
        let k2 = derive_wan_key("123456789", "654321", "deadbeef");
        assert_eq!(k1, k2);
        assert_ne!(k1, derive_room_p2p_key("123456789", "deadbeef"));

        assert!(is_local_coord("https://127.0.0.1:8443"));
        assert!(is_local_coord("http://localhost:8080"));
        assert!(!is_local_coord("https://coord.example.com"));
        assert_eq!(
            build_coord_ws_url("https://coord.example.com/", "123", "role=host"),
            "wss://coord.example.com/v1/ws/123?role=host"
        );
    }

    #[test]
    fn clamp_ctrl_json_bitrate_clamps_start_and_abr_only() {
        let start = r#"{"t":"start","bitrate":15000,"fps":60}"#;
        let clamped_start = clamp_ctrl_json_bitrate(start, 4000);
        let v_start: serde_json::Value = serde_json::from_str(&clamped_start).unwrap();
        assert_eq!(v_start["bitrate"], 4000);
        assert_eq!(v_start["fps"], 60);

        let low_start = r#"{"t":"start","bitrate":2000}"#;
        assert_eq!(clamp_ctrl_json_bitrate(low_start, 4000), low_start);

        let abr = r#"{"t":"abr","kbps":8000}"#;
        let clamped_abr = clamp_ctrl_json_bitrate(abr, 3500);
        let v_abr: serde_json::Value = serde_json::from_str(&clamped_abr).unwrap();
        assert_eq!(v_abr["kbps"], 3500);

        let other = r#"{"t":"ping","bitrate":99999}"#;
        assert_eq!(clamp_ctrl_json_bitrate(other, 1000), other);
        assert_eq!(clamp_ctrl_json_bitrate("not json", 1000), "not json");
    }

    #[test]
    fn reassembler_recovers_frame_with_rs_fec_and_wire_packet() {
        let payload: Vec<u8> = (0..5000u32).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let chunks: Vec<&[u8]> = payload.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
        let k = chunks.len() as u16;
        assert_eq!(k, 5);
        let m = 2usize;
        let parities = rs_encode_parity(&chunks, MAX_UDP_CHUNK_PAYLOAD, m);
        let orig_len_le = (payload.len() as u32).to_le_bytes();

        let mut reasm = UdpFrameReassembler::new();
        // Drop data chunks 1 and 3, deliver 0, 2, 4
        for (idx, chunk) in chunks.iter().enumerate() {
            if idx == 1 || idx == 3 {
                continue;
            }
            let pkt = build_lp_packet(PKT_MEDIA, 1, 42, idx as u16, k, 1, 0, 99_000, chunk);
            assert!(reasm.push_media_chunk(&pkt).is_none());
        }
        // Feed first parity shard -> still missing 1 shard
        let mut p0 = vec![m as u8, 0];
        p0.extend_from_slice(&orig_len_le);
        p0.extend_from_slice(&parities[0]);
        assert!(reasm
            .push_fec_chunk(&build_lp_packet(PKT_FEC, 1, 42, 0, k, 1, 0, 99_000, &p0))
            .is_none());

        // Feed second parity shard -> recovers full frame via wire packet wrapper
        let mut p1 = vec![m as u8, 0];
        p1.extend_from_slice(&orig_len_le);
        p1.extend_from_slice(&parities[1]);
        let wire = reasm
            .push_fec_chunk_wire(&build_lp_packet(PKT_FEC, 1, 42, 1, k, 1, 0, 99_000, &p1))
            .expect("frame recovered by RS FEC");
        assert_eq!(wire[0], 1); // kind = video
        assert_eq!(wire[1], 1); // flags = keyframe
        assert_eq!(wire[2], 0); // codec = 0
        assert_eq!(u64::from_le_bytes(wire[4..12].try_into().unwrap()), 99_000);
        assert_eq!(&wire[12..], &payload[..]);

        // Late duplicate chunk is ignored
        let late = build_lp_packet(PKT_MEDIA, 1, 42, 1, k, 1, 0, 99_000, chunks[1]);
        assert!(reasm.push_media_chunk(&late).is_none());

        let snap = reasm.take_loss_snapshot();
        assert_eq!(snap.video_frames_completed, 1);
        assert_eq!(snap.chunks_lost, 2);
    }
}

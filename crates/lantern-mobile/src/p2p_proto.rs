use std::net::SocketAddr;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
pub use lantern_net::lp_proto::{
    bind_and_verify_turn_relay, build_lp_packet, clamp_ctrl_json_bitrate, ct_eq_32,
    derive_room_p2p_key, derive_wan_key, derive_zk_material, gather_udp_candidates_with_filter,
    is_local_coord, DecodedMediaFrame, EncryptedIcePayload, GatherCandidatesOptions,
    UdpFrameReassembler, WanHelloMsg, WanOfferMsg, WanReadyMsg, ZkChallengeMsg, ZkHelloMsg,
    ZkIceOfferMsg, ZkMaterial, ZkTurnOfferMsg, ZkVerifyIceMsg, DIR_CLIENT_TO_HOST,
    DIR_HOST_TO_CLIENT, LP_HEADER_LEN, LP_MAGIC, MAX_UDP_CHUNK_PAYLOAD, PKT_CTRL, PKT_CTRL_ACK,
    PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};
use lantern_net::punch::PunchSockets;
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::rand::SystemRandom;

pub fn generate_x25519_ephemeral() -> Option<(EphemeralPrivateKey, [u8; 32])> {
    let rng = SystemRandom::new();
    let priv_key = EphemeralPrivateKey::generate(&X25519, &rng).ok()?;
    let pub_key = priv_key.compute_public_key().ok()?;
    let pub_arr: [u8; 32] = pub_key.as_ref().try_into().ok()?;
    Some((priv_key, pub_arr))
}

pub fn agree_x25519_ephemeral(priv_key: EphemeralPrivateKey, peer_pub: &[u8; 32]) -> Option<[u8; 32]> {
    let peer = UnparsedPublicKey::new(&X25519, peer_pub);
    agreement::agree_ephemeral(priv_key, &peer, |shared| -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(shared);
        out
    })
    .ok()
}

pub fn encrypt_ice_candidates(key: &[u8; 16], dir: u32, cands: &[SocketAddr]) -> Option<String> {
    let raw = serde_json::to_vec(&EncryptedIcePayload {
        udp_candidates: cands.to_vec(),
    })
    .ok()?;
    encrypt_udp_packet(key, dir, 0, &raw).map(hex::encode)
}

pub fn decrypt_ice_candidates(key: &[u8; 16], dir: u32, enc_hex: &str) -> Option<Vec<SocketAddr>> {
    let raw = hex::decode(enc_hex.trim()).ok()?;
    let pt = decrypt_udp_packet(key, dir, &raw)?;
    let parsed: EncryptedIcePayload = serde_json::from_slice(&pt).ok()?;
    Some(parsed.udp_candidates)
}

/// Cached per-session AES-128-GCM cipher avoiding key-schedule + GHASH table setup on every UDP packet.
pub struct UdpCipher {
    cipher: Aes128Gcm,
}

impl UdpCipher {
    pub fn new(key: &[u8; 16]) -> Option<Self> {
        Some(Self {
            cipher: Aes128Gcm::new_from_slice(key).ok()?,
        })
    }

    pub fn encrypt(&self, dir: u32, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes[..4].copy_from_slice(&dir.to_be_bytes());
        nonce_bytes[4..12].copy_from_slice(&seq.to_be_bytes());
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ct_tag = self.cipher.encrypt(nonce, plaintext).ok()?;
        let mut out = Vec::with_capacity(12 + ct_tag.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct_tag);
        Some(out)
    }

    pub fn decrypt(&self, expected_dir: u32, raw: &[u8]) -> Option<Vec<u8>> {
        if raw.len() < 28 {
            return None;
        }
        let dir = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
        if dir != expected_dir {
            return None;
        }
        let nonce = Nonce::from_slice(&raw[..12]);
        self.cipher.decrypt(nonce, &raw[12..]).ok()
    }
}

pub fn encrypt_udp_packet(key: &[u8; 16], dir: u32, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
    UdpCipher::new(key)?.encrypt(dir, seq, plaintext)
}

pub fn decrypt_udp_packet(key: &[u8; 16], expected_dir: u32, raw: &[u8]) -> Option<Vec<u8>> {
    UdpCipher::new(key)?.decrypt(expected_dir, raw)
}

pub async fn gather_udp_candidates(
    sockets: &PunchSockets,
    local_only: bool,
    public_stun: bool,
) -> Vec<SocketAddr> {
    gather_udp_candidates_with_filter(
        sockets,
        GatherCandidatesOptions {
            local_only,
            public_stun,
            stun_timeout_ms: 650,
            router_portmap: false,
        },
        |_| false,
    )
    .await
}

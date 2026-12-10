use std::net::SocketAddr;

use openssl::derive::Deriver;
use openssl::pkey::{Id, PKey, Private};
use openssl::symm::{decrypt_aead, encrypt_aead, Cipher};

use super::EncryptedIcePayload;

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

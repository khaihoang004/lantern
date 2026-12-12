use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) use lantern_net::lp_proto::{
    bind_and_verify_turn_relay, build_coord_ws_url, build_lp_packet, clamp_ctrl_json_bitrate,
    ct_eq_32, derive_room_p2p_key, derive_wan_key, derive_zk_material,
    gather_udp_candidates_with_filter, is_local_coord, EncryptedIcePayload,
    GatherCandidatesOptions, UdpFrameReassembler, WanHelloMsg, WanOfferMsg, WanReadyMsg,
    ZkChallengeMsg, ZkHelloMsg, ZkIceOfferMsg, ZkMaterial, ZkTurnOfferMsg, ZkVerifyIceMsg,
    DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, LP_MAGIC, MAX_UDP_CHUNK_PAYLOAD,
    PKT_CTRL, PKT_CTRL_ACK, PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};
use lantern_net::punch::PunchSockets;
use lantern_net::turn::{TurnConfig, TurnCredentials, TurnResolveMode};
use tokio::sync::{broadcast, mpsc};

use crate::consent::ExternalConsent;
use crate::ws_client::{WsClientReader, WsClientWriter, WsMsg};

mod client_tunnel;
mod crypto;
mod host_agent;

pub use client_tunnel::connect_wan_hybrid;
pub use host_agent::spawn_host_wan_agent;
pub(crate) use crypto::{
    decrypt_ice_candidates, decrypt_udp_packet, derive_x25519_shared, encrypt_ice_candidates,
    encrypt_udp_packet, generate_x25519_ephemeral,
};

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

pub(crate) async fn fetch_turn_credentials_detailed(
    cfg: &TurnConfig,
) -> Result<TurnCredentials, String> {
    match cfg.resolve_mode() {
        TurnResolveMode::Disabled => {
            Err("Cấu hình TURN chưa bật hoặc thiếu địa chỉ/thông tin xác thực hợp lệ.".to_string())
        }
        TurnResolveMode::Direct(creds) => Ok(creds),
        TurnResolveMode::HttpGet { url } => {
            let (status, raw) = crate::updater::http_fetch_with_headers(
                "GET",
                &url,
                &[],
                None,
                Duration::from_secs(5),
            )
            .await
            .map_err(|e| format!("Không gọi được TURN API: {e}"))?;
            if !(200..300).contains(&status) {
                return Err(format!(
                    "TURN API trả về HTTP {status}. Kiểm tra lại URL / Key ID / API Token."
                ));
            }
            TurnCredentials::from_ice_servers_json(&raw).ok_or_else(|| {
                "TURN API phản hồi không có máy chủ TURN UDP (turn:...?transport=udp) hoặc thiếu username/credential.".to_string()
            })
        }
        TurnResolveMode::HttpPostBearer {
            url,
            bearer_token,
            body,
        } => {
            let auth = format!("Bearer {bearer_token}");
            let (status, raw) = crate::updater::http_fetch_with_headers(
                "POST",
                &url,
                &[("Authorization", &auth)],
                Some(body),
                Duration::from_secs(5),
            )
            .await
            .map_err(|e| format!("Không gọi được TURN API: {e}"))?;
            if !(200..300).contains(&status) {
                return Err(format!(
                    "TURN API trả về HTTP {status}. Kiểm tra lại URL / Key ID / API Token."
                ));
            }
            TurnCredentials::from_ice_servers_json(&raw).ok_or_else(|| {
                "TURN API phản hồi không có máy chủ TURN UDP (turn:...?transport=udp) hoặc thiếu username/credential.".to_string()
            })
        }
    }
}

static TURN_CRED_CACHE: OnceLock<Mutex<HashMap<String, (TurnCredentials, Instant)>>> =
    OnceLock::new();
const TURN_CRED_CACHE_TTL: Duration = Duration::from_secs(600);

fn turn_cache_key(cfg: &TurnConfig) -> String {
    format!("{}|{}|{}", cfg.endpoint.trim(), cfg.username.trim(), cfg.secret.len())
}

pub(crate) async fn fetch_turn_credentials(cfg: &TurnConfig) -> Option<TurnCredentials> {
    if !cfg.relay_enabled() {
        return None;
    }
    let key = turn_cache_key(cfg);
    if let Some(cache) = TURN_CRED_CACHE.get() {
        if let Ok(guard) = cache.lock() {
            if let Some((creds, fetched_at)) = guard.get(&key) {
                if fetched_at.elapsed() < TURN_CRED_CACHE_TTL {
                    return Some(creds.clone());
                }
            }
        }
    }
    match fetch_turn_credentials_detailed(cfg).await {
        Ok(creds) => {
            if matches!(
                cfg.resolve_mode(),
                TurnResolveMode::HttpGet { .. } | TurnResolveMode::HttpPostBearer { .. }
            ) {
                let cache = TURN_CRED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
                if let Ok(mut guard) = cache.lock() {
                    guard.insert(key, (creds.clone(), Instant::now()));
                }
            }
            Some(creds)
        }
        Err(err) => {
            tracing::warn!("TURN credential fetch failed: {err}");
            None
        }
    }
}

pub(crate) fn turn_allowed_for_coord(local_only: bool, cfg: &TurnConfig) -> bool {
    if !cfg.relay_enabled() {
        return false;
    }
    if !local_only {
        return true;
    }
    let ep = cfg.endpoint.to_ascii_lowercase();
    ep.contains("127.0.0.1") || ep.contains("localhost")
}

pub(crate) async fn gather_udp_candidates(
    sockets: &PunchSockets,
    local_only: bool,
    consent: &ExternalConsent,
) -> Vec<SocketAddr> {
    gather_udp_candidates_with_filter(
        sockets,
        GatherCandidatesOptions {
            local_only,
            public_stun: consent.public_stun,
            stun_timeout_ms: 650,
            router_portmap: consent.router_portmap,
        },
        |provider| consent.allows_vpn_provider(provider),
    )
    .await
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

pub fn cleanup_remote_sessions(map: &Arc<Mutex<HashMap<String, RemoteWanSession>>>) {
    let mut guard = map.lock().unwrap();
    guard.retain(|_, s| !s.cancel.load(Ordering::Acquire));
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::pkey::{Id, PKey};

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
            assert!(reasm.push_media_chunk_wire(&pkt).is_none());
        }
        // First parity shard is enough to cover 1 missing? No, 2 missing -> still None after p=0
        let mut p0 = vec![m as u8, 0];
        p0.extend_from_slice(&orig_len_le);
        p0.extend_from_slice(&parities[0]);
        assert!(reasm
            .push_fec_chunk_wire(&build_lp_packet(PKT_FEC, 1, 42, 0, k, 1, 0, 99_000, &p0))
            .is_none());

        // Second parity shard p=1 triggers immediate 0-RTT recovery
        let mut p1 = vec![m as u8, 0];
        p1.extend_from_slice(&orig_len_le);
        p1.extend_from_slice(&parities[1]);
        let recovered = reasm
            .push_fec_chunk_wire(&build_lp_packet(PKT_FEC, 1, 42, 1, k, 1, 0, 99_000, &p1))
            .expect("should recover frame 42 via RS FEC");
        assert_eq!(recovered[0], 1);
        assert_eq!(&recovered[12..], payload.as_slice());

        // Trailing late data chunk 1 must be ignored without emitting a duplicate frame
        let late = build_lp_packet(PKT_MEDIA, 1, 42, 1, k, 1, 0, 99_000, chunks[1]);
        assert!(reasm.push_media_chunk_wire(&late).is_none());

        let snap = reasm.take_loss_snapshot();
        assert_eq!(snap.video_frames_completed, 1);
        assert_eq!(snap.video_frames_dropped, 0);
        assert_eq!(snap.chunks_lost, 2);
    }
}

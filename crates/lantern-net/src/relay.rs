use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::Result;

pub const RELAY_MAGIC: &[u8; 6] = b"LNTRLY";
pub const RELAY_WRAP_HDR: usize = 22; // magic(6) + token(16)
pub const RELAY_REG_LEGACY_LEN: usize = 23; // magic(6) + token(16) + role(1)
pub const RELAY_REG_AUTH_LEN: usize = 47; // magic(6) + token(16) + role(1) + ts_ms(8) + mac16(16)
pub const RELAY_AUTH_WINDOW_MS: u64 = 120_000;

pub const RELAY_CHAN_VIDEO: u8 = 1;
pub const RELAY_CHAN_CONTROL: u8 = 2;
pub const RELAY_CHAN_AUDIO: u8 = 3;

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Derives an independent 16-byte relay token per media stream channel (video/control/audio) from a session token.
pub fn derive_relay_channel_token(base_token: &[u8; 16], channel: u8) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(b"lantern-relay-chan-v1:");
    h.update(base_token);
    h.update([channel]);
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn compute_relay_mac16(auth_secret: &[u8], token: &[u8; 16], role: u8, ts_ms: u64) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(b"lantern-relay-v1:");
    h.update(auth_secret);
    h.update(token);
    h.update([role]);
    h.update(ts_ms.to_be_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn ct_eq_16(a: &[u8], b: &[u8; 16]) -> bool {
    if a.len() != 16 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Builds an authenticated Zero-Trust UDP relay registration packet (`47` bytes).
pub fn build_relay_reg_packet(
    token: &[u8; 16],
    role: u8,
    auth_secret: &[u8],
    ts_ms: u64,
) -> [u8; RELAY_REG_AUTH_LEN] {
    let mut pkt = [0u8; RELAY_REG_AUTH_LEN];
    pkt[..6].copy_from_slice(RELAY_MAGIC);
    pkt[6..22].copy_from_slice(token);
    pkt[22] = role;
    pkt[23..31].copy_from_slice(&ts_ms.to_be_bytes());
    let mac = compute_relay_mac16(auth_secret, token, role, ts_ms);
    pkt[31..47].copy_from_slice(&mac);
    pkt
}

/// Verifies a `47`-byte signed relay registration packet against an auth secret and replay window.
pub fn verify_relay_reg_packet(pkt: &[u8], auth_secret: &[u8], now_ms: u64) -> Option<([u8; 16], u8)> {
    if pkt.len() != RELAY_REG_AUTH_LEN || &pkt[..6] != RELAY_MAGIC {
        return None;
    }
    let role = pkt[22];
    if role != b'H' && role != b'C' {
        return None;
    }
    let mut token = [0u8; 16];
    token.copy_from_slice(&pkt[6..22]);
    let mut ts_bytes = [0u8; 8];
    ts_bytes.copy_from_slice(&pkt[23..31]);
    let ts_ms = u64::from_be_bytes(ts_bytes);
    if now_ms.abs_diff(ts_ms) > RELAY_AUTH_WINDOW_MS {
        return None;
    }
    let expected = compute_relay_mac16(auth_secret, &token, role, ts_ms);
    if !ct_eq_16(&pkt[31..47], &expected) {
        return None;
    }
    Some((token, role))
}

async fn run_channel_bridge(
    role: u8,
    relay_addr: SocketAddr,
    local_target: Option<SocketAddr>,
    channel_sock: UdpSocket,
    token: [u8; 16],
    auth_secret: Vec<u8>,
) {
    let Ok(relay_sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    crate::tune_udp_socket(&relay_sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
    crate::tune_udp_socket(&channel_sock, 2 * 1024 * 1024, 2 * 1024 * 1024);
    let reg = build_relay_reg_packet(&token, role, &auth_secret, now_unix_ms());
    let _ = relay_sock.send_to(&reg, relay_addr).await;

    let relay_sock = Arc::new(relay_sock);
    let local_sock = Arc::new(channel_sock);

    let r_tx = Arc::clone(&relay_sock);
    let l_rx = Arc::clone(&local_sock);
    let peer_addr_slot: Arc<tokio::sync::RwLock<Option<SocketAddr>>> =
        Arc::new(tokio::sync::RwLock::new(local_target));
    let peer_write = Arc::clone(&peer_addr_slot);

    let secret_ka = auth_secret.clone();
    let up_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut out = [0u8; 2048 + RELAY_WRAP_HDR];
        out[..6].copy_from_slice(RELAY_MAGIC);
        out[6..22].copy_from_slice(&token);
        let mut last_from: Option<SocketAddr> = local_target;
        let mut ka_tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                _ = ka_tick.tick() => {
                    let ka = build_relay_reg_packet(&token, role, &secret_ka, now_unix_ms());
                    let _ = r_tx.send_to(&ka, relay_addr).await;
                }
                res = l_rx.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    if local_target.is_none() && last_from != Some(from) {
                        last_from = Some(from);
                        *peer_write.write().await = Some(from);
                    }
                    if n <= 2048 {
                        out[RELAY_WRAP_HDR..RELAY_WRAP_HDR + n].copy_from_slice(&buf[..n]);
                        let _ = r_tx.send_to(&out[..RELAY_WRAP_HDR + n], relay_addr).await;
                    }
                }
            }
        }
    });

    let r_rx = Arc::clone(&relay_sock);
    let l_tx = Arc::clone(&local_sock);
    let peer_read = Arc::clone(&peer_addr_slot);
    let down_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048 + RELAY_WRAP_HDR];
        while let Ok((n, from)) = r_rx.recv_from(&mut buf).await {
            if from != relay_addr {
                continue;
            }
            if n == 8 && &buf[..8] == b"LNTRLYOK" {
                continue;
            }
            if let Some(target) = *peer_read.read().await {
                let _ = l_tx.send_to(&buf[..n], target).await;
            }
        }
    });

    let _ = tokio::join!(up_task, down_task);
}

/// Manages Host-side (`'H'`) or Client-side (`'C'`) local UDP relay proxies for video/control/audio.
pub struct MediaRelayBridge {
    pub local_video_port: u16,
    pub local_control_port: u16,
    pub local_audio_port: u16,
    tasks: Vec<JoinHandle<()>>,
}

impl MediaRelayBridge {
    /// Starts a Host-side bridge forwarding between `relay_addr` (`:4181`) and local Host ports (`127.0.0.1`).
    pub async fn start_host(
        relay_addr: SocketAddr,
        base_token: [u8; 16],
        auth_secret: Vec<u8>,
        host_video_port: u16,
        host_control_port: u16,
        host_audio_port: u16,
    ) -> Result<Self> {
        let mut tasks = Vec::new();
        for (chan, port) in [
            (RELAY_CHAN_VIDEO, host_video_port),
            (RELAY_CHAN_CONTROL, host_control_port),
            (RELAY_CHAN_AUDIO, host_audio_port),
        ] {
            let ls = UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
            let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            let tok = derive_relay_channel_token(&base_token, chan);
            let sec = auth_secret.clone();
            tasks.push(tokio::spawn(run_channel_bridge(
                b'H',
                relay_addr,
                Some(target),
                ls,
                tok,
                sec,
            )));
        }
        Ok(Self {
            local_video_port: host_video_port,
            local_control_port: host_control_port,
            local_audio_port: host_audio_port,
            tasks,
        })
    }

    /// Starts a Client-side bridge exposing local `127.0.0.1` UDP ports that tunnel through `:4181`.
    pub async fn start_client(
        relay_addr: SocketAddr,
        base_token: [u8; 16],
        auth_secret: Vec<u8>,
    ) -> Result<Self> {
        let s_vid = UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let s_ctl = UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let s_aud = UdpSocket::bind((IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
        let vport = s_vid.local_addr()?.port();
        let cport = s_ctl.local_addr()?.port();
        let aport = s_aud.local_addr()?.port();

        let mut tasks = Vec::new();
        for (chan, sock) in [
            (RELAY_CHAN_VIDEO, s_vid),
            (RELAY_CHAN_CONTROL, s_ctl),
            (RELAY_CHAN_AUDIO, s_aud),
        ] {
            let tok = derive_relay_channel_token(&base_token, chan);
            let sec = auth_secret.clone();
            tasks.push(tokio::spawn(run_channel_bridge(
                b'C',
                relay_addr,
                None,
                sock,
                tok,
                sec,
            )));
        }
        Ok(Self {
            local_video_port: vport,
            local_control_port: cport,
            local_audio_port: aport,
            tasks,
        })
    }
}

impl Drop for MediaRelayBridge {
    fn drop(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_hmac_auth_validates_and_rejects_forgery() {
        let tok = [0x11u8; 16];
        let sec = b"pin-secret-1234";
        let now = 1_700_000_000_000u64;
        let pkt = build_relay_reg_packet(&tok, b'H', sec, now);
        assert_eq!(verify_relay_reg_packet(&pkt, sec, now + 5000), Some((tok, b'H')));
        assert_eq!(verify_relay_reg_packet(&pkt, b"wrong-secret", now + 5000), None);
        assert_eq!(verify_relay_reg_packet(&pkt, sec, now + RELAY_AUTH_WINDOW_MS + 1), None);
        let mut forged = pkt;
        forged[35] ^= 0xFF;
        assert_eq!(verify_relay_reg_packet(&forged, sec, now), None);
    }

    #[tokio::test]
    async fn host_and_client_relay_bridges_forward_udp_media() {
        let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let relay_addr = relay.local_addr().unwrap();
        let secret = b"session-auth-secret".to_vec();
        let sec_srv = secret.clone();

        let srv_task = tokio::spawn(async move {
            use std::collections::HashMap;
            let mut peers: HashMap<[u8; 16], (Option<SocketAddr>, Option<SocketAddr>)> = HashMap::new();
            let mut buf = [0u8; 4096];
            while let Ok((n, from)) = relay.recv_from(&mut buf).await {
                if n == RELAY_REG_AUTH_LEN {
                    if let Some((tok, role)) = verify_relay_reg_packet(&buf[..n], &sec_srv, now_unix_ms()) {
                        let e = peers.entry(tok).or_default();
                        if role == b'H' { e.0 = Some(from); } else { e.1 = Some(from); }
                        let _ = relay.send_to(b"LNTRLYOK", from).await;
                    }
                    continue;
                }
                if n > RELAY_WRAP_HDR && &buf[..6] == RELAY_MAGIC {
                    let mut tok = [0u8; 16];
                    tok.copy_from_slice(&buf[6..22]);
                    if let Some((h, c)) = peers.get(&tok) {
                        let dst = if *h == Some(from) { *c } else if *c == Some(from) { *h } else { None };
                        if let Some(d) = dst {
                            let _ = relay.send_to(&buf[RELAY_WRAP_HDR..n], d).await;
                        }
                    }
                }
            }
        });

        let host_vid = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let hv_port = host_vid.local_addr().unwrap().port();
        let client_vid = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let token = [0x77u8; 16];

        let _hb = MediaRelayBridge::start_host(relay_addr, token, secret.clone(), hv_port, hv_port, hv_port)
            .await
            .unwrap();
        let cb = MediaRelayBridge::start_client(relay_addr, token, secret)
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(40)).await;
        client_vid
            .send_to(b"SS_PING_VID", SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), cb.local_video_port))
            .await
            .unwrap();

        let mut rx_buf = [0u8; 64];
        let (hn, from_bridge) = tokio::time::timeout(Duration::from_secs(1), host_vid.recv_from(&mut rx_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&rx_buf[..hn], b"SS_PING_VID");

        host_vid.send_to(b"ENC_HEVC_NALU_01", from_bridge).await.unwrap();
        let (cn, _) = tokio::time::timeout(Duration::from_secs(1), client_vid.recv_from(&mut rx_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&rx_buf[..cn], b"ENC_HEVC_NALU_01");

        srv_task.abort();
    }
}

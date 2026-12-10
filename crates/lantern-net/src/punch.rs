use std::net::SocketAddr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::time::timeout;

use crate::{NetError, Result};

const PUNCH_MAGIC: &[u8; 8] = b"LNTPUNCH";
const PUNCH_SYN: u8 = 0x01;
const PUNCH_SYN_ACK: u8 = 0x02;
const PUNCH_ACK: u8 = 0x03;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PunchSuccess {
    pub peer_addr: SocketAddr,
    pub rtt_ms: u32,
}

fn build_punch_pkt(kind: u8, token: &[u8; 16], tid_ms: u32) -> [u8; 29] {
    let mut pkt = [0u8; 29];
    pkt[..8].copy_from_slice(PUNCH_MAGIC);
    pkt[8] = kind;
    pkt[9..25].copy_from_slice(token);
    pkt[25..29].copy_from_slice(&tid_ms.to_be_bytes());
    pkt
}

/// Perform a synchronized bidirectional UDP NAT hole-punch (`CallMeMaybe` + RustDesk `tid` RTT)
/// from `socket` toward candidate peer addresses. Both sides confirm two-way reachability before returning.
pub async fn punch_udp_candidates(
    socket: &UdpSocket,
    candidates: &[SocketAddr],
    session_token: &[u8; 16],
    overall_timeout: Duration,
) -> Result<PunchSuccess> {
    let deadline = Instant::now() + overall_timeout;
    let start = Instant::now();
    let mut backoff_ms = 20u64;
    let mut buf = [0u8; 256];
    let mut learned_peers: Vec<SocketAddr> = Vec::new();

    while Instant::now() < deadline {
        let now_ms = start.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let syn = build_punch_pkt(PUNCH_SYN, session_token, now_ms);
        for &target in candidates.iter().chain(learned_peers.iter()) {
            let _ = socket.send_to(&syn, target).await;
        }

        let slice_end = Instant::now() + Duration::from_millis(backoff_ms);
        while Instant::now() < slice_end && Instant::now() < deadline {
            let rem = slice_end.saturating_duration_since(Instant::now());
            match timeout(rem, socket.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => {
                    if !((n == 25 || n == 29) && &buf[..8] == PUNCH_MAGIC && &buf[9..25] == session_token) {
                        continue;
                    }
                    let kind = buf[8];
                    let peer_tid = if n == 29 {
                        u32::from_be_bytes([buf[25], buf[26], buf[27], buf[28]])
                    } else {
                        0
                    };
                    if kind == PUNCH_SYN {
                        if !candidates.contains(&from) && !learned_peers.contains(&from) && learned_peers.len() < 4 {
                            learned_peers.push(from);
                        }
                        let syn_ack = build_punch_pkt(PUNCH_SYN_ACK, session_token, peer_tid);
                        let _ = socket.send_to(&syn_ack, from).await;
                    } else if kind == PUNCH_SYN_ACK || kind == PUNCH_ACK {
                        let ack = build_punch_pkt(PUNCH_ACK, session_token, peer_tid);
                        let _ = socket.send_to(&ack, from).await;
                        if kind == PUNCH_SYN_ACK {
                            let _ = socket.send_to(&ack, from).await;
                        }
                        let cur_ms = start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                        let rtt_ms = if n == 29 && cur_ms >= peer_tid {
                            cur_ms - peer_tid
                        } else {
                            cur_ms
                        };
                        return Ok(PunchSuccess { peer_addr: from, rtt_ms });
                    }
                }
                _ => break,
            }
        }
        backoff_ms = (backoff_ms * 2).min(200);
    }

    Err(NetError::NoReachableRoute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bidirectional_udp_hole_punch_opens_both_sides_and_measures_rtt() {
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();
        let token = [0xABu8; 16];

        let cand_b = [addr_b];
        let cand_a = [addr_a];
        let (res_a, res_b) = tokio::join!(
            punch_udp_candidates(&sock_a, &cand_b, &token, Duration::from_secs(2)),
            punch_udp_candidates(&sock_b, &cand_a, &token, Duration::from_secs(2)),
        );
        let a = res_a.expect("side A punch succeeded");
        let b = res_b.expect("side B punch succeeded");
        assert_eq!(a.peer_addr, addr_b);
        assert_eq!(b.peer_addr, addr_a);
        assert!(a.rtt_ms < 250 && b.rtt_ms < 250);
    }

    #[tokio::test]
    async fn punch_ignores_stray_packets_and_learns_asymmetric_peer_source() {
        let sock_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock_noise = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr_a = sock_a.local_addr().unwrap();
        let addr_b = sock_b.local_addr().unwrap();
        let token = [0xCDu8; 16];

        // Inject stray non-punch packet into sock_a right as punching starts.
        sock_noise.send_to(b"STUN_LATE_REPLY", addr_a).await.unwrap();

        // side B uses an asymmetric port not listed in side A's initial candidates.
        let cand_a = [addr_a];
        let (res_a, res_b) = tokio::join!(
            punch_udp_candidates(&sock_a, &[], &token, Duration::from_secs(2)),
            punch_udp_candidates(&sock_b, &cand_a, &token, Duration::from_secs(2)),
        );
        let a = res_a.expect("side A learns asymmetric peer from SYN");
        let b = res_b.expect("side B completes punch");
        assert_eq!(a.peer_addr, addr_b);
        assert_eq!(b.peer_addr, addr_a);
    }
}

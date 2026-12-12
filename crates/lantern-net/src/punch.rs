use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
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

/// Bound IPv4 + optional IPv6 UDP sockets that share the same OS lifecycle until one path wins.
pub struct PunchSockets {
    pub v4: Arc<UdpSocket>,
    pub v6: Option<Arc<UdpSocket>>,
}

impl PunchSockets {
    pub async fn bind(local_only: bool) -> std::io::Result<Self> {
        let v4 = Arc::new(UdpSocket::bind("0.0.0.0:0").await?);
        crate::tune_udp_socket(&v4, 2 * 1024 * 1024, 2 * 1024 * 1024);
        let v6 = if local_only {
            None
        } else {
            UdpSocket::bind("[::]:0").await.ok().map(|s| {
                crate::tune_udp_socket(&s, 2 * 1024 * 1024, 2 * 1024 * 1024);
                Arc::new(s)
            })
        };
        Ok(Self { v4, v6 })
    }
}

pub struct DualPunchSuccess {
    pub socket: Arc<UdpSocket>,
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

fn parse_punch_pkt(pkt: &[u8], expected_token: &[u8; 16]) -> Option<(u8, u32)> {
    let n = pkt.len();
    if (n == 25 || n == 29) && &pkt[..8] == PUNCH_MAGIC && &pkt[9..25] == expected_token {
        let peer_tid = if n == 29 {
            u32::from_be_bytes([pkt[25], pkt[26], pkt[27], pkt[28]])
        } else {
            0
        };
        Some((pkt[8], peer_tid))
    } else {
        None
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_unspecified()
        && !(o[0] == 100 && (o[1] & 0b1100_0000) == 64)
}

fn build_sequential_spray_targets(
    public_v4_cands: &[SocketAddr],
    already_known: &[SocketAddr],
) -> Vec<SocketAddr> {
    let mut seen: HashSet<SocketAddr> = already_known.iter().copied().collect();
    let mut out = Vec::new();
    let mut base_seen = HashSet::new();
    for &sa in public_v4_cands {
        let SocketAddr::V4(v4) = sa else { continue };
        let ip = *v4.ip();
        let base = v4.port() as i32;
        if !base_seen.insert((ip, base)) {
            continue;
        }
        for delta in (1i32..=48).chain(-16i32..=-1) {
            let p = base + delta;
            if (1024..=65535).contains(&p) {
                let target = SocketAddr::new(ip.into(), p as u16);
                if seen.insert(target) {
                    out.push(target);
                }
            }
        }
        if base_seen.len() >= 2 {
            break;
        }
    }
    out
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
                    let Some((kind, peer_tid)) = parse_punch_pkt(&buf[..n], session_token) else {
                        continue;
                    };
                    if kind == PUNCH_SYN {
                        if !candidates.contains(&from)
                            && !learned_peers.contains(&from)
                            && learned_peers.len() < 4
                        {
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
        backoff_ms = (backoff_ms * 2).min(120);
    }

    Err(NetError::NoReachableRoute)
}

async fn punch_v4_adaptive(
    v4_sock: Arc<UdpSocket>,
    v4_cands: Vec<SocketAddr>,
    public_v4_cands: Vec<SocketAddr>,
    token: [u8; 16],
    overall_timeout: Duration,
    enable_birthday_spray: bool,
) -> Option<DualPunchSuccess> {
    let deadline = Instant::now() + overall_timeout;
    let phase1_dur = if enable_birthday_spray && !public_v4_cands.is_empty() {
        overall_timeout.min(Duration::from_millis(600))
    } else {
        overall_timeout
    };

    if let Ok(p) = punch_udp_candidates(&v4_sock, &v4_cands, &token, phase1_dur).await {
        return Some(DualPunchSuccess {
            socket: v4_sock,
            peer_addr: p.peer_addr,
            rtt_ms: p.rtt_ms,
        });
    }

    if !enable_birthday_spray
        || public_v4_cands.is_empty()
        || Instant::now() + Duration::from_millis(200) >= deadline
    {
        return None;
    }

    let phase2_start = Instant::now();
    let seq_targets = build_sequential_spray_targets(&public_v4_cands, &v4_cands);
    let mut public_ips: Vec<Ipv4Addr> = Vec::new();
    for &sa in &public_v4_cands {
        if let SocketAddr::V4(v4) = sa {
            if !public_ips.contains(v4.ip()) {
                public_ips.push(*v4.ip());
                if public_ips.len() >= 2 {
                    break;
                }
            }
        }
    }

    let (win_tx, mut win_rx) = mpsc::channel::<DualPunchSuccess>(4);
    let mut workers = JoinSet::new();

    // Birthday Paradox ephemeral sockets (16) probing peer public STUN endpoints
    // without exhausting home-router / mobile NAT conntrack tables.
    for _ in 0..16 {
        let Ok(bsock) = UdpSocket::bind("0.0.0.0:0").await else {
            break;
        };
        let bsock = Arc::new(bsock);
        let cands = public_v4_cands.clone();
        let tx = win_tx.clone();
        workers.spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(250));
            let mut buf = [0u8; 256];
            loop {
                tokio::select! {
                    _ = iv.tick() => {
                        let now_ms = phase2_start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                        let syn = build_punch_pkt(PUNCH_SYN, &token, now_ms);
                        for &t in &cands {
                            let _ = bsock.send_to(&syn, t).await;
                        }
                    }
                    res = bsock.recv_from(&mut buf) => {
                        let Ok((n, from)) = res else { break; };
                        let Some((kind, peer_tid)) = parse_punch_pkt(&buf[..n], &token) else {
                            continue;
                        };
                        if kind == PUNCH_SYN {
                            let syn_ack = build_punch_pkt(PUNCH_SYN_ACK, &token, peer_tid);
                            let _ = bsock.send_to(&syn_ack, from).await;
                        } else if kind == PUNCH_SYN_ACK || kind == PUNCH_ACK {
                            let ack = build_punch_pkt(PUNCH_ACK, &token, peer_tid);
                            let _ = bsock.send_to(&ack, from).await;
                            if kind == PUNCH_SYN_ACK {
                                let _ = bsock.send_to(&ack, from).await;
                            }
                            let cur_ms = phase2_start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                            let rtt_ms = if n == 29 && cur_ms >= peer_tid {
                                cur_ms - peer_tid
                            } else {
                                cur_ms
                            };
                            crate::tune_udp_socket(&bsock, 2 * 1024 * 1024, 2 * 1024 * 1024);
                            let _ = tx.send(DualPunchSuccess { socket: bsock, peer_addr: from, rtt_ms }).await;
                            break;
                        }
                    }
                }
            }
        });
    }

    // Main v4 socket: keeps normal candidates + sequential -16..+48 spray (Phase 2a) -> paced random spray (Phase 2b).
    let main_tx = win_tx;
    workers.spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        let mut buf = [0u8; 256];
        let mut learned: Vec<SocketAddr> = Vec::new();
        let mut seq_idx = 0usize;
        let mut seq_passes = 0u8;
        let mut step = 0u32;

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let now_ms = phase2_start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                    let syn = build_punch_pkt(PUNCH_SYN, &token, now_ms);
                    if step % 5 == 0 {
                        for &t in v4_cands.iter().chain(learned.iter()) {
                            let _ = v4_sock.send_to(&syn, t).await;
                        }
                    }
                    step = step.wrapping_add(1);

                    if seq_passes < 2 && !seq_targets.is_empty() && phase2_start.elapsed() < Duration::from_millis(1000) {
                        let end = (seq_idx + 16).min(seq_targets.len());
                        for &t in &seq_targets[seq_idx..end] {
                            let _ = v4_sock.send_to(&syn, t).await;
                        }
                        seq_idx = end;
                        if seq_idx >= seq_targets.len() {
                            seq_idx = 0;
                            seq_passes += 1;
                        }
                    } else if !public_ips.is_empty() {
                        let targets: Vec<SocketAddr> = {
                            let mut rng = rand::thread_rng();
                            (0..12)
                                .map(|i| {
                                    let ip = public_ips[i % public_ips.len()];
                                    let port: u16 = if rng.gen_bool(0.5) {
                                        rng.gen_range(32768u16..=65535u16)
                                    } else {
                                        rng.gen_range(1024u16..=32767u16)
                                    };
                                    SocketAddr::new(ip.into(), port)
                                })
                                .collect()
                        };
                        for target in targets {
                            let _ = v4_sock.send_to(&syn, target).await;
                        }
                    }
                }
                res = v4_sock.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let Some((kind, peer_tid)) = parse_punch_pkt(&buf[..n], &token) else {
                        continue;
                    };
                    if kind == PUNCH_SYN {
                        if !v4_cands.contains(&from) && !learned.contains(&from) && learned.len() < 8 {
                            learned.push(from);
                        }
                        let syn_ack = build_punch_pkt(PUNCH_SYN_ACK, &token, peer_tid);
                        let _ = v4_sock.send_to(&syn_ack, from).await;
                    } else if kind == PUNCH_SYN_ACK || kind == PUNCH_ACK {
                        let ack = build_punch_pkt(PUNCH_ACK, &token, peer_tid);
                        let _ = v4_sock.send_to(&ack, from).await;
                        if kind == PUNCH_SYN_ACK {
                            let _ = v4_sock.send_to(&ack, from).await;
                        }
                        let cur_ms = phase2_start.elapsed().as_millis().min(u32::MAX as u128) as u32;
                        let rtt_ms = if n == 29 && cur_ms >= peer_tid {
                            cur_ms - peer_tid
                        } else {
                            cur_ms
                        };
                        let _ = main_tx.send(DualPunchSuccess { socket: v4_sock, peer_addr: from, rtt_ms }).await;
                        break;
                    }
                }
            }
        }
    });

    let rem = deadline.saturating_duration_since(Instant::now());
    timeout(rem, win_rx.recv()).await.ok().flatten()
}

/// Race IPv6 global P2P and adaptive IPv4 P2P (Phase 1 quiet + Phase 2 port-spray & birthday punch)
/// in parallel, returning the first winning `(socket, peer_addr, rtt_ms)`.
pub async fn punch_dual_stack_candidates(
    sockets: PunchSockets,
    candidates: &[SocketAddr],
    session_token: &[u8; 16],
    overall_timeout: Duration,
    enable_birthday_spray: bool,
) -> Result<DualPunchSuccess> {
    let mut v4_cands = Vec::new();
    let mut v6_cands = Vec::new();
    let mut public_v4_cands = Vec::new();
    for &sa in candidates {
        match sa {
            SocketAddr::V4(v4) => {
                v4_cands.push(sa);
                if is_public_ipv4(*v4.ip()) {
                    public_v4_cands.push(sa);
                }
            }
            SocketAddr::V6(_) => v6_cands.push(sa),
        }
    }

    let mut racers: JoinSet<Option<DualPunchSuccess>> = JoinSet::new();
    let tok = *session_token;
    let v4_sock = sockets.v4;
    racers.spawn(punch_v4_adaptive(
        v4_sock,
        v4_cands,
        public_v4_cands,
        tok,
        overall_timeout,
        enable_birthday_spray,
    ));

    if let Some(v6_sock) = sockets.v6 {
        if !v6_cands.is_empty() {
            racers.spawn(async move {
                match punch_udp_candidates(&v6_sock, &v6_cands, &tok, overall_timeout).await {
                    Ok(p) => Some(DualPunchSuccess {
                        socket: v6_sock,
                        peer_addr: p.peer_addr,
                        rtt_ms: p.rtt_ms,
                    }),
                    Err(_) => None,
                }
            });
        }
    }

    while let Some(res) = racers.join_next().await {
        if let Ok(Some(win)) = res {
            return Ok(win);
        }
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

    #[tokio::test]
    async fn dual_stack_punch_succeeds_over_ipv6_loopback() {
        let Ok(v6_a) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let Ok(v6_b) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let socks_a = PunchSockets {
            v4: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            v6: Some(Arc::new(v6_a)),
        };
        let socks_b = PunchSockets {
            v4: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            v6: Some(Arc::new(v6_b)),
        };
        let addr_a = socks_a.v6.as_ref().unwrap().local_addr().unwrap();
        let addr_b = socks_b.v6.as_ref().unwrap().local_addr().unwrap();
        let token = [0x55u8; 16];

        let cand_b = [addr_b];
        let cand_a = [addr_a];
        let (res_a, res_b) = tokio::join!(
            punch_dual_stack_candidates(socks_a, &cand_b, &token, Duration::from_secs(2), false),
            punch_dual_stack_candidates(socks_b, &cand_a, &token, Duration::from_secs(2), false),
        );
        let a = res_a.expect("IPv6 A punch succeeded");
        let b = res_b.expect("IPv6 B punch succeeded");
        assert_eq!(a.peer_addr, addr_b);
        assert_eq!(b.peer_addr, addr_a);
        assert!(a.socket.local_addr().unwrap().is_ipv6());
        assert!(b.socket.local_addr().unwrap().is_ipv6());
    }

    #[tokio::test]
    async fn adaptive_punch_handles_phase2_birthday_and_returns_winning_socket() {
        let socks_a = PunchSockets {
            v4: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            v6: None,
        };
        let socks_b = PunchSockets {
            v4: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            v6: None,
        };
        let addr_a = socks_a.v4.local_addr().unwrap();
        let addr_b = socks_b.v4.local_addr().unwrap();
        let token = [0x77u8; 16];

        // Delay side B past Phase 1 (600ms) so side A enters Phase 2 adaptive loop.
        let cands_for_a = [addr_b, SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2)), 40000)];
        let cands_for_b = [addr_a];
        let (res_a, res_b) = tokio::join!(
            punch_dual_stack_candidates(
                socks_a,
                &cands_for_a,
                &token,
                Duration::from_millis(2500),
                true,
            ),
            async move {
                tokio::time::sleep(Duration::from_millis(750)).await;
                punch_dual_stack_candidates(socks_b, &cands_for_b, &token, Duration::from_millis(2000), false).await
            }
        );
        let a = res_a.expect("side A wins with adaptive spray enabled");
        let b = res_b.expect("side B connects back to winning socket");
        assert_eq!(a.peer_addr, addr_b);
        assert_eq!(b.peer_addr, a.socket.local_addr().unwrap());
    }
}

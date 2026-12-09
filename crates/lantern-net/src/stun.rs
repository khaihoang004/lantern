use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::time::Duration;

use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::{lookup_host, UdpSocket};
use tokio::time::timeout;

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;

pub const DEFAULT_STUN_SERVERS: &[&str] = &[
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.qq.com:3478",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StunProbeResult {
    pub local_port: u16,
    pub mapped_addrs: Vec<SocketAddr>,
    /// True if multiple STUN servers observe different external ports from the same local socket,
    /// indicating symmetric NAT (direct UDP hole-punching unlikely without relay/VPN).
    pub symmetric_nat: bool,
    /// Detected sequential external port stride across STUN responses (e.g. +1 or +2).
    #[serde(default)]
    pub port_delta: Option<i16>,
}

impl StunProbeResult {
    /// Returns mapped addresses plus OpenUU-style predicted `±1..2 * delta` port candidates
    /// when a small deterministic port-allocation stride is observed under symmetric NAT.
    pub fn predicted_candidates(&self) -> Vec<SocketAddr> {
        let mut out = self.mapped_addrs.clone();
        if let (true, Some(delta)) = (self.symmetric_nat, self.port_delta) {
            if delta != 0 && delta.abs() <= 4 {
                if let Some(last) = self.mapped_addrs.last().copied() {
                    let base = last.port() as i32;
                    for step in [delta as i32, delta as i32 * 2, -(delta as i32)] {
                        let cand_port = base + step;
                        if (1024..=65535).contains(&cand_port) {
                            let cand = SocketAddr::new(last.ip(), cand_port as u16);
                            if !out.contains(&cand) {
                                out.push(cand);
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

fn build_binding_request(tx_id: &[u8; 12]) -> [u8; 20] {
    let mut buf = [0u8; 20];
    buf[0] = 0x00;
    buf[1] = 0x01; // Binding Request
    buf[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    buf[8..20].copy_from_slice(tx_id);
    buf
}

fn parse_binding_response(pkt: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != 0x0101 || cookie != STUN_MAGIC_COOKIE || pkt.len() < 20 + msg_len {
        return None;
    }
    if &pkt[8..20] != expected_tx_id {
        return None;
    }

    let cookie_bytes = STUN_MAGIC_COOKIE.to_be_bytes();
    let mut xor_mapped: Option<SocketAddr> = None;
    let mut plain_mapped: Option<SocketAddr> = None;

    let mut off = 20usize;
    let end = 20 + msg_len;
    while off + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[off], pkt[off + 1]]);
        let attr_len = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        off += 4;
        if off + attr_len > end {
            break;
        }
        let val = &pkt[off..off + attr_len];

        if (attr_type == 0x0020 || attr_type == 0x8020) && attr_len >= 8 {
            let family = val[1];
            let port = u16::from_be_bytes([val[2], val[3]]) ^ 0x2112;
            if family == 0x01 {
                let ip = Ipv4Addr::new(
                    val[4] ^ cookie_bytes[0],
                    val[5] ^ cookie_bytes[1],
                    val[6] ^ cookie_bytes[2],
                    val[7] ^ cookie_bytes[3],
                );
                xor_mapped = Some(SocketAddr::V4(SocketAddrV4::new(ip, port)));
            } else if family == 0x02 && attr_len >= 20 {
                let mut x = [0u8; 16];
                x[..4].copy_from_slice(&cookie_bytes);
                x[4..16].copy_from_slice(expected_tx_id);
                let mut addr = [0u8; 16];
                for i in 0..16 {
                    addr[i] = val[4 + i] ^ x[i];
                }
                xor_mapped = Some(SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::from(addr),
                    port,
                    0,
                    0,
                )));
            }
        } else if attr_type == 0x0001 && attr_len >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            plain_mapped = Some(SocketAddr::V4(SocketAddrV4::new(ip, port)));
        }

        let padded = (attr_len + 3) & !3;
        off = off.saturating_add(padded);
    }

    xor_mapped.or(plain_mapped)
}

/// Probe public NAT-mapped IPv4 addresses using an already bound UDP socket (so NAT bindings match media/punch ports).
pub async fn probe_stun_on_socket(
    sock: &UdpSocket,
    servers: &[&str],
    per_server_timeout: Duration,
) -> StunProbeResult {
    let local_port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut mapped_addrs = Vec::new();
    let mut distinct_servers_ok = 0usize;

    let dns_timeout = per_server_timeout.min(Duration::from_millis(350));
    let mut resolve_set = tokio::task::JoinSet::new();
    for &server in servers {
        let srv = server.to_string();
        resolve_set.spawn(async move {
            let Ok(Ok(addrs)) = timeout(dns_timeout, lookup_host(srv.as_str())).await else {
                return None;
            };
            addrs.into_iter().find(|a| matches!(a.ip(), IpAddr::V4(_)))
        });
    }

    let mut targets: Vec<SocketAddr> = Vec::with_capacity(servers.len());
    while let Some(res) = resolve_set.join_next().await {
        if let Ok(Some(addr)) = res {
            if !targets.contains(&addr) {
                targets.push(addr);
            }
        }
    }

    let mut pending: Vec<([u8; 12], bool)> = Vec::with_capacity(targets.len());
    for target in targets {
        let mut tx_id = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut tx_id);
        let req = build_binding_request(&tx_id);
        if sock.send_to(&req, target).await.is_ok() {
            pending.push((tx_id, false));
        }
    }

    let recv_deadline = tokio::time::Instant::now() + per_server_timeout;
    let mut buf = [0u8; 512];
    while !pending.is_empty() {
        let now = tokio::time::Instant::now();
        if now >= recv_deadline {
            break;
        }
        let rem = recv_deadline.saturating_duration_since(now);
        match timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, _from))) => {
                for (tx_id, answered) in pending.iter_mut() {
                    if *answered {
                        continue;
                    }
                    if let Some(mapped) = parse_binding_response(&buf[..n], tx_id) {
                        *answered = true;
                        distinct_servers_ok += 1;
                        if !mapped_addrs.contains(&mapped) {
                            mapped_addrs.push(mapped);
                        }
                        break;
                    }
                }
                let distinct_ports: std::collections::HashSet<u16> =
                    mapped_addrs.iter().map(|a| a.port()).collect();
                if distinct_servers_ok >= pending.len()
                    || (distinct_servers_ok >= 2 && distinct_ports.len() > 1)
                    || (distinct_servers_ok >= 2 && pending.len() <= 2)
                {
                    break;
                }
            }
            _ => break,
        }
    }

    let distinct_ports: std::collections::HashSet<u16> =
        mapped_addrs.iter().map(|a| a.port()).collect();
    let symmetric_nat = distinct_ports.len() > 1;
    let port_delta = if mapped_addrs.len() >= 2 {
        let d = mapped_addrs[1].port() as i32 - mapped_addrs[0].port() as i32;
        if d != 0 && d.abs() <= 16 {
            Some(d as i16)
        } else {
            None
        }
    } else {
        None
    };

    StunProbeResult {
        local_port,
        mapped_addrs,
        symmetric_nat,
        port_delta,
    }
}

/// Probe public NAT-mapped IPv4 addresses and detect symmetric NAT using one ephemeral UDP socket.
pub async fn probe_stun_v4(servers: &[&str], per_server_timeout: Duration) -> StunProbeResult {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return StunProbeResult {
            local_port: 0,
            mapped_addrs: Vec::new(),
            symmetric_nat: false,
            port_delta: None,
        };
    };
    probe_stun_on_socket(&sock, servers, per_server_timeout).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_ipv4_response() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let mut pkt = vec![
            0x01, 0x01, // Binding Success Response
            0x00, 0x0c, // Length = 12 bytes
            0x21, 0x12, 0xa4, 0x42, // Magic cookie
        ];
        pkt.extend_from_slice(&tx_id);
        // Attribute: XOR-MAPPED-ADDRESS (0x0020), len 8
        pkt.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        let xor_port = 51820u16 ^ 0x2112;
        pkt.extend_from_slice(&xor_port.to_be_bytes());
        let ip = [203u8, 0, 113, 42];
        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
        for i in 0..4 {
            pkt.push(ip[i] ^ cookie[i]);
        }

        let parsed = parse_binding_response(&pkt, &tx_id).expect("valid STUN response");
        assert_eq!(
            parsed,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 42), 51820))
        );
    }

    #[tokio::test]
    async fn predicts_sequential_port_delta_and_probes_existing_socket() {
        async fn spawn_mock_stun(mapped_ip: Ipv4Addr, mapped_port: u16) -> SocketAddr {
            let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = s.local_addr().unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                if let Ok((n, from)) = s.recv_from(&mut buf).await {
                    if n >= 20 {
                        let mut resp = vec![0x01, 0x01, 0x00, 0x0c, 0x21, 0x12, 0xa4, 0x42];
                        resp.extend_from_slice(&buf[8..20]);
                        resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
                        resp.extend_from_slice(&(mapped_port ^ 0x2112).to_be_bytes());
                        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
                        for i in 0..4 {
                            resp.push(mapped_ip.octets()[i] ^ cookie[i]);
                        }
                        let _ = s.send_to(&resp, from).await;
                    }
                }
            });
            addr
        }

        let s1 = spawn_mock_stun(Ipv4Addr::new(198, 51, 100, 10), 40000).await;
        let s2 = spawn_mock_stun(Ipv4Addr::new(198, 51, 100, 10), 40002).await;
        let media_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let media_port = media_sock.local_addr().unwrap().port();
        let s1_str = s1.to_string();
        let s2_str = s2.to_string();

        let res = probe_stun_on_socket(&media_sock, &[&s1_str, &s2_str], Duration::from_millis(500)).await;
        assert_eq!(res.local_port, media_port);
        assert!(res.symmetric_nat);
        assert_eq!(res.port_delta, Some(2));
        let predicted = res.predicted_candidates();
        assert!(predicted.contains(&SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)), 40004)));
        assert!(predicted.contains(&SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10)), 40006)));
    }
}

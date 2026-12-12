use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::interfaces::{candidate_priority, detect_vpn_provider};
use crate::{NetError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Lan,
    OverlayVpn,
    WanDirect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RacedEndpoint {
    pub addr: SocketAddr,
    pub rtt_ms: u32,
    pub route: RouteKind,
    pub vpn_provider: Option<String>,
}

/// Stateful Tailscale `magicsock` `betterAddr` path selector with 6.5s trust hysteresis & 20ms LAN preference.
#[derive(Debug, Clone)]
pub struct PathSelector {
    current: Option<RacedEndpoint>,
    trust_until_ms: u64,
}

impl Default for PathSelector {
    fn default() -> Self {
        Self::new()
    }
}

impl PathSelector {
    pub const LAN_BONUS_MS: u32 = 20;
    pub const TRUST_BEST_ADDR_MS: u64 = 6500;
    pub const SWITCH_GAIN_MS: u32 = 15;

    pub fn new() -> Self {
        Self {
            current: None,
            trust_until_ms: 0,
        }
    }

    fn effective_score(ep: &RacedEndpoint) -> i32 {
        let base = ep.rtt_ms as i32;
        if ep.route == RouteKind::Lan {
            base - Self::LAN_BONUS_MS as i32
        } else {
            base
        }
    }

    pub fn current(&self) -> Option<&RacedEndpoint> {
        self.current.as_ref()
    }

    pub fn evaluate(&mut self, candidate: RacedEndpoint, now_ms: u64) -> RacedEndpoint {
        match &self.current {
            None => {
                self.trust_until_ms = now_ms.saturating_add(Self::TRUST_BEST_ADDR_MS);
                self.current = Some(candidate.clone());
                candidate
            }
            Some(cur) => {
                if cur.addr == candidate.addr {
                    let updated = candidate.clone();
                    self.current = Some(updated.clone());
                    self.trust_until_ms = now_ms.saturating_add(Self::TRUST_BEST_ADDR_MS);
                    return updated;
                }
                let gain = Self::effective_score(cur) - Self::effective_score(&candidate);
                let trust_expired = now_ms >= self.trust_until_ms;
                if (trust_expired && gain > 0) || gain >= Self::SWITCH_GAIN_MS as i32 {
                    self.trust_until_ms = now_ms.saturating_add(Self::TRUST_BEST_ADDR_MS);
                    self.current = Some(candidate.clone());
                    candidate
                } else {
                    cur.clone()
                }
            }
        }
    }
}

async fn dial_endpoint(ip: IpAddr, port: u16, connect_timeout: Duration) -> Option<RacedEndpoint> {
    let addr = SocketAddr::new(ip, port);
    let start = Instant::now();
    match timeout(connect_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(_stream)) => {
            let rtt_ms = start.elapsed().as_millis().min(u32::MAX as u128) as u32;
            let vpn = detect_vpn_provider("", ip).map(str::to_string);
            let route = if vpn.is_some() {
                RouteKind::OverlayVpn
            } else if match ip {
                IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
                IpAddr::V6(v6) => v6.is_loopback() || v6.is_unicast_link_local(),
            } {
                RouteKind::Lan
            } else {
                RouteKind::WanDirect
            };
            Some(RacedEndpoint {
                addr,
                rtt_ms,
                route,
                vpn_provider: vpn,
            })
        }
        _ => None,
    }
}

/// 2-phase Happy Eyeballs race (LAN + Overlay VPN get a 120ms head start before public WAN; losers aborted immediately).
pub async fn race_tcp_endpoints(
    candidates: &[IpAddr],
    port: u16,
    connect_timeout: Duration,
) -> Result<RacedEndpoint> {
    if candidates.is_empty() {
        return Err(NetError::NoReachableRoute);
    }

    let mut sorted = candidates.to_vec();
    sorted.sort_by_key(|ip| candidate_priority(*ip));
    sorted.dedup();

    let (fast_tier, wan_tier): (Vec<IpAddr>, Vec<IpAddr>) = sorted
        .into_iter()
        .partition(|ip| candidate_priority(*ip) <= 1);

    let mut set = JoinSet::new();
    if !fast_tier.is_empty() {
        for ip in fast_tier {
            set.spawn(dial_endpoint(ip, port, connect_timeout));
        }
        let head_start = Duration::from_millis(120);
        if let Ok(Some(ep)) = timeout(head_start, async {
            while let Some(res) = set.join_next().await {
                if let Ok(Some(ep)) = res {
                    return Some(ep);
                }
            }
            None
        })
        .await
        {
            set.abort_all();
            return Ok(ep);
        }
    }

    for ip in wan_tier {
        set.spawn(dial_endpoint(ip, port, connect_timeout));
    }

    let mut best: Option<RacedEndpoint> = None;
    let mut grace_deadline: Option<tokio::time::Instant> = None;
    loop {
        let next = if let Some(dl) = grace_deadline {
            let rem = dl.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                break;
            }
            match timeout(rem, set.join_next()).await {
                Ok(item) => item,
                Err(_) => break,
            }
        } else {
            set.join_next().await
        };
        let Some(res) = next else { break };
        if let Ok(Some(ep)) = res {
            if ep.route == RouteKind::Lan {
                set.abort_all();
                return Ok(ep);
            }
            if best.as_ref().map_or(true, |b| ep.rtt_ms < b.rtt_ms) {
                best = Some(ep);
            }
            if grace_deadline.is_none() {
                // Don't block for 2-5s waiting on unreachable LAN IPs once a reachable route won.
                grace_deadline = Some(tokio::time::Instant::now() + Duration::from_millis(40));
            }
        }
    }

    set.abort_all();
    best.ok_or(NetError::NoReachableRoute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn two_phase_race_and_better_addr_hysteresis_prevents_flapping() {
        let mut sel = PathSelector::new();
        let lan = RacedEndpoint {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 47989),
            rtt_ms: 2,
            route: RouteKind::Lan,
            vpn_provider: None,
        };
        let wan_slight = RacedEndpoint {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)), 47989),
            rtt_ms: 1, // Even with lower raw ms, LAN gets +20ms bonus (score -18 vs 1)
            route: RouteKind::WanDirect,
            vpn_provider: None,
        };
        let chosen1 = sel.evaluate(lan.clone(), 1000);
        assert_eq!(chosen1.addr, lan.addr);
        // Should NOT flap to WAN within or even after 6.5s because LAN has 20ms bonus
        let chosen2 = sel.evaluate(wan_slight, 2000);
        assert_eq!(chosen2.addr, lan.addr);

        let wan_fast = RacedEndpoint {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)), 47989),
            rtt_ms: 35,
            route: RouteKind::WanDirect,
            vpn_provider: None,
        };
        let wan_slightly_faster = RacedEndpoint {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6)), 47989),
            rtt_ms: 30, // only 5ms gain (< 15ms switch gain) within 6.5s trust window
            route: RouteKind::WanDirect,
            vpn_provider: None,
        };
        let mut sel_wan = PathSelector::new();
        assert_eq!(sel_wan.evaluate(wan_fast.clone(), 1000).addr, wan_fast.addr);
        assert_eq!(sel_wan.evaluate(wan_slightly_faster.clone(), 3000).addr, wan_fast.addr);
        // After 6.5s trust window expires (now_ms >= 7500), 5ms gain switches cleanly
        assert_eq!(sel_wan.evaluate(wan_slightly_faster.clone(), 7600).addr, wan_slightly_faster.addr);
    }
}

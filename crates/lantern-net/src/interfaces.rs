use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

/// Classification of a local or peer network interface for optimal game-streaming path selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceKind {
    /// Physical Ethernet / Wi-Fi RFC1918 LAN (lowest latency, < 2 ms).
    PhysicalLan = 0,
    /// Overlay mesh / VPN tunnel (Tailscale 100.64.0.0/10, ZeroTier, WireGuard).
    OverlayVpn = 1,
    /// Global Unicast IPv6 (direct WAN path without NAT).
    GlobalIpv6 = 2,
    /// Public IPv4 address.
    PublicIpv4 = 3,
    /// Virtual bridge / Docker / container / other private interface.
    VirtualPrivate = 4,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalInterface {
    pub name: String,
    pub ip: IpAddr,
    pub kind: InterfaceKind,
    pub vpn_provider: Option<String>,
}

/// Returns true for IP addresses that should never be advertised or dialed directly over LAN/WAN.
pub fn is_unusable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_multicast()
                || v4.is_broadcast()
                || (o[0] == 169 && o[1] == 254) // Link-local APIPA
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // Benchmarking / TUN fake-IP
                || (o[0] == 192 && o[1] == 0 && o[2] == 2) // TEST-NET-1
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_unusable_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // Documentation
                || (seg[0] & 0xfe00) == 0xfc00 // ULA (except Tailscale fd7a:: checked separately)
        }
    }
}

#[cfg(target_os = "linux")]
fn is_linux_tun_iface(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let sys_base = std::path::Path::new("/sys/class/net").join(name);
    if let Ok(if_type) = std::fs::read_to_string(sys_base.join("type")) {
        if if_type.trim() == "65534" {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn is_linux_tun_iface(_name: &str) -> bool {
    false
}

/// Detects whether an interface name, IP, or Linux sysfs attributes belong to Tailscale, ZeroTier, or WireGuard.
/// Note: IPv4 100.64.0.0/10 is RFC 6598 CGNAT and is ONLY treated as Tailscale when paired with a tunnel/tailscale interface.
pub fn detect_vpn_provider(name: &str, ip: IpAddr) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    let is_tun_name = lower.starts_with("utun") || lower.starts_with("tun");
    if lower.contains("tailscale") {
        return Some("tailscale");
    }
    if matches!(ip, IpAddr::V6(_)) && is_tailscale_ip(ip) {
        return Some("tailscale");
    }
    if is_tailscale_ip(ip) && (is_tun_name || is_linux_tun_iface(name)) {
        return Some("tailscale");
    }
    if lower.contains("zerotier") || lower.starts_with("zt") {
        return Some("zerotier");
    }
    if lower.contains("wireguard") || lower.starts_with("wg") {
        return Some("wireguard");
    }
    #[cfg(target_os = "linux")]
    if !name.is_empty() {
        let sys_base = std::path::Path::new("/sys/class/net").join(name);
        if let Ok(uevent) = std::fs::read_to_string(sys_base.join("uevent")) {
            if uevent.lines().any(|l| l.trim() == "DEVTYPE=wireguard") {
                return Some("wireguard");
            }
        }
        if is_linux_tun_iface(name) {
            return Some("vpn");
        }
    }
    if is_tun_name {
        return Some("vpn");
    }
    None
}

/// Returns true if the local machine currently has an active Tailscale tunnel interface.
pub fn local_has_tailscale_tun() -> bool {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return false;
    };
    ifaces
        .into_iter()
        .any(|i| detect_vpn_provider(&i.name, i.ip()) == Some("tailscale"))
}

pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0b1100_0000) == 64
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            seg[0] == 0xfd7a && seg[1] == 0x115c && seg[2] == 0xa1e0
        }
    }
}

fn is_container_or_noise_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("docker")
        || lower.starts_with("veth")
        || lower.starts_with("br-")
        || lower.starts_with("virbr")
        || lower.starts_with("vmnet")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
}

fn is_global_unicast_v6(v6: Ipv6Addr) -> bool {
    let seg = v6.segments();
    (seg[0] & 0xe000) == 0x2000 && seg[0] != 0x2002 && !(seg[0] == 0x2001 && seg[1] == 0x0000)
}

/// Enumerate usable network interfaces on this host, ordered from lowest-latency path to fallback.
pub fn list_ranked_interfaces() -> Vec<LocalInterface> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for iface in ifaces {
        if iface.is_loopback() || is_container_or_noise_iface(&iface.name) {
            continue;
        }
        let ip = iface.ip();
        let vpn = detect_vpn_provider(&iface.name, ip);

        // Allow Tailscale fd7a:: ULA even though generic ULA is filtered out.
        let tailscale_v6 = matches!(ip, IpAddr::V6(_)) && is_tailscale_ip(ip);
        if !tailscale_v6 && is_unusable_ip(ip) {
            continue;
        }

        let kind = if vpn.is_some() {
            InterfaceKind::OverlayVpn
        } else {
            match ip {
                IpAddr::V4(v4) if v4.is_private() => InterfaceKind::PhysicalLan,
                IpAddr::V4(_) => InterfaceKind::PublicIpv4,
                IpAddr::V6(v6) if is_global_unicast_v6(v6) => InterfaceKind::GlobalIpv6,
                IpAddr::V6(_) => InterfaceKind::VirtualPrivate,
            }
        };

        out.push(LocalInterface {
            name: iface.name,
            ip,
            kind,
            vpn_provider: vpn.map(str::to_string),
        });
    }

    out.sort_by_key(|item| item.kind);
    out
}

/// Rank an arbitrary remote candidate IP (from mDNS, STUN, or user input).
pub fn candidate_priority(ip: IpAddr) -> u8 {
    candidate_priority_with_vpn(ip, false)
}

/// Rank a remote candidate IP, promoting IPv4 `100.64.0.0/10` to OverlayVpn only when local Tailscale is up
/// or the remote peer explicitly advertised it as a VPN address (preventing ISP CGNAT misranking).
pub fn candidate_priority_with_vpn(ip: IpAddr, peer_marked_vpn: bool) -> u8 {
    match ip {
        IpAddr::V4(v4) if v4.is_loopback() => 5,
        IpAddr::V4(v4) if v4.is_private() => 0, // Physical LAN first
        IpAddr::V6(v6) if is_tailscale_ip(IpAddr::V6(v6)) => 1,
        IpAddr::V4(v4) if is_tailscale_ip(IpAddr::V4(v4)) => {
            if peer_marked_vpn || local_has_tailscale_tun() { 1 } else { 3 }
        }
        IpAddr::V6(v6) if is_global_unicast_v6(v6) => 2,
        IpAddr::V4(_) => 3,
        IpAddr::V6(_) => 4,
    }
}

/// Check whether two IPv4 addresses sit on the same RFC1918 `/24` LAN subnet.
pub fn shares_lan_subnet_v4(a: Ipv4Addr, b: Ipv4Addr) -> bool {
    if !a.is_private() || !b.is_private() {
        return false;
    }
    let oa = a.octets();
    let ob = b.octets();
    oa[0] == ob[0] && oa[1] == ob[1] && oa[2] == ob[2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_tailscale_zerotier_wireguard() {
        let ts = IpAddr::V4(Ipv4Addr::new(100, 101, 20, 3));
        assert!(is_tailscale_ip(ts));
        assert_eq!(detect_vpn_provider("tailscale0", ts), Some("tailscale"));

        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        assert_eq!(detect_vpn_provider("zt3j2k1", lan), Some("zerotier"));
        assert_eq!(detect_vpn_provider("wg0", lan), Some("wireguard"));
        assert_eq!(detect_vpn_provider("wlp2s0", lan), None);
    }

    #[test]
    fn ranks_lan_ahead_of_vpn_and_wan() {
        let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let ts_v6 = IpAddr::V6("fd7a:115c:a1e0::12".parse().unwrap());
        let ts_v4 = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 12));
        let wan = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
        assert!(candidate_priority(lan) < candidate_priority(ts_v6));
        assert!(candidate_priority(ts_v6) < candidate_priority(wan));
        assert!(candidate_priority_with_vpn(ts_v4, true) < candidate_priority(wan));
    }

    #[test]
    fn distinguishes_isp_cgnat_from_tailscale_tun() {
        let cgnat = IpAddr::V4(Ipv4Addr::new(100, 100, 12, 34));
        let ts_v6 = IpAddr::V6("fd7a:115c:a1e0::1".parse().unwrap());
        assert_eq!(detect_vpn_provider("eth0", cgnat), None);
        assert_eq!(detect_vpn_provider("wwan0", cgnat), None);
        assert_eq!(detect_vpn_provider("tailscale0", cgnat), Some("tailscale"));
        assert_eq!(detect_vpn_provider("utun3", cgnat), Some("tailscale"));
        assert_eq!(detect_vpn_provider("", ts_v6), Some("tailscale"));
    }
}

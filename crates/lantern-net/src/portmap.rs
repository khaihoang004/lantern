use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

use crate::interfaces::{list_ranked_interfaces, InterfaceKind};

const NAT_PMP_PORT: u16 = 5351;
const SSDP_MULTICAST_V4: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub protocol: String,
    pub external_ip: IpAddr,
    pub external_port: u16,
    pub internal_port: u16,
    pub lifetime_secs: u32,
}

/// Detect the primary IPv4 default gateway address on this machine.
pub fn detect_default_gateway_v4() -> Option<Ipv4Addr> {
    #[cfg(target_os = "linux")]
    if let Ok(route_txt) = std::fs::read_to_string("/proc/net/route") {
        for line in route_txt.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 3 && cols[1] == "00000000" {
                if let Ok(gw_le) = u32::from_str_radix(cols[2], 16) {
                    let ip = Ipv4Addr::from(u32::from_le(gw_le));
                    if !ip.is_unspecified() {
                        return Some(ip);
                    }
                }
            }
        }
    }

    if let Some(ip) = first_lan_ipv4() {
        let o = ip.octets();
        return Some(Ipv4Addr::new(o[0], o[1], o[2], 1));
    }
    None
}

fn first_lan_ipv4() -> Option<Ipv4Addr> {
    list_ranked_interfaces().into_iter().find_map(|iface| {
        if iface.kind == InterfaceKind::PhysicalLan {
            if let IpAddr::V4(v4) = iface.ip {
                return Some(v4);
            }
        }
        None
    })
}

/// Request a UDP port mapping directly against a specific NAT-PMP / PCP gateway socket.
pub async fn map_udp_nat_pmp_at(
    gateway_addr: SocketAddr,
    internal_port: u16,
    lifetime_secs: u32,
    timeout: Duration,
) -> Option<PortMapping> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .await
        .ok()?;
    sock.connect(gateway_addr).await.ok()?;

    // 1. Query external public IP (RFC 6886 op=0)
    let mut buf = [0u8; 32];
    sock.send(&[0u8, 0u8]).await.ok()?;
    let n = tokio::time::timeout(timeout, sock.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    if n < 12 || buf[0] != 0 || buf[1] != 128 {
        return None;
    }
    let result_code = u16::from_be_bytes([buf[2], buf[3]]);
    if result_code != 0 {
        return None;
    }
    let external_ip = Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]);

    // 2. Request UDP port mapping (RFC 6886 op=1)
    let mut req = [0u8; 12];
    req[0] = 0;
    req[1] = 1; // MAP UDP
    req[4..6].copy_from_slice(&internal_port.to_be_bytes());
    req[6..8].copy_from_slice(&internal_port.to_be_bytes());
    req[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());

    sock.send(&req).await.ok()?;
    let n2 = tokio::time::timeout(timeout, sock.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    if n2 < 16 || buf[0] != 0 || buf[1] != 129 {
        return None;
    }
    if u16::from_be_bytes([buf[2], buf[3]]) != 0 {
        return None;
    }
    let mapped_internal = u16::from_be_bytes([buf[8], buf[9]]);
    let mapped_external = u16::from_be_bytes([buf[10], buf[11]]);
    let granted_life = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);

    Some(PortMapping {
        protocol: "nat-pmp".to_string(),
        external_ip: IpAddr::V4(external_ip),
        external_port: mapped_external,
        internal_port: mapped_internal,
        lifetime_secs: granted_life,
    })
}

fn parse_http_url(url: &str) -> Option<(String, String, u16, String)> {
    let rest = url.trim().strip_prefix("http://")?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if let Some((h, p)) = host_port.rsplit_once(':') {
        (h.to_string(), p.parse::<u16>().ok()?)
    } else {
        (host_port.to_string(), 80)
    };
    Some((host_port.to_string(), host, port, path))
}

async fn http_raw(
    host_port: &str,
    addr: &str,
    req_bytes: &[u8],
    timeout: Duration,
) -> Option<String> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    stream.write_all(req_bytes).await.ok()?;
    stream.flush().await.ok()?;
    let mut raw = Vec::with_capacity(8192);
    let _ = tokio::time::timeout(timeout, stream.read_to_end(&mut raw)).await;
    let _ = host_port;
    Some(String::from_utf8_lossy(&raw).into_owned())
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(xml[start..end].trim())
}

fn find_upnp_control_url(desc_xml: &str) -> Option<(String, String)> {
    for svc in [
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
    ] {
        if let Some(pos) = desc_xml.find(svc) {
            let tail = &desc_xml[pos..];
            if let Some(ctrl) = extract_xml_tag(tail, "controlURL") {
                return Some((svc.to_string(), ctrl.to_string()));
            }
        }
    }
    None
}

fn build_control_path(base_path: &str, control_url: &str) -> String {
    if control_url.starts_with('/') {
        control_url.to_string()
    } else if let Some((_, _, _, p)) = parse_http_url(control_url) {
        p
    } else {
        let dir = base_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        format!("{dir}/{control_url}")
    }
}

async fn send_upnp_soap(
    host_header: &str,
    connect_addr: &str,
    control_path: &str,
    service_type: &str,
    action: &str,
    inner_xml: &str,
    timeout: Duration,
) -> Option<String> {
    let envelope = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{service_type}\">{inner_xml}</u:{action}></s:Body></s:Envelope>"
    );
    let req = format!(
        "POST {control_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: text/xml; charset=\"utf-8\"\r\n\
         SOAPACTION: \"{service_type}#{action}\"\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{envelope}",
        envelope.len()
    );
    http_raw(host_header, connect_addr, req.as_bytes(), timeout).await
}

/// Map a UDP port via a UPnP IGD root device description XML URL.
pub async fn map_udp_upnp_via_desc_url(
    desc_url: &str,
    local_ip: Ipv4Addr,
    internal_port: u16,
    lifetime_secs: u32,
    timeout: Duration,
) -> Option<PortMapping> {
    let (host_hdr, host, port, base_path) = parse_http_url(desc_url)?;
    let connect_addr = format!("{host}:{port}");
    let get_req = format!(
        "GET {base_path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n"
    );
    let desc_resp = http_raw(&host_hdr, &connect_addr, get_req.as_bytes(), timeout).await?;
    let (service_type, raw_ctrl) = find_upnp_control_url(&desc_resp)?;
    let ctrl_path = build_control_path(&base_path, &raw_ctrl);

    let add_body = format!(
        "<NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{internal_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         <NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{local_ip}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>LanternStream</NewPortMappingDescription>\
         <NewLeaseDuration>{lifetime_secs}</NewLeaseDuration>"
    );
    let add_resp = send_upnp_soap(
        &host_hdr,
        &connect_addr,
        &ctrl_path,
        &service_type,
        "AddPortMapping",
        &add_body,
        timeout,
    )
    .await?;
    if !add_resp.lines().next().unwrap_or("").contains("200") {
        return None;
    }

    let ip_resp = send_upnp_soap(
        &host_hdr,
        &connect_addr,
        &ctrl_path,
        &service_type,
        "GetExternalIPAddress",
        "",
        timeout,
    )
    .await?;
    let ext_ip_str = extract_xml_tag(&ip_resp, "NewExternalIPAddress")?;
    let external_ip: IpAddr = ext_ip_str.parse().ok()?;

    Some(PortMapping {
        protocol: "upnp-igd".to_string(),
        external_ip,
        external_port: internal_port,
        internal_port,
        lifetime_secs,
    })
}

async fn discover_upnp_location_ssdp(timeout: Duration) -> Option<String> {
    let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
        .await
        .ok()?;
    for st in [
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
        "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    ] {
        let msg = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 1\r\n\
             ST: {st}\r\n\r\n"
        );
        let _ = sock.send_to(msg.as_bytes(), SocketAddr::V4(SSDP_MULTICAST_V4)).await;
    }
    let mut buf = [0u8; 2048];
    let n = tokio::time::timeout(timeout, sock.recv(&mut buf))
        .await
        .ok()?
        .ok()?;
    let resp = String::from_utf8_lossy(&buf[..n]);
    for line in resp.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("location:") {
            let offset = line.len() - rest.len();
            let loc = line[offset..].trim();
            if loc.starts_with("http://") {
                return Some(loc.to_string());
            }
        }
    }
    None
}

/// Race NAT-PMP and UPnP IGD SSDP concurrently under a strict outer `total_timeout`
/// so slow/silent home routers can never overrun connection setup.
pub async fn try_map_udp_port(
    internal_port: u16,
    lifetime_secs: u32,
    total_timeout: Duration,
) -> Option<PortMapping> {
    let pmp_fut = async {
        let gw = detect_default_gateway_v4()?;
        let gw_sock = SocketAddr::new(IpAddr::V4(gw), NAT_PMP_PORT);
        map_udp_nat_pmp_at(gw_sock, internal_port, lifetime_secs, total_timeout).await
    };
    let upnp_fut = async {
        let location = discover_upnp_location_ssdp(total_timeout / 2).await?;
        let local_ip = first_lan_ipv4()?;
        map_udp_upnp_via_desc_url(&location, local_ip, internal_port, lifetime_secs, total_timeout / 2).await
    };
    tokio::time::timeout(total_timeout, async move {
        tokio::pin!(pmp_fut);
        tokio::pin!(upnp_fut);
        tokio::select! {
            pmp = &mut pmp_fut => {
                if pmp.is_some() {
                    pmp
                } else {
                    upnp_fut.await
                }
            }
            upnp = &mut upnp_fut => {
                if upnp.is_some() {
                    upnp
                } else {
                    pmp_fut.await
                }
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn nat_pmp_maps_udp_port_against_mock_gateway() {
        let gw = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let gw_addr = gw.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            for _ in 0..2 {
                let (n, peer) = gw.recv_from(&mut buf).await.unwrap();
                assert!(n >= 2);
                match buf[1] {
                    0 => {
                        let resp = [0, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 42];
                        gw.send_to(&resp, peer).await.unwrap();
                    }
                    1 => {
                        let mut resp = [0u8; 16];
                        resp[0] = 0;
                        resp[1] = 129;
                        resp[8..10].copy_from_slice(&buf[4..6]);
                        resp[10..12].copy_from_slice(&buf[6..8]);
                        resp[12..16].copy_from_slice(&buf[8..12]);
                        gw.send_to(&resp, peer).await.unwrap();
                    }
                    other => panic!("unexpected NAT-PMP op {other}"),
                }
            }
        });

        let mapped = map_udp_nat_pmp_at(gw_addr, 47998, 900, Duration::from_secs(1))
            .await
            .expect("NAT-PMP mapping should succeed");
        assert_eq!(mapped.protocol, "nat-pmp");
        assert_eq!(mapped.external_ip, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)));
        assert_eq!(mapped.external_port, 47998);
        assert_eq!(mapped.internal_port, 47998);
        assert_eq!(mapped.lifetime_secs, 900);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn upnp_igd_soap_maps_udp_port_against_mock_router() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /rootDesc.xml") {
                    "<root><device><serviceList><service>\
                     <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
                     <controlURL>/ctl/IPConn</controlURL>\
                     </service></serviceList></device></root>"
                        .to_string()
                } else if req.contains("AddPortMapping") {
                    assert!(req.contains("<NewExternalPort>48010</NewExternalPort>"));
                    assert!(req.contains("<NewProtocol>UDP</NewProtocol>"));
                    "<s:Envelope><s:Body><u:AddPortMappingResponse/></s:Body></s:Envelope>"
                        .to_string()
                } else if req.contains("GetExternalIPAddress") {
                    "<s:Envelope><s:Body><u:GetExternalIPAddressResponse>\
                     <NewExternalIPAddress>198.51.100.77</NewExternalIPAddress>\
                     </u:GetExternalIPAddressResponse></s:Body></s:Envelope>"
                        .to_string()
                } else {
                    panic!("unexpected UPnP request: {req}");
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let desc_url = format!("http://{addr}/rootDesc.xml");
        let mapped = map_udp_upnp_via_desc_url(
            &desc_url,
            Ipv4Addr::new(192, 168, 1, 50),
            48010,
            600,
            Duration::from_secs(1),
        )
        .await
        .expect("UPnP mapping should succeed");

        assert_eq!(mapped.protocol, "upnp-igd");
        assert_eq!(mapped.external_ip, IpAddr::V4(Ipv4Addr::new(198, 51, 100, 77)));
        assert_eq!(mapped.external_port, 48010);
        assert_eq!(mapped.internal_port, 48010);
        assert_eq!(mapped.lifetime_secs, 600);
        srv.await.unwrap();
    }
}

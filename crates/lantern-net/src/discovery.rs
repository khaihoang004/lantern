use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::interfaces::candidate_priority;
use crate::{NetError, Result};

/// Standard Sunshine / GameStream mDNS service type.
pub const SERVICE_NVSTREAM: &str = "_nvstream._tcp.local.";
/// Native Lantern Stream mDNS service type (carries device code + capabilities).
pub const SERVICE_LANTERN: &str = "_lantern._udp.local.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub id: String,
    pub name: String,
    pub kind: HostKind,
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    pub device_code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    Lantern,
    Sunshine,
}

/// Discover Sunshine and Lantern Stream hosts on the local network via mDNS.
pub fn discover_lan_hosts(wait: Duration) -> Result<Vec<DiscoveredHost>> {
    let daemon = ServiceDaemon::new().map_err(|e| NetError::Mdns(e.to_string()))?;
    let rx_nv = daemon
        .browse(SERVICE_NVSTREAM)
        .map_err(|e| NetError::Mdns(e.to_string()))?;
    let rx_lantern = daemon
        .browse(SERVICE_LANTERN)
        .map_err(|e| NetError::Mdns(e.to_string()))?;

    let deadline = std::time::Instant::now() + wait;
    let mut by_key: HashMap<String, DiscoveredHost> = HashMap::new();

    while std::time::Instant::now() < deadline {
        let mut progressed = false;
        while let Ok(ev) = rx_nv.try_recv() {
            progressed = true;
            if let ServiceEvent::ServiceResolved(info) = ev {
                insert_resolved(&mut by_key, &info, HostKind::Sunshine);
            }
        }
        while let Ok(ev) = rx_lantern.try_recv() {
            progressed = true;
            if let ServiceEvent::ServiceResolved(info) = ev {
                insert_resolved(&mut by_key, &info, HostKind::Lantern);
            }
        }
        if !progressed {
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    let _ = daemon.shutdown();
    let mut hosts: Vec<DiscoveredHost> = by_key.into_values().collect();
    hosts.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(hosts)
}

fn insert_resolved(
    by_key: &mut HashMap<String, DiscoveredHost>,
    info: &ServiceInfo,
    kind: HostKind,
) {
    let mut addrs: Vec<IpAddr> = info
        .get_addresses()
        .iter()
        .copied()
        .filter(|ip| !ip.is_loopback())
        .collect();
    if addrs.is_empty() {
        return;
    }
    addrs.sort_by_key(|ip| candidate_priority(*ip));
    addrs.dedup();

    let props = info.get_properties();
    let id = props
        .get_property_val_str("id")
        .map(str::to_string)
        .unwrap_or_else(|| info.get_fullname().to_string());
    let name = props
        .get_property_val_str("name")
        .map(str::to_string)
        .unwrap_or_else(|| {
            info.get_fullname()
                .split('.')
                .next()
                .unwrap_or("Host")
                .to_string()
        });
    let device_code = props.get_property_val_str("code").map(str::to_string);

    debug!("mDNS resolved {:?} host {} ({:?})", kind, name, addrs);

    by_key.insert(
        format!("{kind:?}:{name}"),
        DiscoveredHost {
            id,
            name,
            kind,
            addresses: addrs,
            port: info.get_port(),
            device_code,
        },
    );
}

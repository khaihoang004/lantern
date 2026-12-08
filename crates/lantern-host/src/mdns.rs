use std::collections::HashMap;

use mdns_sd::{ServiceDaemon, ServiceInfo};
use tracing::warn;

use crate::{HostError, Result};

pub struct HostMdnsAdvertiser {
    daemon: ServiceDaemon,
    fullnames: Vec<String>,
}

impl HostMdnsAdvertiser {
    pub fn advertise(unique_id: &str, hostname: &str, http_port: u16) -> Result<Self> {
        let daemon = ServiceDaemon::new().map_err(|e| HostError::Mdns(e.to_string()))?;
        let mut fullnames = Vec::new();
        let short_id = &unique_id[..unique_id.len().min(8)];
        let host_label = format!("lantern-{short_id}.local.");

        let mut nv_props = HashMap::new();
        nv_props.insert("id".to_string(), unique_id.to_string());
        nv_props.insert("name".to_string(), hostname.to_string());

        for service_type in ["_nvstream._tcp.local.", "_lantern._udp.local."] {
            let instance = format!("{hostname}-{short_id}");
            let info = ServiceInfo::new(
                service_type,
                &instance,
                &host_label,
                "",
                http_port,
                Some(nv_props.clone()),
            )
            .map_err(|e| HostError::Mdns(e.to_string()))?
            .enable_addr_auto();

            let fullname = info.get_fullname().to_string();
            if let Err(err) = daemon.register(info) {
                warn!("mDNS register {} failed: {}", service_type, err);
            } else {
                fullnames.push(fullname);
            }
        }

        Ok(Self { daemon, fullnames })
    }
}

impl Drop for HostMdnsAdvertiser {
    fn drop(&mut self) {
        for name in &self.fullnames {
            let _ = self.daemon.unregister(name);
        }
        let _ = self.daemon.shutdown();
    }
}

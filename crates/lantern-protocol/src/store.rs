use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::identity::lantern_state_dir;
use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedHost {
    pub id: String,
    pub name: String,
    pub addresses: Vec<IpAddr>,
    pub http_port: u16,
    pub https_port: u16,
    pub server_cert_pem: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct HostBook {
    pub hosts: Vec<PairedHost>,
}

impl HostBook {
    fn path() -> PathBuf {
        lantern_state_dir().join("hosts.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        if !path.is_file() {
            return Ok(Self::default());
        }
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn save(&self) -> Result<()> {
        let dir = lantern_state_dir();
        fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(Self::path(), bytes)?;
        Ok(())
    }

    pub fn upsert(&mut self, host: PairedHost) {
        if let Some(existing) = self.hosts.iter_mut().find(|h| h.id == host.id || h.name == host.name) {
            *existing = host;
        } else {
            self.hosts.push(host);
        }
    }

    pub fn find(&self, query: &str) -> Option<&PairedHost> {
        self.hosts.iter().find(|h| {
            h.id == query
                || h.name.eq_ignore_ascii_case(query)
                || h.addresses.iter().any(|ip| ip.to_string() == query)
        })
    }
}

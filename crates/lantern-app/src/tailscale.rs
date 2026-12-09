use std::collections::HashMap;
use std::time::Duration;

use lantern_protocol::identity::lantern_state_dir;
use serde::{Deserialize, Serialize};

use crate::consent::ExternalConsent;
use crate::updater;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TailscaleConfig {
    pub tailnet: String,
    pub api_key: String,
    pub prefer_tailscale_routing: bool,
    pub auto_sync_peers: bool,
}

impl Default for TailscaleConfig {
    fn default() -> Self {
        Self {
            tailnet: String::new(),
            api_key: String::new(),
            prefer_tailscale_routing: false,
            auto_sync_peers: false,
        }
    }
}

impl TailscaleConfig {
    pub fn load() -> Self {
        let path = lantern_state_dir().join("tailscale_config.json");
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = lantern_state_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(dir.join("tailscale_config.json"), bytes);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TailscalePeer {
    pub id: String,
    pub hostname: String,
    pub dns_name: String,
    pub ips: Vec<String>,
    pub os: String,
    pub online: bool,
    pub active: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct LocalTailscaleStatus {
    pub available: bool,
    pub connected: bool,
    pub backend_state: String,
    pub tailnet_name: String,
    pub self_hostname: String,
    pub self_dns: String,
    pub self_ip: Option<String>,
    pub user_login: Option<String>,
    pub peers: Vec<TailscalePeer>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TailscaleSummary {
    pub linked: bool,
    pub local_consented: bool,
    pub api_consented: bool,
    pub has_api_key: bool,
    pub tailnet: String,
    pub prefer_tailscale_routing: bool,
    pub auto_sync_peers: bool,
    pub local_available: bool,
    pub local_connected: bool,
    pub backend_state: String,
    pub self_hostname: String,
    pub self_dns: String,
    pub self_ip: Option<String>,
    pub user_login: Option<String>,
    pub peers: Vec<TailscalePeer>,
    pub api_error: Option<String>,
}

pub fn parse_tailscale_status_json(raw: &str) -> Result<LocalTailscaleStatus, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid tailscale status JSON: {e}"))?;
    let backend_state = val
        .get("BackendState")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string();
    let connected = backend_state.eq_ignore_ascii_case("Running");
    let tailnet_name = val
        .get("CurrentTailnet")
        .and_then(|t| t.get("Name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let self_obj = val.get("Self");
    let self_hostname = self_obj
        .and_then(|s| s.get("HostName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let self_dns = self_obj
        .and_then(|s| s.get("DNSName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string();
    let self_ips: Vec<String> = self_obj
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let self_ip = self_ips
        .iter()
        .find(|ip| !ip.contains(':'))
        .cloned()
        .or_else(|| self_ips.into_iter().next());

    let self_uid = self_obj
        .and_then(|s| s.get("UserID"))
        .and_then(|v| v.as_u64())
        .map(|u| u.to_string());
    let user_login = self_uid.and_then(|uid| {
        val.get("User")
            .and_then(|u| u.get(&uid))
            .and_then(|entry| entry.get("LoginName"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });

    let mut peers = Vec::new();
    if let Some(peer_map) = val.get("Peer").and_then(|v| v.as_object()) {
        for (k, p) in peer_map {
            let ips: Vec<String> = p
                .get("TailscaleIPs")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ips.is_empty() {
                continue;
            }
            let hostname = p
                .get("HostName")
                .and_then(|v| v.as_str())
                .unwrap_or("peer")
                .to_string();
            let dns_name = p
                .get("DNSName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_end_matches('.')
                .to_string();
            let os = p
                .get("OS")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let online = p.get("Online").and_then(|v| v.as_bool()).unwrap_or(false);
            let active = p.get("Active").and_then(|v| v.as_bool()).unwrap_or(false);
            let id = p
                .get("ID")
                .and_then(|v| v.as_str())
                .unwrap_or(k)
                .to_string();
            peers.push(TailscalePeer {
                id,
                hostname,
                dns_name,
                ips,
                os,
                online,
                active,
                source: "local".to_string(),
            });
        }
    }
    peers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.hostname.cmp(&b.hostname)));

    Ok(LocalTailscaleStatus {
        available: true,
        connected,
        backend_state,
        tailnet_name,
        self_hostname,
        self_dns,
        self_ip,
        user_login,
        peers,
    })
}

pub fn parse_tailscale_api_devices_json(raw: &str) -> Result<Vec<TailscalePeer>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid Tailscale API JSON: {e}"))?;
    let Some(arr) = val.get("devices").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for d in arr {
        let ips: Vec<String> = d
            .get("addresses")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if ips.is_empty() {
            continue;
        }
        let id = d
            .get("nodeId")
            .or_else(|| d.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let dns_name = d
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim_end_matches('.')
            .to_string();
        let hostname = d
            .get("hostname")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| dns_name.split('.').next().unwrap_or("tailscale-node").to_string());
        let os = d.get("os").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let online = d
            .get("connectedToControl")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        out.push(TailscalePeer {
            id,
            hostname,
            dns_name,
            ips,
            os,
            online,
            active: false,
            source: "api".to_string(),
        });
    }
    Ok(out)
}

pub fn detect_local_tailscale() -> LocalTailscaleStatus {
    #[allow(unused_mut)]
    let mut bins = vec!["tailscale"];
    #[cfg(target_os = "windows")]
    bins.push(r"C:\Program Files\Tailscale\tailscale.exe");

    for bin in bins {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(["status", "--json"]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = cmd.output() {
            if out.status.success() {
                let txt = String::from_utf8_lossy(&out.stdout);
                if let Ok(parsed) = parse_tailscale_status_json(&txt) {
                    return parsed;
                }
            }
        }
    }
    LocalTailscaleStatus::default()
}

pub async fn fetch_cloud_tailscale_devices(tailnet: &str, api_key: &str) -> Result<Vec<TailscalePeer>, String> {
    let clean_key = api_key.trim();
    if clean_key.is_empty() {
        return Ok(Vec::new());
    }
    let tn = if tailnet.trim().is_empty() { "-" } else { tailnet.trim() };
    let url = format!("https://api.tailscale.com/api/v2/tailnet/{tn}/devices");
    let auth = format!("Bearer {clean_key}");
    let (status, body) =
        updater::http_fetch_with_headers("GET", &url, &[("Authorization", &auth)], None, Duration::from_secs(6))
            .await?;
    if !(200..300).contains(&status) {
        return Err(format!("Tailscale API HTTP {status}"));
    }
    let raw = String::from_utf8_lossy(&body);
    parse_tailscale_api_devices_json(&raw)
}

pub async fn merged_tailscale_summary(
    cfg: &TailscaleConfig,
    consent: &ExternalConsent,
) -> TailscaleSummary {
    let linked = consent.tailscale_local || consent.tailscale_api;
    if !linked {
        return TailscaleSummary {
            linked: false,
            local_consented: false,
            api_consented: false,
            has_api_key: false,
            tailnet: String::new(),
            prefer_tailscale_routing: false,
            auto_sync_peers: false,
            local_available: false,
            local_connected: false,
            backend_state: "Unlinked".to_string(),
            self_hostname: String::new(),
            self_dns: String::new(),
            self_ip: None,
            user_login: None,
            peers: Vec::new(),
            api_error: None,
        };
    }

    let local = if consent.tailscale_local {
        tokio::task::spawn_blocking(detect_local_tailscale)
            .await
            .unwrap_or_default()
    } else {
        LocalTailscaleStatus::default()
    };
    let mut by_ip: HashMap<String, TailscalePeer> = HashMap::new();
    for p in &local.peers {
        if let Some(ip) = p.ips.first() {
            by_ip.insert(ip.clone(), p.clone());
        }
    }

    let mut api_error = None;
    if consent.tailscale_api && !cfg.api_key.trim().is_empty() {
        let tn = if cfg.tailnet.trim().is_empty() {
            if local.tailnet_name.is_empty() {
                "-"
            } else {
                &local.tailnet_name
            }
        } else {
            cfg.tailnet.trim()
        };
        match fetch_cloud_tailscale_devices(tn, &cfg.api_key).await {
            Ok(api_peers) => {
                for p in api_peers {
                    if let Some(ip) = p.ips.first() {
                        by_ip.entry(ip.clone()).or_insert(p);
                    }
                }
            }
            Err(e) => api_error = Some(e),
        }
    }

    let mut peers: Vec<TailscalePeer> = by_ip.into_values().collect();
    peers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.hostname.cmp(&b.hostname)));
    let tailnet = if !cfg.tailnet.trim().is_empty() {
        cfg.tailnet.clone()
    } else {
        local.tailnet_name.clone()
    };

    TailscaleSummary {
        linked: true,
        local_consented: consent.tailscale_local,
        api_consented: consent.tailscale_api,
        has_api_key: !cfg.api_key.trim().is_empty(),
        tailnet,
        prefer_tailscale_routing: cfg.prefer_tailscale_routing,
        auto_sync_peers: cfg.auto_sync_peers,
        local_available: local.available,
        local_connected: local.connected,
        backend_state: local.backend_state,
        self_hostname: local.self_hostname,
        self_dns: local.self_dns,
        self_ip: local.self_ip,
        user_login: local.user_login,
        peers,
        api_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_and_api_tailscale_payloads() {
        let local_raw = r#"{
            "BackendState": "Running",
            "CurrentTailnet": { "Name": "khaihoang.ts.net" },
            "Self": {
                "HostName": "khai-linux",
                "DNSName": "khai-linux.tail123.ts.net.",
                "TailscaleIPs": ["100.88.12.5", "fd7a:115c:a1e0::1"],
                "UserID": 42
            },
            "User": {
                "42": { "LoginName": "khai@github" }
            },
            "Peer": {
                "node1": {
                    "ID": "n1",
                    "HostName": "win-laptop",
                    "DNSName": "win-laptop.tail123.ts.net.",
                    "TailscaleIPs": ["100.88.12.9"],
                    "OS": "windows",
                    "Online": true,
                    "Active": false
                }
            }
        }"#;
        let parsed = parse_tailscale_status_json(local_raw).unwrap();
        assert!(parsed.connected);
        assert_eq!(parsed.self_ip.as_deref(), Some("100.88.12.5"));
        assert_eq!(parsed.user_login.as_deref(), Some("khai@github"));
        assert_eq!(parsed.peers.len(), 1);
        assert_eq!(parsed.peers[0].hostname, "win-laptop");

        let api_raw = r#"{
            "devices": [
                {
                    "nodeId": "n2",
                    "name": "office-pc.tail123.ts.net",
                    "hostname": "office-pc",
                    "addresses": ["100.88.12.77"],
                    "os": "linux",
                    "connectedToControl": true
                }
            ]
        }"#;
        let api_peers = parse_tailscale_api_devices_json(api_raw).unwrap();
        assert_eq!(api_peers.len(), 1);
        assert_eq!(api_peers[0].ips[0], "100.88.12.77");
        assert_eq!(api_peers[0].source, "api");
    }
}

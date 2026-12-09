use lantern_protocol::identity::lantern_state_dir;
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

/// Consent registry for external services, third-party overlays, and non-Lantern hosts.
/// `public_stun` defaults to `true` for instant zero-config P2P UDP discovery (20-byte IP:Port probe, zero media),
/// while all other third-party integrations default to `false` until explicitly granted by the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ExternalConsent {
    /// Permission to run local `tailscale status --json` and expose/advertise local Tailscale IPs.
    pub tailscale_local: bool,
    /// Permission to query `https://api.tailscale.com` with user-provided API credentials.
    pub tailscale_api: bool,
    /// Permission to query public third-party STUN servers (Google/Cloudflare) for UDP hole punching.
    #[serde(default = "default_true")]
    pub public_stun: bool,
    /// Permission to send UPnP IGD / NAT-PMP requests to modify local router port mappings.
    pub router_portmap: bool,
    /// Permission to expose/advertise non-Tailscale VPN overlays (ZeroTier / WireGuard).
    pub other_vpn_overlays: bool,
    /// Permission to connect to GitHub Releases (`github.com`) for checking/downloading updates.
    pub github_updates: bool,
}

impl Default for ExternalConsent {
    fn default() -> Self {
        Self {
            tailscale_local: false,
            tailscale_api: false,
            public_stun: true,
            router_portmap: false,
            other_vpn_overlays: false,
            github_updates: false,
        }
    }
}

impl ExternalConsent {
    pub fn load() -> Self {
        let path = lantern_state_dir().join("external_consent.json");
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = lantern_state_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(dir.join("external_consent.json"), bytes);
            }
        }
    }

    /// Returns true if exposing or dialing this interface's VPN provider is consented.
    /// Physical LAN / non-VPN interfaces (`None`) do not require third-party consent.
    pub fn allows_vpn_provider(&self, provider: Option<&str>) -> bool {
        match provider {
            Some(p) if p.eq_ignore_ascii_case("tailscale") => self.tailscale_local,
            Some(_) => self.other_vpn_overlays,
            None => true,
        }
    }
}

/// Returns true only when `url` targets loopback (`127.0.0.1`, `localhost`, `[::1]`).
pub fn is_loopback_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or("");
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consent_defaults_to_all_false_and_filters_vpn_providers() {
        let c = ExternalConsent::default();
        assert!(!c.tailscale_local);
        assert!(!c.tailscale_api);
        assert!(c.public_stun);
        assert!(!c.router_portmap);
        assert!(!c.other_vpn_overlays);
        assert!(!c.github_updates);

        assert!(c.allows_vpn_provider(None));
        assert!(!c.allows_vpn_provider(Some("tailscale")));
        assert!(!c.allows_vpn_provider(Some("Tailscale")));
        assert!(!c.allows_vpn_provider(Some("zerotier")));

        assert!(is_loopback_url("http://127.0.0.1:8080/latest.json"));
        assert!(is_loopback_url("https://localhost/latest.json"));
        assert!(!is_loopback_url(
            "https://github.com/khaihoang004/lantern/releases/latest/download/latest.json"
        ));
    }
}

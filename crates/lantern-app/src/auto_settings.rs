use lantern_net::interfaces::{InterfaceKind, LocalInterface};
use lantern_protocol::identity::lantern_state_dir;
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

fn default_preset() -> String {
    "auto".to_string()
}

fn default_room_mode() -> String {
    "remote_control".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoSettingsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default = "default_true")]
    pub auto_prefer_tailscale: bool,
    #[serde(default = "default_room_mode")]
    pub default_room_mode: String,
}

impl Default for AutoSettingsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            preset: default_preset(),
            auto_prefer_tailscale: true,
            default_room_mode: default_room_mode(),
        }
    }
}

impl AutoSettingsConfig {
    pub fn load() -> Self {
        let path = lantern_state_dir().join("auto_settings.json");
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = lantern_state_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(dir.join("auto_settings.json"), bytes);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoRecommendation {
    pub preset: String,
    pub network_class: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: String,
    pub web_codec: u32,
    pub room_mode: String,
    pub allow_audio: bool,
    pub allow_input: bool,
    pub allow_gamepad: bool,
    pub allow_clipboard: bool,
    pub view_only: bool,
    pub prefer_tailscale: bool,
    pub reason: String,
}

pub fn recommend_settings(
    preset: &str,
    interfaces: &[LocalInterface],
    tailscale_connected: bool,
    target_transport: &str,
) -> AutoRecommendation {
    let has_lan = interfaces.iter().any(|i| i.kind == InterfaceKind::PhysicalLan);
    let has_ts_iface = interfaces.iter().any(|i| {
        i.vpn_provider
            .as_deref()
            .map(|p| p.eq_ignore_ascii_case("tailscale"))
            .unwrap_or(false)
    });
    let ts_ready = tailscale_connected || has_ts_iface;

    let net_class = match target_transport {
        "wss-relay" => "wss-relay",
        "p2p-udp" => "p2p-udp",
        "tailscale" => "tailscale",
        "lan" => "lan",
        _ => {
            if ts_ready && has_lan {
                "lan"
            } else if ts_ready {
                "tailscale"
            } else if has_lan {
                "lan"
            } else {
                "p2p-udp"
            }
        }
    };

    match preset {
        "meeting" => AutoRecommendation {
            preset: "meeting".to_string(),
            network_class: net_class.to_string(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: if net_class == "wss-relay" { 3000 } else { 4500 },
            codec: "h264".to_string(),
            web_codec: 0,
            room_mode: "meeting".to_string(),
            allow_audio: true,
            allow_input: false,
            allow_gamepad: false,
            allow_clipboard: true,
            view_only: true,
            prefer_tailscale: ts_ready,
            reason: "Phòng họp: H.264 720p30 dễ giải mã đa máy, mặc định Chỉ xem để tránh cướp chuột.".to_string(),
        },
        "present" => AutoRecommendation {
            preset: "present".to_string(),
            network_class: net_class.to_string(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: if net_class == "wss-relay" { 4000 } else { 8000 },
            codec: "h264".to_string(),
            web_codec: 0,
            room_mode: "present".to_string(),
            allow_audio: true,
            allow_input: false,
            allow_gamepad: false,
            allow_clipboard: false,
            view_only: true,
            prefer_tailscale: ts_ready,
            reason: "Trình chiếu: 1080p60 nét chữ, khóa chuột/phím khách hoàn toàn.".to_string(),
        },
        "support" => AutoRecommendation {
            preset: "support".to_string(),
            network_class: net_class.to_string(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: match net_class {
                "wss-relay" => 4000,
                "p2p-udp" => 8000,
                _ => 12000,
            },
            codec: "h264".to_string(),
            web_codec: 0,
            room_mode: "remote_control".to_string(),
            allow_audio: true,
            allow_input: true,
            allow_gamepad: false,
            allow_clipboard: true,
            view_only: false,
            prefer_tailscale: ts_ready,
            reason: "Hỗ trợ từ xa: 1080p60 bật chuột/phím + clipboard 2 chiều, tự hạ bitrate nếu qua Relay.".to_string(),
        },
        "gaming" => AutoRecommendation {
            preset: "gaming".to_string(),
            network_class: net_class.to_string(),
            width: 1920,
            height: 1080,
            fps: if matches!(net_class, "lan" | "tailscale") { 120 } else { 60 },
            bitrate_kbps: match net_class {
                "lan" => 25000,
                "tailscale" => 18000,
                "p2p-udp" => 12000,
                _ => 6000,
            },
            codec: "hevc".to_string(),
            web_codec: 1,
            room_mode: "remote_control".to_string(),
            allow_audio: true,
            allow_input: true,
            allow_gamepad: true,
            allow_clipboard: true,
            view_only: false,
            prefer_tailscale: ts_ready,
            reason: "Chơi game: ưu tiên HEVC 120 FPS trên LAN/Tailscale và bật tay cầm Xbox360.".to_string(),
        },
        "low_bandwidth" => AutoRecommendation {
            preset: "low_bandwidth".to_string(),
            network_class: net_class.to_string(),
            width: 1280,
            height: 720,
            fps: 30,
            bitrate_kbps: 2500,
            codec: "h264".to_string(),
            web_codec: 0,
            room_mode: "remote_control".to_string(),
            allow_audio: true,
            allow_input: true,
            allow_gamepad: false,
            allow_clipboard: true,
            view_only: false,
            prefer_tailscale: ts_ready,
            reason: "Mạng yếu / 4G: 720p30 @ 2.5 Mbps chống giật & rớt gói.".to_string(),
        },
        _ => {
            let (width, height, fps, bitrate_kbps, codec, web_codec, reason) = match net_class {
                "wss-relay" => (
                    1280,
                    720,
                    60,
                    4000,
                    "h264",
                    0,
                    "Tự động (Cloudflare WSS Relay): đặt 720p60 @ 4 Mbps để mượt trên gói miễn phí.",
                ),
                "p2p-udp" => (
                    1280,
                    720,
                    60,
                    8000,
                    "h264",
                    0,
                    "Tự động (P2P Direct UDP): đặt 720p60 @ 8 Mbps cân bằng độ nét và độ trễ.",
                ),
                "tailscale" => (
                    1920,
                    1080,
                    60,
                    14000,
                    "hevc",
                    1,
                    "Tự động (Tailscale Mesh): phát hiện mạng Tailscale sẵn sàng, chọn 1080p60 HEVC 14 Mbps.",
                ),
                _ => (
                    1920,
                    1080,
                    60,
                    18000,
                    "hevc",
                    1,
                    "Tự động (LAN tốc độ cao): chọn 1080p60 HEVC 18 Mbps.",
                ),
            };
            AutoRecommendation {
                preset: "auto".to_string(),
                network_class: net_class.to_string(),
                width,
                height,
                fps,
                bitrate_kbps,
                codec: codec.to_string(),
                web_codec,
                room_mode: "remote_control".to_string(),
                allow_audio: true,
                allow_input: true,
                allow_gamepad: true,
                allow_clipboard: true,
                view_only: false,
                prefer_tailscale: ts_ready,
                reason: reason.to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn recommendations_respect_presets_and_transports() {
        let lan_iface = vec![LocalInterface {
            name: "eth0".into(),
            ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
            kind: InterfaceKind::PhysicalLan,
            vpn_provider: None,
        }];
        let m = recommend_settings("meeting", &lan_iface, false, "auto");
        assert!(m.view_only);
        assert!(!m.allow_input);

        let g = recommend_settings("gaming", &lan_iface, true, "tailscale");
        assert_eq!(g.fps, 120);
        assert_eq!(g.codec, "hevc");

        let relay = recommend_settings("auto", &lan_iface, false, "wss-relay");
        assert_eq!(relay.bitrate_kbps, 4000);
        assert_eq!(relay.network_class, "wss-relay");
    }
}

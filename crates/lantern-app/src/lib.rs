use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use lantern_client::{
    launch_query_params, run_stream_session, stop_stream_session, telemetry_snapshot, CodecChoice,
    StreamRequest, TelemetrySnapshot,
};
use lantern_host::{HostOptions, HostTelemetry, LanternHostService};
use lantern_net::discovery::discover_lan_hosts;
use lantern_net::interfaces::{list_ranked_interfaces, InterfaceKind, LocalInterface};
use lantern_net::portmap::{try_map_udp_port, PortMapping};
use lantern_net::race::race_tcp_endpoints;
use lantern_net::stun::{probe_stun_v4, DEFAULT_STUN_SERVERS};
use lantern_protocol::identity::{lantern_state_dir, parse_cert_pem, ClientIdentity};
use lantern_protocol::nvhttp::{NvHttpClient, RemoteApp, DEFAULT_HTTP_PORT};
use lantern_protocol::pairing::pair_with_pin;
use lantern_protocol::store::{HostBook, PairedHost};
use rand::{Rng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub mod accounts;
pub mod api_v04;
pub mod auto_settings;
pub mod consent;
pub mod native_ui;
pub mod qr;
pub mod rooms;
pub mod tailscale;
pub mod tls;
pub mod updater;
pub mod wan_tunnel;
pub mod ws;
pub mod ws_client;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const STYLES_CSS: &str = include_str!("../ui/styles.css");
const WATCH_HTML: &str = include_str!("../ui/watch.html");
const WATCH_JS: &str = include_str!("../ui/watch.js");
const ROOM_HTML: &str = include_str!("../ui/room.html");
const ROOM_JS: &str = include_str!("../ui/room.js");

pub const DEFAULT_COORD_URL: &str = "https://lantern-coord-edge.khaihoang004.workers.dev";

pub fn default_coord_url() -> String {
    std::env::var("LANTERN_COORD_URL").unwrap_or_else(|_| DEFAULT_COORD_URL.to_string())
}

pub fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_true() -> bool {
    true
}

fn default_update_url() -> String {
    updater::DEFAULT_UPDATE_MANIFEST_URL.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityPolicy {
    pub strict_mode: bool,
    pub host_accept_required: bool,
    #[serde(default = "default_true")]
    pub allow_audio: bool,
    #[serde(default = "default_true")]
    pub allow_input: bool,
    #[serde(default = "default_true")]
    pub allow_gamepad: bool,
    #[serde(default = "default_true")]
    pub allow_clipboard: bool,
    pub block_public_relay: bool,
    #[serde(default = "default_coord_url")]
    pub coord_url: String,
    pub custom_relay: String,
    #[serde(default = "default_update_url")]
    pub update_url: String,
    pub update_pubkey_hex: String,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self {
            strict_mode: false,
            host_accept_required: false,
            allow_audio: true,
            allow_input: true,
            allow_gamepad: true,
            allow_clipboard: true,
            block_public_relay: false,
            coord_url: default_coord_url(),
            custom_relay: String::new(),
            update_url: default_update_url(),
            update_pubkey_hex: updater::DEFAULT_UPDATE_PUBKEY_HEX.to_string(),
        }
    }
}

impl SecurityPolicy {
    pub fn load() -> Self {
        let path = lantern_state_dir().join("app_policy.json");
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = lantern_state_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(dir.join("app_policy.json"), bytes);
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestJoinRequest {
    pub id: String,
    pub client_name: String,
    pub remote_hint: String,
    pub created_at_ms: u64,
    pub status: String,
    pub guest_token: Option<String>,
    pub view_only: bool,
}

#[derive(Debug, Clone)]
pub struct ApprovedGuest {
    pub view_only: bool,
    pub expires_at_ms: u64,
}

#[derive(Clone)]
pub struct AppState {
    pub streaming: Arc<AtomicBool>,
    pub host: Arc<Mutex<Option<LanternHostService>>>,
    pub host_pin: Arc<Mutex<Option<String>>>,
    pub host_device_code: Arc<Mutex<Option<String>>>,
    pub host_one_time_ticket: Arc<Mutex<Option<(String, std::time::Instant)>>>,
    pub host_secret: Arc<Mutex<Option<String>>>,
    pub viewer_token: Arc<String>,
    pub require_viewer_token: bool,
    pub web_tx: Arc<tokio::sync::broadcast::Sender<ws::WebMediaFrame>>,
    pub policy: Arc<Mutex<SecurityPolicy>>,
    pub pending_guests: Arc<Mutex<Vec<GuestJoinRequest>>>,
    pub approved_guests: Arc<Mutex<HashMap<String, ApprovedGuest>>>,
    pub port_mapping: Arc<Mutex<Option<PortMapping>>>,
    pub wan_agent_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    pub remote_sessions: Arc<Mutex<HashMap<String, wan_tunnel::RemoteWanSession>>>,
    pub accounts: Arc<Mutex<accounts::AccountVault>>,
    pub consent: Arc<Mutex<consent::ExternalConsent>>,
    pub tailscale: Arc<Mutex<tailscale::TailscaleConfig>>,
    pub auto_settings: Arc<Mutex<auto_settings::AutoSettingsConfig>>,
    pub room_sessions: Arc<Mutex<HashMap<String, rooms::ActiveRoomSession>>>,
    pub host_capture_source: Arc<Mutex<String>>,
    pub host_quality: Arc<Mutex<HostQualityCap>>,
    pub turn_config: Arc<Mutex<lantern_net::turn::TurnConfig>>,
}

pub fn load_turn_config() -> lantern_net::turn::TurnConfig {
    let path = lantern_protocol::identity::lantern_state_dir().join("turn_config.json");
    std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_turn_config(cfg: &lantern_net::turn::TurnConfig) {
    let dir = lantern_protocol::identity::lantern_state_dir();
    if std::fs::create_dir_all(&dir).is_ok() {
        if let Ok(bytes) = serde_json::to_vec_pretty(cfg) {
            let _ = std::fs::write(dir.join("turn_config.json"), bytes);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostQualityCap {
    pub preset: String,
    pub max_w: u32,
    pub max_h: u32,
    pub max_fps: u32,
    pub max_bitrate_kbps: u32,
}

impl Default for HostQualityCap {
    fn default() -> Self {
        Self::from_preset("auto")
    }
}

impl HostQualityCap {
    pub fn from_preset(preset: &str) -> Self {
        match preset.trim() {
            "480p" => Self {
                preset: "480p".to_string(),
                max_w: 854,
                max_h: 480,
                max_fps: 30,
                max_bitrate_kbps: 2000,
            },
            "720p" => Self {
                preset: "720p".to_string(),
                max_w: 1280,
                max_h: 720,
                max_fps: 60,
                max_bitrate_kbps: 6000,
            },
            "1080p" => Self {
                preset: "1080p".to_string(),
                max_w: 1920,
                max_h: 1080,
                max_fps: 60,
                max_bitrate_kbps: 10000,
            },
            "1080p_hq" => Self {
                preset: "1080p_hq".to_string(),
                max_w: 1920,
                max_h: 1080,
                max_fps: 60,
                max_bitrate_kbps: 20000,
            },
            "1440p" => Self {
                preset: "1440p".to_string(),
                max_w: 2560,
                max_h: 1440,
                max_fps: 60,
                max_bitrate_kbps: 30000,
            },
            _ => Self {
                preset: "auto".to_string(),
                max_w: 1920,
                max_h: 1080,
                max_fps: 60,
                max_bitrate_kbps: 15000,
            },
        }
    }

    pub fn clamp_start(
        &self,
        w: Option<u32>,
        h: Option<u32>,
        fps: Option<u32>,
        bitrate: Option<u32>,
    ) -> (u32, u32, u32, u32) {
        (
            w.unwrap_or(1280).clamp(320, self.max_w.max(320)),
            h.unwrap_or(720).clamp(240, self.max_h.max(240)),
            fps.unwrap_or(60).clamp(15, self.max_fps.max(15)),
            bitrate
                .unwrap_or(self.max_bitrate_kbps.min(12000))
                .clamp(500, self.max_bitrate_kbps.max(500)),
        )
    }
}

impl Default for AppState {
    fn default() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(512);
        let mut tok = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut tok);
        Self {
            streaming: Arc::new(AtomicBool::new(false)),
            host: Arc::new(Mutex::new(None)),
            host_pin: Arc::new(Mutex::new(None)),
            host_device_code: Arc::new(Mutex::new(None)),
            host_one_time_ticket: Arc::new(Mutex::new(None)),
            host_secret: Arc::new(Mutex::new(None)),
            viewer_token: Arc::new(hex::encode(tok)),
            require_viewer_token: false,
            web_tx: Arc::new(tx),
            policy: Arc::new(Mutex::new(SecurityPolicy::load())),
            pending_guests: Arc::new(Mutex::new(Vec::new())),
            approved_guests: Arc::new(Mutex::new(HashMap::new())),
            port_mapping: Arc::new(Mutex::new(None)),
            wan_agent_cancel: Arc::new(Mutex::new(None)),
            remote_sessions: Arc::new(Mutex::new(HashMap::new())),
            accounts: Arc::new(Mutex::new(accounts::AccountVault::load())),
            consent: Arc::new(Mutex::new(consent::ExternalConsent::load())),
            tailscale: Arc::new(Mutex::new(tailscale::TailscaleConfig::load())),
            auto_settings: Arc::new(Mutex::new(auto_settings::AutoSettingsConfig::load())),
            room_sessions: Arc::new(Mutex::new(HashMap::new())),
            host_capture_source: Arc::new(Mutex::new("monitor".to_string())),
            host_quality: Arc::new(Mutex::new(HostQualityCap::default())),
            turn_config: Arc::new(Mutex::new(load_turn_config())),
        }
    }
}

#[derive(Serialize)]
pub struct StateResp {
    pub interfaces: Vec<LocalInterface>,
    pub paired_hosts: Vec<PairedHost>,
    pub streaming: bool,
    pub telemetry: TelemetrySnapshot,
    pub host_running: bool,
    pub host_pin: Option<String>,
    pub host_device_code: Option<String>,
    pub host_one_time_ticket: Option<String>,
    pub viewer_token: String,
    pub host_telemetry: HostTelemetry,
    pub policy: SecurityPolicy,
    pub pending_guests: Vec<GuestJoinRequest>,
    pub invite_url: String,
    pub app_version: String,
    pub port_mapping: Option<PortMapping>,
    pub active_account: Option<String>,
    pub active_display_name: String,
    pub guest_name: String,
    pub saved_accounts_count: usize,
    pub auto_settings: auto_settings::AutoSettingsConfig,
    pub tailscale_connected: bool,
    pub tailscale_ip: Option<String>,
    pub recent_rooms: Vec<accounts::RecentRoom>,
    pub consent: consent::ExternalConsent,
    pub host_capture_source: String,
    pub host_quality: HostQualityCap,
    pub turn_config: lantern_net::turn::TurnConfig,
}

#[derive(Deserialize)]
struct HostStartReq {
    synthetic: Option<bool>,
    #[serde(alias = "basePort")]
    base_port: Option<u16>,
    #[serde(alias = "advertiseMdns")]
    advertise_mdns: Option<bool>,
    room_mode: Option<String>,
    capture_source: Option<String>,
    quality: Option<String>,
}

#[derive(Deserialize)]
struct HostQualityReq {
    preset: String,
}

#[derive(Deserialize)]
struct HostCaptureSourceReq {
    source: String,
}

#[derive(Deserialize)]
struct HostRegisterCodeReq {
    coord_url: Option<String>,
    access_pin: Option<String>,
    probe_stun: Option<bool>,
}

#[derive(Deserialize)]
struct ConnectCodeReq {
    coord_url: Option<String>,
    device_code: String,
    pin: String,
    force_wan: Option<bool>,
    allow_udp_punch: Option<bool>,
}

#[derive(Serialize, Deserialize)]
struct CoordRegisterReq {
    host_secret: Option<String>,
    device_code: Option<String>,
    device_name: String,
    http_port: u16,
    https_port: u16,
    candidates: Vec<SocketAddr>,
    vpn_ips: Vec<String>,
    access_pin: String,
    blind_mode: bool,
    ttl_secs: Option<u64>,
}

#[derive(Deserialize)]
struct CoordRegisterResp {
    device_code: String,
    #[serde(default)]
    host_secret: String,
    expires_in_secs: u64,
}

#[derive(Serialize)]
struct CoordResolveReq {
    device_code: String,
    access_pin: String,
}

#[derive(Deserialize)]
struct CoordResolveResp {
    #[allow(dead_code)]
    device_name: String,
    http_port: u16,
    #[allow(dead_code)]
    https_port: u16,
    candidates: Vec<SocketAddr>,
    vpn_ips: Vec<String>,
}

#[derive(Deserialize)]
struct PairReq {
    host: String,
    pin: String,
    port: Option<u16>,
}

#[derive(Deserialize)]
struct AppsReq {
    host: String,
}

#[derive(Deserialize)]
struct PlayReq {
    host: String,
    app: String,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    codec: CodecChoice,
    vsync: bool,
    fullscreen: bool,
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": msg.into() })))
}

pub(crate) async fn http_post_json<TReq: Serialize, TResp: DeserializeOwned>(
    base_url: &str,
    path: &str,
    body: &TReq,
) -> Result<TResp, (StatusCode, String)> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Coordinator URL phải bắt đầu bằng http:// hoặc https://".to_string(),
        ));
    }
    let full_url = format!("{trimmed}{path}");
    let payload = serde_json::to_vec(body)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Serialize error: {e}")))?;

    let (code_num, resp_body) =
        updater::http_fetch_raw("POST", &full_url, Some(&payload), Duration::from_secs(5))
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

    let status = StatusCode::from_u16(code_num).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let err_msg = String::from_utf8_lossy(&resp_body).trim().to_string();
        return Err((
            status,
            if err_msg.is_empty() {
                format!("Coordinator HTTP {code_num}")
            } else {
                err_msg
            },
        ));
    }

    serde_json::from_slice(&resp_body)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Lỗi parse JSON từ Coordinator: {e}")))
}

pub fn build_app_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(|| async { Html(INDEX_HTML) }))
        .route("/watch", get(|| async { Html(WATCH_HTML) }))
        .route("/room", get(|| async { Html(ROOM_HTML) }))
        .route("/app.js", get(|| async {
            ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], APP_JS).into_response()
        }))
        .route("/watch.js", get(|| async {
            ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], WATCH_JS).into_response()
        }))
        .route("/room.js", get(|| async {
            ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], ROOM_JS).into_response()
        }))
        .route("/styles.css", get(|| async {
            ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLES_CSS).into_response()
        }))
        .route("/ws", get(ws::get_ws))
        .route("/ws/remote/{id}", get(ws::get_remote_ws))
        .route("/ws/room/{id}", get(rooms::get_ws_room))
        .route("/api/state", get(get_state))
        .route("/api/policy", get(get_policy).post(post_policy))
        .route("/api/host/start", post(post_host_start))
        .route("/api/host/stop", post(post_host_stop))
        .route("/api/host/pin", post(post_host_pin))
        .route("/api/host/capture-source", post(post_host_capture_source))
        .route("/api/host/quality", post(post_host_quality))
        .route("/api/host/register-code", post(post_host_register_code))
        .route("/api/host/quick-share", post(post_host_quick_share))
        .route("/api/host/guest-decide", post(post_host_guest_decide))
        .route("/api/update/check", post(post_update_check))
        .route("/api/update/install", post(api_v04::post_update_install))
        .route("/api/clipboard", get(get_clipboard_api).post(post_clipboard_api))
        .route("/api/connect-code", post(post_connect_code))
        .route("/api/smart-join", post(api_v04::post_smart_join))
        .route("/api/rooms/create", post(api_v04::post_rooms_create))
        .route("/api/rooms/inspect", post(api_v04::post_rooms_inspect))
        .route("/api/rooms/join", post(api_v04::post_rooms_join))
        .route("/api/rooms/leave", post(api_v04::post_rooms_leave))
        .route("/api/rooms/devices", get(api_v04::get_rooms_devices))
        .route("/api/rooms/media", post(api_v04::post_rooms_media))
        .route("/api/rooms/peer-audio", post(api_v04::post_rooms_peer_audio))
        .route("/api/accounts", get(api_v04::get_accounts))
        .route("/api/accounts/register", post(api_v04::post_accounts_register))
        .route("/api/accounts/login", post(api_v04::post_accounts_login))
        .route("/api/accounts/switch", post(api_v04::post_accounts_switch))
        .route("/api/accounts/logout", post(api_v04::post_accounts_logout))
        .route("/api/accounts/guest", post(api_v04::post_accounts_guest))
        .route("/api/devices", get(api_v04::get_devices))
        .route("/api/devices/register-self", post(api_v04::post_devices_register_self))
        .route("/api/devices/upsert", post(api_v04::post_devices_upsert))
        .route("/api/devices/delete", post(api_v04::post_devices_delete))
        .route("/api/devices/sync", post(api_v04::post_devices_sync))
        .route("/api/tailscale/status", get(api_v04::get_tailscale_status))
        .route("/api/tailscale/link", post(api_v04::post_tailscale_link))
        .route("/api/tailscale/unlink", post(api_v04::post_tailscale_unlink))
        .route("/api/tailscale/config", post(api_v04::post_tailscale_config))
        .route("/api/tailscale/import", post(api_v04::post_tailscale_import))
        .route("/api/consent", get(api_v04::get_consent).post(api_v04::post_consent))
        .route("/api/turn-config", get(get_turn_config).post(post_turn_config))
        .route("/api/auto-settings", get(api_v04::get_auto_settings).post(api_v04::post_auto_settings))
        .route("/api/auto-settings/recommend", get(api_v04::get_auto_settings_recommend))
        .route("/api/auto-settings/apply", post(api_v04::post_auto_settings_apply))
        .route("/api/discover", post(post_discover))
        .route("/api/pair", post(post_pair))
        .route("/api/apps", post(post_apps))
        .route("/api/play", post(post_play))
        .route("/api/stop", post(post_stop))
        .with_state(state)
}

/// External TLS viewer router (`0.0.0.0:4175`): exposes ONLY the `/watch` viewer, guest knock/poll, and token-gated `/ws`
/// without leaking admin pairing, PINs, or host management APIs.
pub fn build_viewer_router(mut state: AppState) -> Router {
    state.require_viewer_token = true;
    Router::new()
        .route("/", get(|| async { Html(WATCH_HTML) }))
        .route("/watch", get(|| async { Html(WATCH_HTML) }))
        .route("/watch.js", get(|| async {
            ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], WATCH_JS).into_response()
        }))
        .route("/styles.css", get(|| async {
            ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], STYLES_CSS).into_response()
        }))
        .route("/api/guest/info", get(get_guest_info))
        .route("/api/guest/knock", post(post_guest_knock))
        .route("/api/guest/poll", get(get_guest_poll))
        .route("/ws", get(ws::get_ws))
        .route("/ws/remote/{id}", get(ws::get_remote_ws))
        .with_state(state)
}

fn compute_invite_url(interfaces: &[LocalInterface], token: &str) -> String {
    let best_ip = interfaces
        .iter()
        .find(|i| i.kind == InterfaceKind::PhysicalLan || i.kind == InterfaceKind::OverlayVpn)
        .map(|i| i.ip)
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    match best_ip {
        IpAddr::V6(v6) => format!("https://[{v6}]:4175/watch?token={token}"),
        IpAddr::V4(v4) => format!("https://{v4}:4175/watch?token={token}"),
    }
}

async fn get_state(State(state): State<AppState>) -> Json<StateResp> {
    let consent = state.consent.lock().unwrap().clone();
    let interfaces: Vec<LocalInterface> = list_ranked_interfaces()
        .into_iter()
        .filter(|i| {
            i.kind != InterfaceKind::OverlayVpn
                || consent.allows_vpn_provider(i.vpn_provider.as_deref())
        })
        .collect();
    let paired_hosts = HostBook::load().map(|b| b.hosts).unwrap_or_default();
    let streaming = state.streaming.load(Ordering::Acquire);
    let telemetry = telemetry_snapshot();
    let (host_running, host_telemetry) = {
        let guard = state.host.lock().unwrap();
        match guard.as_ref() {
            Some(h) => (true, h.telemetry()),
            None => (false, HostTelemetry::default()),
        }
    };
    let (host_pin, host_device_code, host_one_time_ticket) = if host_running {
        let mut ticket_guard = state.host_one_time_ticket.lock().unwrap();
        let ticket = ticket_guard
            .as_ref()
            .filter(|(_, created)| created.elapsed() < std::time::Duration::from_secs(300))
            .map(|(t, _)| t.clone());
        if ticket.is_none() {
            *ticket_guard = None;
        }
        (
            state.host_pin.lock().unwrap().clone(),
            state.host_device_code.lock().unwrap().clone(),
            ticket,
        )
    } else {
        (None, None, None)
    };
    let policy = state.policy.lock().unwrap().clone();
    let now_ms = unix_ms_now();
    let pending_guests: Vec<GuestJoinRequest> = {
        let mut pg = state.pending_guests.lock().unwrap();
        pg.retain(|g| now_ms.saturating_sub(g.created_at_ms) < 5 * 60 * 1000);
        pg.iter().filter(|g| g.status == "pending").cloned().collect()
    };
    let invite_url = compute_invite_url(&interfaces, &state.viewer_token);
    let port_mapping = state.port_mapping.lock().unwrap().clone();
    let tailscale_ip = if consent.tailscale_local {
        interfaces
            .iter()
            .find(|i| {
                i.vpn_provider
                    .as_deref()
                    .map(|p| p.eq_ignore_ascii_case("tailscale"))
                    .unwrap_or(false)
            })
            .map(|i| i.ip.to_string())
    } else {
        None
    };
    let (active_account, active_display_name, guest_name, saved_accounts_count, recent_rooms) = {
        let v = state.accounts.lock().unwrap();
        (
            v.active_username.clone(),
            v.active_display_name(),
            v.guest_name.clone(),
            v.accounts.len(),
            v.effective_recent_rooms(),
        )
    };
    let auto_settings = state.auto_settings.lock().unwrap().clone();
    let host_capture_source = state.host_capture_source.lock().unwrap().clone();
    let host_quality = state.host_quality.lock().unwrap().clone();
    let turn_config = state.turn_config.lock().unwrap().clone();
    Json(StateResp {
        interfaces,
        paired_hosts,
        streaming,
        telemetry,
        host_running,
        host_pin,
        host_device_code,
        host_one_time_ticket,
        viewer_token: state.viewer_token.as_ref().clone(),
        host_telemetry,
        policy,
        pending_guests,
        invite_url,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        port_mapping,
        active_account,
        active_display_name,
        guest_name,
        saved_accounts_count,
        auto_settings,
        tailscale_connected: tailscale_ip.is_some(),
        tailscale_ip,
        recent_rooms,
        consent,
        host_capture_source,
        host_quality,
        turn_config,
    })
}

async fn get_turn_config(State(state): State<AppState>) -> Json<lantern_net::turn::TurnConfig> {
    Json(state.turn_config.lock().unwrap().clone())
}

async fn post_turn_config(
    State(state): State<AppState>,
    Json(cfg): Json<lantern_net::turn::TurnConfig>,
) -> (StatusCode, Json<serde_json::Value>) {
    if !cfg.is_valid() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "Nhập địa chỉ TURN/API hợp lệ (kèm Username/Password hoặc Secret nếu cần)."
            })),
        );
    }
    save_turn_config(&cfg);
    *state.turn_config.lock().unwrap() = cfg.clone();
    (
        StatusCode::OK,
        Json(serde_json::json!({ "ok": true, "turn_config": cfg })),
    )
}

async fn post_host_quality(
    State(state): State<AppState>,
    Json(req): Json<HostQualityReq>,
) -> Json<serde_json::Value> {
    let cap = HostQualityCap::from_preset(&req.preset);
    *state.host_quality.lock().unwrap() = cap.clone();
    if let Some(h) = state.host.lock().unwrap().as_ref() {
        h.set_web_bitrate(cap.max_bitrate_kbps);
    }
    Json(serde_json::json!({ "ok": true, "hostQuality": cap }))
}

fn parse_capture_source_mode(raw: Option<&str>) -> (String, i32) {
    match raw.map(str::trim).unwrap_or("monitor") {
        "monitor_pick" => ("monitor_pick".to_string(), 1),
        "window" => ("window".to_string(), 2),
        "pick" => ("pick".to_string(), 3),
        _ => ("monitor".to_string(), 0),
    }
}

async fn post_host_capture_source(
    State(state): State<AppState>,
    Json(req): Json<HostCaptureSourceReq>,
) -> Json<serde_json::Value> {
    let (label, code) = parse_capture_source_mode(Some(&req.source));
    *state.host_capture_source.lock().unwrap() = label.clone();
    if let Some(h) = state.host.lock().unwrap().as_ref() {
        h.set_capture_source(code);
    }
    Json(serde_json::json!({ "ok": true, "source": label }))
}

async fn post_host_start(
    State(state): State<AppState>,
    Json(req): Json<HostStartReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if let Some(ref q) = req.quality {
        *state.host_quality.lock().unwrap() = HostQualityCap::from_preset(q);
    }
    let mut guard = state.host.lock().unwrap();
    if let Some(h) = guard.as_ref() {
        return Ok(Json(serde_json::json!({
            "running": true,
            "httpPort": h.http_port,
            "httpsPort": h.https_port,
            "rtspPort": h.rtsp_port,
        })));
    }
    let mut opts = HostOptions::default();
    opts.synthetic = req.synthetic.unwrap_or(false);
    if let Some(p) = req.base_port {
        opts.base_port = p;
    }
    if let Some(mdns) = req.advertise_mdns {
        opts.advertise_mdns = mdns;
    }
    let (cs_label, cs_code) = parse_capture_source_mode(req.capture_source.as_deref());
    *state.host_capture_source.lock().unwrap() = cs_label;
    opts.capture_source = cs_code;
    let service = LanternHostService::start(opts)
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    service.set_frame_callback(
        Some(ws::host_web_frame_trampoline),
        Arc::as_ptr(&state.web_tx) as *mut std::ffi::c_void,
    );
    let resp = serde_json::json!({
        "running": true,
        "httpPort": service.http_port,
        "httpsPort": service.https_port,
        "rtspPort": service.rtsp_port,
    });
    *guard = Some(service);
    Ok(Json(resp))
}

async fn post_host_stop(State(state): State<AppState>) -> Json<serde_json::Value> {
    if let Some(cancel) = state.wan_agent_cancel.lock().unwrap().take() {
        cancel.store(true, Ordering::Release);
    }
    let old_host = {
        let mut guard = state.host.lock().unwrap();
        if let Some(h) = guard.as_ref() {
            h.set_frame_callback(None, std::ptr::null_mut());
        }
        guard.take()
    };
    *state.host_pin.lock().unwrap() = None;
    *state.host_device_code.lock().unwrap() = None;
    *state.host_one_time_ticket.lock().unwrap() = None;
    if let Some(host) = old_host {
        let _ = tokio::task::spawn_blocking(move || drop(host)).await;
    }
    Json(serde_json::json!({ "running": false }))
}

async fn post_host_pin(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let guard = state.host.lock().unwrap();
    let Some(host) = guard.as_ref() else {
        return Err(json_err(StatusCode::CONFLICT, "Hãy bật Máy phát trước."));
    };
    let pin = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000u32));
    host.set_pin(pin.clone(), 120);
    *state.host_pin.lock().unwrap() = Some(pin.clone());
    Ok(Json(serde_json::json!({ "pin": pin, "ttlSecs": 120 })))
}

async fn post_host_register_code(
    State(state): State<AppState>,
    Json(req): Json<HostRegisterCodeReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let (hostname, http_port, https_port, pin, existing_code, existing_secret) = {
        let guard = state.host.lock().unwrap();
        let Some(host) = guard.as_ref() else {
            return Err(json_err(StatusCode::CONFLICT, "Hãy bật Máy phát trước."));
        };

        let pin = match req.access_pin.filter(|p| !p.trim().is_empty()) {
            Some(p) => p,
            None => state
                .host_pin
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| format!("{:06}", rand::thread_rng().gen_range(0..1_000_000u32))),
        };
        host.set_pin(pin.clone(), 900);
        *state.host_pin.lock().unwrap() = Some(pin.clone());

        let existing = state.host_device_code.lock().unwrap().clone();
        let existing_secret = state.host_secret.lock().unwrap().clone();
        (host.hostname.clone(), host.http_port, host.https_port, pin, existing, existing_secret)
    };

    let consent = state.consent.lock().unwrap().clone();
    let ifaces = list_ranked_interfaces();
    let mut candidates: Vec<SocketAddr> = Vec::new();
    let mut vpn_ips: Vec<String> = Vec::new();
    for iface in &ifaces {
        if iface.kind == InterfaceKind::OverlayVpn
            && !consent.allows_vpn_provider(iface.vpn_provider.as_deref())
        {
            continue;
        }
        if iface.vpn_provider.is_some() {
            vpn_ips.push(iface.ip.to_string());
        }
        let sa = SocketAddr::new(iface.ip, http_port);
        if !candidates.contains(&sa) {
            candidates.push(sa);
        }
    }
    if candidates.is_empty() {
        candidates.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), http_port));
    }

    let coord_url = req
        .coord_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_coord_url);
    let blind_mode = !wan_tunnel::is_local_coord(&coord_url);

    let mut stun_mapped = Vec::new();
    let mut symmetric_nat = false;
    if !blind_mode && consent.public_stun && req.probe_stun.unwrap_or(true) {
        if let Ok(stun) = tokio::time::timeout(
            Duration::from_millis(350),
            probe_stun_v4(DEFAULT_STUN_SERVERS, Duration::from_millis(300)),
        )
        .await
        {
            symmetric_nat = stun.symmetric_nat;
            for m in stun.mapped_addrs {
                stun_mapped.push(m.to_string());
                let host_sa = SocketAddr::new(m.ip(), http_port);
                if !candidates.contains(&host_sa) {
                    candidates.push(host_sa);
                }
            }
        }
    }

    let coord_req = CoordRegisterReq {
        host_secret: existing_secret,
        device_code: existing_code,
        device_name: hostname,
        http_port,
        https_port,
        candidates: if blind_mode { Vec::new() } else { candidates.clone() },
        vpn_ips: if blind_mode { Vec::new() } else { vpn_ips.clone() },
        access_pin: pin.clone(),
        blind_mode,
        ttl_secs: Some(900),
    };
    let resp: CoordRegisterResp = http_post_json(&coord_url, "/v1/register", &coord_req)
        .await
        .map_err(|(st, msg)| json_err(st, msg))?;

    let mut registered_secret = String::new();
    let mut one_time_ticket = String::new();
    if state.host.lock().unwrap().is_some() {
        *state.host_device_code.lock().unwrap() = Some(resp.device_code.clone());
        if !resp.host_secret.is_empty() {
            registered_secret = resp.host_secret.clone();
            *state.host_secret.lock().unwrap() = Some(resp.host_secret);
        } else if let Some(s) = state.host_secret.lock().unwrap().as_ref() {
            registered_secret = s.clone();
        }
        let mut t_guard = state.host_one_time_ticket.lock().unwrap();
        let existing_t = t_guard
            .as_ref()
            .filter(|(_, created)| created.elapsed() < std::time::Duration::from_secs(240))
            .map(|(t, _)| t.clone());
        one_time_ticket = if let Some(t) = existing_t {
            t
        } else {
            let mut tb = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut tb);
            let t = hex::encode(tb);
            *t_guard = Some((t.clone(), std::time::Instant::now()));
            t
        };
    }
    if !registered_secret.is_empty() {
        if let Some(prev) = state.wan_agent_cancel.lock().unwrap().take() {
            prev.store(true, Ordering::Release);
        }
        let cancel = wan_tunnel::spawn_host_wan_agent(
            state.clone(),
            coord_url,
            resp.device_code.clone(),
            registered_secret,
            pin.clone(),
        );
        *state.wan_agent_cancel.lock().unwrap() = Some(cancel);
    }

    Ok(Json(serde_json::json!({
        "deviceCode": resp.device_code,
        "accessPin": pin,
        "oneTimeTicket": one_time_ticket,
        "expiresInSecs": resp.expires_in_secs,
        "candidates": candidates,
        "vpnIps": vpn_ips,
        "stunMapped": stun_mapped,
        "symmetricNat": symmetric_nat,
    })))
}

#[derive(Deserialize)]
struct GuestKnockReq {
    client_name: Option<String>,
}

#[derive(Deserialize)]
struct GuestDecideReq {
    request_id: String,
    approve: bool,
    view_only: Option<bool>,
}

#[derive(Deserialize)]
struct GuestPollQuery {
    id: String,
}

#[derive(Deserialize)]
struct UpdateCheckReq {
    manifest_url: Option<String>,
    pubkey_hex: Option<String>,
    confirm_consent: Option<bool>,
}

#[derive(Deserialize)]
struct ClipboardReq {
    text: String,
}

fn is_lan_or_vpn_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

async fn get_policy(State(state): State<AppState>) -> Json<SecurityPolicy> {
    Json(state.policy.lock().unwrap().clone())
}

async fn post_policy(
    State(state): State<AppState>,
    Json(mut req): Json<SecurityPolicy>,
) -> Json<SecurityPolicy> {
    if req.coord_url.trim().is_empty() {
        req.coord_url = default_coord_url();
    }
    if req.update_url.trim().is_empty() {
        req.update_url = updater::DEFAULT_UPDATE_MANIFEST_URL.to_string();
    }
    req.save();
    *state.policy.lock().unwrap() = req.clone();
    Json(req)
}

async fn post_host_quick_share(
    State(state): State<AppState>,
    Json(req): Json<HostStartReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if let Some(ref mode) = req.room_mode {
        let mut p = state.policy.lock().unwrap();
        if mode == "present" {
            p.allow_input = false;
            p.allow_gamepad = false;
            p.save();
        } else if mode == "remote_control" {
            p.allow_input = true;
            p.save();
        }
    }
    let start_res = post_host_start(State(state.clone()), Json(req)).await?;
    let rtsp_port = start_res.0["rtspPort"].as_u64().unwrap_or(48010) as u16;

    let consent = state.consent.lock().unwrap().clone();
    // Opt-in UPnP / NAT-PMP UDP port map (only when user granted router_portmap consent)
    let mapped = if consent.router_portmap {
        let pm = try_map_udp_port(47998, 900, Duration::from_millis(650)).await;
        if pm.is_some() {
            *state.port_mapping.lock().unwrap() = pm.clone();
        }
        pm
    } else {
        None
    };

    let coord_url = state.policy.lock().unwrap().coord_url.clone();
    let reg_result = post_host_register_code(
        State(state.clone()),
        Json(HostRegisterCodeReq {
            coord_url: Some(coord_url),
            access_pin: None,
            probe_stun: Some(consent.public_stun),
        }),
    )
    .await;

    let ifaces = list_ranked_interfaces();
    let invite_url = compute_invite_url(&ifaces, &state.viewer_token);
    let local_pin = {
        let mut g = state.host_pin.lock().unwrap();
        if let Some(p) = g.clone() {
            p
        } else {
            let p = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000u32));
            if let Some(cancel) = state.wan_agent_cancel.lock().unwrap().take() {
        cancel.store(true, Ordering::Release);
    }
    if let Some(h) = state.host.lock().unwrap().as_ref() {
                h.set_pin(p.clone(), 900);
            }
            *g = Some(p.clone());
            p
        }
    };

    match reg_result {
        Ok(Json(v)) => Ok(Json(serde_json::json!({
            "running": true,
            "rtspPort": rtsp_port,
            "inviteUrl": invite_url,
            "deviceCode": v["deviceCode"],
            "accessPin": v["accessPin"],
            "oneTimeTicket": v["oneTimeTicket"],
            "portMapping": mapped,
            "coordRegistered": true,
        }))),
        Err((_, err_json)) => Ok(Json(serde_json::json!({
            "running": true,
            "rtspPort": rtsp_port,
            "inviteUrl": invite_url,
            "deviceCode": serde_json::Value::Null,
            "accessPin": local_pin,
            "portMapping": mapped,
            "coordRegistered": false,
            "coordError": err_json["error"],
        }))),
    }
}

async fn get_guest_info(State(state): State<AppState>) -> Json<serde_json::Value> {
    let p = state.policy.lock().unwrap().clone();
    Json(serde_json::json!({
        "hostAcceptRequired": p.host_accept_required,
        "allowClipboard": p.allow_clipboard,
    }))
}

async fn post_guest_knock(
    State(state): State<AppState>,
    Json(req): Json<GuestKnockReq>,
) -> Json<serde_json::Value> {
    let host_accept_required = state.policy.lock().unwrap().host_accept_required;
    let client_name = req
        .client_name
        .unwrap_or_else(|| "Khách Web".to_string())
        .chars()
        .take(48)
        .collect::<String>();
    let mut id_bytes = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut id_bytes);
    let id = hex::encode(id_bytes);

    let entry = GuestJoinRequest {
        id: id.clone(),
        client_name,
        remote_hint: "Web Viewer".to_string(),
        created_at_ms: unix_ms_now(),
        status: if host_accept_required {
            "pending".to_string()
        } else {
            "approved".to_string()
        },
        guest_token: if host_accept_required {
            None
        } else {
            Some(state.viewer_token.as_ref().clone())
        },
        view_only: state.policy.lock().unwrap().strict_mode,
    };

    let mut pending = state.pending_guests.lock().unwrap();
    if pending.len() >= 32 {
        pending.remove(0);
    }
    pending.push(entry.clone());

    Json(serde_json::json!({
        "requestId": id,
        "status": entry.status,
        "hostAcceptRequired": host_accept_required,
        "guestToken": entry.guest_token,
    }))
}

async fn get_guest_poll(
    State(state): State<AppState>,
    Query(q): Query<GuestPollQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let pending = state.pending_guests.lock().unwrap();
    let Some(req) = pending.iter().find(|g| g.id == q.id) else {
        return Err(json_err(StatusCode::NOT_FOUND, "Yêu cầu tham gia không tồn tại"));
    };
    Ok(Json(serde_json::json!({
        "status": req.status,
        "guestToken": req.guest_token,
        "viewOnly": req.view_only,
    })))
}

async fn post_host_guest_decide(
    State(state): State<AppState>,
    Json(req): Json<GuestDecideReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut pending = state.pending_guests.lock().unwrap();
    let Some(item) = pending.iter_mut().find(|g| g.id == req.request_id) else {
        return Err(json_err(StatusCode::NOT_FOUND, "Không tìm thấy yêu cầu khách"));
    };
    if !req.approve {
        item.status = "rejected".to_string();
        item.guest_token = None;
        return Ok(Json(serde_json::json!({ "status": "rejected" })));
    }
    let mut tok_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut tok_bytes);
    let guest_tok = hex::encode(tok_bytes);
    let view_only = req.view_only.unwrap_or(false);
    item.status = "approved".to_string();
    item.guest_token = Some(guest_tok.clone());
    item.view_only = view_only;

    state.approved_guests.lock().unwrap().insert(
        guest_tok.clone(),
        ApprovedGuest {
            view_only,
            expires_at_ms: unix_ms_now() + 6 * 3600 * 1000,
        },
    );
    Ok(Json(serde_json::json!({
        "status": "approved",
        "guestToken": guest_tok,
        "viewOnly": view_only,
    })))
}

async fn post_update_check(
    State(state): State<AppState>,
    Json(req): Json<UpdateCheckReq>,
) -> Result<Json<updater::UpdateCheckResult>, (StatusCode, Json<serde_json::Value>)> {
    let (default_url, default_pk) = {
        let p = state.policy.lock().unwrap();
        (p.update_url.clone(), p.update_pubkey_hex.clone())
    };
    let manifest_url = req
        .manifest_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_url);
    if !consent::is_loopback_url(&manifest_url) {
        let mut c = state.consent.lock().unwrap();
        if req.confirm_consent == Some(true) {
            c.github_updates = true;
            c.save();
        }
        if !c.github_updates {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "error": "Cần xác nhận cho phép kết nối GitHub Releases (github.com) trước khi kiểm tra cập nhật.",
                    "consentRequired": "github_updates",
                })),
            ));
        }
    }
    let pubkey_hex = req
        .pubkey_hex
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_pk);

    updater::check_for_updates(&manifest_url, &pubkey_hex)
        .await
        .map(Json)
        .map_err(|e| json_err(StatusCode::BAD_GATEWAY, e))
}

async fn get_clipboard_api(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !state.policy.lock().unwrap().allow_clipboard {
        return Err(json_err(StatusCode::FORBIDDEN, "Clipboard đang bị khóa theo chính sách bảo mật"));
    }
    let guard = state.host.lock().unwrap();
    let Some(host) = guard.as_ref() else {
        return Err(json_err(StatusCode::CONFLICT, "Máy phát chưa bật"));
    };
    let (text, seq) = host.get_clipboard();
    Ok(Json(serde_json::json!({ "text": text, "seq": seq })))
}

async fn post_clipboard_api(
    State(state): State<AppState>,
    Json(req): Json<ClipboardReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !state.policy.lock().unwrap().allow_clipboard {
        return Err(json_err(StatusCode::FORBIDDEN, "Clipboard đang bị khóa theo chính sách bảo mật"));
    }
    let guard = state.host.lock().unwrap();
    let Some(host) = guard.as_ref() else {
        return Err(json_err(StatusCode::CONFLICT, "Máy phát chưa bật"));
    };
    host.set_clipboard(&req.text);
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn post_connect_code(
    State(state): State<AppState>,
    Json(req): Json<ConnectCodeReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let policy = state.policy.lock().unwrap().clone();
    let coord_url = req
        .coord_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(policy.coord_url);

    let resolved: CoordResolveResp = http_post_json(
        &coord_url,
        "/v1/resolve",
        &CoordResolveReq {
            device_code: req.device_code.clone(),
            access_pin: req.pin.clone(),
        },
    )
    .await
    .map_err(|(st, msg)| json_err(st, msg))?;

    let mut ips: Vec<IpAddr> = Vec::new();
    for raw in &resolved.vpn_ips {
        if let Ok(ip) = raw.parse::<IpAddr>() {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    for cand in &resolved.candidates {
        if !ips.contains(&cand.ip()) {
            ips.push(cand.ip());
        }
    }
    if policy.block_public_relay {
        ips.retain(|ip| is_lan_or_vpn_ip(*ip));
        if ips.is_empty() {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "Đang bật 'Chặn Relay công cộng' và máy đích không có lộ trình LAN/Tailscale trực tiếp.",
            ));
        }
    }
    if req.force_wan != Some(true) && !ips.is_empty() {
        if let Ok(raced) = race_tcp_endpoints(&ips, resolved.http_port, Duration::from_millis(1200)).await {
            let winning_ip = raced.addr.ip();
            let mut ordered_ips = vec![winning_ip];
            for ip in ips {
                if ip != winning_ip {
                    ordered_ips.push(ip);
                }
            }
            let http_port = resolved.http_port;
            let pin = req.pin.clone();

            let paired = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
                let identity = ClientIdentity::load_or_create()?;
                let mut client = NvHttpClient::new(winning_ip, http_port, identity);
                let info = client.server_info(Duration::from_secs(4))?;
                let cert = pair_with_pin(&mut client, &info.app_version, &pin)?;
                let cert_pem = String::from_utf8(cert.to_pem()?)?;

                let mut book = HostBook::load()?;
                book.upsert(PairedHost {
                    id: info.unique_id.clone(),
                    name: info.hostname.clone(),
                    addresses: ordered_ips.clone(),
                    http_port,
                    https_port: info.https_port,
                    server_cert_pem: cert_pem,
                });
                book.save()?;
                Ok(serde_json::json!({
                    "mode": "direct",
                    "hostname": info.hostname,
                    "address": winning_ip,
                    "addresses": ordered_ips,
                    "httpPort": http_port,
                    "httpsPort": info.https_port,
                    "rttMs": raced.rtt_ms,
                    "route": raced.route,
                    "vpnProvider": raced.vpn_provider,
                }))
            })
            .await
            .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .map_err(|e| json_err(StatusCode::BAD_REQUEST, e.to_string()))?;

            return Ok(Json(paired));
        }
    }

    if policy.block_public_relay && req.force_wan != Some(true) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "Không nối trực tiếp được và chính sách đang bật Chặn Relay công cộng.",
        ));
    }

    wan_tunnel::cleanup_remote_sessions(&state.remote_sessions);
    let wan = wan_tunnel::connect_wan_hybrid(
        &state,
        &coord_url,
        &req.device_code,
        &req.pin,
        req.allow_udp_punch.unwrap_or(true),
    )
    .await
    .map_err(|(st, msg)| json_err(st, msg))?;

    Ok(Json(serde_json::json!({
        "mode": "wan",
        "transport": wan.transport,
        "rttMs": wan.rtt_ms,
        "hostname": resolved.device_name,
        "sessionId": wan.session_id,
        "watchUrl": format!("/watch?remote={}&transport={}", wan.session_id, wan.transport),
    })))
}

async fn post_discover() -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let hosts = tokio::task::spawn_blocking(|| discover_lan_hosts(Duration::from_millis(1200)))
        .await
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!(hosts)))
}

async fn post_pair(
    Json(req): Json<PairReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let port = req.port.unwrap_or(DEFAULT_HTTP_PORT);
    let ip: IpAddr = req
        .host
        .parse()
        .map_err(|_| json_err(StatusCode::BAD_REQUEST, "Địa chỉ IP không hợp lệ"))?;

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let identity = ClientIdentity::load_or_create()?;
        let mut client = NvHttpClient::new(ip, port, identity);
        let info = client.server_info(Duration::from_secs(4))?;
        let cert = pair_with_pin(&mut client, &info.app_version, &req.pin)?;
        let cert_pem = String::from_utf8(cert.to_pem()?)?;

        let mut book = HostBook::load()?;
        book.upsert(PairedHost {
            id: info.unique_id.clone(),
            name: info.hostname.clone(),
            addresses: vec![ip],
            http_port: port,
            https_port: info.https_port,
            server_cert_pem: cert_pem,
        });
        book.save()?;
        Ok(serde_json::json!({
            "hostname": info.hostname,
            "address": ip,
            "httpsPort": info.https_port,
        }))
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| json_err(StatusCode::BAD_REQUEST, e.to_string()))?;

    Ok(Json(res))
}

async fn open_paired_client(host_query: &str) -> Result<NvHttpClient, String> {
    let book = HostBook::load().map_err(|e| e.to_string())?;
    let entry = book
        .find(host_query)
        .cloned()
        .ok_or_else(|| format!("Chưa ghép đôi với '{host_query}'"))?;
    let raced = race_tcp_endpoints(&entry.addresses, entry.http_port, Duration::from_secs(2))
        .await
        .map(|r| r.addr.ip())
        .unwrap_or(entry.addresses[0]);

    let identity = ClientIdentity::load_or_create().map_err(|e| e.to_string())?;
    let cert = parse_cert_pem(entry.server_cert_pem.as_bytes()).map_err(|e| e.to_string())?;
    Ok(NvHttpClient::new(raced, entry.http_port, identity).with_pinned_cert(cert, entry.https_port))
}

async fn post_apps(
    Json(req): Json<AppsReq>,
) -> Result<Json<Vec<RemoteApp>>, (StatusCode, Json<serde_json::Value>)> {
    let client = open_paired_client(&req.host)
        .await
        .map_err(|e| json_err(StatusCode::NOT_FOUND, e))?;
    let apps = tokio::task::spawn_blocking(move || client.app_list(Duration::from_secs(5)))
        .await
        .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| json_err(StatusCode::BAD_GATEWAY, e.to_string()))?;
    Ok(Json(apps))
}

async fn post_play(
    State(state): State<AppState>,
    Json(req): Json<PlayReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if state.streaming.swap(true, Ordering::AcqRel) {
        return Err(json_err(StatusCode::CONFLICT, "Đang có một phiên stream chạy."));
    }

    let mut client = match open_paired_client(&req.host).await {
        Ok(c) => c,
        Err(e) => {
            state.streaming.store(false, Ordering::Release);
            return Err(json_err(StatusCode::NOT_FOUND, e));
        }
    };

    let launch = tokio::task::spawn_blocking(move || -> anyhow::Result<StreamRequest> {
        let info = client.server_info(Duration::from_secs(5))?;
        let apps = client.app_list(Duration::from_secs(5))?;
        let chosen = apps
            .iter()
            .find(|a| a.title.eq_ignore_ascii_case(&req.app) || a.id.to_string() == req.app)
            .ok_or_else(|| anyhow::anyhow!("Không tìm thấy '{}'", req.app))?;

        let mut ri_key = [0u8; 16];
        let mut ri_iv = [0u8; 16];
        let mut id_bytes = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut ri_key);
        rand::thread_rng().fill_bytes(&mut id_bytes);
        ri_iv[..4].copy_from_slice(&id_bytes);
        let ri_key_id = i32::from_be_bytes(id_bytes);

        let rtsp_url = client.start_or_resume_app(
            chosen.id,
            info.current_game,
            req.width,
            req.height,
            req.fps,
            (0x3 << 16) | 2,
            &hex::encode(ri_key),
            ri_key_id,
            &launch_query_params(),
        )?;

        Ok(StreamRequest {
            address: client.host.to_string(),
            app_version: info.app_version,
            gfe_version: info.gfe_version,
            rtsp_session_url: rtsp_url,
            server_codec_mode_support: info.server_codec_mode_support,
            width: req.width,
            height: req.height,
            fps: req.fps,
            bitrate_kbps: req.bitrate_kbps,
            packet_size: 1024,
            codec: req.codec,
            vsync: req.vsync,
            fullscreen: req.fullscreen,
            ri_key,
            ri_iv,
        })
    })
    .await;

    let stream_req = match launch {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            state.streaming.store(false, Ordering::Release);
            return Err(json_err(StatusCode::BAD_GATEWAY, e.to_string()));
        }
        Err(e) => {
            state.streaming.store(false, Ordering::Release);
            return Err(json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
        }
    };

    let flag = Arc::clone(&state.streaming);
    std::thread::spawn(move || {
        let _ = run_stream_session(&stream_req);
        flag.store(false, Ordering::Release);
    });

    Ok(Json(serde_json::json!({ "started": true })))
}

async fn post_stop() -> Json<serde_json::Value> {
    stop_stream_session();
    Json(serde_json::json!({ "stopping": true }))
}

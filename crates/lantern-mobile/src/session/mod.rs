use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use lantern_net::turn::{TurnConfig, TurnCredentials, TurnResolveMode};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};

use crate::net_io::{http_request, http_request_with_headers, WsMsg, WsReader};

mod room_mesh;
mod wan_1on1;

use room_mesh::run_room_client;
use wan_1on1::run_wan_1on1_client;

pub trait SessionCallback: Send + Sync + 'static {
    fn on_media_frame(&self, peer_tag: u32, kind: u8, flags: u8, codec: u8, ts_us: u64, data: &[u8]);
    fn on_event_json(&self, json: &str);
}

pub(super) fn peer_id_tag(peer_id: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in peer_id.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    if h == 0 {
        1
    } else {
        h
    }
}

#[derive(Clone, Debug)]
pub struct JoinParams {
    pub coord_url: String,
    pub code: String,
    pub pin: String,
    pub display_name: String,
    pub public_stun: bool,
    pub req_width: u32,
    pub req_height: u32,
    pub req_fps: u32,
    pub req_bitrate_kbps: u32,
}

#[derive(Clone, Debug)]
pub struct CreateRoomParams {
    pub coord_url: String,
    pub title: String,
    pub room_mode: String,
    pub pin: String,
    pub display_name: String,
    pub public_stun: bool,
    pub req_width: u32,
    pub req_height: u32,
    pub req_fps: u32,
    pub req_bitrate_kbps: u32,
}

static MOBILE_TURN_CACHE: OnceLock<Mutex<HashMap<String, (TurnCredentials, Instant)>>> =
    OnceLock::new();
const MOBILE_TURN_CACHE_TTL: Duration = Duration::from_secs(600);

pub(super) async fn fetch_turn_credentials(cfg: &TurnConfig) -> Option<TurnCredentials> {
    if !cfg.relay_enabled() {
        return None;
    }
    let cache_key = format!("{}|{}|{}", cfg.endpoint.trim(), cfg.username.trim(), cfg.secret.len());
    if let Some(cache) = MOBILE_TURN_CACHE.get() {
        if let Ok(guard) = cache.lock() {
            if let Some((creds, fetched_at)) = guard.get(&cache_key) {
                if fetched_at.elapsed() < MOBILE_TURN_CACHE_TTL {
                    return Some(creds.clone());
                }
            }
        }
    }
    let fetched = match cfg.resolve_mode() {
        TurnResolveMode::Disabled => None,
        TurnResolveMode::Direct(creds) => Some(creds),
        TurnResolveMode::HttpGet { url } => {
            let (status, raw) =
                http_request_with_headers("GET", &url, &[], None, Duration::from_secs(5))
                    .await
                    .ok()?;
            if !(200..300).contains(&status) {
                return None;
            }
            TurnCredentials::from_ice_servers_json(&raw)
        }
        TurnResolveMode::HttpPostBearer {
            url,
            bearer_token,
            body,
        } => {
            let auth = format!("Bearer {bearer_token}");
            let (status, raw) = http_request_with_headers(
                "POST",
                &url,
                &[("Authorization", auth.as_str())],
                Some(body),
                Duration::from_secs(5),
            )
            .await
            .ok()?;
            if !(200..300).contains(&status) {
                return None;
            }
            TurnCredentials::from_ice_servers_json(&raw)
        }
    };
    if let Some(ref creds) = fetched {
        if matches!(
            cfg.resolve_mode(),
            TurnResolveMode::HttpGet { .. } | TurnResolveMode::HttpPostBearer { .. }
        ) {
            let cache = MOBILE_TURN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            if let Ok(mut guard) = cache.lock() {
                guard.insert(cache_key, (creds.clone(), Instant::now()));
            }
        }
    }
    fetched
}

#[derive(Clone)]
pub struct OutboundMediaFrame {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub ts_us: u64,
    pub data: Arc<[u8]>,
}

struct ActiveSession {
    cancel: Arc<AtomicBool>,
    to_peer_tx: mpsc::Sender<String>,
}

pub struct MobileEngine {
    rt: tokio::runtime::Runtime,
    active: Mutex<Option<ActiveSession>>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    turn_config: Mutex<TurnConfig>,
}

impl MobileEngine {
    pub fn new() -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("Tokio runtime init failed: {e}"))?;
        let (local_media_tx, _) = broadcast::channel(128);
        Ok(Self {
            rt,
            active: Mutex::new(None),
            local_media_tx,
            turn_config: Mutex::new(TurnConfig::default()),
        })
    }

    pub fn set_turn_config(&self, cfg: TurnConfig) {
        *self.turn_config.lock().unwrap() = cfg;
    }

    pub fn disconnect(&self) {
        if let Some(prev) = self.active.lock().unwrap().take() {
            prev.cancel.store(true, Ordering::Release);
        }
    }

    pub fn send_control_json(&self, json: &str) -> bool {
        let guard = self.active.lock().unwrap();
        if let Some(ref sess) = *guard {
            sess.to_peer_tx.try_send(json.to_string()).is_ok()
        } else {
            false
        }
    }

    pub fn send_media_frame(
        &self,
        kind: u8,
        flags: u8,
        codec: u8,
        ts_us: u64,
        data: &[u8],
    ) -> bool {
        if self.active.lock().unwrap().is_none() || data.is_empty() {
            return false;
        }
        let _ = self.local_media_tx.send(OutboundMediaFrame {
            kind,
            flags,
            codec,
            ts_us,
            data: Arc::from(data),
        });
        true
    }

    pub fn smart_join(&self, params: JoinParams, cb: Arc<dyn SessionCallback>) {
        self.disconnect();
        let clean_code: String = params.code.chars().filter(|c| c.is_ascii_digit()).collect();
        if clean_code.len() != 9 {
            emit_err(&*cb, "Mã kết nối / Mã phòng phải gồm đúng 9 chữ số.");
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (to_peer_tx, to_peer_rx) = mpsc::channel::<String>(128);
        *self.active.lock().unwrap() = Some(ActiveSession {
            cancel: Arc::clone(&cancel),
            to_peer_tx: to_peer_tx.clone(),
        });

        let mut norm_params = params;
        norm_params.code = clean_code;
        let local_media_tx = self.local_media_tx.clone();
        let turn_cfg = self.turn_config.lock().unwrap().clone();

        self.rt.spawn(async move {
            run_smart_join(norm_params, turn_cfg, cancel, to_peer_tx, to_peer_rx, local_media_tx, cb).await;
        });
    }

    pub fn create_room(&self, params: CreateRoomParams, cb: Arc<dyn SessionCallback>) {
        self.disconnect();
        let cancel = Arc::new(AtomicBool::new(false));
        let (to_peer_tx, to_peer_rx) = mpsc::channel::<String>(128);
        *self.active.lock().unwrap() = Some(ActiveSession {
            cancel: Arc::clone(&cancel),
            to_peer_tx: to_peer_tx.clone(),
        });
        let local_media_tx = self.local_media_tx.clone();
        let turn_cfg = self.turn_config.lock().unwrap().clone();

        self.rt.spawn(async move {
            run_create_room(params, turn_cfg, cancel, to_peer_tx, to_peer_rx, local_media_tx, cb).await;
        });
    }
}

pub(super) fn emit_err(cb: &dyn SessionCallback, msg: &str) {
    cb.on_event_json(&serde_json::json!({ "type": "error", "error": msg }).to_string());
}

pub(super) fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub(super) fn build_ws_base(coord_url: &str) -> String {
    let base = coord_url.trim().trim_end_matches('/');
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_string()
    } else {
        format!("wss://{base}")
    }
}

pub(super) fn spawn_ws_reader_chan(mut reader: WsReader) -> mpsc::Receiver<WsMsg> {
    let (tx, rx) = mpsc::channel(128);
    tokio::spawn(async move {
        while let Ok(Some(msg)) = reader.recv().await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    rx
}

async fn run_smart_join(
    params: JoinParams,
    turn_cfg: TurnConfig,
    cancel: Arc<AtomicBool>,
    to_peer_tx: mpsc::Sender<String>,
    to_peer_rx: mpsc::Receiver<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    cb: Arc<dyn SessionCallback>,
) {
    let base = params.coord_url.trim().trim_end_matches('/');
    let inspect_url = format!("{base}/v1/rooms/{}", params.code);
    if let Ok((st, raw)) = http_request("GET", &inspect_url, None, Duration::from_secs(5)).await {
        if (200..300).contains(&st) {
            if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
                if v.get("kind").and_then(|x| x.as_str()) == Some("room") {
                    run_room_client(
                        &params.coord_url,
                        &params.code,
                        &params.pin,
                        None,
                        &params.display_name,
                        params.public_stun,
                        params.req_width,
                        params.req_height,
                        params.req_fps,
                        params.req_bitrate_kbps,
                        turn_cfg,
                        cancel,
                        to_peer_tx,
                        to_peer_rx,
                        local_media_tx,
                        cb,
                    )
                    .await;
                    return;
                }
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        return;
    }

    run_wan_1on1_client(params, turn_cfg, cancel, to_peer_rx, cb).await;
}

async fn run_create_room(
    params: CreateRoomParams,
    turn_cfg: TurnConfig,
    cancel: Arc<AtomicBool>,
    to_peer_tx: mpsc::Sender<String>,
    to_peer_rx: mpsc::Receiver<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    cb: Arc<dyn SessionCallback>,
) {
    let base = params.coord_url.trim().trim_end_matches('/');
    let create_url = format!("{base}/v1/rooms/create");
    let host_name = if params.display_name.trim().is_empty() {
        "Android"
    } else {
        params.display_name.trim()
    };
    let body = serde_json::json!({
        "title": if params.title.trim().is_empty() { "Phòng họp di động" } else { params.title.trim() },
        "room_mode": params.room_mode,
        "host_name": host_name,
        "access_pin": params.pin,
        "allow_anyone_share": true,
    })
    .to_string();

    let (st, raw) = match http_request("POST", &create_url, Some(body.as_bytes()), Duration::from_secs(6)).await {
        Ok(r) => r,
        Err(e) => {
            emit_err(&*cb, &format!("Không tạo được phòng: {e}"));
            return;
        }
    };
    if !(200..300).contains(&st) {
        let msg = String::from_utf8_lossy(&raw);
        emit_err(&*cb, &format!("Tạo phòng thất bại ({st}): {msg}"));
        return;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&raw) else {
        emit_err(&*cb, "Phản hồi tạo phòng không hợp lệ");
        return;
    };
    let room_code = v.get("room_code").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let owner_secret = v.get("owner_secret").and_then(|x| x.as_str()).map(str::to_string);
    if room_code.len() != 9 {
        emit_err(&*cb, "Coordinator trả mã phòng không hợp lệ");
        return;
    }
    cb.on_event_json(
        &serde_json::json!({
            "type": "room_created",
            "room_code": room_code,
            "room": v.get("room").cloned().unwrap_or(Value::Null),
        })
        .to_string(),
    );

    run_room_client(
        &params.coord_url,
        &room_code,
        &params.pin,
        owner_secret.as_deref(),
        &params.display_name,
        params.public_stun,
        params.req_width,
        params.req_height,
        params.req_fps,
        params.req_bitrate_kbps,
        turn_cfg,
        cancel,
        to_peer_tx,
        to_peer_rx,
        local_media_tx,
        cb,
    )
    .await;
}

pub(super) fn map_ws_err(err: &str) -> String {
    if err.contains("HTTP 401") {
        "Mã PIN không đúng hoặc bị từ chối.".to_string()
    } else if err.contains("HTTP 403") {
        "Không được phép vào phòng.".to_string()
    } else if err.contains("HTTP 404") {
        "Mã 9 số không tồn tại hoặc đã hết hạn.".to_string()
    } else if err.contains("HTTP 429") {
        "Thử sai PIN quá nhiều lần, vui lòng chờ 5 phút.".to_string()
    } else {
        format!("Không kết nối được Coordinator: {err}")
    }
}


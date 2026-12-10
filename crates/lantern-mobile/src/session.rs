use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lantern_net::punch::{punch_dual_stack_candidates, punch_udp_candidates, DualPunchSuccess, PunchSockets};
use lantern_net::turn::{
    probe_udp_path, should_prefer_turn, spawn_turn_udp_bridge, TurnAllocation, TurnConfig,
    TurnCredentials, TurnResolveMode, SMART_PROBE_RTT_THRESHOLD_MS,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::net_io::{connect_ws, http_request, http_request_with_headers, WsMsg, WsReader};
use crate::p2p_proto::{
    agree_x25519_ephemeral, build_lp_packet, ct_eq_32, decrypt_ice_candidates,
    decrypt_udp_packet, derive_room_p2p_key, derive_zk_material, encrypt_ice_candidates,
    encrypt_udp_packet, gather_udp_candidates, generate_x25519_ephemeral, is_local_coord,
    UdpFrameReassembler, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, LP_MAGIC,
    PKT_CTRL, PKT_CTRL_ACK, PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};

pub trait SessionCallback: Send + Sync + 'static {
    fn on_media_frame(&self, peer_tag: u32, kind: u8, flags: u8, codec: u8, ts_us: u64, data: &[u8]);
    fn on_event_json(&self, json: &str);
}

fn peer_id_tag(peer_id: &str) -> u32 {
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

#[derive(Serialize, Deserialize)]
struct ZkHelloMsg {
    #[serde(rename = "type")]
    kind: String,
    c_pub: String,
    c_nonce: String,
    #[serde(default)]
    auth_mode: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct ZkChallengeMsg {
    #[serde(rename = "type")]
    kind: String,
    h_pub: String,
    h_nonce: String,
    host_proof: String,
}

#[derive(Serialize, Deserialize)]
struct ZkVerifyIceMsg {
    #[serde(rename = "type")]
    kind: String,
    client_proof: String,
    enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
struct ZkIceOfferMsg {
    #[serde(rename = "type")]
    kind: String,
    enc_ice_hex: String,
}

#[derive(Serialize, Deserialize)]
struct ZkTurnOfferMsg {
    #[serde(rename = "type")]
    kind: String,
    enc_addr_hex: String,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pTurn {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    relayed_addr: String,
}

fn clamp_ctrl_json_bitrate(txt: &str, max_kbps: u32) -> String {
    let Ok(mut v) = serde_json::from_str::<Value>(txt) else {
        return txt.to_string();
    };
    let t = v.get("t").and_then(|x| x.as_str()).unwrap_or("");
    if t == "start" {
        if let Some(br) = v.get("bitrate").and_then(|x| x.as_u64()) {
            if br > max_kbps as u64 {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("bitrate".to_string(), Value::from(max_kbps));
                }
                return v.to_string();
            }
        }
    } else if t == "abr" {
        if let Some(br) = v.get("kbps").and_then(|x| x.as_u64()) {
            if br > max_kbps as u64 {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("kbps".to_string(), Value::from(max_kbps));
                }
                return v.to_string();
            }
        }
    }
    txt.to_string()
}

async fn fetch_turn_credentials(cfg: &TurnConfig) -> Option<TurnCredentials> {
    match cfg.resolve_mode() {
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
    }
}

async fn bind_and_verify_turn_relay(
    mut alloc: TurnAllocation,
    peer_relayed: SocketAddr,
    punch_token: &[u8; 16],
    cancel: Arc<AtomicBool>,
) -> Option<(Arc<UdpSocket>, SocketAddr, u32)> {
    if alloc
        .bind_peer_channel(peer_relayed, 0x4000, Duration::from_secs(3))
        .await
        .is_err()
    {
        return None;
    }
    let bridge = spawn_turn_udp_bridge(alloc, peer_relayed, 0x4000, cancel).await.ok()?;
    let cands = [bridge.bridge_addr];
    let res = punch_udp_candidates(&bridge.app_sock, &cands, punch_token, Duration::from_secs(4))
        .await
        .ok()?;
    Some((bridge.app_sock, bridge.bridge_addr, res.rtt_ms))
}

#[derive(Serialize, Deserialize)]
struct WanReadyMsg {
    #[serde(rename = "type")]
    kind: String,
    transport: String,
    rtt_ms: u32,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pHello {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pOffer {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    udp_candidates: Vec<SocketAddr>,
}

#[derive(Serialize, Deserialize)]
struct RoomP2pReady {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    #[serde(default)]
    from_id: Option<String>,
    session_token_hex: String,
    transport: String,
    rtt_ms: u32,
}

#[derive(Clone)]
pub struct OutboundMediaFrame {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub ts_us: u64,
    pub data: Arc<[u8]>,
}

const MAX_UDP_CHUNK_PAYLOAD: usize = 1160;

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

fn emit_err(cb: &dyn SessionCallback, msg: &str) {
    cb.on_event_json(&serde_json::json!({ "type": "error", "error": msg }).to_string());
}

fn pct_encode(raw: &str) -> String {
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

fn build_ws_base(coord_url: &str) -> String {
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

fn spawn_ws_reader_chan(mut reader: WsReader) -> mpsc::Receiver<WsMsg> {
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

fn map_ws_err(err: &str) -> String {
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

async fn run_wan_1on1_client(
    params: JoinParams,
    turn_cfg: TurnConfig,
    cancel: Arc<AtomicBool>,
    mut to_peer_rx: mpsc::Receiver<String>,
    cb: Arc<dyn SessionCallback>,
) {
    // Blind Relay upgrade: never leak PIN in query string
    let ws_url = format!(
        "{}/v1/ws/{}?role=client&blind=1",
        build_ws_base(&params.coord_url),
        params.code,
    );
    let (reader, mut writer) = match connect_ws(&ws_url, Duration::from_secs(6)).await {
        Ok(c) => c,
        Err(e) => {
            emit_err(&*cb, &map_ws_err(&e));
            return;
        }
    };
    let mut ws_in_rx = spawn_ws_reader_chan(reader);

    let Some((c_priv, c_pub)) = generate_x25519_ephemeral() else {
        emit_err(&*cb, "Không khởi tạo được khóa X25519.");
        return;
    };
    let mut c_nonce = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut c_nonce);
    let auth_mode = if params.pin.starts_with("ot:") { "ticket" } else { "pin" };

    let hello = ZkHelloMsg {
        kind: "zk_hello".to_string(),
        c_pub: hex::encode(c_pub),
        c_nonce: hex::encode(c_nonce),
        auth_mode: Some(auth_mode.to_string()),
    };
    let hello_json = serde_json::to_string(&hello).unwrap();
    if writer.send_text(&hello_json).await.is_err() {
        emit_err(&*cb, "Không gửi được zk_hello tới Coordinator.");
        return;
    }

    let mut challenge_opt: Option<ZkChallengeMsg> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    let retry_at = Instant::now() + Duration::from_millis(3500);
    let mut resent_hello = false;
    while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
        if !resent_hello && Instant::now() >= retry_at {
            resent_hello = true;
            let _ = writer.send_text(&hello_json).await;
        }
        let next_tick = if !resent_hello && retry_at < deadline {
            retry_at
        } else {
            deadline
        };
        let rem = next_tick.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("zk_auth_failed") {
                        emit_err(
                            &*cb,
                            if auth_mode == "ticket" {
                                "Vé mời không hợp lệ hoặc đã hết hạn."
                            } else {
                                "Mã PIN không đúng hoặc bị từ chối."
                            },
                        );
                        return;
                    }
                }
                if let Ok(ch) = serde_json::from_str::<ZkChallengeMsg>(&txt) {
                    if ch.kind == "zk_challenge" {
                        challenge_opt = Some(ch);
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                emit_err(&*cb, "Máy phát ngắt kết nối trước khi bắt tay.");
                return;
            }
            Err(_) => {
                if !resent_hello && Instant::now() >= retry_at {
                    resent_hello = true;
                    let _ = writer.send_text(&hello_json).await;
                } else {
                    break;
                }
            }
        }
    }

    let Some(ch) = challenge_opt else {
        emit_err(&*cb, "Máy phát chưa sẵn sàng hoặc hết thời gian chờ P2P.");
        return;
    };

    let (Ok(hp_vec), Ok(hn_vec), Ok(pr_vec)) = (
        hex::decode(&ch.h_pub),
        hex::decode(&ch.h_nonce),
        hex::decode(&ch.host_proof),
    ) else {
        emit_err(&*cb, "Phản hồi mật mã từ Host không hợp lệ.");
        return;
    };
    let (Ok(h_pub), Ok(h_nonce), Ok(rx_host_proof)) = (
        <[u8; 32]>::try_from(hp_vec),
        <[u8; 16]>::try_from(hn_vec),
        <[u8; 32]>::try_from(pr_vec),
    ) else {
        emit_err(&*cb, "Kích thước khóa Host X25519 không hợp lệ.");
        return;
    };

    let Some(shared) = agree_x25519_ephemeral(c_priv, &h_pub) else {
        emit_err(&*cb, "Trao đổi khóa X25519 thất bại.");
        return;
    };
    let zk = derive_zk_material(&shared, &params.code, &params.pin, &c_nonce, &h_nonce);

    // Step 3b: Verify Host key-confirmation BEFORE gathering/sending any Client IP
    if !ct_eq_32(&zk.host_proof, &rx_host_proof) {
        let _ = writer.send_text(r#"{"type":"zk_auth_abort"}"#).await;
        let _ = writer.close().await;
        emit_err(
            &*cb,
            if auth_mode == "ticket" {
                "Vé mời không hợp lệ hoặc đã được sử dụng / hết hạn."
            } else {
                "Mã PIN không đúng hoặc bị từ chối."
            },
        );
        return;
    }

    let local_only = is_local_coord(&params.coord_url);
    let sockets = match PunchSockets::bind(local_only).await {
        Ok(s) => s,
        Err(e) => {
            emit_err(&*cb, &format!("Không mở được UDP socket: {e}"));
            return;
        }
    };
    let udp_candidates = gather_udp_candidates(&sockets, local_only, params.public_stun).await;

    let Some(enc_ice_hex) = encrypt_ice_candidates(&zk.session_key, DIR_CLIENT_TO_HOST, &udp_candidates) else {
        emit_err(&*cb, "Không mã hóa được danh sách ICE.");
        return;
    };
    let verify = ZkVerifyIceMsg {
        kind: "zk_verify_ice".to_string(),
        client_proof: hex::encode(zk.client_proof),
        enc_ice_hex,
    };
    if writer
        .send_text(&serde_json::to_string(&verify).unwrap())
        .await
        .is_err()
    {
        emit_err(&*cb, "Không gửi được xác thực P2P.");
        return;
    }

    let mut host_cands_opt: Option<Vec<SocketAddr>> = None;
    let ice_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < ice_deadline && !cancel.load(Ordering::Acquire) {
        let rem = ice_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                    if val.get("type").and_then(|v| v.as_str()) == Some("zk_auth_failed") {
                        let _ = writer.close().await;
                        emit_err(
                            &*cb,
                            if auth_mode == "ticket" {
                                "Vé mời không hợp lệ hoặc đã được sử dụng."
                            } else {
                                "Mã PIN không đúng hoặc bị từ chối."
                            },
                        );
                        return;
                    }
                }
                if let Ok(offer) = serde_json::from_str::<ZkIceOfferMsg>(&txt) {
                    if offer.kind == "zk_ice_offer" {
                        if let Some(cands) = decrypt_ice_candidates(
                            &zk.session_key,
                            DIR_HOST_TO_CLIENT,
                            &offer.enc_ice_hex,
                        ) {
                            host_cands_opt = Some(cands);
                            break;
                        }
                    }
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                emit_err(&*cb, "Mã PIN không đúng hoặc phiên đã bị ngắt.");
                return;
            }
            Err(_) => break,
        }
    }

    let Some(host_cands) = host_cands_opt else {
        emit_err(&*cb, "Hết thời gian chờ danh sách P2P đã mã hóa từ Host.");
        return;
    };

    let punch_res = punch_dual_stack_candidates(
        sockets,
        &host_cands,
        &zk.punch_token,
        Duration::from_millis(3500),
        !local_only,
    )
    .await
    .ok();

    let mut active_transport = "p2p-udp".to_string();
    let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
    let (sock, mut peer_addr, rtt_ms) = if let Some(punch) = punch_res {
        let mut chosen_sock = punch.socket;
        let mut chosen_addr = punch.peer_addr;
        let mut chosen_rtt = punch.rtt_ms;

        if turn_cfg.relay_enabled()
            && turn_cfg.smart_probe_enabled
            && punch.rtt_ms >= SMART_PROBE_RTT_THRESHOLD_MS
            && !local_only
            && params.public_stun
            && !cancel.load(Ordering::Acquire)
        {
            let _ = writer.send_text(r#"{"type":"zk_probe_start"}"#).await;
            let mut turn_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
            if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                if let Ok(alloc) = TurnAllocation::allocate(
                    &creds.udp_urls,
                    &creds.username,
                    &creds.credential,
                    Duration::from_secs(3),
                )
                .await
                {
                    if let Some(enc_addr_hex) = encrypt_ice_candidates(
                        &zk.session_key,
                        DIR_CLIENT_TO_HOST,
                        &[alloc.relayed_addr],
                    ) {
                        let offer = ZkTurnOfferMsg {
                            kind: "zk_turn_offer".to_string(),
                            enc_addr_hex,
                        };
                        let _ = writer.send_text(&serde_json::to_string(&offer).unwrap()).await;
                        let mut host_relayed: Option<SocketAddr> = None;
                        let td = Instant::now() + Duration::from_secs(5);
                        while Instant::now() < td && !cancel.load(Ordering::Acquire) {
                            let rem = td.saturating_duration_since(Instant::now());
                            match tokio::time::timeout(rem, ws_in_rx.recv()).await {
                                Ok(Some(WsMsg::Ping(p))) => {
                                    let _ = writer.send_pong(&p).await;
                                }
                                Ok(Some(WsMsg::Text(txt))) => {
                                    if txt.contains("zk_probe_abort") {
                                        break;
                                    }
                                    if let Ok(tmsg) = serde_json::from_str::<ZkTurnOfferMsg>(&txt) {
                                        if tmsg.kind == "zk_turn_offer" {
                                            if let Some(addrs) = decrypt_ice_candidates(
                                                &zk.session_key,
                                                DIR_HOST_TO_CLIENT,
                                                &tmsg.enc_addr_hex,
                                            ) {
                                                host_relayed = addrs.into_iter().next();
                                                break;
                                            }
                                        }
                                    }
                                }
                                Ok(Some(_)) => {}
                                _ => break,
                            }
                        }
                        if let Some(pr) = host_relayed {
                            let tc = Arc::new(AtomicBool::new(false));
                            if let Some((ts, ta, _)) = bind_and_verify_turn_relay(
                                alloc,
                                pr,
                                &zk.punch_token,
                                Arc::clone(&tc),
                            )
                            .await
                            {
                                turn_opt = Some((ts, ta, tc));
                            }
                        }
                    }
                }
            }
            if let Some((turn_sock, turn_addr, turn_cancel)) = turn_opt {
                let (p2p_stats, turn_stats) = tokio::join!(
                    probe_udp_path(
                        &chosen_sock,
                        chosen_addr,
                        &zk.punch_token,
                        5,
                        Duration::from_millis(60),
                        Duration::from_millis(420),
                    ),
                    probe_udp_path(
                        &turn_sock,
                        turn_addr,
                        &zk.punch_token,
                        5,
                        Duration::from_millis(60),
                        Duration::from_millis(420),
                    ),
                );
                if should_prefer_turn(&p2p_stats, &turn_stats) {
                    active_transport = "turn-relay".to_string();
                    chosen_sock = turn_sock;
                    chosen_addr = turn_addr;
                    chosen_rtt = turn_stats.avg_rtt_ms;
                    active_turn_cancel = Some(turn_cancel);
                } else {
                    turn_cancel.store(true, Ordering::Release);
                    if p2p_stats.received > 0 {
                        chosen_rtt = p2p_stats.avg_rtt_ms.max(1);
                    }
                }
            }
        }
        (chosen_sock, chosen_addr, chosen_rtt)
    } else {
        let mut turn_connected: Option<(Arc<UdpSocket>, SocketAddr, u32)> = None;
        if !local_only && params.public_stun && !cancel.load(Ordering::Acquire) {
            if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                if let Ok(alloc) = TurnAllocation::allocate(
                    &creds.udp_urls,
                    &creds.username,
                    &creds.credential,
                    Duration::from_secs(3),
                )
                .await
                {
                    if let Some(enc_addr_hex) = encrypt_ice_candidates(
                        &zk.session_key,
                        DIR_CLIENT_TO_HOST,
                        &[alloc.relayed_addr],
                    ) {
                        let offer = ZkTurnOfferMsg {
                            kind: "zk_turn_offer".to_string(),
                            enc_addr_hex,
                        };
                        let _ = writer.send_text(&serde_json::to_string(&offer).unwrap()).await;
                        let mut host_relayed: Option<SocketAddr> = None;
                        let td = Instant::now() + Duration::from_secs(6);
                        while Instant::now() < td && !cancel.load(Ordering::Acquire) {
                            let rem = td.saturating_duration_since(Instant::now());
                            match tokio::time::timeout(rem, ws_in_rx.recv()).await {
                                Ok(Some(WsMsg::Ping(p))) => {
                                    let _ = writer.send_pong(&p).await;
                                }
                                Ok(Some(WsMsg::Text(txt))) => {
                                    if let Ok(tmsg) = serde_json::from_str::<ZkTurnOfferMsg>(&txt) {
                                        if tmsg.kind == "zk_turn_offer" {
                                            if let Some(addrs) = decrypt_ice_candidates(
                                                &zk.session_key,
                                                DIR_HOST_TO_CLIENT,
                                                &tmsg.enc_addr_hex,
                                            ) {
                                                host_relayed = addrs.into_iter().next();
                                                break;
                                            }
                                        }
                                    }
                                }
                                Ok(Some(_)) => {}
                                _ => break,
                            }
                        }
                        if let Some(pr) = host_relayed {
                            turn_connected = bind_and_verify_turn_relay(
                                alloc,
                                pr,
                                &zk.punch_token,
                                Arc::clone(&cancel),
                            )
                            .await;
                        }
                    }
                }
            }
        }
        if let Some(tc) = turn_connected {
            active_transport = "turn-relay".to_string();
            tc
        } else {
            let _ = writer
                .send_text(r#"{"type":"wan_p2p_failed","error":"NAT chặn P2P UDP từ Android"}"#)
                .await;
            let _ = writer.close().await;
            emit_err(
                &*cb,
                turn_cfg.connection_failure_message(),
            );
            return;
        }
    };
    let key = zk.session_key;

    let ready = WanReadyMsg {
        kind: "wan_ready".to_string(),
        transport: active_transport.clone(),
        rtt_ms,
    };
    let _ = writer.send_text(&serde_json::to_string(&ready).unwrap()).await;

    let ready_deadline = Instant::now() + Duration::from_millis(450);
    while Instant::now() < ready_deadline && !cancel.load(Ordering::Acquire) {
        let rem = ready_deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem, ws_in_rx.recv()).await {
            Ok(Some(WsMsg::Ping(p))) => {
                let _ = writer.send_pong(&p).await;
            }
            Ok(Some(WsMsg::Text(txt))) => {
                if let Ok(r) = serde_json::from_str::<WanReadyMsg>(&txt) {
                    if r.kind == "wan_ready" {
                        break;
                    }
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    // Close Cloudflare signaling WebSocket immediately once direct UDP P2P is up
    let _ = writer.close().await;
    drop(ws_in_rx);

    cb.on_event_json(
        &serde_json::json!({
            "type": "wan_connected",
            "transport": active_transport,
            "rtt_ms": rtt_ms,
            "code": params.code,
        })
        .to_string(),
    );

    let turn_cap = turn_cfg.effective_turn_bitrate_cap();
    let eff_req_bitrate = if active_transport == "turn-relay" {
        params.req_bitrate_kbps.min(turn_cap)
    } else {
        params.req_bitrate_kbps
    };

    let mut seq = 1u64;
    let mut ctrl_tx = lantern_net::ctrl_arq::CtrlArqSender::new();
    let mut ctrl_rx = lantern_net::ctrl_arq::CtrlArqReceiver::new();
    let start_cmd = serde_json::json!({
        "t": "start",
        "w": params.req_width.clamp(320, 3840),
        "h": params.req_height.clamp(240, 2160),
        "fps": params.req_fps.clamp(15, 120),
        "bitrate": eff_req_bitrate.clamp(500, 50_000),
        "codec": 0
    })
    .to_string();
    let start_cseq = ctrl_tx.enqueue(start_cmd.clone(), Instant::now());
    let lp_start = build_lp_packet(PKT_CTRL, 0, start_cseq, 0, 1, 0, 0, 0, start_cmd.as_bytes());
    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp_start) {
        seq += 1;
        let _ = sock.send_to(&enc, peer_addr).await;
    }

    let mut reasm = UdpFrameReassembler::new();
    let mut abr = lantern_net::abr::AbrController::new(eff_req_bitrate.clamp(500, 50_000));
    let ping_base = Instant::now();
    let mut pending_ping: Option<(u64, Instant)> = None;
    let mut buf = [0u8; 4096];
    let mut keepalive = tokio::time::interval(Duration::from_secs(2));
    let mut arq_tick = tokio::time::interval(Duration::from_millis(25));
    let mut abr_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(500),
        Duration::from_millis(500),
    );
    let mut last_rx = Instant::now();

    while !cancel.load(Ordering::Acquire) {
        tokio::select! {
            res = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = res else { break; };
                let pkt = &buf[..n];
                if n >= 25 && &pkt[..8] == b"LNTPUNCH" {
                    if pkt[8] == 0x01 {
                        let mut ack = pkt[..n.min(29)].to_vec();
                        ack[8] = 0x02;
                        let _ = sock.send_to(&ack, from).await;
                    }
                    continue;
                }
                if let Some(pt) = decrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, pkt) {
                    last_rx = Instant::now();
                    if peer_addr != from {
                        peer_addr = from;
                    }
                    if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC {
                        match pt[2] {
                            PKT_MEDIA => {
                                if let Some(frame) = reasm.push_media_chunk(&pt) {
                                    cb.on_media_frame(
                                        0,
                                        frame.kind,
                                        frame.flags,
                                        frame.codec,
                                        frame.ts_us,
                                        &frame.payload,
                                    );
                                }
                            }
                            PKT_FEC => {
                                if let Some(frame) = reasm.push_fec_chunk(&pt) {
                                    cb.on_media_frame(
                                        0,
                                        frame.kind,
                                        frame.flags,
                                        frame.codec,
                                        frame.ts_us,
                                        &frame.payload,
                                    );
                                }
                            }
                            PKT_CTRL => {
                                let cseq = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
                                if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                    let (delivered, (cum_ack, sack_mask)) =
                                        ctrl_rx.on_packet(cseq, txt.to_string(), Instant::now());
                                    if cseq > 0 {
                                        let lp_ack = build_lp_packet(
                                            PKT_CTRL_ACK,
                                            0,
                                            cum_ack,
                                            0,
                                            1,
                                            0,
                                            0,
                                            sack_mask,
                                            &[],
                                        );
                                        if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp_ack) {
                                            seq += 1;
                                            let _ = sock.send_to(&enc, peer_addr).await;
                                        }
                                    }
                                    let mut bye = false;
                                    for item in delivered {
                                        if let Ok(v) = serde_json::from_str::<Value>(&item) {
                                            match v.get("t").and_then(|x| x.as_str()) {
                                                Some("bye") => {
                                                    bye = true;
                                                    break;
                                                }
                                                Some("pong") => {
                                                    if let Some(ts) = v.get("ts").and_then(|x| {
                                                        x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                                    }) {
                                                        if let Some((exp_ts, sent_at)) = pending_ping {
                                                            if ts == exp_ts {
                                                                let now = Instant::now();
                                                                let rtt_ms = sent_at.elapsed().as_millis() as u32;
                                                                abr.on_rtt_sample(rtt_ms, now);
                                                                ctrl_tx.update_rtt(rtt_ms);
                                                                pending_ping = None;
                                                            }
                                                        }
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                        cb.on_event_json(&item);
                                    }
                                    if bye {
                                        break;
                                    }
                                }
                            }
                            PKT_CTRL_ACK => {
                                let cum_ack = u32::from_be_bytes([pt[4], pt[5], pt[6], pt[7]]);
                                let sack_mask = u64::from_le_bytes(
                                    pt[14..22].try_into().unwrap_or([0u8; 8]),
                                );
                                ctrl_tx.on_ack(cum_ack, sack_mask);
                            }
                            _ => {}
                        }
                    }
                }
            }
            maybe_cmd = to_peer_rx.recv() => {
                let Some(raw_txt) = maybe_cmd else { break; };
                let txt = if active_transport == "turn-relay" {
                    clamp_ctrl_json_bitrate(&raw_txt, turn_cap)
                } else {
                    raw_txt
                };
                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                    if v.get("t").and_then(|x| x.as_str()) == Some("start") {
                        if let Some(br) = v.get("bitrate").and_then(|x| x.as_u64()) {
                            let capped = if active_transport == "turn-relay" {
                                (br as u32).min(turn_cap)
                            } else {
                                br as u32
                            };
                            abr.set_user_cap(capped);
                        }
                    }
                }
                let cseq = if lantern_net::ctrl_arq::is_reliable_ctrl_json(&txt) {
                    ctrl_tx.enqueue(txt.clone(), Instant::now())
                } else {
                    0
                };
                let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, txt.as_bytes());
                if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                    seq += 1;
                    let _ = sock.send_to(&enc, peer_addr).await;
                }
            }
            _ = arq_tick.tick() => {
                let now = Instant::now();
                for (cseq, payload) in ctrl_tx.poll_retransmits(now) {
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, payload.as_bytes());
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
                for item in ctrl_rx.flush_stale_gap(now) {
                    cb.on_event_json(&item);
                }
            }
            _ = abr_tick.tick() => {
                let now = Instant::now();
                let ts = ping_base.elapsed().as_millis() as u64;
                let ping_txt = format!(r#"{{"t":"ping","ts":{ts}}}"#);
                let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, ping_txt.as_bytes());
                if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                    seq += 1;
                    if sock.send_to(&enc, peer_addr).await.is_ok() {
                        pending_ping = Some((ts, now));
                    }
                }
                let dec = abr.on_interval(reasm.take_loss_snapshot(), now);
                if let Some(kbps) = dec.new_bitrate_kbps {
                    let abr_txt = format!(r#"{{"t":"abr","kbps":{kbps}}}"#);
                    let cseq = ctrl_tx.enqueue(abr_txt.clone(), now);
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, abr_txt.as_bytes());
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
                if dec.request_idr {
                    let idr_txt = r#"{"t":"idr"}"#;
                    let cseq = ctrl_tx.enqueue(idr_txt.to_string(), now);
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, idr_txt.as_bytes());
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
                if let Some(fec_pct) = dec.new_fec_pct {
                    let fec_txt = format!(r#"{{"t":"fec","pct":{fec_pct}}}"#);
                    let cseq = ctrl_tx.enqueue(fec_txt.clone(), now);
                    let lp = build_lp_packet(PKT_CTRL, 0, cseq, 0, 1, 0, 0, 0, fec_txt.as_bytes());
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
            }
            _ = keepalive.tick() => {
                if last_rx.elapsed() >= Duration::from_secs(12) {
                    break;
                }
                let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp) {
                    seq += 1;
                    let _ = sock.send_to(&enc, peer_addr).await;
                }
            }
        }
    }

    let lp_bye = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, br#"{"t":"bye"}"#);
    if let Some(enc) = encrypt_udp_packet(&key, DIR_CLIENT_TO_HOST, seq, &lp_bye) {
        let _ = sock.send_to(&enc, peer_addr).await;
    }
    if let Some(tc) = active_turn_cancel {
        tc.store(true, Ordering::Release);
    }
    cb.on_event_json(r#"{"type":"disconnected"}"#);
}

fn extract_room_member_id(m: &Value) -> Option<&str> {
    m.get("id")
        .or_else(|| m.get("member_id"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
}

#[derive(Default)]
struct MobileSignalSlot {
    buffered: VecDeque<String>,
    tx: Option<mpsc::UnboundedSender<String>>,
}

type MobilePendingOffers = Arc<Mutex<HashMap<String, (String, oneshot::Sender<RoomP2pOffer>)>>>;
type MobileSignalMap = Arc<Mutex<HashMap<(String, String), MobileSignalSlot>>>;
type MobileMeshPeersMap = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

fn push_mobile_signal(map: &MobileSignalMap, peer_id: String, tok: String, val: String) {
    let mut guard = map.lock().unwrap();
    let slot = guard.entry((peer_id, tok)).or_default();
    if let Some(ref tx) = slot.tx {
        if tx.send(val.clone()).is_ok() {
            return;
        }
        slot.tx = None;
    }
    if slot.buffered.len() < 16 {
        slot.buffered.push_back(val);
    }
}

fn subscribe_mobile_signal(
    map: &MobileSignalMap,
    peer_id: &str,
    tok: &str,
) -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut guard = map.lock().unwrap();
    let slot = guard
        .entry((peer_id.to_string(), tok.to_string()))
        .or_default();
    while let Some(v) = slot.buffered.pop_front() {
        let _ = tx.send(v);
    }
    slot.tx = Some(tx);
    rx
}

#[allow(clippy::too_many_arguments)]
fn spawn_mobile_room_mesh_peer(
    coord_url: String,
    room_code: String,
    peer_id: String,
    incoming_hello: Option<RoomP2pHello>,
    public_stun: bool,
    req_w: u32,
    req_h: u32,
    req_fps: u32,
    req_bitrate: u32,
    turn_cfg: TurnConfig,
    to_peer_tx: mpsc::Sender<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    pending_offers: &MobilePendingOffers,
    turn_signals: &MobileSignalMap,
    ready_signals: &MobileSignalMap,
    mesh_peers: &MobileMeshPeersMap,
    mesh_rtts: Arc<Mutex<HashMap<String, u32>>>,
    active_presenter: Arc<Mutex<Option<String>>>,
    session_cancel: Arc<AtomicBool>,
    cb: Arc<dyn SessionCallback>,
) {
    let is_initiator = incoming_hello.is_none();
    let peer_cancel = Arc::new(AtomicBool::new(false));
    {
        let mut peers = mesh_peers.lock().unwrap();
        if let Some(prev) = peers.remove(&peer_id) {
            prev.store(true, Ordering::Release);
        }
        if peers.len() >= 12 {
            return;
        }
        peers.insert(peer_id.clone(), Arc::clone(&peer_cancel));
    }

    let peer_cancel_bg = Arc::clone(&peer_cancel);
    let local_only = is_local_coord(&coord_url);
    let pending_owned = Arc::clone(pending_offers);
    let turn_sigs_owned = Arc::clone(turn_signals);
    let ready_sigs_owned = Arc::clone(ready_signals);
    let peers_map = Arc::clone(mesh_peers);

    tokio::spawn(async move {
        let cleanup_peer = |tok_opt: Option<&str>, tc_opt: Option<Arc<AtomicBool>>| {
            if let Some(tc) = tc_opt {
                tc.store(true, Ordering::Release);
            }
            if let Some(tok) = tok_opt {
                let k = (peer_id.clone(), tok.to_string());
                turn_sigs_owned.lock().unwrap().remove(&k);
                ready_sigs_owned.lock().unwrap().remove(&k);
            }
            let mut peers = peers_map.lock().unwrap();
            if peers.get(&peer_id).is_some_and(|c| Arc::ptr_eq(c, &peer_cancel_bg)) {
                peers.remove(&peer_id);
            }
        };

        if mesh_rtts.lock().unwrap().is_empty() {
            cb.on_event_json(
                &serde_json::json!({
                    "type": "room_media_transport",
                    "transport": "p2p-connecting",
                    "peer_id": peer_id,
                })
                .to_string(),
            );
        }

        let mut connected: Option<(Arc<UdpSocket>, String, u32, SocketAddr)> = None;
        let mut used_turn = false;
        let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
        let mut turn_token_hex: Option<String> = None;
        let mut last_err = "Không kết nối được P2P UDP trực tiếp trong phòng (NAT/tường lửa chặn).".to_string();

        if let Some(hello) = incoming_hello {
            let Ok(tb) = hex::decode(&hello.session_token_hex) else {
                cleanup_peer(None, None);
                return;
            };
            if tb.len() != 16 {
                cleanup_peer(None, None);
                return;
            }
            let mut tok = [0u8; 16];
            tok.copy_from_slice(&tb);
            let sockets = match PunchSockets::bind(local_only).await {
                Ok(s) => s,
                Err(e) => {
                    last_err = format!("Không mở được UDP P2P: {e}");
                    if mesh_rtts.lock().unwrap().is_empty() {
                        cb.on_event_json(
                            &serde_json::json!({
                                "type": "room_media_transport",
                                "transport": "p2p-failed",
                                "error": last_err,
                            })
                            .to_string(),
                        );
                    }
                    cleanup_peer(None, None);
                    return;
                }
            };
            let cands = if hello.udp_candidates.is_empty() {
                Vec::new()
            } else {
                gather_udp_candidates(&sockets, local_only, public_stun).await
            };
            let offer = RoomP2pOffer {
                kind: "room_mesh_offer".to_string(),
                target_id: peer_id.clone(),
                from_id: None,
                session_token_hex: hello.session_token_hex.clone(),
                udp_candidates: cands,
            };
            if let Ok(txt) = serde_json::to_string(&offer) {
                let _ = to_peer_tx.send(txt).await;
            }
            if !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
                if let Ok(DualPunchSuccess { socket, peer_addr, rtt_ms }) = punch_dual_stack_candidates(
                    sockets,
                    &hello.udp_candidates,
                    &tok,
                    Duration::from_millis(3500),
                    !local_only,
                )
                .await
                {
                    connected = Some((socket, hello.session_token_hex, rtt_ms, peer_addr));
                } else {
                    turn_token_hex = Some(hello.session_token_hex);
                }
            }
        } else {
            let sockets = match PunchSockets::bind(local_only).await {
                Ok(s) => Some(s),
                Err(e) => {
                    last_err = format!("Không mở được UDP P2P: {e}");
                    None
                }
            };
            if let Some(sockets) = sockets {
                let udp_candidates = gather_udp_candidates(&sockets, local_only, public_stun).await;
                let mut token = [0u8; 16];
                rand::thread_rng().fill_bytes(&mut token);
                let token_hex = hex::encode(token);

                let (offer_tx, offer_rx) = oneshot::channel::<RoomP2pOffer>();
                pending_owned
                    .lock()
                    .unwrap()
                    .insert(peer_id.clone(), (token_hex.clone(), offer_tx));

                let hello = RoomP2pHello {
                    kind: "room_mesh_hello".to_string(),
                    target_id: peer_id.clone(),
                    from_id: None,
                    session_token_hex: token_hex.clone(),
                    udp_candidates,
                };
                if to_peer_tx
                    .send(serde_json::to_string(&hello).unwrap())
                    .await
                    .is_err()
                {
                    pending_owned.lock().unwrap().remove(&peer_id);
                    cleanup_peer(Some(&token_hex), None);
                    return;
                }

                match tokio::time::timeout(Duration::from_secs(7), offer_rx).await {
                    Ok(Ok(offer)) => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        if peer_cancel_bg.load(Ordering::Acquire) || session_cancel.load(Ordering::Acquire) {
                            cleanup_peer(Some(&token_hex), None);
                            return;
                        }
                        if let Ok(DualPunchSuccess { socket, peer_addr, rtt_ms }) = punch_dual_stack_candidates(
                            sockets,
                            &offer.udp_candidates,
                            &token,
                            Duration::from_millis(3500),
                            !local_only,
                        )
                        .await
                        {
                            connected = Some((socket, token_hex, rtt_ms, peer_addr));
                        } else {
                            turn_token_hex = Some(token_hex);
                        }
                    }
                    _ => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        last_err = "Hết thời gian chờ ứng viên P2P từ thành viên trong phòng.".to_string();
                    }
                }
            }
        }

        if connected.is_none()
            && !local_only
            && public_stun
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Some(tok_hex) = turn_token_hex.take() {
                if let Ok(tb) = hex::decode(&tok_hex) {
                    if tb.len() == 16 {
                        let mut tok = [0u8; 16];
                        tok.copy_from_slice(&tb);
                        if turn_cfg.relay_enabled() && mesh_rtts.lock().unwrap().is_empty() {
                            cb.on_event_json(
                                &serde_json::json!({
                                    "type": "room_media_transport",
                                    "transport": "turn-connecting",
                                    "peer_id": peer_id,
                                })
                                .to_string(),
                            );
                        }
                        let mut turn_rx = subscribe_mobile_signal(&turn_sigs_owned, &peer_id, &tok_hex);
                        if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                            if let Ok(alloc) = TurnAllocation::allocate(
                                &creds.udp_urls,
                                &creds.username,
                                &creds.credential,
                                Duration::from_secs(3),
                            )
                            .await
                            {
                                let turn_msg = RoomP2pTurn {
                                    kind: "room_mesh_turn".to_string(),
                                    target_id: peer_id.clone(),
                                    from_id: None,
                                    session_token_hex: tok_hex.clone(),
                                    relayed_addr: alloc.relayed_addr.to_string(),
                                };
                                let _ = to_peer_tx.send(serde_json::to_string(&turn_msg).unwrap()).await;
                                let mut peer_relayed: Option<SocketAddr> = None;
                                let td = Instant::now() + Duration::from_secs(6);
                                while Instant::now() < td && !peer_cancel_bg.load(Ordering::Acquire) {
                                    let rem = td.saturating_duration_since(Instant::now());
                                    match tokio::time::timeout(rem, turn_rx.recv()).await {
                                        Ok(Some(msg)) => {
                                            if let Ok(addr) = msg.parse::<SocketAddr>() {
                                                peer_relayed = Some(addr);
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                if let Some(pr) = peer_relayed {
                                    let tc = Arc::new(AtomicBool::new(false));
                                    if let Some((sock, bridge_addr, rtt_ms)) = bind_and_verify_turn_relay(
                                        alloc,
                                        pr,
                                        &tok,
                                        Arc::clone(&tc),
                                    )
                                    .await
                                    {
                                        connected = Some((sock, tok_hex.clone(), rtt_ms, bridge_addr));
                                        used_turn = true;
                                        active_turn_cancel = Some(tc);
                                    } else {
                                        last_err = "Kết nối TURN Relay thất bại.".to_string();
                                    }
                                } else {
                                    last_err = "Không nhận được địa chỉ TURN Relay từ thành viên.".to_string();
                                }
                            } else {
                                last_err = "Không khởi tạo được UDP relay qua TURN của bạn.".to_string();
                            }
                        } else {
                            last_err = turn_cfg.connection_failure_message().to_string();
                        }
                        if connected.is_none() {
                            cleanup_peer(Some(&tok_hex), active_turn_cancel.take());
                            if mesh_rtts.lock().unwrap().is_empty() {
                                cb.on_event_json(
                                    &serde_json::json!({
                                        "type": "room_media_transport",
                                        "transport": "p2p-failed",
                                        "error": last_err,
                                    })
                                    .to_string(),
                                );
                            }
                            return;
                        }
                    }
                }
            }
        }

        let Some((mut sock, token_hex, mut rtt_ms, mut peer_addr)) = connected else {
            if mesh_rtts.lock().unwrap().is_empty() {
                cb.on_event_json(
                    &serde_json::json!({
                        "type": "room_media_transport",
                        "transport": "p2p-failed",
                        "error": last_err,
                    })
                    .to_string(),
                );
            }
            cleanup_peer(None, active_turn_cancel.take());
            return;
        };

        if !used_turn
            && !local_only
            && public_stun
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Ok(tb) = hex::decode(&token_hex) {
                if tb.len() == 16 {
                    let mut tok = [0u8; 16];
                    tok.copy_from_slice(&tb);
                    let mut turn_rx = subscribe_mobile_signal(&turn_sigs_owned, &peer_id, &token_hex);
                    let mut ready_rx = subscribe_mobile_signal(&ready_sigs_owned, &peer_id, &token_hex);

                    let should_probe = if is_initiator {
                        if turn_cfg.relay_enabled()
                            && turn_cfg.smart_probe_enabled
                            && rtt_ms >= SMART_PROBE_RTT_THRESHOLD_MS
                        {
                            let start_msg = RoomP2pTurn {
                                kind: "room_mesh_turn".to_string(),
                                target_id: peer_id.clone(),
                                from_id: None,
                                session_token_hex: token_hex.clone(),
                                relayed_addr: "probe_start".to_string(),
                            };
                            let _ = to_peer_tx.send(serde_json::to_string(&start_msg).unwrap()).await;
                            true
                        } else {
                            false
                        }
                    } else {
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
                        let mut got_start = false;
                        while tokio::time::Instant::now() < deadline {
                            tokio::select! {
                                m = turn_rx.recv() => {
                                    if matches!(m.as_deref(), Some("probe_start")) {
                                        got_start = true;
                                        break;
                                    } else if m.is_none() {
                                        break;
                                    }
                                }
                                _ = ready_rx.recv() => break,
                                _ = tokio::time::sleep_until(deadline) => break,
                            }
                        }
                        got_start
                    };

                    if should_probe {
                        let mut turn_opt: Option<(Arc<UdpSocket>, SocketAddr, Arc<AtomicBool>)> = None;
                        if let Some(creds) = fetch_turn_credentials(&turn_cfg).await {
                            if let Ok(alloc) = TurnAllocation::allocate(
                                &creds.udp_urls,
                                &creds.username,
                                &creds.credential,
                                Duration::from_secs(3),
                            )
                            .await
                            {
                                let turn_msg = RoomP2pTurn {
                                    kind: "room_mesh_turn".to_string(),
                                    target_id: peer_id.clone(),
                                    from_id: None,
                                    session_token_hex: token_hex.clone(),
                                    relayed_addr: alloc.relayed_addr.to_string(),
                                };
                                let _ = to_peer_tx.send(serde_json::to_string(&turn_msg).unwrap()).await;
                                let mut peer_relayed: Option<SocketAddr> = None;
                                let td = Instant::now() + Duration::from_secs(5);
                                while Instant::now() < td && !peer_cancel_bg.load(Ordering::Acquire) {
                                    let rem = td.saturating_duration_since(Instant::now());
                                    match tokio::time::timeout(rem, turn_rx.recv()).await {
                                        Ok(Some(msg)) => {
                                            if msg == "probe_abort" {
                                                break;
                                            }
                                            if let Ok(addr) = msg.parse::<SocketAddr>() {
                                                peer_relayed = Some(addr);
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                if let Some(pr) = peer_relayed {
                                    let tc = Arc::new(AtomicBool::new(false));
                                    if let Some((ts, ta, _)) = bind_and_verify_turn_relay(
                                        alloc,
                                        pr,
                                        &tok,
                                        Arc::clone(&tc),
                                    )
                                    .await
                                    {
                                        turn_opt = Some((ts, ta, tc));
                                    }
                                }
                            }
                        } else {
                            let abort_msg = RoomP2pTurn {
                                kind: "room_mesh_turn".to_string(),
                                target_id: peer_id.clone(),
                                from_id: None,
                                session_token_hex: token_hex.clone(),
                                relayed_addr: "probe_abort".to_string(),
                            };
                            let _ = to_peer_tx.send(serde_json::to_string(&abort_msg).unwrap()).await;
                        }

                        if let Some((turn_sock, turn_addr, turn_cancel)) = turn_opt {
                            let (p2p_stats, turn_stats) = tokio::join!(
                                probe_udp_path(
                                    &sock,
                                    peer_addr,
                                    &tok,
                                    5,
                                    Duration::from_millis(60),
                                    Duration::from_millis(420),
                                ),
                                probe_udp_path(
                                    &turn_sock,
                                    turn_addr,
                                    &tok,
                                    5,
                                    Duration::from_millis(60),
                                    Duration::from_millis(420),
                                ),
                            );
                            let switch_to_turn = if is_initiator {
                                should_prefer_turn(&p2p_stats, &turn_stats)
                            } else {
                                matches!(
                                    tokio::time::timeout(Duration::from_secs(3), ready_rx.recv()).await,
                                    Ok(Some(ref chosen)) if chosen == "turn-relay"
                                )
                            };
                            if switch_to_turn {
                                sock = turn_sock;
                                peer_addr = turn_addr;
                                rtt_ms = if turn_stats.received > 0 {
                                    turn_stats.avg_rtt_ms
                                } else {
                                    rtt_ms
                                };
                                used_turn = true;
                                active_turn_cancel = Some(turn_cancel);
                            } else {
                                turn_cancel.store(true, Ordering::Release);
                                if p2p_stats.received > 0 {
                                    rtt_ms = p2p_stats.avg_rtt_ms.max(1);
                                }
                            }
                        }
                    }
                }
            }
        }

        if peer_cancel_bg.load(Ordering::Acquire) || session_cancel.load(Ordering::Acquire) {
            cleanup_peer(Some(&token_hex), active_turn_cancel.take());
            return;
        }

        let tr_name = if used_turn { "turn-relay" } else { "p2p-udp" };
        let key = derive_room_p2p_key(&format!("mesh:{room_code}"), &token_hex);
        mesh_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);

        let ready = RoomP2pReady {
            kind: "room_mesh_ready".to_string(),
            target_id: peer_id.clone(),
            from_id: None,
            session_token_hex: token_hex.clone(),
            transport: tr_name.to_string(),
            rtt_ms,
        };
        let _ = to_peer_tx.send(serde_json::to_string(&ready).unwrap()).await;
        cb.on_event_json(
            &serde_json::json!({
                "type": "room_media_transport",
                "transport": tr_name,
                "rtt_ms": rtt_ms,
                "peer_id": peer_id,
            })
            .to_string(),
        );

        let eff_bitrate = if used_turn {
            req_bitrate.min(turn_cfg.effective_turn_bitrate_cap())
        } else {
            req_bitrate
        }
        .clamp(500, 50_000);

        let is_active_pres = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
        if is_active_pres {
            let _ = to_peer_tx
                .send(
                    serde_json::json!({
                        "t": "start",
                        "w": req_w.clamp(320, 3840),
                        "h": req_h.clamp(240, 2160),
                        "fps": req_fps.clamp(15, 120),
                        "bitrate": eff_bitrate,
                        "codec": 0
                    })
                    .to_string(),
                )
                .await;
            let _ = to_peer_tx.send(r#"{"t":"idr"}"#.to_string()).await;
        }

        let (send_dir, recv_dir) = if is_initiator {
            (DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT)
        } else {
            (DIR_HOST_TO_CLIENT, DIR_CLIENT_TO_HOST)
        };
        let mut reasm = UdpFrameReassembler::new();
        let mut abr = lantern_net::abr::AbrController::new(eff_bitrate);
        let mut was_pres = is_active_pres;
        let ping_base = Instant::now();
        let mut pending_ping: Option<(u64, Instant)> = None;
        let mut out_rx = local_media_tx.subscribe();
        let mut out_frame_id = 1u32;
        let mut seq = 1u64;
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));
        let mut abr_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_millis(500),
        );
        while !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let pkt = &buf[..n];
                    if n >= 25 && &pkt[..8] == b"LNTPUNCH" {
                        if pkt[8] == 0x01 {
                            let mut ack = pkt[..n.min(29)].to_vec();
                            ack[8] = 0x02;
                            let _ = sock.send_to(&ack, from).await;
                        }
                        continue;
                    }
                    if let Some(pt) = decrypt_udp_packet(&key, recv_dir, pkt) {
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && pt[2] == PKT_CTRL {
                            if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                if let Ok(v) = serde_json::from_str::<Value>(txt) {
                                    match v.get("t").and_then(|x| x.as_str()) {
                                        Some("ping") => {
                                            if let Some(ts) = v.get("ts").and_then(|x| {
                                                x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                            }) {
                                                let pong = format!(r#"{{"t":"pong","ts":{ts}}}"#);
                                                let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, pong.as_bytes());
                                                if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                                                    seq += 1;
                                                    let _ = sock.send_to(&enc, peer_addr).await;
                                                }
                                            }
                                        }
                                        Some("pong") => {
                                            if let Some(ts) = v.get("ts").and_then(|x| {
                                                x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                            }) {
                                                if let Some((exp_ts, sent_at)) = pending_ping {
                                                    if ts == exp_ts {
                                                        let rtt_ms = sent_at.elapsed().as_millis() as u32;
                                                        abr.on_rtt_sample(rtt_ms, Instant::now());
                                                        mesh_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);
                                                        pending_ping = None;
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        } else if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && (pt[2] == PKT_MEDIA || pt[2] == PKT_FEC) {
                            let frame_opt = if pt[2] == PKT_MEDIA {
                                reasm.push_media_chunk(&pt)
                            } else {
                                reasm.push_fec_chunk(&pt)
                            };
                            if let Some(frame) = frame_opt {
                                let peer_tag = peer_id_tag(&peer_id);
                                if frame.kind == 1 || frame.kind == 2 {
                                    let pres_match = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
                                    if pres_match {
                                        cb.on_media_frame(
                                            peer_tag,
                                            frame.kind,
                                            frame.flags,
                                            frame.codec,
                                            frame.ts_us,
                                            &frame.payload,
                                        );
                                    }
                                } else if frame.kind == 3 || frame.kind == 4 {
                                    cb.on_media_frame(
                                        peer_tag,
                                        frame.kind,
                                        frame.flags,
                                        frame.codec,
                                        frame.ts_us,
                                        &frame.payload,
                                    );
                                }
                            }
                        }
                    }
                }
                out_res = out_rx.recv() => match out_res {
                    Ok(frame) => {
                        let fid = out_frame_id;
                        out_frame_id = out_frame_id.wrapping_add(1);
                        let chunks: Vec<&[u8]> = frame.data.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
                        let total = chunks.len().max(1) as u16;
                        for (idx, chunk) in chunks.into_iter().enumerate() {
                            let lp = build_lp_packet(
                                PKT_MEDIA,
                                frame.flags,
                                fid,
                                idx as u16,
                                total,
                                frame.kind,
                                frame.codec,
                                frame.ts_us,
                                chunk,
                            );
                            if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                                seq += 1;
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = abr_tick.tick() => {
                    let snap = reasm.take_loss_snapshot();
                    let is_pres_now = active_presenter.lock().unwrap().as_deref() == Some(peer_id.as_str());
                    if is_pres_now {
                        if !was_pres && used_turn {
                            let _ = to_peer_tx.send(format!(r#"{{"t":"abr","kbps":{eff_bitrate}}}"#)).await;
                        }
                        let now = Instant::now();
                        let ts = ping_base.elapsed().as_millis() as u64;
                        let ping_txt = format!(r#"{{"t":"ping","ts":{ts}}}"#);
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, ping_txt.as_bytes());
                        if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                            seq += 1;
                            if sock.send_to(&enc, peer_addr).await.is_ok() {
                                pending_ping = Some((ts, now));
                            }
                        }
                        let dec = abr.on_interval(snap, now);
                        if let Some(kbps) = dec.new_bitrate_kbps {
                            let capped = if used_turn { kbps.min(eff_bitrate) } else { kbps };
                            let _ = to_peer_tx.send(format!(r#"{{"t":"abr","kbps":{capped}}}"#)).await;
                        }
                        if dec.request_idr {
                            let _ = to_peer_tx.send(r#"{"t":"idr"}"#.to_string()).await;
                        }
                    }
                    was_pres = is_pres_now;
                }
                _ = keepalive.tick() => {
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                        seq += 1;
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
            }
        }

        mesh_rtts.lock().unwrap().remove(&peer_id);
        cleanup_peer(Some(&token_hex), active_turn_cancel);
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_room_client(
    coord_url: &str,
    room_code: &str,
    pin: &str,
    owner_secret: Option<&str>,
    display_name: &str,
    public_stun: bool,
    req_w: u32,
    req_h: u32,
    req_fps: u32,
    req_bitrate: u32,
    turn_cfg: TurnConfig,
    cancel: Arc<AtomicBool>,
    to_peer_tx: mpsc::Sender<String>,
    mut to_peer_rx: mpsc::Receiver<String>,
    local_media_tx: broadcast::Sender<OutboundMediaFrame>,
    cb: Arc<dyn SessionCallback>,
) {
    let name = if display_name.trim().is_empty() {
        "Android"
    } else {
        display_name.trim()
    };
    let mut q = vec![format!("name={}", pct_encode(name))];
    if !pin.trim().is_empty() {
        q.push(format!("pin={}", pct_encode(pin.trim())));
    }
    if let Some(sec) = owner_secret {
        if !sec.is_empty() {
            q.push(format!("owner_secret={}", pct_encode(sec)));
        }
    }
    let ws_url = format!(
        "{}/v1/rooms/{room_code}/ws?{}",
        build_ws_base(coord_url),
        q.join("&")
    );
    let (reader, mut writer) = match connect_ws(&ws_url, Duration::from_secs(6)).await {
        Ok(c) => c,
        Err(e) => {
            emit_err(&*cb, &map_ws_err(&e));
            return;
        }
    };
    let mut ws_in_rx = spawn_ws_reader_chan(reader);

    let mut my_id: Option<String> = None;
    let mut approved = true;
    let mut started_presenter: Option<String> = None;
    let active_presenter: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mesh_peers: MobileMeshPeersMap = Arc::new(Mutex::new(HashMap::new()));
    let mesh_rtts: Arc<Mutex<HashMap<String, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let pending_mesh_offers: MobilePendingOffers = Arc::new(Mutex::new(HashMap::new()));
    let mesh_turn_signals: MobileSignalMap = Arc::new(Mutex::new(HashMap::new()));
    let mesh_ready_signals: MobileSignalMap = Arc::new(Mutex::new(HashMap::new()));
    let mut ping_iv = tokio::time::interval(Duration::from_secs(20));

    while !cancel.load(Ordering::Acquire) {
        tokio::select! {
            biased;
            maybe_out = to_peer_rx.recv() => {
                let Some(txt) = maybe_out else { break; };
                if writer.send_text(&txt).await.is_err() {
                    break;
                }
            }
            ws_evt = ws_in_rx.recv() => match ws_evt {
                Some(WsMsg::Ping(p)) => {
                    let _ = writer.send_pong(&p).await;
                }
                Some(WsMsg::Binary(_)) => {}
                Some(WsMsg::Text(txt)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                        let tp = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                        if tp == "room_mesh_hello" {
                            if approved {
                                if let Ok(hello) = serde_json::from_value::<RoomP2pHello>(v) {
                                    if let Some(peer_id) = hello.from_id.clone() {
                                        spawn_mobile_room_mesh_peer(
                                            coord_url.to_string(),
                                            room_code.to_string(),
                                            peer_id,
                                            Some(hello),
                                            public_stun,
                                            req_w,
                                            req_h,
                                            req_fps,
                                            req_bitrate,
                                            turn_cfg.clone(),
                                            to_peer_tx.clone(),
                                            local_media_tx.clone(),
                                            &pending_mesh_offers,
                                            &mesh_turn_signals,
                                            &mesh_ready_signals,
                                            &mesh_peers,
                                            Arc::clone(&mesh_rtts),
                                            Arc::clone(&active_presenter),
                                            Arc::clone(&cancel),
                                            Arc::clone(&cb),
                                        );
                                    }
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_offer" {
                            if let Ok(offer) = serde_json::from_value::<RoomP2pOffer>(v) {
                                if let Some(peer_id) = offer.from_id.clone() {
                                    let mut g = pending_mesh_offers.lock().unwrap();
                                    if let Some((expected, tx)) = g.remove(&peer_id) {
                                        if expected == offer.session_token_hex {
                                            let _ = tx.send(offer);
                                        } else {
                                            g.insert(peer_id, (expected, tx));
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_turn" {
                            if let Ok(tmsg) = serde_json::from_value::<RoomP2pTurn>(v) {
                                if let Some(peer_id) = tmsg.from_id {
                                    push_mobile_signal(
                                        &mesh_turn_signals,
                                        peer_id,
                                        tmsg.session_token_hex,
                                        tmsg.relayed_addr,
                                    );
                                }
                            }
                            continue;
                        }
                        if tp == "room_mesh_ready" {
                            if let Ok(r) = serde_json::from_value::<RoomP2pReady>(v) {
                                if let Some(peer_id) = r.from_id {
                                    push_mobile_signal(
                                        &mesh_ready_signals,
                                        peer_id,
                                        r.session_token_hex,
                                        r.transport,
                                    );
                                }
                            }
                            continue;
                        }
                        if tp == "room_closed" {
                            cb.on_event_json(&txt);
                            break;
                        }
                        if matches!(
                            tp,
                            "room_p2p_hello"
                                | "room_p2p_offer"
                                | "room_p2p_ready"
                                | "room_p2p_failed"
                                | "room_mesh_failed"
                        ) {
                            continue;
                        }
                        if matches!(tp, "room_welcome" | "room_state" | "room_approved") {
                            if tp == "room_welcome" {
                                my_id = v.get("member_id").and_then(|x| x.as_str()).map(str::to_string);
                                approved = v.get("approved").and_then(|x| x.as_bool()).unwrap_or(true);
                            } else if tp == "room_approved" {
                                approved = true;
                            }
                            let room_obj = v.get("room").unwrap_or(&v);
                            let presenter = room_obj.get("active_presenter_id").and_then(|x| x.as_str());
                            *active_presenter.lock().unwrap() = presenter.map(str::to_string);

                            if approved {
                                if let (Some(mid), Some(arr)) = (
                                    my_id.as_deref(),
                                    room_obj.get("members").and_then(|x| x.as_array()),
                                ) {
                                    let active_approved: HashSet<String> = arr
                                        .iter()
                                        .filter(|m| m.get("approved").and_then(|x| x.as_bool()).unwrap_or(true))
                                        .filter_map(extract_room_member_id)
                                        .map(str::to_string)
                                        .collect();
                                    {
                                        let mut mp = mesh_peers.lock().unwrap();
                                        let mut rtts = mesh_rtts.lock().unwrap();
                                        mp.retain(|pid, p_cancel| {
                                            let keep = active_approved.contains(pid);
                                            if !keep {
                                                p_cancel.store(true, Ordering::Release);
                                                rtts.remove(pid);
                                            }
                                            keep
                                        });
                                    }
                                    for pid in &active_approved {
                                        if pid != mid && mid < pid.as_str() {
                                            let need_spawn = {
                                                let mp = mesh_peers.lock().unwrap();
                                                mp.get(pid).map(|c| c.load(Ordering::Acquire)).unwrap_or(true)
                                            };
                                            if need_spawn {
                                                spawn_mobile_room_mesh_peer(
                                                    coord_url.to_string(),
                                                    room_code.to_string(),
                                                    pid.clone(),
                                                    None,
                                                    public_stun,
                                                    req_w,
                                                    req_h,
                                                    req_fps,
                                                    req_bitrate,
                                                    turn_cfg.clone(),
                                                    to_peer_tx.clone(),
                                                    local_media_tx.clone(),
                                                    &pending_mesh_offers,
                                                    &mesh_turn_signals,
                                                    &mesh_ready_signals,
                                                    &mesh_peers,
                                                    Arc::clone(&mesh_rtts),
                                                    Arc::clone(&active_presenter),
                                                    Arc::clone(&cancel),
                                                    Arc::clone(&cb),
                                                );
                                            }
                                        }
                                    }
                                }
                            }

                            if approved && matches!(presenter, Some(pid) if Some(pid) != my_id.as_deref()) {
                                if let Some(pid) = presenter {
                                    if started_presenter.as_deref() != Some(pid) {
                                        started_presenter = Some(pid.to_string());
                                        let rtt_opt = mesh_rtts.lock().unwrap().get(pid).copied();
                                        if let Some(rtt_ms) = rtt_opt {
                                            let _ = to_peer_tx
                                                .send(
                                                    serde_json::json!({
                                                        "t": "start",
                                                        "w": req_w.clamp(320, 3840),
                                                        "h": req_h.clamp(240, 2160),
                                                        "fps": req_fps.clamp(15, 120),
                                                        "bitrate": req_bitrate.clamp(500, 50_000),
                                                        "codec": 0
                                                    })
                                                    .to_string(),
                                                )
                                                .await;
                                            let _ = to_peer_tx.send(r#"{"t":"idr"}"#.to_string()).await;
                                            cb.on_event_json(
                                                &serde_json::json!({
                                                    "type": "room_media_transport",
                                                    "transport": "p2p-udp",
                                                    "rtt_ms": rtt_ms,
                                                    "presenter_id": pid,
                                                })
                                                .to_string(),
                                            );
                                        }
                                    }
                                }
                            } else {
                                started_presenter = None;
                            }
                        }
                    }
                    cb.on_event_json(&txt);
                }
                Some(WsMsg::Pong(_)) => {}
                None => break,
            },
            _ = ping_iv.tick() => {
                let _ = writer.send_text(r#"{"type":"keepalive"}"#).await;
            }
        }
    }

    {
        let mut mp = mesh_peers.lock().unwrap();
        for (_, p_cancel) in mp.drain() {
            p_cancel.store(true, Ordering::Release);
        }
    }
    let _ = writer.close().await;
    cb.on_event_json(r#"{"type":"disconnected"}"#);
}

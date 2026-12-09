use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use hyper_util::rt::TokioIo;
use lantern_host::{HostOptions, LanternHostService};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc};

use crate::wan_tunnel::RemoteWsMsg;
use crate::ws::{
    encode_ws_media_packet, handle_browser_cmd, origin_matches_host, read_ws_frame, write_ws_frame,
};
use crate::ws_client::{connect_ws, WsClientReader, WsMsg};
use crate::{http_post_json, updater, AppState};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSnapshot {
    #[serde(default)]
    pub kind: String,
    pub room_code: String,
    pub title: String,
    pub room_mode: String,
    #[serde(default)]
    pub requires_pin: bool,
    #[serde(default)]
    pub waiting_room: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub allow_anyone_share: bool,
    #[serde(default)]
    pub active_presenter_id: Option<String>,
    #[serde(default)]
    pub active_presenter_name: Option<String>,
    #[serde(default)]
    pub remote_assist_member_id: Option<String>,
    #[serde(default)]
    pub participant_count: usize,
    #[serde(default)]
    pub members: Vec<serde_json::Value>,
}

#[derive(Clone)]
pub struct ActiveRoomSession {
    pub session_id: String,
    pub room_code: String,
    pub owner_secret: Option<String>,
    pub member_id: Arc<Mutex<Option<String>>>,
    pub my_role: Arc<Mutex<String>>,
    pub approved: Arc<AtomicBool>,
    pub last_room_json: Arc<Mutex<Option<serde_json::Value>>>,
    pub from_room_tx: broadcast::Sender<RemoteWsMsg>,
    pub to_room_tx: mpsc::Sender<String>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Deserialize)]
pub struct CreateRoomReq {
    pub coord_url: Option<String>,
    pub title: Option<String>,
    pub room_mode: Option<String>,
    pub access_pin: Option<String>,
    pub waiting_room: Option<bool>,
    pub allow_anyone_share: Option<bool>,
    pub locked: Option<bool>,
    pub display_name: Option<String>,
    pub synthetic: Option<bool>,
}

#[derive(Deserialize)]
pub struct JoinRoomReq {
    pub coord_url: Option<String>,
    pub room_code: String,
    pub pin: Option<String>,
    pub display_name: Option<String>,
    pub owner_secret: Option<String>,
    pub synthetic: Option<bool>,
}

#[derive(Deserialize)]
struct CoordCreateRoomResp {
    room_code: String,
    owner_secret: String,
    room: RoomSnapshot,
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

fn build_room_ws_url(coord_url: &str, code: &str, query: &str) -> String {
    let base = coord_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if base.starts_with("wss://") || base.starts_with("ws://") {
        base.to_string()
    } else {
        format!("wss://{base}")
    };
    format!("{ws_base}/v1/rooms/{code}/ws?{query}")
}

fn spawn_ws_reader(mut reader: WsClientReader) -> mpsc::Receiver<WsMsg> {
    let (tx, rx) = mpsc::channel::<WsMsg>(128);
    tokio::spawn(async move {
        while let Ok(Some(msg)) = reader.recv().await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
    });
    rx
}

fn ensure_host_started_for_room(state: &AppState, synthetic: bool) {
    let mut guard = state.host.lock().unwrap();
    if guard.is_none() {
        let make_opts = |base_port: Option<u16>| {
            let mut opts = HostOptions::default();
            opts.synthetic = synthetic;
            opts.advertise_mdns = false;
            if let Some(p) = base_port {
                opts.base_port = p;
            }
            opts
        };
        let mut started = LanternHostService::start(make_opts(None));
        if started.is_err() {
            for _ in 0..5 {
                let port = 48200 + (rand::thread_rng().next_u32() % 8000) as u16;
                started = LanternHostService::start(make_opts(Some(port)));
                if started.is_ok() {
                    break;
                }
            }
        }
        match started {
            Ok(service) => {
                service.set_frame_callback(
                    Some(crate::ws::host_web_frame_trampoline),
                    Arc::as_ptr(&state.web_tx) as *mut std::ffi::c_void,
                );
                *guard = Some(service);
            }
            Err(e) => {
                tracing::warn!("ensure_host_started_for_room failed: {e}");
            }
        }
    }
    if let Some(host) = guard.as_ref() {
        let tel = host.telemetry();
        if !tel.session_active {
            let _ = host.start_web_stream(1280, 720, 60, 6000, 0);
        }
        host.request_idr();
    }
}

pub async fn inspect_room_or_host(coord_url: &str, code: &str) -> Result<RoomSnapshot, (StatusCode, String)> {
    let clean: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() != 9 {
        return Err((StatusCode::BAD_REQUEST, "Mã phòng phải gồm đúng 9 chữ số".to_string()));
    }
    let url = format!("{}/v1/rooms/{clean}", coord_url.trim().trim_end_matches('/'));
    let (status_num, raw) = updater::http_fetch_raw("GET", &url, None, Duration::from_secs(5))
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let status = StatusCode::from_u16(status_num).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let msg = String::from_utf8_lossy(&raw).trim().to_string();
        return Err((status, if msg.is_empty() { format!("HTTP {status_num}") } else { msg }));
    }
    serde_json::from_slice(&raw)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Lỗi JSON phòng: {e}")))
}

pub async fn create_and_join_room(
    state: &AppState,
    coord_url: &str,
    req: CreateRoomReq,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let (display_name, account_username) = {
        let vault = state.accounts.lock().unwrap();
        let dn = req
            .display_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| vault.active_display_name());
        (dn, vault.active_username.clone())
    };

    let body = serde_json::json!({
        "title": req.title,
        "room_mode": req.room_mode.clone().unwrap_or_else(|| "meeting".to_string()),
        "host_name": display_name,
        "access_pin": req.access_pin.clone().unwrap_or_default(),
        "waiting_room": req.waiting_room.unwrap_or(false),
        "allow_anyone_share": req.allow_anyone_share,
        "locked": req.locked.unwrap_or(false),
        "owner_account": account_username,
    });
    let created: CoordCreateRoomResp = http_post_json(coord_url, "/v1/rooms/create", &body).await?;

    let join_res = join_room_session(
        state,
        coord_url,
        JoinRoomReq {
            coord_url: Some(coord_url.to_string()),
            room_code: created.room_code.clone(),
            pin: req.access_pin,
            display_name: Some(display_name),
            owner_secret: Some(created.owner_secret.clone()),
            synthetic: req.synthetic,
        },
    )
    .await?;

    Ok(serde_json::json!({
        "roomCode": created.room_code,
        "ownerSecret": created.owner_secret,
        "room": created.room,
        "sessionId": join_res["sessionId"],
        "roomUrl": join_res["roomUrl"],
    }))
}

pub async fn join_room_session(
    state: &AppState,
    coord_url: &str,
    req: JoinRoomReq,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let clean_code: String = req.room_code.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean_code.len() != 9 {
        return Err((StatusCode::BAD_REQUEST, "Mã phòng phải gồm đúng 9 chữ số".to_string()));
    }

    let (display_name, account_username) = {
        let vault = state.accounts.lock().unwrap();
        let dn = req
            .display_name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| vault.active_display_name());
        (dn, vault.active_username.clone())
    };

    let mut q_parts = vec![format!("name={}", pct_encode(&display_name))];
    if let Some(ref pin) = req.pin {
        if !pin.is_empty() {
            q_parts.push(format!("pin={}", pct_encode(pin)));
        }
    }
    if let Some(ref sec) = req.owner_secret {
        if !sec.is_empty() {
            q_parts.push(format!("owner_secret={}", pct_encode(sec)));
        }
    }
    if let Some(ref acct) = account_username {
        q_parts.push(format!("account={}", pct_encode(acct)));
    }
    let ws_url = build_room_ws_url(coord_url, &clean_code, &q_parts.join("&"));
    let (reader, mut writer) = connect_ws(&ws_url, Duration::from_secs(6))
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Không vào được phòng: {e}")))?;
    let mut ws_in_rx = spawn_ws_reader(reader);

    // Read initial room_welcome frame before returning session URL
    let mut initial_member_id: Option<String> = None;
    let mut initial_role = "viewer".to_string();
    let mut initial_approved = true;
    let mut initial_room_val: Option<serde_json::Value> = None;
    let mut initial_title = format!("Phòng {clean_code}");
    let mut initial_mode = "meeting".to_string();

    if let Ok(Some(WsMsg::Text(txt))) = tokio::time::timeout(Duration::from_secs(3), ws_in_rx.recv()).await {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            initial_member_id = v.get("member_id").and_then(|m| m.as_str()).map(str::to_string);
            if let Some(r) = v.get("role").and_then(|m| m.as_str()) {
                initial_role = r.to_string();
            }
            if let Some(a) = v.get("approved").and_then(|m| m.as_bool()) {
                initial_approved = a;
            }
            if let Some(rm) = v.get("room") {
                if let Some(t) = rm.get("title").and_then(|x| x.as_str()) {
                    initial_title = t.to_string();
                }
                if let Some(m) = rm.get("room_mode").and_then(|x| x.as_str()) {
                    initial_mode = m.to_string();
                }
                initial_room_val = Some(rm.clone());
            }
        }
    }

    state
        .accounts
        .lock()
        .unwrap()
        .record_recent_room(&clean_code, &initial_title, &initial_mode);

    let mut sid_raw = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut sid_raw);
    let session_id = hex::encode(sid_raw);

    let (from_room_tx, _) = broadcast::channel::<RemoteWsMsg>(256);
    let (to_room_tx, mut to_room_rx) = mpsc::channel::<String>(128);
    let cancel = Arc::new(AtomicBool::new(false));
    let member_id_cell = Arc::new(Mutex::new(initial_member_id));
    let my_role_cell = Arc::new(Mutex::new(initial_role));
    let approved_flag = Arc::new(AtomicBool::new(initial_approved));
    let last_room_cell = Arc::new(Mutex::new(initial_room_val));

    let session = ActiveRoomSession {
        session_id: session_id.clone(),
        room_code: clean_code.clone(),
        owner_secret: req.owner_secret,
        member_id: Arc::clone(&member_id_cell),
        my_role: Arc::clone(&my_role_cell),
        approved: Arc::clone(&approved_flag),
        last_room_json: Arc::clone(&last_room_cell),
        from_room_tx: from_room_tx.clone(),
        to_room_tx: to_room_tx.clone(),
        cancel: Arc::clone(&cancel),
    };
    state
        .room_sessions
        .lock()
        .unwrap()
        .insert(session_id.clone(), session);

    let bg_state = state.clone();
    let bg_session_id = session_id.clone();
    let synthetic = req.synthetic.unwrap_or(false);
    tokio::spawn(async move {
        let mut media_rx = bg_state.web_tx.subscribe();
        let (host_reply_tx, mut host_reply_rx) = mpsc::channel::<String>(32);
        let mut is_presenting = false;
        let mut current_room_mode = initial_mode;
        let mut current_remote_assist: Option<String> = None;
        let mut awaiting_idr = true;
        let mut packet_buf = Vec::with_capacity(65536);
        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));

        while !cancel.load(Ordering::Acquire) {
            tokio::select! {
                biased;
                maybe_reply = host_reply_rx.recv() => {
                    if let Some(rep) = maybe_reply {
                        if writer.send_text(&rep).await.is_err() {
                            break;
                        }
                    }
                }
                maybe_out = to_room_rx.recv() => {
                    let Some(txt) = maybe_out else { break; };
                    if writer.send_text(&txt).await.is_err() {
                        break;
                    }
                }
                ws_evt = ws_in_rx.recv() => match ws_evt {
                    Some(WsMsg::Ping(p)) => {
                        let _ = writer.send_pong(&p).await;
                    }
                    Some(WsMsg::Binary(bin)) => {
                        if !is_presenting {
                            let _ = from_room_tx.send(RemoteWsMsg::Binary(bin));
                        }
                    }
                    Some(WsMsg::Text(txt)) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            let msg_type = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if matches!(msg_type, "room_state" | "room_approved" | "room_welcome") {
                                let room_obj = v.get("room").unwrap_or(&v);
                                *last_room_cell.lock().unwrap() = Some(room_obj.clone());
                                if let Some(m) = room_obj.get("room_mode").and_then(|x| x.as_str()) {
                                    current_room_mode = m.to_string();
                                }
                                current_remote_assist = room_obj
                                    .get("remote_assist_member_id")
                                    .and_then(|x| x.as_str())
                                    .map(str::to_string);
                                let my_id = member_id_cell.lock().unwrap().clone();
                                let presenter_id = room_obj.get("active_presenter_id").and_then(|x| x.as_str());
                                let should_present = my_id.as_deref().is_some() && presenter_id == my_id.as_deref();
                                if should_present && !is_presenting {
                                    is_presenting = true;
                                    awaiting_idr = true;
                                    let st_clone = bg_state.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        ensure_host_started_for_room(&st_clone, synthetic);
                                    })
                                    .await;
                                } else if !should_present && is_presenting {
                                    is_presenting = false;
                                }
                                if msg_type == "room_approved" {
                                    approved_flag.store(true, Ordering::Release);
                                }
                            } else if is_presenting && v.get("t").is_some() {
                                let allow_control = current_room_mode == "remote_control"
                                    || current_remote_assist.is_some();
                                let guest_view_only = !allow_control;
                                handle_browser_cmd(&bg_state, &txt, &host_reply_tx, guest_view_only);
                                continue;
                            }
                        }
                        let _ = from_room_tx.send(RemoteWsMsg::Text(txt));
                    }
                    Some(WsMsg::Pong(_)) => {}
                    None => break,
                },
                frame_res = media_rx.recv(), if is_presenting => match frame_res {
                    Ok(frame) => {
                        if frame.kind == 2 && !bg_state.policy.lock().unwrap().allow_audio {
                            continue;
                        }
                        if frame.kind == 1 {
                            if (frame.flags & 1) != 0 {
                                awaiting_idr = false;
                            } else if awaiting_idr {
                                continue;
                            }
                        }
                        encode_ws_media_packet(&mut packet_buf, &frame);
                        if writer.send_binary(&packet_buf).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        awaiting_idr = true;
                        if let Some(h) = bg_state.host.lock().unwrap().as_ref() {
                            h.request_idr();
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = ping_iv.tick() => {
                    let _ = writer.send_text(r#"{"type":"keepalive"}"#).await;
                }
            }
        }

        cancel.store(true, Ordering::Release);
        let _ = writer.close().await;
        bg_state.room_sessions.lock().unwrap().remove(&bg_session_id);
    });

    Ok(serde_json::json!({
        "sessionId": session_id,
        "roomCode": clean_code,
        "roomUrl": format!("/room?session={session_id}"),
    }))
}

pub async fn get_ws_room(
    Path(id): Path<String>,
    State(state): State<AppState>,
    req: Request,
) -> impl IntoResponse {
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !origin_matches_host(origin, host) {
            return (StatusCode::FORBIDDEN, "Origin mismatch").into_response();
        }
    }
    let session = state.room_sessions.lock().unwrap().get(&id).cloned();
    let Some(session) = session else {
        return (StatusCode::NOT_FOUND, "Room session not found").into_response();
    };
    let Some(key_hdr) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key").into_response();
    };
    let digest = openssl::sha::sha1(format!("{key_hdr}{WS_GUID}").as_bytes());
    let accept = openssl::base64::encode_block(&digest);
    let Ok(accept_val) = HeaderValue::from_str(&accept) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            handle_local_room_ws(TokioIo::new(upgraded), session).await;
        }
    });

    let mut headers = HeaderMap::new();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(
        header::HeaderName::from_static("sec-websocket-accept"),
        accept_val,
    );
    (StatusCode::SWITCHING_PROTOCOLS, headers).into_response()
}

async fn handle_local_room_ws<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    session: ActiveRoomSession,
) {
    let (mut reader, mut writer) = tokio::io::split(io);
    let mut rx = session.from_room_tx.subscribe();
    let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(8);
    let welcome_snapshot = serde_json::json!({
        "type": "room_welcome",
        "member_id": session.member_id.lock().unwrap().clone(),
        "role": session.my_role.lock().unwrap().clone(),
        "approved": session.approved.load(Ordering::Acquire),
        "room": session.last_room_json.lock().unwrap().clone(),
    })
    .to_string();

    let send_task = tokio::spawn(async move {
        let write_budget = Duration::from_millis(450);
        if write_ws_frame(&mut writer, 0x01, welcome_snapshot.as_bytes()).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                biased;
                maybe_pong = pong_rx.recv() => {
                    if let Some(p) = maybe_pong {
                        if !matches!(tokio::time::timeout(write_budget, write_ws_frame(&mut writer, 0x0A, &p)).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                }
                res = rx.recv() => match res {
                    Ok(RemoteWsMsg::Binary(b)) => {
                        if !matches!(tokio::time::timeout(write_budget, write_ws_frame(&mut writer, 0x02, &b)).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Ok(RemoteWsMsg::Text(t)) => {
                        if !matches!(tokio::time::timeout(write_budget, write_ws_frame(&mut writer, 0x01, t.as_bytes())).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    while let Ok(Some((opcode, payload))) = read_ws_frame(&mut reader).await {
        match opcode {
            0x08 => break,
            0x09 => {
                let _ = pong_tx.try_send(payload);
            }
            0x01 => {
                if let Ok(txt) = std::str::from_utf8(&payload) {
                    if session.to_room_tx.send(txt.to_string()).await.is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    send_task.abort();
}

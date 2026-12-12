pub mod rooms_accounts;

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use hyper_util::rt::TokioIo;
use lantern_net::relay::{
    now_unix_ms, verify_relay_reg_packet, RELAY_CHAN_AUDIO, RELAY_CHAN_CONTROL, RELAY_CHAN_VIDEO,
    RELAY_MAGIC, RELAY_REG_AUTH_LEN, RELAY_REG_LEGACY_LEN, RELAY_WRAP_HDR,
};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, RwLock};

const TTL_MS: u64 = 15 * 60 * 1000;
const MAX_FAILS_PER_CODE: u32 = 3;
const LOCKOUT_MS: u64 = 5 * 60 * 1000;
const RELAY_WINDOW_MAX_PKTS: u32 = 192; // Burst allowance for 1080p/1440p IDR + FEC
const RELAY_REFILL_PKTS_PER_WINDOW: u32 = 32; // Sustained ~3,200 pkt/s per session
const RELAY_WINDOW_MS: u64 = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostTicket {
    device_code: String,
    host_secret: String,
    device_name: String,
    http_port: u16,
    https_port: u16,
    candidates: Vec<SocketAddr>,
    vpn_ips: Vec<String>,
    pin_hash_hex: String,
    ttl_ms: u64,
    updated_at_ms: u64,
}

#[derive(Default)]
struct FailState {
    count: u32,
    locked_until_ms: u64,
}

#[derive(Default)]
pub struct RelayChannelGrant {
    auth_secret: Vec<u8>,
    expires_at_ms: u64,
}

pub type RelayGrantBook = Arc<RwLock<HashMap<[u8; 16], RelayChannelGrant>>>;

#[derive(Default)]
pub(crate) struct WanWsRoom {
    host: Option<(u64, mpsc::UnboundedSender<String>)>,
    client: Option<(u64, mpsc::UnboundedSender<String>)>,
    next_conn_id: u64,
}

#[derive(Default)]
pub(crate) struct CoordState {
    pub(crate) hosts: HashMap<String, HostTicket>,
    pub(crate) wan_ws: HashMap<String, WanWsRoom>,
    pub(crate) failures: HashMap<(String, IpAddr), FailState>,
    pub(crate) auth_failures: HashMap<String, FailState>,
    pub(crate) accounts: HashMap<String, rooms_accounts::AccountRecord>,
    pub(crate) rooms: HashMap<String, rooms_accounts::RoomRecord>,
    pub(crate) punch_boxes: HashMap<String, Vec<PunchOffer>>,
    pub(crate) relay_grants: Option<RelayGrantBook>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterReq {
    #[serde(default)]
    pub host_secret: Option<String>,
    pub device_code: Option<String>,
    pub device_name: String,
    pub http_port: u16,
    pub https_port: u16,
    pub candidates: Vec<SocketAddr>,
    pub vpn_ips: Vec<String>,
    pub access_pin: String,
    #[serde(default)]
    pub blind_mode: bool,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RegisterResp {
    pub device_code: String,
    #[serde(default)]
    pub host_secret: String,
    pub expires_in_secs: u64,
}

#[derive(Deserialize)]
pub struct PunchQuery {
    #[serde(default)]
    pub pin: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResolveReq {
    pub device_code: String,
    pub access_pin: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResolveResp {
    pub device_name: String,
    pub http_port: u16,
    pub https_port: u16,
    pub candidates: Vec<SocketAddr>,
    pub vpn_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PunchOffer {
    pub from_role: String,
    pub candidates: Vec<SocketAddr>,
    pub session_token_hex: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PunchPostReq {
    pub device_code: String,
    pub access_pin: String,
    pub from_role: String,
    pub candidates: Vec<SocketAddr>,
    pub session_token_hex: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn normalize_code(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).collect()
}

pub fn hash_pin(code: &str, pin: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"lantern-coord-v1:");
    h.update(code.as_bytes());
    h.update(b":");
    h.update(pin.as_bytes());
    hex::encode(h.finalize())
}

/// Derives the per-code Zero-Trust Relay HMAC auth secret matching the Coordinator's registered PIN hash.
pub fn derive_pin_auth_secret(code: &str, pin: &str) -> Vec<u8> {
    hash_pin(&normalize_code(code), pin).into_bytes()
}

fn random_9_digit_code(existing: &HashMap<String, HostTicket>) -> String {
    let mut rng = rand::thread_rng();
    loop {
        let code = format!("{:09}", rng.gen_range(100_000_000u32..=999_999_999u32));
        if !existing.contains_key(&code) {
            return code;
        }
    }
}

pub fn build_coord_router() -> Router {
    build_coord_router_inner(None)
}

/// Builds the Coordinator HTTP router + shared Zero-Trust Relay grant registry so
/// `/v1/punch` session tokens authorize authenticated `LNTRLY` relay sessions automatically.
pub fn build_coord_service() -> (Router, RelayGrantBook) {
    let grants = Arc::new(RwLock::new(HashMap::new()));
    let router = build_coord_router_inner(Some(Arc::clone(&grants)));
    (router, grants)
}

fn build_coord_router_inner(relay_grants: Option<RelayGrantBook>) -> Router {
    let state = Arc::new(RwLock::new(CoordState {
        relay_grants: relay_grants.clone(),
        ..Default::default()
    }));

    let cleanup_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            let now = now_ms();
            let cutoff = now.saturating_sub(TTL_MS);
            let mut guard = cleanup_state.write().await;
            guard.hosts.retain(|_, v| v.updated_at_ms >= cutoff);
            let alive_hosts: std::collections::HashSet<String> = guard.hosts.keys().cloned().collect();
            guard.wan_ws.retain(|k, _| alive_hosts.contains(k));
            guard.failures.retain(|_, v| v.locked_until_ms > now);
            guard.punch_boxes.retain(|_, list| {
                list.retain(|item| item.created_at_ms >= cutoff);
                !list.is_empty()
            });
            drop(guard);
            if let Some(ref gbook) = relay_grants {
                let mut gg = gbook.write().await;
                gg.retain(|_, g| g.expires_at_ms > now);
            }
        }
    });

    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/healthz", get(|| async { Json(serde_json::json!({ "ok": true, "service": "lantern-coord" })) }))
        .route("/v1/register", post(register))
        .route("/v1/resolve", post(resolve))
        .route("/v1/punch", post(post_punch))
        .route("/v1/punch/{code}", get(get_punch))
        .route("/v1/ws/{code}", get(wan_ws_upgrade))
        .route("/v1/auth/register", post(rooms_accounts::auth_register))
        .route("/v1/auth/login", post(rooms_accounts::auth_login))
        .route("/v1/account/me", get(rooms_accounts::account_me))
        .route("/v1/account/devices/upsert", post(rooms_accounts::account_devices_upsert))
        .route("/v1/account/devices/delete", post(rooms_accounts::account_devices_delete))
        .route("/v1/account/settings", post(rooms_accounts::account_settings_post))
        .route("/v1/rooms/create", post(rooms_accounts::room_create))
        .route("/v1/rooms/{code}", get(rooms_accounts::room_inspect))
        .route("/v1/rooms/{code}/settings", post(rooms_accounts::room_settings))
        .route("/v1/rooms/{code}/ws", get(rooms_accounts::room_ws_upgrade))
        .with_state(state)
}

async fn register(
    State(state): State<Arc<RwLock<CoordState>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<RegisterReq>,
) -> Result<Json<RegisterResp>, (StatusCode, String)> {
    let mut guard = state.write().await;
    let now = now_ms();
    let cutoff = now.saturating_sub(TTL_MS);
    let requested = req
        .device_code
        .as_deref()
        .map(normalize_code)
        .filter(|c| c.len() == 9);

    let (code, host_secret) = if let Some(req_code) = requested {
        if let Some(existing) = guard.hosts.get(&req_code) {
            if now.saturating_sub(existing.updated_at_ms) <= existing.ttl_ms {
                let secret_ok = req.host_secret.as_deref() == Some(existing.host_secret.as_str());
                let pin_ok = hash_pin(&req_code, &req.access_pin) == existing.pin_hash_hex;
                if !secret_ok && !pin_ok {
                    return Err((StatusCode::CONFLICT, "Device code already registered".into()));
                }
                (req_code, existing.host_secret.clone())
            } else {
                let mut sec = [0u8; 16];
                rand::thread_rng().fill_bytes(&mut sec);
                (req_code, hex::encode(sec))
            }
        } else {
            let mut sec = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut sec);
            (req_code, hex::encode(sec))
        }
    } else {
        if guard.hosts.len() >= 10_000 {
            guard.hosts.retain(|_, v| v.updated_at_ms >= cutoff);
            let alive_hosts: std::collections::HashSet<String> = guard.hosts.keys().cloned().collect();
            guard.wan_ws.retain(|k, _| alive_hosts.contains(k));
        }
        let mut sec = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut sec);
        (random_9_digit_code(&guard.hosts), hex::encode(sec))
    };

    let ttl_ms = req.ttl_secs.map(|s| s.clamp(60, 900) * 1000).unwrap_or(TTL_MS);
    let mut candidates = if req.blind_mode { Vec::new() } else { req.candidates };
    if !req.blind_mode && !peer.ip().is_loopback() && !candidates.iter().any(|c| c.ip() == peer.ip()) {
        candidates.push(SocketAddr::new(peer.ip(), req.http_port));
    }

    let ticket = HostTicket {
        device_code: code.clone(),
        host_secret: host_secret.clone(),
        device_name: req.device_name,
        http_port: req.http_port,
        https_port: req.https_port,
        candidates,
        vpn_ips: if req.blind_mode { Vec::new() } else { req.vpn_ips },
        pin_hash_hex: hash_pin(&code, &req.access_pin),
        ttl_ms,
        updated_at_ms: now,
    };
    guard.hosts.insert(code.clone(), ticket);

    Ok(Json(RegisterResp {
        device_code: code,
        host_secret,
        expires_in_secs: ttl_ms / 1000,
    }))
}

fn check_and_record_pin(
    guard: &mut CoordState,
    code: &str,
    peer_ip: IpAddr,
    pin: &str,
    now: u64,
) -> Result<HostTicket, (StatusCode, String)> {
    let key = (code.to_string(), peer_ip);
    if let Some(fail) = guard.failures.get(&key) {
        if fail.locked_until_ms > now {
            return Err((StatusCode::TOO_MANY_REQUESTS, "Too many failed attempts".into()));
        }
    }

    let expected_hash = hash_pin(code, pin);
    if let Some(ticket) = guard.hosts.get(code).cloned() {
        if ticket.pin_hash_hex == expected_hash {
            guard.failures.remove(&key);
            return Ok(ticket);
        }
    }

    let entry = guard.failures.entry(key).or_default();
    entry.count += 1;
    if entry.count >= MAX_FAILS_PER_CODE {
        entry.locked_until_ms = now + LOCKOUT_MS;
        entry.count = 0;
    }
    Err((StatusCode::UNAUTHORIZED, "Invalid device code or access PIN".into()))
}

async fn resolve(
    State(state): State<Arc<RwLock<CoordState>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<ResolveReq>,
) -> Result<Json<ResolveResp>, (StatusCode, String)> {
    let code = normalize_code(&req.device_code);
    let now = now_ms();
    let mut guard = state.write().await;
    let ticket = check_and_record_pin(&mut guard, &code, peer.ip(), &req.access_pin, now)?;
    Ok(Json(ResolveResp {
        device_name: ticket.device_name,
        http_port: ticket.http_port,
        https_port: ticket.https_port,
        candidates: ticket.candidates,
        vpn_ips: ticket.vpn_ips,
    }))
}

async fn post_punch(
    State(state): State<Arc<RwLock<CoordState>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(req): Json<PunchPostReq>,
) -> Result<StatusCode, (StatusCode, String)> {
    let code = normalize_code(&req.device_code);
    let now = now_ms();
    let mut guard = state.write().await;
    let ticket = check_and_record_pin(&mut guard, &code, peer.ip(), &req.access_pin, now)?;
    let box_list = guard.punch_boxes.entry(code).or_default();
    if box_list.len() >= 32 {
        box_list.remove(0);
    }
    box_list.push(PunchOffer {
        from_role: req.from_role,
        candidates: req.candidates,
        session_token_hex: req.session_token_hex.clone(),
        created_at_ms: now,
    });
    let grants = guard.relay_grants.clone();
    drop(guard);

    if let Some(gbook) = grants {
        if let Ok(tok_bytes) = hex::decode(req.session_token_hex.trim()) {
            if tok_bytes.len() == 16 {
                let mut base = [0u8; 16];
                base.copy_from_slice(&tok_bytes);
                let mut gg = gbook.write().await;
                let secret = ticket.pin_hash_hex.into_bytes();
                let exp = now.saturating_add(TTL_MS);
                for chan in [RELAY_CHAN_VIDEO, RELAY_CHAN_CONTROL, RELAY_CHAN_AUDIO] {
                    let ctok = lantern_net::relay::derive_relay_channel_token(&base, chan);
                    gg.insert(ctok, RelayChannelGrant { auth_secret: secret.clone(), expires_at_ms: exp });
                }
                gg.insert(base, RelayChannelGrant { auth_secret: secret, expires_at_ms: exp });
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn get_punch(
    State(state): State<Arc<RwLock<CoordState>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(code): Path<String>,
    Query(q): Query<PunchQuery>,
) -> Result<Json<Vec<PunchOffer>>, (StatusCode, String)> {
    let norm = normalize_code(&code);
    let pin = q.pin.as_deref().unwrap_or("");
    let now = now_ms();
    let mut guard = state.write().await;
    let _ticket = check_and_record_pin(&mut guard, &norm, peer.ip(), pin, now)?;
    Ok(Json(guard.punch_boxes.get(&norm).cloned().unwrap_or_default()))
}

#[derive(Deserialize)]
pub struct WanWsQuery {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub pin: Option<String>,
    #[serde(default)]
    pub blind: Option<String>,
}

async fn wan_ws_upgrade(
    State(state): State<Arc<RwLock<CoordState>>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(code): Path<String>,
    Query(q): Query<WanWsQuery>,
    req: Request,
) -> impl IntoResponse {
    let norm = normalize_code(&code);
    let Some(key_hdr) = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
    else {
        return (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key").into_response();
    };
    let Some(ws_resp) = rooms_accounts::build_ws_switching_response(key_hdr) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let is_host = q.role.as_deref() == Some("host");
    let (conn_id, rx) = {
        let mut guard = state.write().await;
        let now = now_ms();
        let Some(ticket) = guard.hosts.get(&norm).cloned() else {
            return (StatusCode::NOT_FOUND, "Device code not found").into_response();
        };
        if now.saturating_sub(ticket.updated_at_ms) > ticket.ttl_ms {
            return (StatusCode::NOT_FOUND, "Device code expired").into_response();
        }
        if is_host {
            if q.secret.as_deref() != Some(ticket.host_secret.as_str()) {
                return (StatusCode::UNAUTHORIZED, "Invalid host secret").into_response();
            }
        } else if q.blind.as_deref() != Some("1") {
            let pin = q.pin.as_deref().unwrap_or("");
            if let Err((st, msg)) = check_and_record_pin(&mut guard, &norm, peer.ip(), pin, now) {
                return (st, msg).into_response();
            }
        }
        let room = guard.wan_ws.entry(norm.clone()).or_default();
        room.next_conn_id = room.next_conn_id.wrapping_add(1).max(1);
        let conn_id = room.next_conn_id;
        let (tx, rx) = mpsc::unbounded_channel();
        if is_host {
            room.host = Some((conn_id, tx));
        } else {
            room.client = Some((conn_id, tx));
        }
        (conn_id, rx)
    };

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            handle_wan_ws_conn(TokioIo::new(upgraded), state, norm, is_host, conn_id, rx).await;
        }
    });

    ws_resp
}

async fn handle_wan_ws_conn<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
    io: S,
    state: Arc<RwLock<CoordState>>,
    code: String,
    is_host: bool,
    conn_id: u64,
    mut rx: mpsc::UnboundedReceiver<String>,
) {
    let (mut reader, mut writer) = tokio::io::split(io);
    let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(8);

    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                Some(p) = pong_rx.recv() => {
                    if rooms_accounts::write_ws_frame(&mut writer, 0x0A, &p).await.is_err() {
                        break;
                    }
                }
                msg = rx.recv() => match msg {
                    Some(txt) => {
                        if rooms_accounts::write_ws_frame(&mut writer, 0x01, txt.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let _ = rooms_accounts::write_ws_frame(&mut writer, 0x08, &[]).await;
                        break;
                    }
                }
            }
        }
    });

    while let Ok(Some((opcode, payload))) = rooms_accounts::read_ws_frame(&mut reader).await {
        match opcode {
            0x08 => break,
            0x09 => {
                let _ = pong_tx.try_send(payload);
            }
            0x02 => {} // Zero binary media ever traverses coordinator
            0x01 => {
                let Ok(txt) = std::str::from_utf8(&payload) else { continue; };
                let guard = state.read().await;
                if let Some(room) = guard.wan_ws.get(&code) {
                    let target = if is_host { &room.client } else { &room.host };
                    if let Some((_, tx)) = target {
                        let _ = tx.send(txt.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    send_task.abort();
    let mut guard = state.write().await;
    if let Some(room) = guard.wan_ws.get_mut(&code) {
        if is_host {
            if room.host.as_ref().map(|(id, _)| *id) == Some(conn_id) {
                room.host = None;
                if let Some((_, tx)) = &room.client {
                    let _ = tx.send(r#"{"type":"host_disconnected"}"#.to_string());
                }
            }
        } else if room.client.as_ref().map(|(id, _)| *id) == Some(conn_id) {
            room.client = None;
            if let Some((_, tx)) = &room.host {
                let _ = tx.send(r#"{"type":"client_disconnected"}"#.to_string());
            }
        }
        if room.host.is_none() && room.client.is_none() {
            guard.wan_ws.remove(&code);
        }
    }
}

#[derive(Default)]
struct RelayPair {
    host: Option<SocketAddr>,
    client: Option<SocketAddr>,
    last_seen_ms: u64,
    win_start_ms: u64,
    win_pkts: u32,
}

/// Encrypted-payload UDP relay fallback for double Symmetric NAT environments.
/// Unauthenticated mode supports unit/local dev; production Coordinator passes `grants` to require signed 47B registrations.
pub async fn run_udp_relay(sock: UdpSocket) {
    run_udp_relay_with_auth(sock, None, None).await
}

/// Zero-Trust authenticated UDP relay: enforces HMAC-signed 47B `LNTRLY` registrations against `static_secret` or `grants`,
/// expires idle sessions after 60s, and bounds per-session burst rate (`RELAY_WINDOW_MAX_PKTS`) against reflection/OOM.
pub async fn run_udp_relay_with_auth(
    sock: UdpSocket,
    grants: Option<RelayGrantBook>,
    static_secret: Option<Arc<Vec<u8>>>,
) {
    lantern_net::tune_udp_socket(&sock, 4 * 1024 * 1024, 4 * 1024 * 1024);
    let require_auth = grants.is_some() || static_secret.is_some();
    let mut pairs: HashMap<[u8; 16], RelayPair> = HashMap::new();
    let mut buf = [0u8; 4096];
    let mut pkt_ctr: u32 = 0;

    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf).await else {
            continue;
        };
        pkt_ctr = pkt_ctr.wrapping_add(1);
        let now = now_ms();
        if (pkt_ctr & 0xFF) == 0 && !pairs.is_empty() {
            let cutoff = now.saturating_sub(60_000);
            pairs.retain(|_, v| v.last_seen_ms >= cutoff);
        }
        if n < RELAY_WRAP_HDR || &buf[..6] != RELAY_MAGIC {
            continue;
        }
        let mut token = [0u8; 16];
        token.copy_from_slice(&buf[6..22]);

        let reg_role = if n == RELAY_REG_AUTH_LEN && (buf[22] == b'H' || buf[22] == b'C') {
            if let Some(ref gbook) = grants {
                let gg = gbook.read().await;
                let Some(grant) = gg.get(&token) else { continue; };
                if grant.expires_at_ms < now { continue; }
                verify_relay_reg_packet(&buf[..n], &grant.auth_secret, now_unix_ms()).map(|(_, r)| r)
            } else if let Some(ref sec) = static_secret {
                verify_relay_reg_packet(&buf[..n], sec, now_unix_ms()).map(|(_, r)| r)
            } else {
                Some(buf[22])
            }
        } else if !require_auth && n == RELAY_REG_LEGACY_LEN && (buf[22] == b'H' || buf[22] == b'C') {
            Some(buf[22])
        } else {
            None
        };

        if let Some(role) = reg_role {
            if pairs.len() >= 4096 && !pairs.contains_key(&token) {
                let cutoff = now.saturating_sub(60_000);
                pairs.retain(|_, v| v.last_seen_ms >= cutoff);
                if pairs.len() >= 4096 {
                    continue;
                }
            }
            let entry = pairs.entry(token).or_default();
            entry.last_seen_ms = now;
            if role == b'H' {
                entry.host = Some(from);
            } else {
                entry.client = Some(from);
            }
            let _ = sock.send_to(b"LNTRLYOK", from).await;
            continue;
        }

        if require_auth && (n == RELAY_REG_AUTH_LEN || n == RELAY_REG_LEGACY_LEN) {
            continue;
        }

        if let Some(entry) = pairs.get_mut(&token) {
            entry.last_seen_ms = now;
            if entry.win_start_ms == 0 {
                entry.win_start_ms = now;
                entry.win_pkts = RELAY_WINDOW_MAX_PKTS;
            } else {
                let elapsed_wins = now.saturating_sub(entry.win_start_ms) / RELAY_WINDOW_MS;
                if elapsed_wins > 0 {
                    entry.win_start_ms = entry.win_start_ms.saturating_add(elapsed_wins * RELAY_WINDOW_MS);
                    let refill = (elapsed_wins.min(16) as u32).saturating_mul(RELAY_REFILL_PKTS_PER_WINDOW);
                    entry.win_pkts = entry.win_pkts.saturating_add(refill).min(RELAY_WINDOW_MAX_PKTS);
                }
            }
            if entry.win_pkts == 0 {
                continue; // Token-bucket guard against sustained reflection/amplification flood
            }
            entry.win_pkts -= 1;

            let dst = if entry.host == Some(from) {
                entry.client
            } else if entry.client == Some(from) {
                entry.host
            } else {
                None
            };
            if let Some(target) = dst {
                let _ = sock.send_to(&buf[22..n], target).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn udp_relay_forwards_between_registered_peers() {
        let srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = srv.local_addr().unwrap();
        let task = tokio::spawn(run_udp_relay(srv));

        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let token = [0x42u8; 16];

        let mut reg_h = Vec::from(&RELAY_MAGIC[..]);
        reg_h.extend_from_slice(&token);
        reg_h.push(b'H');
        host.send_to(&reg_h, srv_addr).await.unwrap();

        let mut reg_c = Vec::from(&RELAY_MAGIC[..]);
        reg_c.extend_from_slice(&token);
        reg_c.push(b'C');
        client.send_to(&reg_c, srv_addr).await.unwrap();

        let mut ack = [0u8; 16];
        let (hn, _) = host.recv_from(&mut ack).await.unwrap();
        assert_eq!(&ack[..hn], b"LNTRLYOK");
        let (cn, _) = client.recv_from(&mut ack).await.unwrap();
        assert_eq!(&ack[..cn], b"LNTRLYOK");

        let mut pkt = Vec::from(&RELAY_MAGIC[..]);
        pkt.extend_from_slice(&token);
        pkt.extend_from_slice(b"enc-video-frame");
        host.send_to(&pkt, srv_addr).await.unwrap();

        let mut out = [0u8; 64];
        let (n, _) = client.recv_from(&mut out).await.unwrap();
        assert_eq!(&out[..n], b"enc-video-frame");
        task.abort();
    }

    #[tokio::test]
    async fn authenticated_relay_rejects_forged_token_and_forwards_valid_media() {
        let srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = srv.local_addr().unwrap();
        let secret = Arc::new(b"zero-trust-relay-key".to_vec());
        let task = tokio::spawn(run_udp_relay_with_auth(srv, None, Some(Arc::clone(&secret))));

        let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let token = [0x99u8; 16];

        // Unsigned legacy 23-byte registration MUST be ignored in authenticated mode.
        let mut legacy = Vec::from(&RELAY_MAGIC[..]);
        legacy.extend_from_slice(&token);
        legacy.push(b'H');
        attacker.send_to(&legacy, srv_addr).await.unwrap();
        let mut tmp = [0u8; 32];
        assert!(
            tokio::time::timeout(Duration::from_millis(60), attacker.recv_from(&mut tmp))
                .await
                .is_err()
        );

        let now = now_unix_ms();
        let reg_h = lantern_net::relay::build_relay_reg_packet(&token, b'H', &secret, now);
        let reg_c = lantern_net::relay::build_relay_reg_packet(&token, b'C', &secret, now);
        host.send_to(&reg_h, srv_addr).await.unwrap();
        client.send_to(&reg_c, srv_addr).await.unwrap();

        let (hn, _) = host.recv_from(&mut tmp).await.unwrap();
        assert_eq!(&tmp[..hn], b"LNTRLYOK");
        let (cn, _) = client.recv_from(&mut tmp).await.unwrap();
        assert_eq!(&tmp[..cn], b"LNTRLYOK");

        let mut pkt = Vec::from(&RELAY_MAGIC[..]);
        pkt.extend_from_slice(&token);
        pkt.extend_from_slice(b"auth-hevc-idr");
        host.send_to(&pkt, srv_addr).await.unwrap();

        let (rn, _) = client.recv_from(&mut tmp).await.unwrap();
        assert_eq!(&tmp[..rn], b"auth-hevc-idr");
        task.abort();
    }

    async fn ws_connect_for_test(
        addr: SocketAddr,
        path_and_query: &str,
    ) -> std::io::Result<(String, tokio::net::TcpStream)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut sock = tokio::net::TcpStream::connect(addr).await?;
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(req.as_bytes()).await?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while head.len() < 4096 {
            let n = sock.read(&mut byte).await?;
            if n == 0 {
                break;
            }
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let status_line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
        Ok((status_line, sock))
    }

    async fn write_masked_text_ws(sock: &mut tokio::net::TcpStream, msg: &str) {
        use tokio::io::AsyncWriteExt;
        let payload = msg.as_bytes();
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x81u8];
        frame.push(0x80 | (payload.len() as u8));
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        sock.write_all(&frame).await.unwrap();
    }

    #[tokio::test]
    async fn wan_ws_relays_text_for_host_and_blind_client() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (app, _grants) = build_coord_service();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        // Register a 9-digit host code
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = r#"{"device_code":"999111222","device_name":"TestPC","http_port":47989,"https_port":47984,"candidates":[],"vpn_ips":[],"access_pin":"123456","blind_mode":true}"#;
        let req = format!(
            "POST /v1/register HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).await.unwrap();
        let json_part = raw.split("\r\n\r\n").nth(1).unwrap();
        let reg: RegisterResp = serde_json::from_str(json_part).unwrap();

        // Missing code -> 404; bad secret -> 401
        let (st_404, _) = ws_connect_for_test(addr, "/v1/ws/000000000?role=client&blind=1")
            .await
            .unwrap();
        assert!(st_404.contains("404"), "expected 404 got {st_404}");
        let (st_401, _) = ws_connect_for_test(addr, "/v1/ws/999111222?role=host&secret=wrong")
            .await
            .unwrap();
        assert!(st_401.contains("401"), "expected 401 got {st_401}");

        // Valid host + blind client exchange text frame
        let (st_h, mut ws_host) = ws_connect_for_test(
            addr,
            &format!("/v1/ws/999111222?role=host&secret={}", reg.host_secret),
        )
        .await
        .unwrap();
        assert!(st_h.contains("101"), "host expected 101 got {st_h}");

        let (st_c, mut ws_client) =
            ws_connect_for_test(addr, "/v1/ws/999111222?role=client&blind=1")
                .await
                .unwrap();
        assert!(st_c.contains("101"), "client expected 101 got {st_c}");

        write_masked_text_ws(&mut ws_client, r#"{"type":"zk_hello"}"#).await;
        let frame = rooms_accounts::read_ws_frame(&mut ws_host)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.0, 0x01);
        assert_eq!(std::str::from_utf8(&frame.1).unwrap(), r#"{"type":"zk_hello"}"#);

        write_masked_text_ws(&mut ws_host, r#"{"type":"zk_challenge"}"#).await;
        let frame2 = rooms_accounts::read_ws_frame(&mut ws_client)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame2.0, 0x01);
        assert_eq!(std::str::from_utf8(&frame2.1).unwrap(), r#"{"type":"zk_challenge"}"#);

        srv.abort();
    }
}

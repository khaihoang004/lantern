use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use hyper_util::rt::TokioIo;
use openssl::hash::MessageDigest;
use openssl::pkcs5::pbkdf2_hmac;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, RwLock};

use crate::{now_ms, CoordState, LOCKOUT_MS, MAX_FAILS_PER_CODE, TTL_MS};

const ROOM_TTL_MS: u64 = 6 * 60 * 60 * 1000;
const ACCOUNT_TOKEN_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const PBKDF2_ITERS: usize = 100_000;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedDeviceRecord {
    pub device_id: String,
    pub name: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub lan_ips: Vec<String>,
    #[serde(default)]
    pub tailscale_ip: Option<String>,
    #[serde(default)]
    pub tailscale_dns: Option<String>,
    #[serde(default)]
    pub active_code: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: String,
    #[serde(default = "default_room_mode_str")]
    pub preferred_mode: String,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default = "default_source_cloud")]
    pub source: String,
}

fn default_room_mode_str() -> String {
    "remote_control".to_string()
}

fn default_source_cloud() -> String {
    "cloud".to_string()
}

fn default_true() -> bool {
    true
}

fn default_preset() -> String {
    "auto".to_string()
}

fn default_theme() -> String {
    "dark".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentRoomRecord {
    pub room_code: String,
    pub title: String,
    pub room_mode: String,
    pub last_joined_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSettingsRecord {
    #[serde(default = "default_true")]
    pub auto_tune: bool,
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default = "default_room_mode_str")]
    pub default_room_mode: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_true")]
    pub prefer_tailscale: bool,
    #[serde(default)]
    pub tailnet_name: String,
    #[serde(default)]
    pub recent_rooms: Vec<RecentRoomRecord>,
}

impl Default for AccountSettingsRecord {
    fn default() -> Self {
        Self {
            auto_tune: true,
            preset: default_preset(),
            default_room_mode: default_room_mode_str(),
            theme: default_theme(),
            prefer_tailscale: true,
            tailnet_name: String::new(),
            recent_rooms: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct AccountRecord {
    pub username: String,
    pub display_name: String,
    pub salt_hex: String,
    pub pass_hash_hex: String,
    pub token_secret: [u8; 32],
    pub created_at_ms: u64,
    pub devices: Vec<SavedDeviceRecord>,
    pub settings: AccountSettingsRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicRoomMember {
    pub id: String,
    pub name: String,
    pub account: Option<String>,
    pub role: String,
    pub approved: bool,
    pub joined_at_ms: u64,
    pub mic_on: bool,
    pub cam_on: bool,
    pub hand_raised: bool,
    pub noise_filter: bool,
    pub muted_by_host: bool,
}

#[derive(Clone)]
pub enum RoomWsMsg {
    Text(String),
    Close(u16, String),
}

pub struct RoomConnEntry {
    pub member: PublicRoomMember,
    pub tx: mpsc::Sender<RoomWsMsg>,
}

pub struct RoomRecord {
    pub room_code: String,
    pub title: String,
    pub room_mode: String,
    pub host_name: String,
    pub requires_pin: bool,
    pub pin_hash_hex: String,
    pub owner_secret: String,
    pub owner_account: Option<String>,
    pub waiting_room: bool,
    pub allow_anyone_share: bool,
    pub locked: bool,
    pub active_presenter_id: Option<String>,
    pub remote_assist_member_id: Option<String>,
    pub spotlight_member_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub members: HashMap<String, RoomConnEntry>,
}

#[derive(Deserialize)]
pub struct AuthRegisterReq {
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct AuthLoginReq {
    pub username: String,
    pub password: String,
}

#[derive(Deserialize)]
pub struct DeviceDeleteReq {
    pub device_id: String,
}

#[derive(Deserialize)]
pub struct RoomCreateReq {
    #[serde(default)]
    pub room_code: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub room_mode: Option<String>,
    #[serde(default)]
    pub host_name: Option<String>,
    #[serde(default)]
    pub access_pin: Option<String>,
    #[serde(default)]
    pub waiting_room: Option<bool>,
    #[serde(default)]
    pub allow_anyone_share: Option<bool>,
    #[serde(default)]
    pub locked: Option<bool>,
    #[serde(default)]
    pub owner_account: Option<String>,
    #[serde(default)]
    pub owner_secret: Option<String>,
}

#[derive(Deserialize)]
pub struct RoomSettingsReq {
    pub owner_secret: String,
    pub locked: Option<bool>,
    pub waiting_room: Option<bool>,
    pub allow_anyone_share: Option<bool>,
    pub room_mode: Option<String>,
    pub title: Option<String>,
}

#[derive(Deserialize)]
pub struct RoomWsQuery {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub pin: Option<String>,
    #[serde(default)]
    pub owner_secret: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": msg.into() })))
}

fn normalize_username(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn valid_username(u: &str) -> bool {
    (3..=32).contains(&u.len())
        && u.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn random_hex(len_bytes: usize) -> String {
    let mut buf = vec![0u8; len_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

fn ct_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn pbkdf2_sha256_hex(password: &str, salt_hex: &str) -> String {
    let salt = hex::decode(salt_hex).unwrap_or_default();
    let mut out = [0u8; 32];
    let _ = pbkdf2_hmac(password.as_bytes(), &salt, PBKDF2_ITERS, MessageDigest::sha256(), &mut out);
    hex::encode(out)
}

fn hmac_sha256_hex(secret: &[u8], payload: &str) -> String {
    let pkey = PKey::hmac(secret).expect("hmac key");
    let mut signer = Signer::new(MessageDigest::sha256(), &pkey).expect("hmac signer");
    signer.update(payload.as_bytes()).expect("hmac update");
    hex::encode(signer.sign_to_vec().expect("hmac sign"))
}

fn sha256_hex(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    hex::encode(h.finalize())
}

fn issue_token(acct: &AccountRecord) -> (String, u64) {
    let expires_at_ms = now_ms().saturating_add(ACCOUNT_TOKEN_TTL_MS);
    let payload = format!("{}.{expires_at_ms}", acct.username);
    let sig = hmac_sha256_hex(&acct.token_secret, &payload);
    (format!("{payload}.{sig}"), expires_at_ms)
}

fn public_account_json(acct: &AccountRecord) -> serde_json::Value {
    serde_json::json!({
        "profile": {
            "username": acct.username,
            "display_name": acct.display_name,
            "created_at_ms": acct.created_at_ms,
        },
        "devices": acct.devices,
        "recent_rooms": acct.settings.recent_rooms,
        "settings": acct.settings,
    })
}

fn parse_bearer_username(headers: &HeaderMap) -> Option<(String, u64, String)> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let tok = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))?
        .trim();
    let (rest, sig_hex) = tok.rsplit_once('.')?;
    let (user_raw, exp_raw) = rest.rsplit_once('.')?;
    let username = normalize_username(user_raw);
    if !valid_username(&username) {
        return None;
    }
    let expires_ms = exp_raw.parse::<u64>().ok()?;
    Some((username, expires_ms, sig_hex.to_string()))
}

fn authenticate_bearer(guard: &CoordState, headers: &HeaderMap) -> Option<String> {
    let (username, expires_ms, sig_hex) = parse_bearer_username(headers)?;
    if now_ms() > expires_ms {
        return None;
    }
    let acct = guard.accounts.get(&username)?;
    let expected = hmac_sha256_hex(&acct.token_secret, &format!("{username}.{expires_ms}"));
    if ct_eq(&expected, &sig_hex) {
        Some(username)
    } else {
        None
    }
}

pub(crate) async fn auth_register(
    State(state): State<Arc<RwLock<CoordState>>>,
    Json(req): Json<AuthRegisterReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let username = normalize_username(&req.username);
    if !valid_username(&username) {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "Username must be 3-32 chars (a-z, 0-9, ., _, -)",
        ));
    }
    if req.password.len() < 6 {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "Password must be at least 6 characters",
        ));
    }
    let display_name = {
        let trimmed = req.display_name.trim();
        if trimmed.is_empty() {
            username.clone()
        } else {
            trimmed.chars().take(48).collect()
        }
    };
    {
        let guard = state.read().await;
        if guard.accounts.contains_key(&username) {
            return Err(json_err(StatusCode::CONFLICT, "Account already exists"));
        }
    }
    let salt_hex = random_hex(16);
    let pw_owned = req.password.clone();
    let salt_owned = salt_hex.clone();
    let pass_hash_hex = tokio::task::spawn_blocking(move || pbkdf2_sha256_hex(&pw_owned, &salt_owned))
        .await
        .map_err(|_| json_err(StatusCode::INTERNAL_SERVER_ERROR, "Auth hashing failed"))?;
    let mut guard = state.write().await;
    if guard.accounts.contains_key(&username) {
        return Err(json_err(StatusCode::CONFLICT, "Account already exists"));
    }
    let mut token_secret = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut token_secret);
    let acct = AccountRecord {
        username: username.clone(),
        display_name,
        salt_hex,
        pass_hash_hex,
        token_secret,
        created_at_ms: now_ms(),
        devices: Vec::new(),
        settings: AccountSettingsRecord::default(),
    };
    let (token, expires_at_ms) = issue_token(&acct);
    let mut out = public_account_json(&acct);
    guard.accounts.insert(username, acct);
    out["token"] = serde_json::json!(token);
    out["expires_at_ms"] = serde_json::json!(expires_at_ms);
    Ok(Json(out))
}

pub(crate) async fn auth_login(
    State(state): State<Arc<RwLock<CoordState>>>,
    Json(req): Json<AuthLoginReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let username = normalize_username(&req.username);
    let now = now_ms();
    let acct_opt = {
        let guard = state.read().await;
        if let Some(f) = guard.auth_failures.get(&username) {
            if f.locked_until_ms > now {
                return Err(json_err(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many failed login attempts; temporarily locked",
                ));
            }
        }
        guard.accounts.get(&username).cloned()
    };
    if let Some(acct) = acct_opt {
        let pw_owned = req.password.clone();
        let salt_owned = acct.salt_hex.clone();
        let attempt = tokio::task::spawn_blocking(move || pbkdf2_sha256_hex(&pw_owned, &salt_owned))
            .await
            .map_err(|_| json_err(StatusCode::INTERNAL_SERVER_ERROR, "Auth hashing failed"))?;
        if ct_eq(&attempt, &acct.pass_hash_hex) {
            let mut guard = state.write().await;
            guard.auth_failures.remove(&username);
            let (token, expires_at_ms) = issue_token(&acct);
            let mut out = public_account_json(&acct);
            out["token"] = serde_json::json!(token);
            out["expires_at_ms"] = serde_json::json!(expires_at_ms);
            return Ok(Json(out));
        }
    }
    let mut guard = state.write().await;
    let fail = guard.auth_failures.entry(username).or_default();
    fail.count += 1;
    if fail.count >= MAX_FAILS_PER_CODE {
        fail.locked_until_ms = now + LOCKOUT_MS;
        fail.count = 0;
    }
    Err(json_err(StatusCode::UNAUTHORIZED, "Invalid username or password"))
}

pub(crate) async fn account_me(
    State(state): State<Arc<RwLock<CoordState>>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let guard = state.read().await;
    let username = authenticate_bearer(&guard, &headers)
        .ok_or_else(|| json_err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let acct = guard.accounts.get(&username).unwrap();
    Ok(Json(public_account_json(acct)))
}

pub(crate) async fn account_devices_upsert(
    State(state): State<Arc<RwLock<CoordState>>>,
    headers: HeaderMap,
    Json(mut dev): Json<SavedDeviceRecord>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if dev.device_id.trim().is_empty() {
        return Err(json_err(StatusCode::BAD_REQUEST, "device_id required"));
    }
    dev.device_id = dev.device_id.trim().chars().take(64).collect();
    if dev.last_seen_ms == 0 {
        dev.last_seen_ms = now_ms();
    }
    let mut guard = state.write().await;
    let username = authenticate_bearer(&guard, &headers)
        .ok_or_else(|| json_err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let acct = guard.accounts.get_mut(&username).unwrap();
    if let Some(pos) = acct.devices.iter().position(|d| d.device_id == dev.device_id) {
        acct.devices[pos] = dev;
    } else {
        acct.devices.insert(0, dev);
    }
    acct.devices.truncate(64);
    Ok(Json(serde_json::json!({ "ok": true, "devices": acct.devices })))
}

pub(crate) async fn account_devices_delete(
    State(state): State<Arc<RwLock<CoordState>>>,
    headers: HeaderMap,
    Json(req): Json<DeviceDeleteReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut guard = state.write().await;
    let username = authenticate_bearer(&guard, &headers)
        .ok_or_else(|| json_err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let acct = guard.accounts.get_mut(&username).unwrap();
    let target = req.device_id.trim();
    acct.devices.retain(|d| d.device_id != target);
    Ok(Json(serde_json::json!({ "ok": true, "devices": acct.devices })))
}

pub(crate) async fn account_settings_post(
    State(state): State<Arc<RwLock<CoordState>>>,
    headers: HeaderMap,
    Json(mut settings): Json<AccountSettingsRecord>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut guard = state.write().await;
    let username = authenticate_bearer(&guard, &headers)
        .ok_or_else(|| json_err(StatusCode::UNAUTHORIZED, "Unauthorized"))?;
    let acct = guard.accounts.get_mut(&username).unwrap();
    if settings.recent_rooms.is_empty() && !acct.settings.recent_rooms.is_empty() {
        settings.recent_rooms = acct.settings.recent_rooms.clone();
    }
    settings.recent_rooms.truncate(20);
    acct.settings = settings;
    Ok(Json(serde_json::json!({ "ok": true, "settings": acct.settings })))
}

fn room_state_json(room: &RoomRecord) -> serde_json::Value {
    let members: Vec<PublicRoomMember> = room.members.values().map(|e| e.member.clone()).collect();
    let active_presenter_name = room
        .active_presenter_id
        .as_ref()
        .and_then(|id| room.members.get(id))
        .map(|e| e.member.name.clone());
    let participant_count = members.iter().filter(|m| m.approved).count();
    serde_json::json!({
        "type": "room_state",
        "room_code": room.room_code,
        "title": room.title,
        "room_mode": room.room_mode,
        "requires_pin": room.requires_pin,
        "waiting_room": room.waiting_room,
        "locked": room.locked,
        "allow_anyone_share": room.allow_anyone_share,
        "active_presenter_id": room.active_presenter_id,
        "active_presenter_name": active_presenter_name,
        "remote_assist_member_id": room.remote_assist_member_id,
        "spotlight_member_id": room.spotlight_member_id,
        "participant_count": participant_count,
        "members": members,
    })
}

fn broadcast_room_state(room: &RoomRecord) {
    let state_txt = room_state_json(room).to_string();
    for entry in room.members.values() {
        if entry.member.approved || entry.member.role == "owner" {
            let _ = entry.tx.try_send(RoomWsMsg::Text(state_txt.clone()));
        } else {
            let wait_txt = serde_json::json!({
                "type": "room_waiting",
                "room_code": room.room_code,
                "title": room.title,
                "room_mode": room.room_mode,
                "member_id": entry.member.id,
            })
            .to_string();
            let _ = entry.tx.try_send(RoomWsMsg::Text(wait_txt));
        }
    }
}

fn broadcast_room_text(room: &RoomRecord, payload: &str) {
    for entry in room.members.values() {
        if entry.member.approved {
            let _ = entry.tx.try_send(RoomWsMsg::Text(payload.to_string()));
        }
    }
}

pub(crate) async fn room_create(
    State(state): State<Arc<RwLock<CoordState>>>,
    Json(req): Json<RoomCreateReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let now = now_ms();
    let cutoff = now.saturating_sub(ROOM_TTL_MS);
    let mut guard = state.write().await;
    let requested = req
        .room_code
        .as_deref()
        .map(|s| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>())
        .filter(|s| s.len() == 9);
    let code = if let Some(c) = requested {
        if let Some(existing) = guard.rooms.get(&c) {
            if existing.updated_at_ms >= cutoff
                && req.owner_secret.as_deref() != Some(existing.owner_secret.as_str())
            {
                return Err(json_err(StatusCode::CONFLICT, "Room code already in use"));
            }
        }
        c
    } else {
        let mut rng = rand::thread_rng();
        loop {
            let candidate = format!("{:09}", rng.gen_range(100_000_000u32..=999_999_999u32));
            if !guard.rooms.contains_key(&candidate) && !guard.hosts.contains_key(&candidate) {
                break candidate;
            }
        }
    };

    let room_mode = match req.room_mode.as_deref() {
        Some("remote_control") => "remote_control".to_string(),
        Some("present") => "present".to_string(),
        _ => "meeting".to_string(),
    };
    let default_title = match room_mode.as_str() {
        "present" => "Trình chiếu màn hình",
        "remote_control" => "Hỗ trợ từ xa",
        _ => "Phòng họp Lantern",
    };
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_title)
        .chars()
        .take(64)
        .collect();
    let pin = req.access_pin.unwrap_or_default().trim().to_string();
    let owner_secret = random_hex(16);
    let allow_anyone_share = req
        .allow_anyone_share
        .unwrap_or_else(|| room_mode == "meeting");
    let room = RoomRecord {
        room_code: code.clone(),
        title,
        room_mode,
        host_name: req
            .host_name
            .unwrap_or_else(|| "Lantern Host".to_string())
            .chars()
            .take(48)
            .collect(),
        requires_pin: !pin.is_empty(),
        pin_hash_hex: if pin.is_empty() {
            String::new()
        } else {
            sha256_hex(&format!("room:{code}:{pin}"))
        },
        owner_secret: owner_secret.clone(),
        owner_account: req
            .owner_account
            .map(|a| normalize_username(&a))
            .filter(|a| !a.is_empty()),
        waiting_room: req.waiting_room.unwrap_or(false),
        allow_anyone_share,
        locked: req.locked.unwrap_or(false),
        active_presenter_id: None,
        remote_assist_member_id: None,
        spotlight_member_id: None,
        created_at_ms: now,
        updated_at_ms: now,
        members: HashMap::new(),
    };
    let room_json = room_state_json(&room);
    guard.rooms.insert(code.clone(), room);
    Ok(Json(serde_json::json!({
        "room_code": code,
        "owner_secret": owner_secret,
        "room": room_json,
    })))
}

pub(crate) async fn room_inspect(
    State(state): State<Arc<RwLock<CoordState>>>,
    Path(code): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let norm: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    let now = now_ms();
    let guard = state.read().await;
    if let Some(room) = guard.rooms.get(&norm) {
        if now.saturating_sub(room.updated_at_ms) <= ROOM_TTL_MS {
            let mut v = room_state_json(room);
            if room.requires_pin {
                v["members"] = serde_json::json!([]);
            }
            v["kind"] = serde_json::json!("room");
            return Ok(Json(v));
        }
    }
    if let Some(ticket) = guard.hosts.get(&norm) {
        if now.saturating_sub(ticket.updated_at_ms) <= TTL_MS {
            return Ok(Json(serde_json::json!({
                "kind": "host",
                "room_code": ticket.device_code,
                "title": ticket.device_name,
                "room_mode": "remote_control",
                "requires_pin": true,
                "waiting_room": false,
                "locked": false,
                "allow_anyone_share": false,
                "participant_count": 1,
            })));
        }
    }
    Err(json_err(
        StatusCode::NOT_FOUND,
        "Room or host code not found or expired",
    ))
}

pub(crate) async fn room_settings(
    State(state): State<Arc<RwLock<CoordState>>>,
    Path(code): Path<String>,
    Json(req): Json<RoomSettingsReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let norm: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut guard = state.write().await;
    let room = guard
        .rooms
        .get_mut(&norm)
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "Room not found"))?;
    if !ct_eq(&req.owner_secret, &room.owner_secret) {
        return Err(json_err(StatusCode::FORBIDDEN, "Invalid owner_secret"));
    }
    if let Some(v) = req.locked {
        room.locked = v;
    }
    if let Some(v) = req.waiting_room {
        room.waiting_room = v;
    }
    if let Some(v) = req.allow_anyone_share {
        room.allow_anyone_share = v;
    }
    if let Some(ref mode) = req.room_mode {
        if matches!(mode.as_str(), "remote_control" | "present" | "meeting") {
            room.room_mode = mode.clone();
            if room.room_mode != "remote_control" {
                room.remote_assist_member_id = None;
            }
        }
    }
    if let Some(ref t) = req.title {
        if !t.trim().is_empty() {
            room.title = t.trim().chars().take(64).collect();
        }
    }
    room.updated_at_ms = now_ms();
    broadcast_room_state(room);
    Ok(Json(serde_json::json!({ "ok": true, "room": room_state_json(room) })))
}

pub(crate) fn build_ws_switching_response(key_hdr: &str) -> Option<axum::response::Response> {
    let digest = openssl::sha::sha1(format!("{key_hdr}{WS_GUID}").as_bytes());
    let accept = openssl::base64::encode_block(&digest);
    let accept_val = HeaderValue::from_str(&accept).ok()?;
    let mut headers = HeaderMap::new();
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(
        header::HeaderName::from_static("sec-websocket-accept"),
        accept_val,
    );
    Some((StatusCode::SWITCHING_PROTOCOLS, headers).into_response())
}

pub(crate) async fn write_ws_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut hdr = [0u8; 10];
    hdr[0] = 0x80 | opcode;
    let hdr_len = if payload.len() <= 125 {
        hdr[1] = payload.len() as u8;
        2
    } else if payload.len() <= 65535 {
        hdr[1] = 126;
        hdr[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        4
    } else {
        hdr[1] = 127;
        hdr[2..10].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        10
    };
    let mut frame = Vec::with_capacity(hdr_len + payload.len());
    frame.extend_from_slice(&hdr[..hdr_len]);
    frame.extend_from_slice(payload);
    w.write_all(&frame).await?;
    Ok(())
}

pub(crate) async fn read_ws_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut b = [0u8; 2];
    if r.read_exact(&mut b).await.is_err() {
        return Ok(None);
    }
    let opcode = b[0] & 0x0F;
    let masked = (b[1] & 0x80) != 0;
    let len7 = b[1] & 0x7F;
    let len: usize = if len7 <= 125 {
        len7 as usize
    } else if len7 == 126 {
        let mut ext = [0u8; 2];
        r.read_exact(&mut ext).await?;
        u16::from_be_bytes(ext) as usize
    } else {
        let mut ext = [0u8; 8];
        r.read_exact(&mut ext).await?;
        u64::from_be_bytes(ext) as usize
    };
    if len > 4 * 1024 * 1024 {
        return Ok(None);
    }
    let mut mask = [0u8; 4];
    if masked {
        r.read_exact(&mut mask).await?;
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Ok(Some((opcode, payload)))
}

pub(crate) async fn room_ws_upgrade(
    State(state): State<Arc<RwLock<CoordState>>>,
    Path(code): Path<String>,
    Query(q): Query<RoomWsQuery>,
    req: Request,
) -> impl IntoResponse {
    let norm: String = code.chars().filter(|c| c.is_ascii_digit()).collect();
    let Some(key_hdr) = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
    else {
        return (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key").into_response();
    };
    let Some(ws_resp) = build_ws_switching_response(key_hdr) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };

    let (member_id, welcome_txt, state_txt, rx) = {
        let mut guard = state.write().await;
        let now = now_ms();
        let Some(room) = guard.rooms.get_mut(&norm) else {
            return (StatusCode::NOT_FOUND, "Room not found").into_response();
        };
        if now.saturating_sub(room.updated_at_ms) > ROOM_TTL_MS {
            return (StatusCode::NOT_FOUND, "Room expired").into_response();
        }
        let is_owner = q
            .owner_secret
            .as_deref()
            .map(|s| !s.is_empty() && ct_eq(s, &room.owner_secret))
            .unwrap_or(false);
        if !is_owner && room.locked {
            return (StatusCode::LOCKED, "Room is locked").into_response();
        }
        if !is_owner && room.requires_pin {
            let attempt = sha256_hex(&format!("room:{}:{}", room.room_code, q.pin.as_deref().unwrap_or("")));
            if !ct_eq(&attempt, &room.pin_hash_hex) {
                return (StatusCode::UNAUTHORIZED, "Invalid room PIN").into_response();
            }
        }
        let member_id = random_hex(6);
        let name = q
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(if is_owner { &room.host_name } else { "Khách" })
            .chars()
            .take(48)
            .collect::<String>();
        let account = q
            .account
            .as_deref()
            .map(normalize_username)
            .filter(|s| !s.is_empty());
        let role = if is_owner { "owner" } else { "viewer" }.to_string();
        let approved = is_owner || !room.waiting_room;
        let member = PublicRoomMember {
            id: member_id.clone(),
            name,
            account,
            role: role.clone(),
            approved,
            joined_at_ms: now,
            mic_on: false,
            cam_on: false,
            hand_raised: false,
            noise_filter: false,
            muted_by_host: false,
        };
        let (tx, rx) = mpsc::channel(256);
        room.members.insert(member_id.clone(), RoomConnEntry { member, tx });
        room.updated_at_ms = now;
        let room_snapshot = room_state_json(room);
        let welcome = serde_json::json!({
            "type": "room_welcome",
            "member_id": member_id,
            "role": role,
            "approved": approved,
            "room": room_snapshot,
        })
        .to_string();
        broadcast_room_state(room);
        (member_id, welcome, room_snapshot.to_string(), rx)
    };

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            handle_room_ws_conn(TokioIo::new(upgraded), state, norm, member_id, welcome_txt, state_txt, rx).await;
        }
    });

    ws_resp
}

async fn handle_room_ws_conn<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    state: Arc<RwLock<CoordState>>,
    room_code: String,
    member_id: String,
    welcome_txt: String,
    _state_txt: String,
    mut rx: mpsc::Receiver<RoomWsMsg>,
) {
    let (mut reader, mut writer) = tokio::io::split(io);
    let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(8);

    let send_task = tokio::spawn(async move {
        if write_ws_frame(&mut writer, 0x01, welcome_txt.as_bytes()).await.is_err() {
            return;
        }
        loop {
            tokio::select! {
                biased;
                Some(p) = pong_rx.recv() => {
                    if write_ws_frame(&mut writer, 0x0A, &p).await.is_err() {
                        break;
                    }
                }
                msg = rx.recv() => match msg {
                    Some(RoomWsMsg::Text(t)) => {
                        if write_ws_frame(&mut writer, 0x01, t.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(RoomWsMsg::Close(_, _)) | None => {
                        let _ = write_ws_frame(&mut writer, 0x08, &[]).await;
                        break;
                    }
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
            0x02 => {}
            0x01 => {
                let Ok(text) = std::str::from_utf8(&payload) else { continue; };
                let Ok(cmd) = serde_json::from_str::<serde_json::Value>(text) else { continue; };
                process_room_text_cmd(&state, &room_code, &member_id, text, &cmd).await;
            }
            _ => {}
        }
    }

    send_task.abort();
    let mut guard = state.write().await;
    if let Some(room) = guard.rooms.get_mut(&room_code) {
        room.members.remove(&member_id);
        if room.active_presenter_id.as_deref() == Some(member_id.as_str()) {
            room.active_presenter_id = None;
        }
        if room.remote_assist_member_id.as_deref() == Some(member_id.as_str()) {
            room.remote_assist_member_id = None;
        }
        if room.spotlight_member_id.as_deref() == Some(member_id.as_str()) {
            room.spotlight_member_id = None;
        }
        broadcast_room_state(room);
    }
}

async fn process_room_text_cmd(
    state: &Arc<RwLock<CoordState>>,
    room_code: &str,
    member_id: &str,
    raw_text: &str,
    cmd: &serde_json::Value,
) {
    let mut guard = state.write().await;
    let Some(room) = guard.rooms.get_mut(room_code) else { return; };
    let Some((my_role, my_name, my_approved)) = room
        .members
        .get(member_id)
        .map(|m| (m.member.role.clone(), m.member.name.clone(), m.member.approved))
    else {
        return;
    };
    if !my_approved {
        return;
    }

    if let Some(ctype) = cmd.get("type").and_then(|v| v.as_str()) {
        match ctype {
            "room_chat" => {
                let msg = cmd
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(500)
                    .collect::<String>();
                if !msg.is_empty() {
                    let out = serde_json::json!({
                        "type": "room_chat",
                        "from_id": member_id,
                        "from_name": my_name,
                        "text": msg,
                        "ts_ms": now_ms(),
                    })
                    .to_string();
                    broadcast_room_text(room, &out);
                }
            }
            "start_share" => {
                if my_role == "owner" || my_role == "presenter" || room.allow_anyone_share {
                    room.active_presenter_id = Some(member_id.to_string());
                    room.remote_assist_member_id = None;
                    room.updated_at_ms = now_ms();
                    broadcast_room_state(room);
                }
            }
            "stop_share" => {
                if room.active_presenter_id.as_deref() == Some(member_id) || my_role == "owner" {
                    room.active_presenter_id = None;
                    room.remote_assist_member_id = None;
                    room.updated_at_ms = now_ms();
                    broadcast_room_state(room);
                }
            }
            "end_room" if my_role == "owner" => {
                let notice = serde_json::json!({
                    "type": "room_closed",
                    "reason": "Chủ phòng đã kết thúc phòng họp",
                })
                .to_string();
                for (pid, entry) in room.members.drain() {
                    if pid != member_id {
                        let _ = entry.tx.try_send(RoomWsMsg::Text(notice.clone()));
                    }
                    let _ = entry.tx.try_send(RoomWsMsg::Close(4000, "room_closed".to_string()));
                }
                guard.rooms.remove(room_code);
                return;
            }
            "request_share" => {
                let notice = serde_json::json!({
                    "type": "share_request",
                    "member_id": member_id,
                    "name": my_name,
                })
                .to_string();
                for entry in room.members.values() {
                    if entry.member.role == "owner" {
                        let _ = entry.tx.try_send(RoomWsMsg::Text(notice.clone()));
                    }
                }
            }
            "grant_presenter" if my_role == "owner" => {
                if let Some(tid) = cmd.get("member_id").and_then(|v| v.as_str()) {
                    if let Some(entry) = room.members.get_mut(tid) {
                        entry.member.role = if entry.member.role == "presenter" {
                            "viewer".to_string()
                        } else {
                            "presenter".to_string()
                        };
                        broadcast_room_state(room);
                    }
                }
            }
            "approve_member" if my_role == "owner" => {
                if let Some(tid) = cmd.get("member_id").and_then(|v| v.as_str()) {
                    let approved_msg = if let Some(entry) = room.members.get_mut(tid) {
                        entry.member.approved = true;
                        Some(tid.to_string())
                    } else {
                        None
                    };
                    if let Some(tid_owned) = approved_msg {
                        let msg = serde_json::json!({
                            "type": "room_approved",
                            "room": room_state_json(room),
                        })
                        .to_string();
                        if let Some(entry) = room.members.get(&tid_owned) {
                            let _ = entry.tx.try_send(RoomWsMsg::Text(msg));
                        }
                        broadcast_room_state(room);
                    }
                }
            }
            "deny_member" | "kick_member" if my_role == "owner" => {
                if let Some(tid) = cmd.get("member_id").and_then(|v| v.as_str()) {
                    if tid != member_id {
                        if let Some(removed) = room.members.remove(tid) {
                            let _ = removed.tx.try_send(RoomWsMsg::Close(4004, ctype.to_string()));
                        }
                        if room.active_presenter_id.as_deref() == Some(tid) {
                            room.active_presenter_id = None;
                        }
                        if room.remote_assist_member_id.as_deref() == Some(tid) {
                            room.remote_assist_member_id = None;
                        }
                        if room.spotlight_member_id.as_deref() == Some(tid) {
                            room.spotlight_member_id = None;
                        }
                        broadcast_room_state(room);
                    }
                }
            }
            "update_room" if my_role == "owner" => {
                if let Some(v) = cmd.get("locked").and_then(|v| v.as_bool()) {
                    room.locked = v;
                }
                if let Some(v) = cmd.get("waiting_room").and_then(|v| v.as_bool()) {
                    room.waiting_room = v;
                }
                if let Some(v) = cmd.get("allow_anyone_share").and_then(|v| v.as_bool()) {
                    room.allow_anyone_share = v;
                }
                if let Some(m) = cmd.get("room_mode").and_then(|v| v.as_str()) {
                    if matches!(m, "remote_control" | "present" | "meeting") {
                        room.room_mode = m.to_string();
                        if room.room_mode != "remote_control" {
                            room.remote_assist_member_id = None;
                        }
                    }
                }
                room.updated_at_ms = now_ms();
                broadcast_room_state(room);
            }
            "grant_control" => {
                if my_role == "owner" || room.active_presenter_id.as_deref() == Some(member_id) {
                    if let Some(tid) = cmd.get("member_id").and_then(|v| v.as_str()) {
                        let valid_target = room
                            .members
                            .get(tid)
                            .map(|e| e.member.approved)
                            .unwrap_or(false)
                            && room.active_presenter_id.as_deref() != Some(tid);
                        if valid_target {
                            room.remote_assist_member_id = Some(tid.to_string());
                            room.updated_at_ms = now_ms();
                            broadcast_room_state(room);
                        }
                    }
                }
            }
            "revoke_control" => {
                if my_role == "owner"
                    || room.active_presenter_id.as_deref() == Some(member_id)
                    || room.remote_assist_member_id.as_deref() == Some(member_id)
                {
                    room.remote_assist_member_id = None;
                    room.updated_at_ms = now_ms();
                    broadcast_room_state(room);
                }
            }
            "media_state" => {
                if let Some(entry) = room.members.get_mut(member_id) {
                    if let Some(v) = cmd.get("mic_on").and_then(|v| v.as_bool()) {
                        entry.member.mic_on = v;
                        if v {
                            entry.member.muted_by_host = false;
                        }
                    }
                    if let Some(v) = cmd.get("cam_on").and_then(|v| v.as_bool()) {
                        entry.member.cam_on = v;
                    }
                    if let Some(v) = cmd.get("hand_raised").and_then(|v| v.as_bool()) {
                        entry.member.hand_raised = v;
                    }
                    if let Some(v) = cmd.get("noise_filter").and_then(|v| v.as_bool()) {
                        entry.member.noise_filter = v;
                    }
                    broadcast_room_state(room);
                }
            }
            "director_mute_mic" if my_role == "owner" => {
                let tid = cmd.get("member_id").and_then(|v| v.as_str()).unwrap_or("");
                let notice = serde_json::json!({
                    "type": "director_cmd",
                    "action": "mute_mic",
                    "by": my_name,
                })
                .to_string();
                if tid == "all" {
                    for entry in room.members.values_mut() {
                        if entry.member.approved && entry.member.role != "owner" {
                            entry.member.mic_on = false;
                            entry.member.muted_by_host = true;
                            let _ = entry.tx.try_send(RoomWsMsg::Text(notice.clone()));
                        }
                    }
                    broadcast_room_state(room);
                } else if !tid.is_empty() && tid != member_id {
                    if let Some(entry) = room.members.get_mut(tid) {
                        if entry.member.approved {
                            entry.member.mic_on = false;
                            entry.member.muted_by_host = true;
                            let _ = entry.tx.try_send(RoomWsMsg::Text(notice));
                            broadcast_room_state(room);
                        }
                    }
                }
            }
            "director_stop_cam" if my_role == "owner" => {
                if let Some(tid) = cmd.get("member_id").and_then(|v| v.as_str()) {
                    if tid != member_id {
                        if let Some(entry) = room.members.get_mut(tid) {
                            if entry.member.approved {
                                entry.member.cam_on = false;
                                let notice = serde_json::json!({
                                    "type": "director_cmd",
                                    "action": "stop_cam",
                                    "by": my_name,
                                })
                                .to_string();
                                let _ = entry.tx.try_send(RoomWsMsg::Text(notice));
                                broadcast_room_state(room);
                            }
                        }
                    }
                }
            }
            "director_spotlight" if my_role == "owner" => {
                let tid = cmd
                    .get("member_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(target_id) = tid {
                    let valid = room
                        .members
                        .get(target_id)
                        .map(|e| e.member.approved)
                        .unwrap_or(false);
                    if valid && room.spotlight_member_id.as_deref() != Some(target_id) {
                        room.spotlight_member_id = Some(target_id.to_string());
                    } else {
                        room.spotlight_member_id = None;
                    }
                } else {
                    room.spotlight_member_id = None;
                }
                room.updated_at_ms = now_ms();
                broadcast_room_state(room);
            }
            "room_mesh_hello" | "room_mesh_offer" | "room_mesh_turn" | "room_mesh_ready" | "room_mesh_failed" => {
                if let Some(target_id) = cmd.get("target_id").and_then(|v| v.as_str()) {
                    if target_id != member_id {
                        if let Some(target_entry) = room.members.get(target_id) {
                            if target_entry.member.approved {
                                let mut fwd = cmd.clone();
                                if let Some(obj) = fwd.as_object_mut() {
                                    obj.insert(
                                        "from_id".to_string(),
                                        serde_json::Value::String(member_id.to_string()),
                                    );
                                }
                                let _ = target_entry.tx.try_send(RoomWsMsg::Text(fwd.to_string()));
                            }
                        }
                    }
                }
            }
            "room_p2p_hello" | "room_p2p_offer" | "room_p2p_ready" | "room_p2p_failed" => {
                if let Some(target_id) = cmd.get("target_id").and_then(|v| v.as_str()) {
                    if target_id != member_id {
                        let role_ok = match ctype {
                            "room_p2p_hello" => room.active_presenter_id.as_deref() == Some(target_id),
                            "room_p2p_offer" => room.active_presenter_id.as_deref() == Some(member_id),
                            _ => {
                                room.active_presenter_id.as_deref() == Some(member_id)
                                    || room.active_presenter_id.as_deref() == Some(target_id)
                            }
                        };
                        if role_ok {
                            if let Some(target_entry) = room.members.get(target_id) {
                                if target_entry.member.approved {
                                    let mut fwd = cmd.clone();
                                    if let Some(obj) = fwd.as_object_mut() {
                                        obj.insert(
                                            "from_id".to_string(),
                                            serde_json::Value::String(member_id.to_string()),
                                        );
                                    }
                                    let _ = target_entry.tx.try_send(RoomWsMsg::Text(fwd.to_string()));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        return;
    }

    if let Some(t) = cmd.get("t").and_then(|v| v.as_str()) {
        if room.active_presenter_id.as_deref() == Some(member_id) {
            for (pid, entry) in &room.members {
                if pid != member_id && entry.member.approved {
                    let _ = entry.tx.try_send(RoomWsMsg::Text(raw_text.to_string()));
                }
            }
            return;
        }
        let Some(ref presenter_id) = room.active_presenter_id else { return; };
        let Some(presenter) = room.members.get(presenter_id) else { return; };
        if matches!(t, "start" | "abr" | "idr" | "ping" | "get_clip") {
            let _ = presenter.tx.try_send(RoomWsMsg::Text(raw_text.to_string()));
            return;
        }
        let control_allowed = room.room_mode == "remote_control"
            || room.remote_assist_member_id.as_deref() == Some(member_id);
        if control_allowed && matches!(t, "abs" | "rel" | "btn" | "wheel" | "key" | "pad" | "clip") {
            let _ = presenter.tx.try_send(RoomWsMsg::Text(raw_text.to_string()));
        }
    }
}

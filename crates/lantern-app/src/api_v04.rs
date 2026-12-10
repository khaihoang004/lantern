use std::net::IpAddr;
use std::sync::atomic::Ordering;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::Json;
use lantern_net::interfaces::{list_ranked_interfaces, InterfaceKind};
use serde::Deserialize;

use crate::accounts::{self, AccountVault, SavedDevice};
use crate::auto_settings::{self, AutoSettingsConfig};
use crate::consent::{self, ExternalConsent};
use crate::rooms::{self, CreateRoomReq, JoinRoomReq, RoomMediaReq};
use crate::tailscale::{self, TailscaleConfig};
use crate::{post_connect_code, unix_ms_now, updater, AppState, ConnectCodeReq};

fn consent_err(key: &str, msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": msg,
            "consentRequired": key,
        })),
    )
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (status, Json(serde_json::json!({ "error": msg.into() })))
}

#[derive(Deserialize)]
pub struct SmartJoinReq {
    pub coord_url: Option<String>,
    pub device_code: String,
    #[serde(default)]
    pub pin: String,
    pub display_name: Option<String>,
    pub force_wan: Option<bool>,
    pub allow_udp_punch: Option<bool>,
    pub synthetic: Option<bool>,
    #[serde(default)]
    pub inspect_room_only: bool,
}

pub async fn post_smart_join(
    State(state): State<AppState>,
    Json(req): Json<SmartJoinReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let policy_coord = state.policy.lock().unwrap().coord_url.clone();
    let coord_url = req
        .coord_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(policy_coord);
    let clean: String = req.device_code.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() == 9 {
        if let Ok(info) = rooms::inspect_room_or_host(&coord_url, &clean).await {
            if info.kind == "room" {
                if req.inspect_room_only {
                    return Ok(Json(serde_json::json!({
                        "mode": "room_preview",
                        "roomCode": clean,
                        "roomMode": info.room_mode,
                        "title": info.title,
                        "requiresPin": info.requires_pin,
                        "waitingRoom": info.waiting_room,
                        "participantCount": info.participant_count,
                    })));
                }
                let joined = rooms::join_room_session(
                    &state,
                    &coord_url,
                    JoinRoomReq {
                        coord_url: Some(coord_url.clone()),
                        room_code: clean,
                        pin: Some(req.pin),
                        display_name: req.display_name,
                        owner_secret: None,
                        synthetic: req.synthetic,
                    },
                )
                .await
                .map_err(|(st, m)| json_err(st, m))?;
                return Ok(Json(serde_json::json!({
                    "mode": "room",
                    "roomMode": info.room_mode,
                    "title": info.title,
                    "sessionId": joined["sessionId"],
                    "roomCode": joined["roomCode"],
                    "roomUrl": joined["roomUrl"],
                })));
            }
        }
    }

    post_connect_code(
        State(state),
        Json(ConnectCodeReq {
            coord_url: Some(coord_url),
            device_code: req.device_code,
            pin: req.pin,
            force_wan: req.force_wan,
            allow_udp_punch: req.allow_udp_punch,
        }),
    )
    .await
}

pub async fn post_rooms_create(
    State(state): State<AppState>,
    Json(req): Json<CreateRoomReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let coord_url = req
        .coord_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.policy.lock().unwrap().coord_url.clone());
    rooms::create_and_join_room(&state, &coord_url, req)
        .await
        .map(Json)
        .map_err(|(st, m)| json_err(st, m))
}

#[derive(Deserialize)]
pub struct InspectRoomReq {
    pub coord_url: Option<String>,
    pub room_code: String,
}

pub async fn post_rooms_inspect(
    State(state): State<AppState>,
    Json(req): Json<InspectRoomReq>,
) -> Result<Json<rooms::RoomSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    let coord_url = req
        .coord_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.policy.lock().unwrap().coord_url.clone());
    rooms::inspect_room_or_host(&coord_url, &req.room_code)
        .await
        .map(Json)
        .map_err(|(st, m)| json_err(st, m))
}

pub async fn post_rooms_join(
    State(state): State<AppState>,
    Json(req): Json<JoinRoomReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let coord_url = req
        .coord_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.policy.lock().unwrap().coord_url.clone());
    rooms::join_room_session(&state, &coord_url, req)
        .await
        .map(Json)
        .map_err(|(st, m)| json_err(st, m))
}

#[derive(Deserialize)]
pub struct LeaveRoomReq {
    pub session_id: String,
    #[serde(default)]
    pub end_room: bool,
}

pub async fn post_rooms_leave(
    State(state): State<AppState>,
    Json(req): Json<LeaveRoomReq>,
) -> Json<serde_json::Value> {
    let removed = state.room_sessions.lock().unwrap().remove(&req.session_id);
    if let Some(s) = removed {
        let is_owner = req.end_room || s.my_role.lock().unwrap().as_str() == "owner";
        if is_owner {
            let _ = s.to_room_tx.try_send(r#"{"type":"end_room"}"#.to_string());
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        s.mesh.shutdown();
        s.cancel.store(true, Ordering::Release);
        let st = state.clone();
        let _ = tokio::task::spawn_blocking(move || rooms::stop_room_only_host(&st)).await;
    }
    Json(serde_json::json!({ "ok": true }))
}

pub async fn get_rooms_devices() -> Json<serde_json::Value> {
    let (mics, cams) = tokio::task::spawn_blocking(|| {
        (lantern_client::list_mic_devices(), lantern_client::list_cam_devices())
    })
    .await
    .unwrap_or_default();
    Json(serde_json::json!({
        "mics": mics,
        "cams": cams,
    }))
}

pub async fn post_rooms_media(
    State(state): State<AppState>,
    Json(req): Json<RoomMediaReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sess = state
        .room_sessions
        .lock()
        .unwrap()
        .get(&req.session_id)
        .cloned()
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "Phòng họp không còn hoạt động"))?;
    let res = tokio::task::spawn_blocking(move || {
        sess.mesh.apply_media_req(&req, Some(&sess.to_room_tx))
    })
    .await
    .map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| json_err(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(res))
}

#[derive(Deserialize)]
pub struct RoomPeerAudioReq {
    pub session_id: String,
    pub member_id: String,
    #[serde(default = "default_one_f32")]
    pub gain: f32,
    #[serde(default)]
    pub muted: bool,
}

fn default_one_f32() -> f32 {
    1.0
}

pub async fn post_rooms_peer_audio(
    State(state): State<AppState>,
    Json(req): Json<RoomPeerAudioReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sess = state
        .room_sessions
        .lock()
        .unwrap()
        .get(&req.session_id)
        .cloned()
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "Phòng họp không còn hoạt động"))?;
    sess.mesh.set_peer_audio(&req.member_id, req.gain, req.muted);
    Ok(Json(serde_json::json!({ "ok": true })))
}

// ---------- Accounts (Guest zero-login + Multi-Account switcher) ----------

pub async fn get_accounts(State(state): State<AppState>) -> Json<accounts::AccountsSnapshot> {
    Json(state.accounts.lock().unwrap().snapshot())
}

#[derive(Deserialize)]
pub struct AccountAuthReq {
    pub coord_url: Option<String>,
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    pub password: String,
}

async fn handle_auth(
    state: AppState,
    req: AccountAuthReq,
    is_register: bool,
) -> Result<Json<accounts::AccountsSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    let coord_url = req
        .coord_url
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.policy.lock().unwrap().coord_url.clone());
    let acct = accounts::cloud_register_or_login(
        &coord_url,
        is_register,
        &req.username,
        &req.display_name,
        &req.password,
    )
    .await
    .map_err(|(st, m)| json_err(st, m))?;

    let snap = {
        let mut vault = state.accounts.lock().unwrap();
        let uname = acct.username.clone();
        if let Some(pos) = vault
            .accounts
            .iter()
            .position(|a| a.username.eq_ignore_ascii_case(&uname))
        {
            vault.accounts[pos] = acct;
        } else {
            vault.accounts.push(acct);
        }
        vault.active_username = Some(uname);
        vault.save();
        vault.snapshot()
    };
    Ok(Json(snap))
}

pub async fn post_accounts_register(
    State(state): State<AppState>,
    Json(req): Json<AccountAuthReq>,
) -> Result<Json<accounts::AccountsSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    handle_auth(state, req, true).await
}

pub async fn post_accounts_login(
    State(state): State<AppState>,
    Json(req): Json<AccountAuthReq>,
) -> Result<Json<accounts::AccountsSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    handle_auth(state, req, false).await
}

#[derive(Deserialize)]
pub struct SwitchAccountReq {
    pub username: Option<String>,
}

pub async fn post_accounts_switch(
    State(state): State<AppState>,
    Json(req): Json<SwitchAccountReq>,
) -> Result<Json<accounts::AccountsSnapshot>, (StatusCode, Json<serde_json::Value>)> {
    let mut vault = state.accounts.lock().unwrap();
    match req.username.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => {
            vault.active_username = None;
            vault.save();
            Ok(Json(vault.snapshot()))
        }
        Some(target) => {
            let found = vault
                .accounts
                .iter()
                .find(|a| a.username.eq_ignore_ascii_case(target))
                .map(|a| a.username.clone())
                .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "Tài khoản chưa được lưu trên máy này"))?;
            vault.active_username = Some(found);
            vault.save();
            Ok(Json(vault.snapshot()))
        }
    }
}

#[derive(Deserialize)]
pub struct LogoutAccountReq {
    pub username: String,
}

pub async fn post_accounts_logout(
    State(state): State<AppState>,
    Json(req): Json<LogoutAccountReq>,
) -> Json<accounts::AccountsSnapshot> {
    let mut vault = state.accounts.lock().unwrap();
    let target = req.username.trim();
    vault
        .accounts
        .retain(|a| !a.username.eq_ignore_ascii_case(target));
    if vault
        .active_username
        .as_deref()
        .map(|u| u.eq_ignore_ascii_case(target))
        .unwrap_or(false)
    {
        vault.active_username = None;
    }
    vault.save();
    Json(vault.snapshot())
}

#[derive(Deserialize)]
pub struct GuestNameReq {
    pub guest_name: String,
}

pub async fn post_accounts_guest(
    State(state): State<AppState>,
    Json(req): Json<GuestNameReq>,
) -> Json<accounts::AccountsSnapshot> {
    let mut vault = state.accounts.lock().unwrap();
    let clean: String = req.guest_name.trim().chars().take(48).collect();
    if !clean.is_empty() {
        vault.guest_name = clean;
    }
    vault.active_username = None;
    vault.save();
    Json(vault.snapshot())
}

// ---------- Saved Devices & Cloud Sync ----------

pub async fn get_devices(State(state): State<AppState>) -> Json<serde_json::Value> {
    let vault = state.accounts.lock().unwrap();
    Json(serde_json::json!({
        "active_username": vault.active_username,
        "devices": vault.effective_devices(),
    }))
}

pub async fn post_devices_register_self(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let consent = state.consent.lock().unwrap().clone();
    let ifaces = list_ranked_interfaces();
    let lan_ips: Vec<String> = ifaces
        .iter()
        .filter(|i| i.kind == InterfaceKind::PhysicalLan)
        .map(|i| i.ip.to_string())
        .collect();
    let ts_ip = if consent.tailscale_local {
        ifaces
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
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Lantern-Device".to_string());
    let active_code = state.host_device_code.lock().unwrap().clone();
    let os_name = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let dev = SavedDevice {
        device_id: format!("self-{}", hostname.to_ascii_lowercase()),
        name: hostname,
        os: os_name.to_string(),
        lan_ips,
        tailscale_ip: ts_ip,
        tailscale_dns: None,
        active_code,
        tags: vec!["this-pc".to_string()],
        note: "Thiết bị hiện tại".to_string(),
        preferred_mode: state.auto_settings.lock().unwrap().default_room_mode.clone(),
        last_seen_ms: unix_ms_now(),
        source: "self".to_string(),
    };
    post_devices_upsert(State(state), Json(dev)).await
}

pub async fn post_devices_upsert(
    State(state): State<AppState>,
    Json(mut dev): Json<SavedDevice>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if dev.device_id.trim().is_empty() {
        dev.device_id = format!("dev-{}", unix_ms_now());
    }
    if dev.last_seen_ms == 0 {
        dev.last_seen_ms = unix_ms_now();
    }
    let active_acct = {
        let mut vault = state.accounts.lock().unwrap();
        vault.upsert_local_device(dev.clone());
        vault.active_account().cloned()
    };
    if let Some(acct) = active_acct {
        if let Ok(cloud_devs) = accounts::cloud_upsert_device(&acct, &dev).await {
            let mut vault = state.accounts.lock().unwrap();
            if let Some(a) = vault.active_account_mut() {
                a.devices = cloud_devs;
                vault.save();
            }
        }
    }
    Ok(get_devices(State(state)).await)
}

#[derive(Deserialize)]
pub struct DeleteDeviceReq {
    pub device_id: String,
}

pub async fn post_devices_delete(
    State(state): State<AppState>,
    Json(req): Json<DeleteDeviceReq>,
) -> Json<serde_json::Value> {
    let active_acct = {
        let mut vault = state.accounts.lock().unwrap();
        vault.delete_device(&req.device_id);
        vault.active_account().cloned()
    };
    if let Some(acct) = active_acct {
        if let Ok(cloud_devs) = accounts::cloud_delete_device(&acct, &req.device_id).await {
            let mut vault = state.accounts.lock().unwrap();
            if let Some(a) = vault.active_account_mut() {
                a.devices = cloud_devs;
                vault.save();
            }
        }
    }
    get_devices(State(state)).await
}

pub async fn post_devices_sync(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let active_acct = state
        .accounts
        .lock()
        .unwrap()
        .active_account()
        .cloned()
        .ok_or_else(|| json_err(StatusCode::UNAUTHORIZED, "Chưa đăng nhập tài khoản để đồng bộ cloud"))?;
    let (display_name, devices, settings) = accounts::cloud_sync_account(&active_acct)
        .await
        .map_err(|(st, m)| json_err(st, m))?;
    {
        let mut vault = state.accounts.lock().unwrap();
        if let Some(a) = vault.active_account_mut() {
            a.display_name = display_name;
            a.devices = devices;
            a.settings = settings;
            vault.save();
        }
    }
    Ok(get_devices(State(state)).await)
}

// ---------- External Consent Management ----------

pub async fn get_consent(State(state): State<AppState>) -> Json<ExternalConsent> {
    Json(state.consent.lock().unwrap().clone())
}

pub async fn post_consent(
    State(state): State<AppState>,
    Json(req): Json<ExternalConsent>,
) -> Json<ExternalConsent> {
    req.save();
    *state.consent.lock().unwrap() = req.clone();
    if !req.tailscale_local && !req.tailscale_api {
        let mut ts = state.tailscale.lock().unwrap();
        ts.api_key.clear();
        ts.prefer_tailscale_routing = false;
        ts.auto_sync_peers = false;
        ts.save();
    }
    Json(req)
}

// ---------- Tailscale Account & Peer Integration (Strict Opt-In) ----------

pub async fn get_tailscale_status(State(state): State<AppState>) -> Json<tailscale::TailscaleSummary> {
    let cfg = state.tailscale.lock().unwrap().clone();
    let consent = state.consent.lock().unwrap().clone();
    Json(tailscale::merged_tailscale_summary(&cfg, &consent).await)
}

#[derive(Deserialize)]
pub struct TailscaleLinkReq {
    pub confirm_consent: bool,
    /// "local" | "api" | "both"
    pub mode: String,
    pub tailnet: Option<String>,
    pub api_key: Option<String>,
    pub prefer_tailscale_routing: Option<bool>,
}

pub async fn post_tailscale_link(
    State(state): State<AppState>,
    Json(req): Json<TailscaleLinkReq>,
) -> Result<Json<tailscale::TailscaleSummary>, (StatusCode, Json<serde_json::Value>)> {
    if !req.confirm_consent {
        return Err(consent_err(
            "tailscale_local",
            "Cần bấm đồng ý cấp quyền trước khi liên kết và đọc tài khoản Tailscale.",
        ));
    }
    let mode = req.mode.trim().to_ascii_lowercase();
    let want_local = matches!(mode.as_str(), "local" | "both");
    let want_api = matches!(mode.as_str(), "api" | "both");
    if !want_local && !want_api {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "mode phải là local, api hoặc both",
        ));
    }
    if want_api
        && req
            .api_key
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return Err(json_err(
            StatusCode::BAD_REQUEST,
            "Cần nhập Tailscale API key khi liên kết qua API",
        ));
    }

    let consent = {
        let mut c = state.consent.lock().unwrap();
        if want_local {
            c.tailscale_local = true;
        }
        if want_api {
            c.tailscale_api = true;
        }
        c.save();
        c.clone()
    };
    let cfg = {
        let mut g = state.tailscale.lock().unwrap();
        if let Some(tn) = req.tailnet {
            g.tailnet = tn.trim().to_string();
        }
        if let Some(k) = req.api_key {
            g.api_key = k.trim().to_string();
        }
        g.prefer_tailscale_routing = req.prefer_tailscale_routing.unwrap_or(true);
        g.auto_sync_peers = true;
        g.save();
        g.clone()
    };

    Ok(Json(tailscale::merged_tailscale_summary(&cfg, &consent).await))
}

pub async fn post_tailscale_unlink(State(state): State<AppState>) -> Json<tailscale::TailscaleSummary> {
    let consent = {
        let mut c = state.consent.lock().unwrap();
        c.tailscale_local = false;
        c.tailscale_api = false;
        c.save();
        c.clone()
    };
    let cfg = {
        let mut g = state.tailscale.lock().unwrap();
        g.api_key.clear();
        g.tailnet.clear();
        g.prefer_tailscale_routing = false;
        g.auto_sync_peers = false;
        g.save();
        g.clone()
    };
    Json(tailscale::merged_tailscale_summary(&cfg, &consent).await)
}

#[derive(Deserialize)]
pub struct TailscaleConfigReq {
    pub tailnet: Option<String>,
    pub api_key: Option<String>,
    pub prefer_tailscale_routing: Option<bool>,
    pub auto_sync_peers: Option<bool>,
}

pub async fn post_tailscale_config(
    State(state): State<AppState>,
    Json(req): Json<TailscaleConfigReq>,
) -> Result<Json<tailscale::TailscaleSummary>, (StatusCode, Json<serde_json::Value>)> {
    let consent = state.consent.lock().unwrap().clone();
    if !consent.tailscale_local && !consent.tailscale_api {
        return Err(consent_err(
            "tailscale_local",
            "Chưa liên kết / cấp quyền Tailscale. Hãy dùng nút Liên kết Tailscale trước.",
        ));
    }
    let cfg = {
        let mut g = state.tailscale.lock().unwrap();
        if let Some(tn) = req.tailnet {
            g.tailnet = tn.trim().to_string();
        }
        if let Some(k) = req.api_key {
            if !consent.tailscale_api {
                return Err(consent_err(
                    "tailscale_api",
                    "Chưa cấp quyền gọi api.tailscale.com.",
                ));
            }
            g.api_key = k.trim().to_string();
        }
        if let Some(p) = req.prefer_tailscale_routing {
            g.prefer_tailscale_routing = p;
        }
        if let Some(s) = req.auto_sync_peers {
            g.auto_sync_peers = s;
        }
        g.save();
        g.clone()
    };
    Ok(Json(tailscale::merged_tailscale_summary(&cfg, &consent).await))
}

pub async fn post_tailscale_import(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let consent = state.consent.lock().unwrap().clone();
    if !consent.tailscale_local && !consent.tailscale_api {
        return Err(consent_err(
            "tailscale_local",
            "Chưa liên kết / cấp quyền Tailscale trước khi nhập danh sách thiết bị.",
        ));
    }
    let cfg = state.tailscale.lock().unwrap().clone();
    let summary = tailscale::merged_tailscale_summary(&cfg, &consent).await;
    let mut imported = 0usize;
    let now = unix_ms_now();
    let active_acct = {
        let mut vault = state.accounts.lock().unwrap();
        for p in &summary.peers {
            let primary_ip = p.ips.iter().find(|ip| !ip.contains(':')).cloned().or_else(|| p.ips.first().cloned());
            if primary_ip.is_none() {
                continue;
            }
            let dev = SavedDevice {
                device_id: format!("ts-{}", if p.id.is_empty() { &p.hostname } else { &p.id }),
                name: p.hostname.clone(),
                os: p.os.clone(),
                lan_ips: Vec::new(),
                tailscale_ip: primary_ip,
                tailscale_dns: if p.dns_name.is_empty() { None } else { Some(p.dns_name.clone()) },
                active_code: None,
                tags: vec!["tailscale".to_string()],
                note: if p.online { "Tailscale Online".into() } else { "Tailscale Offline".into() },
                preferred_mode: "remote_control".to_string(),
                last_seen_ms: now,
                source: "tailscale".to_string(),
            };
            vault.upsert_local_device(dev);
            imported += 1;
        }
        vault.active_account().cloned()
    };
    if let Some(acct) = active_acct {
        let devs = state.accounts.lock().unwrap().effective_devices();
        for d in devs.into_iter().filter(|x| x.source == "tailscale") {
            let _ = accounts::cloud_upsert_device(&acct, &d).await;
        }
    }
    Ok(Json(serde_json::json!({
        "imported": imported,
        "devices": state.accounts.lock().unwrap().effective_devices(),
    })))
}

// ---------- Smart Auto-Settings ----------

#[derive(Deserialize)]
pub struct RecommendQuery {
    pub preset: Option<String>,
    pub transport: Option<String>,
}

pub async fn get_auto_settings(State(state): State<AppState>) -> Json<AutoSettingsConfig> {
    Json(state.auto_settings.lock().unwrap().clone())
}

pub async fn post_auto_settings(
    State(state): State<AppState>,
    Json(cfg): Json<AutoSettingsConfig>,
) -> Json<AutoSettingsConfig> {
    cfg.save();
    *state.auto_settings.lock().unwrap() = cfg.clone();
    Json(cfg)
}

pub async fn get_auto_settings_recommend(
    State(state): State<AppState>,
    Query(q): Query<RecommendQuery>,
) -> Json<auto_settings::AutoRecommendation> {
    let consent = state.consent.lock().unwrap().clone();
    let cfg = state.auto_settings.lock().unwrap().clone();
    let ifaces: Vec<_> = list_ranked_interfaces()
        .into_iter()
        .filter(|i| {
            i.kind != InterfaceKind::OverlayVpn
                || consent.allows_vpn_provider(i.vpn_provider.as_deref())
        })
        .collect();
    let ts_connected = consent.tailscale_local
        && ifaces.iter().any(|i| {
            i.vpn_provider
                .as_deref()
                .map(|p| p.eq_ignore_ascii_case("tailscale"))
                .unwrap_or(false)
        });
    let preset = q.preset.as_deref().unwrap_or(&cfg.preset);
    let transport = q.transport.as_deref().unwrap_or("auto");
    Json(auto_settings::recommend_settings(preset, &ifaces, ts_connected, transport))
}

#[derive(Deserialize)]
pub struct ApplyAutoReq {
    pub preset: Option<String>,
    pub transport: Option<String>,
}

pub async fn post_auto_settings_apply(
    State(state): State<AppState>,
    Json(req): Json<ApplyAutoReq>,
) -> Json<serde_json::Value> {
    let consent = state.consent.lock().unwrap().clone();
    let ifaces: Vec<_> = list_ranked_interfaces()
        .into_iter()
        .filter(|i| {
            i.kind != InterfaceKind::OverlayVpn
                || consent.allows_vpn_provider(i.vpn_provider.as_deref())
        })
        .collect();
    let ts_connected = consent.tailscale_local
        && ifaces.iter().any(|i| {
            i.vpn_provider
                .as_deref()
                .map(|p| p.eq_ignore_ascii_case("tailscale"))
                .unwrap_or(false)
        });
    let preset = {
        let mut cfg = state.auto_settings.lock().unwrap();
        if let Some(p) = req.preset {
            cfg.preset = p;
        }
        cfg.enabled = true;
        cfg.save();
        cfg.preset.clone()
    };
    let rec = auto_settings::recommend_settings(
        &preset,
        &ifaces,
        ts_connected,
        req.transport.as_deref().unwrap_or("auto"),
    );
    {
        let mut p = state.policy.lock().unwrap();
        p.allow_audio = rec.allow_audio;
        p.allow_input = rec.allow_input;
        p.allow_gamepad = rec.allow_gamepad;
        p.allow_clipboard = rec.allow_clipboard;
        p.save();
    }
    Json(serde_json::json!({
        "applied": true,
        "recommendation": rec,
    }))
}

// ---------- 1-Click Verified Auto-Updater ----------

#[derive(Deserialize)]
pub struct UpdateInstallReq {
    pub manifest_url: Option<String>,
    pub pubkey_hex: Option<String>,
    pub launch_installer: Option<bool>,
    pub confirm_consent: Option<bool>,
}

pub async fn post_update_install(
    State(state): State<AppState>,
    Json(req): Json<UpdateInstallReq>,
) -> Result<Json<updater::UpdateInstallResult>, (StatusCode, Json<serde_json::Value>)> {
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
            return Err(consent_err(
                "github_updates",
                "Cần xác nhận cho phép kết nối GitHub Releases (github.com) trước khi tải cập nhật.",
            ));
        }
    }
    let pubkey_hex = req
        .pubkey_hex
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_pk);
    updater::download_and_verify_update(&manifest_url, &pubkey_hex, req.launch_installer.unwrap_or(true))
        .await
        .map(Json)
        .map_err(|e| json_err(StatusCode::BAD_GATEWAY, e))
}

#[allow(dead_code)]
fn _keep_ip_import_used(_: IpAddr, _: AccountVault, _: TailscaleConfig) {}

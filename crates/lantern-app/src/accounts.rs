use std::time::Duration;

use axum::http::StatusCode;
use lantern_protocol::identity::lantern_state_dir;
use serde::{Deserialize, Serialize};

use crate::{unix_ms_now, updater};

fn default_mode_str() -> String {
    "remote_control".to_string()
}

fn default_source_manual() -> String {
    "manual".to_string()
}

fn default_preset() -> String {
    "auto".to_string()
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedDevice {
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
    #[serde(default = "default_mode_str")]
    pub preferred_mode: String,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default = "default_source_manual")]
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentRoom {
    pub room_code: String,
    pub title: String,
    pub room_mode: String,
    pub last_joined_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncedUserSettings {
    #[serde(default = "default_true")]
    pub auto_tune: bool,
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default = "default_mode_str")]
    pub default_room_mode: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_true")]
    pub prefer_tailscale: bool,
    #[serde(default)]
    pub tailnet_name: String,
    #[serde(default)]
    pub recent_rooms: Vec<RecentRoom>,
}

impl Default for SyncedUserSettings {
    fn default() -> Self {
        Self {
            auto_tune: true,
            preset: default_preset(),
            default_room_mode: default_mode_str(),
            theme: default_theme(),
            prefer_tailscale: true,
            tailnet_name: String::new(),
            recent_rooms: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedAccount {
    pub username: String,
    pub display_name: String,
    pub coord_url: String,
    pub token: String,
    pub expires_at_ms: u64,
    #[serde(default)]
    pub devices: Vec<SavedDevice>,
    #[serde(default)]
    pub settings: SyncedUserSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountVault {
    pub guest_name: String,
    pub active_username: Option<String>,
    pub accounts: Vec<SavedAccount>,
    pub local_devices: Vec<SavedDevice>,
    pub recent_rooms: Vec<RecentRoom>,
}

impl Default for AccountVault {
    fn default() -> Self {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "Khách".to_string());
        Self {
            guest_name: host,
            active_username: None,
            accounts: Vec::new(),
            local_devices: Vec::new(),
            recent_rooms: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicAccountSummary {
    pub username: String,
    pub display_name: String,
    pub coord_url: String,
    pub device_count: usize,
    pub active: bool,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountsSnapshot {
    pub guest_name: String,
    pub active_username: Option<String>,
    pub active_display_name: String,
    pub is_guest: bool,
    pub accounts: Vec<PublicAccountSummary>,
}

#[derive(Deserialize)]
struct CloudAuthResp {
    token: String,
    expires_at_ms: u64,
    profile: CloudProfile,
    #[serde(default)]
    devices: Vec<SavedDevice>,
    #[serde(default)]
    settings: SyncedUserSettings,
}

#[derive(Deserialize)]
struct CloudProfile {
    username: String,
    display_name: String,
}

#[derive(Deserialize)]
struct CloudMeResp {
    profile: CloudProfile,
    #[serde(default)]
    devices: Vec<SavedDevice>,
    #[serde(default)]
    settings: SyncedUserSettings,
}

#[derive(Deserialize)]
struct CloudDevicesResp {
    #[serde(default)]
    devices: Vec<SavedDevice>,
}

impl AccountVault {
    pub fn load() -> Self {
        let path = lantern_state_dir().join("accounts.json");
        std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = lantern_state_dir();
        if std::fs::create_dir_all(&dir).is_ok() {
            if let Ok(bytes) = serde_json::to_vec_pretty(self) {
                let _ = std::fs::write(dir.join("accounts.json"), bytes);
            }
        }
    }

    pub fn active_account(&self) -> Option<&SavedAccount> {
        let uname = self.active_username.as_deref()?;
        self.accounts
            .iter()
            .find(|a| a.username.eq_ignore_ascii_case(uname))
    }

    pub fn active_account_mut(&mut self) -> Option<&mut SavedAccount> {
        let uname = self.active_username.clone()?;
        self.accounts
            .iter_mut()
            .find(|a| a.username.eq_ignore_ascii_case(&uname))
    }

    pub fn active_display_name(&self) -> String {
        self.active_account()
            .map(|a| a.display_name.clone())
            .unwrap_or_else(|| self.guest_name.clone())
    }

    pub fn snapshot(&self) -> AccountsSnapshot {
        let active_uname = self.active_username.as_deref();
        let summaries = self
            .accounts
            .iter()
            .map(|a| PublicAccountSummary {
                username: a.username.clone(),
                display_name: a.display_name.clone(),
                coord_url: a.coord_url.clone(),
                device_count: a.devices.len(),
                active: active_uname
                    .map(|u| u.eq_ignore_ascii_case(&a.username))
                    .unwrap_or(false),
                expires_at_ms: a.expires_at_ms,
            })
            .collect();
        AccountsSnapshot {
            guest_name: self.guest_name.clone(),
            active_username: self.active_username.clone(),
            active_display_name: self.active_display_name(),
            is_guest: self.active_account().is_none(),
            accounts: summaries,
        }
    }

    pub fn effective_devices(&self) -> Vec<SavedDevice> {
        if let Some(acct) = self.active_account() {
            let mut merged = acct.devices.clone();
            for ld in &self.local_devices {
                if !merged.iter().any(|d| d.device_id == ld.device_id) {
                    merged.push(ld.clone());
                }
            }
            merged
        } else {
            self.local_devices.clone()
        }
    }

    pub fn upsert_local_device(&mut self, mut dev: SavedDevice) {
        if dev.last_seen_ms == 0 {
            dev.last_seen_ms = unix_ms_now();
        }
        if let Some(acct) = self.active_account_mut() {
            if let Some(pos) = acct.devices.iter().position(|d| d.device_id == dev.device_id) {
                acct.devices[pos] = dev.clone();
            } else {
                acct.devices.insert(0, dev.clone());
            }
            acct.devices.truncate(64);
        } else {
            if let Some(pos) = self.local_devices.iter().position(|d| d.device_id == dev.device_id) {
                self.local_devices[pos] = dev;
            } else {
                self.local_devices.insert(0, dev);
            }
            self.local_devices.truncate(64);
        }
        self.save();
    }

    pub fn delete_device(&mut self, device_id: &str) {
        if let Some(acct) = self.active_account_mut() {
            acct.devices.retain(|d| d.device_id != device_id);
        } else {
            self.local_devices.retain(|d| d.device_id != device_id);
        }
        self.save();
    }

    pub fn record_recent_room(&mut self, room_code: &str, title: &str, room_mode: &str) {
        let entry = RecentRoom {
            room_code: room_code.to_string(),
            title: title.to_string(),
            room_mode: room_mode.to_string(),
            last_joined_ms: unix_ms_now(),
        };
        let list = if let Some(acct) = self.active_account_mut() {
            &mut acct.settings.recent_rooms
        } else {
            &mut self.recent_rooms
        };
        list.retain(|r| r.room_code != room_code);
        list.insert(0, entry);
        list.truncate(16);
        self.save();
    }

    pub fn effective_recent_rooms(&self) -> Vec<RecentRoom> {
        self.active_account()
            .map(|a| a.settings.recent_rooms.clone())
            .unwrap_or_else(|| self.recent_rooms.clone())
    }
}

async fn cloud_json_req<TReq: serde::Serialize, TResp: serde::de::DeserializeOwned>(
    method: &str,
    coord_url: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&TReq>,
) -> Result<TResp, (StatusCode, String)> {
    let base = coord_url.trim().trim_end_matches('/');
    let url = format!("{base}{path}");
    let payload = match body {
        Some(b) => Some(
            serde_json::to_vec(b)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        ),
        None => None,
    };
    let auth_hdr = bearer.map(|t| format!("Bearer {t}"));
    let headers: Vec<(&str, &str)> = match auth_hdr.as_deref() {
        Some(h) => vec![("Authorization", h)],
        None => Vec::new(),
    };
    let (status_num, raw) = updater::http_fetch_with_headers(
        method,
        &url,
        &headers,
        payload.as_deref(),
        Duration::from_secs(6),
    )
    .await
    .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let status = StatusCode::from_u16(status_num).unwrap_or(StatusCode::BAD_GATEWAY);
    if !status.is_success() {
        let msg = String::from_utf8_lossy(&raw).trim().to_string();
        return Err((status, if msg.is_empty() { format!("HTTP {status_num}") } else { msg }));
    }
    serde_json::from_slice(&raw)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Lỗi JSON Coordinator: {e}")))
}

pub async fn cloud_register_or_login(
    coord_url: &str,
    is_register: bool,
    username: &str,
    display_name: &str,
    password: &str,
) -> Result<SavedAccount, (StatusCode, String)> {
    let path = if is_register {
        "/v1/auth/register"
    } else {
        "/v1/auth/login"
    };
    let body = serde_json::json!({
        "username": username,
        "display_name": display_name,
        "password": password,
    });
    let resp: CloudAuthResp = cloud_json_req("POST", coord_url, path, None, Some(&body)).await?;
    Ok(SavedAccount {
        username: resp.profile.username,
        display_name: resp.profile.display_name,
        coord_url: coord_url.trim().trim_end_matches('/').to_string(),
        token: resp.token,
        expires_at_ms: resp.expires_at_ms,
        devices: resp.devices,
        settings: resp.settings,
    })
}

pub async fn cloud_sync_account(acct: &SavedAccount) -> Result<(String, Vec<SavedDevice>, SyncedUserSettings), (StatusCode, String)> {
    let me: CloudMeResp = cloud_json_req("GET", &acct.coord_url, "/v1/account/me", Some(&acct.token), None::<&()>).await?;
    Ok((me.profile.display_name, me.devices, me.settings))
}

pub async fn cloud_upsert_device(acct: &SavedAccount, dev: &SavedDevice) -> Result<Vec<SavedDevice>, (StatusCode, String)> {
    let resp: CloudDevicesResp = cloud_json_req(
        "POST",
        &acct.coord_url,
        "/v1/account/devices/upsert",
        Some(&acct.token),
        Some(dev),
    )
    .await?;
    Ok(resp.devices)
}

pub async fn cloud_delete_device(acct: &SavedAccount, device_id: &str) -> Result<Vec<SavedDevice>, (StatusCode, String)> {
    let body = serde_json::json!({ "device_id": device_id });
    let resp: CloudDevicesResp = cloud_json_req(
        "POST",
        &acct.coord_url,
        "/v1/account/devices/delete",
        Some(&acct.token),
        Some(&body),
    )
    .await?;
    Ok(resp.devices)
}

pub async fn cloud_save_settings(acct: &SavedAccount, settings: &SyncedUserSettings) -> Result<(), (StatusCode, String)> {
    let _: serde_json::Value = cloud_json_req(
        "POST",
        &acct.coord_url,
        "/v1/account/settings",
        Some(&acct.token),
        Some(settings),
    )
    .await?;
    Ok(())
}

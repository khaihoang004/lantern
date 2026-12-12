use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use hyper_util::rt::TokioIo;
use lantern_client::{CamCapture, MemVideoDecoder, MicCapture, VoiceMixer};
use lantern_host::{HostOptions, LanternHostService};
use lantern_net::punch::{punch_dual_stack_candidates, DualPunchSuccess, PunchSockets};
use lantern_net::turn::{
    probe_udp_path, should_prefer_turn, TurnAllocation, SMART_PROBE_RTT_THRESHOLD_MS,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::wan_tunnel::{
    bind_and_verify_turn_relay, build_lp_packet, decrypt_udp_packet, derive_room_p2p_key,
    encrypt_udp_packet, fetch_turn_credentials, gather_udp_candidates, is_local_coord, RemoteWsMsg,
    UdpFrameReassembler, DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT, LP_HEADER_LEN, LP_MAGIC,
    MAX_UDP_CHUNK_PAYLOAD, PKT_CTRL, PKT_FEC, PKT_KEEPALIVE, PKT_MEDIA,
};
use crate::ws::{handle_browser_cmd, origin_matches_host, read_ws_frame, write_ws_frame};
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
    pub spotlight_member_id: Option<String>,
    #[serde(default)]
    pub participant_count: usize,
    #[serde(default)]
    pub members: Vec<serde_json::Value>,
}

#[derive(Clone)]
pub struct MeshMediaPacket {
    pub kind: u8,  // 3 = Camera H.264, 4 = Mic Opus
    pub flags: u8, // bit 0: keyframe (cam) or speaking (mic)
    pub codec: u8, // 0 = Opus, 1 = H.264
    pub ts_us: u64,
    pub data: Arc<[u8]>,
}

/// Decoded or pre-encode 48 kHz mono S16 PCM audio chunk for future live STT/Transcript hooks.
#[derive(Clone, Debug)]
pub struct RoomAudioChunk {
    pub speaker_id: String,
    pub ts_us: u64,
    pub speaking: bool,
    pub pcm_48k_mono: Arc<[i16]>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RoomMediaReq {
    pub session_id: String,
    pub mic_on: Option<bool>,
    pub mic_device: Option<String>,
    pub noise_filter: Option<bool>,
    pub agc: Option<bool>,
    pub vad_gate: Option<bool>,
    pub cam_on: Option<bool>,
    pub cam_device: Option<String>,
    pub cam_width: Option<i32>,
    pub cam_height: Option<i32>,
    pub cam_fps: Option<i32>,
    pub cam_bitrate: Option<i32>,
    pub hand_raised: Option<bool>,
}

pub struct RoomLocalMedia {
    pub mic: Option<MicCapture>,
    pub mic_on: bool,
    pub mic_device: String,
    pub noise_filter: bool,
    pub agc: bool,
    pub vad_gate: bool,
    pub cam: Option<CamCapture>,
    pub cam_on: bool,
    pub cam_device: String,
    pub cam_w: i32,
    pub cam_h: i32,
    pub cam_fps: i32,
    pub cam_bitrate: i32,
    pub hand_raised: bool,
}

impl Default for RoomLocalMedia {
    fn default() -> Self {
        Self {
            mic: None,
            mic_on: false,
            mic_device: String::new(),
            noise_filter: false,
            agc: true,
            vad_gate: true,
            cam: None,
            cam_on: false,
            cam_device: String::new(),
            cam_w: 640,
            cam_h: 360,
            cam_fps: 24,
            cam_bitrate: 600,
            hand_raised: false,
        }
    }
}

pub struct RoomMeshContext {
    pub local: Mutex<RoomLocalMedia>,
    pub voice_mixer: Mutex<Option<VoiceMixer>>,
    pub slot_map: Mutex<HashMap<String, i32>>,
    pub reverse_slots: Arc<Mutex<[Option<String>; 16]>>,
    pub peer_cam_frames: Mutex<HashMap<String, (u32, u32, u64, Vec<u8>)>>,
    pub peer_rtts: Mutex<HashMap<String, u32>>,
    pub peer_ctrl_txs: Mutex<HashMap<String, mpsc::Sender<String>>>,
    pub peer_abr_targets: Mutex<HashMap<String, (u32, Instant)>>,
    pub peer_audio_cfg: Mutex<HashMap<String, (f32, bool)>>,
    pub local_cam_rgba: Arc<Mutex<Option<(u32, u32, u64, Vec<u8>)>>>,
    pub local_mic_tx: broadcast::Sender<MeshMediaPacket>,
    pub local_cam_tx: broadcast::Sender<MeshMediaPacket>,
    pub audio_tap_tx: broadcast::Sender<RoomAudioChunk>,
    pub is_presenting: AtomicBool,
    pub active_presenter_id: Mutex<Option<String>>,
    pub room_mode: Mutex<String>,
    pub remote_assist_member_id: Mutex<Option<String>>,
    local_cam_seq: AtomicU64,
}

impl RoomMeshContext {
    pub fn new() -> Arc<Self> {
        let (local_mic_tx, _) = broadcast::channel(128);
        let (local_cam_tx, _) = broadcast::channel(64);
        let (audio_tap_tx, _) = broadcast::channel(256);
        let reverse_slots: Arc<Mutex<[Option<String>; 16]>> =
            Arc::new(Mutex::new(std::array::from_fn(|_| None)));
        let tap_tx_clone = audio_tap_tx.clone();
        let rev_clone = Arc::clone(&reverse_slots);
        let mixer = VoiceMixer::new(Some(move |slot: i32, pcm: &[i16], ts_us: u64, speaking: bool| {
            if tap_tx_clone.receiver_count() == 0 {
                return;
            }
            if let Ok(idx) = usize::try_from(slot) {
                if let Some(speaker_id) = rev_clone.lock().unwrap().get(idx).and_then(|s| s.clone()) {
                    let _ = tap_tx_clone.send(RoomAudioChunk {
                        speaker_id,
                        ts_us,
                        speaking,
                        pcm_48k_mono: Arc::from(pcm),
                    });
                }
            }
        }));
        Arc::new(Self {
            local: Mutex::new(RoomLocalMedia::default()),
            voice_mixer: Mutex::new(mixer),
            slot_map: Mutex::new(HashMap::new()),
            reverse_slots,
            peer_cam_frames: Mutex::new(HashMap::new()),
            peer_rtts: Mutex::new(HashMap::new()),
            peer_ctrl_txs: Mutex::new(HashMap::new()),
            peer_abr_targets: Mutex::new(HashMap::new()),
            peer_audio_cfg: Mutex::new(HashMap::new()),
            local_cam_rgba: Arc::new(Mutex::new(None)),
            local_mic_tx,
            local_cam_tx,
            audio_tap_tx,
            is_presenting: AtomicBool::new(false),
            active_presenter_id: Mutex::new(None),
            room_mode: Mutex::new("meeting".to_string()),
            remote_assist_member_id: Mutex::new(None),
            local_cam_seq: AtomicU64::new(1),
        })
    }

    pub fn slot_for_peer(&self, peer_id: &str) -> Option<i32> {
        let mut map = self.slot_map.lock().unwrap();
        if let Some(&s) = map.get(peer_id) {
            return Some(s);
        }
        let mut rev = self.reverse_slots.lock().unwrap();
        for (idx, cell) in rev.iter_mut().enumerate() {
            if cell.is_none() {
                let s = idx as i32;
                *cell = Some(peer_id.to_string());
                map.insert(peer_id.to_string(), s);
                if let Some(&(gain, muted)) = self.peer_audio_cfg.lock().unwrap().get(peer_id) {
                    if let Some(ref mixer) = *self.voice_mixer.lock().unwrap() {
                        mixer.set_slot_audio(s, gain, muted);
                    }
                }
                return Some(s);
            }
        }
        None
    }

    pub fn release_peer(&self, peer_id: &str) {
        self.peer_cam_frames.lock().unwrap().remove(peer_id);
        self.peer_rtts.lock().unwrap().remove(peer_id);
        let slot = self.slot_map.lock().unwrap().remove(peer_id);
        if let Some(s) = slot {
            if let Ok(idx) = usize::try_from(s) {
                if let Some(cell) = self.reverse_slots.lock().unwrap().get_mut(idx) {
                    *cell = None;
                }
            }
            if let Some(ref mixer) = *self.voice_mixer.lock().unwrap() {
                mixer.clear_slot(s);
            }
        }
    }

    pub fn set_peer_audio(&self, peer_id: &str, gain: f32, muted: bool) {
        self.peer_audio_cfg
            .lock()
            .unwrap()
            .insert(peer_id.to_string(), (gain, muted));
        if let Some(&slot) = self.slot_map.lock().unwrap().get(peer_id) {
            if let Some(ref mixer) = *self.voice_mixer.lock().unwrap() {
                mixer.set_slot_audio(slot, gain, muted);
            }
        }
    }

    pub fn set_master_mute(&self, muted: bool) {
        if let Some(ref mixer) = *self.voice_mixer.lock().unwrap() {
            mixer.set_master_mute(muted);
        }
    }

    pub fn local_mic_level(&self) -> (i32, bool) {
        let guard = self.local.lock().unwrap();
        if !guard.mic_on {
            return (0, false);
        }
        guard
            .mic
            .as_ref()
            .map(|m| (m.level(), m.is_speaking()))
            .unwrap_or((0, false))
    }

    pub fn peer_mic_level(&self, peer_id: &str) -> i32 {
        let Some(&slot) = self.slot_map.lock().unwrap().get(peer_id) else {
            return 0;
        };
        self.voice_mixer
            .lock()
            .unwrap()
            .as_ref()
            .map(|m| m.slot_level(slot))
            .unwrap_or(0)
    }

    pub fn request_cam_idr(&self) {
        if let Some(ref cam) = self.local.lock().unwrap().cam {
            cam.request_idr();
        }
    }

    pub fn apply_media_req(
        self: &Arc<Self>,
        req: &RoomMediaReq,
        ws_tx: Option<&mpsc::Sender<String>>,
    ) -> Result<serde_json::Value, String> {
        let mut local = self.local.lock().unwrap();

        if let Some(ns) = req.noise_filter {
            local.noise_filter = ns;
        }
        if let Some(agc) = req.agc {
            local.agc = agc;
        }
        if let Some(vg) = req.vad_gate {
            local.vad_gate = vg;
        }
        if let Some(hr) = req.hand_raised {
            local.hand_raised = hr;
        }

        let mic_dev_changed = req
            .mic_device
            .as_ref()
            .is_some_and(|d| d.trim() != local.mic_device);
        if let Some(ref d) = req.mic_device {
            local.mic_device = d.trim().to_string();
        }

        let want_mic = req.mic_on.unwrap_or(local.mic_on);
        if want_mic && (!local.mic_on || mic_dev_changed || local.mic.is_none()) {
            local.mic = None;
            let tx_opus = self.local_mic_tx.clone();
            let tap_tx = self.audio_tap_tx.clone();
            let ns = local.noise_filter;
            let agc = local.agc;
            let vg = local.vad_gate;
            let dev_opt = if local.mic_device.is_empty() {
                None
            } else {
                Some(local.mic_device.as_str())
            };
            let mic = MicCapture::start(
                dev_opt,
                ns,
                agc,
                vg,
                move |opus: &[u8], ts_us: u64, speaking: bool| {
                    let _ = tx_opus.send(MeshMediaPacket {
                        kind: 4,
                        flags: if speaking { 1 } else { 0 },
                        codec: 0,
                        ts_us,
                        data: Arc::from(opus),
                    });
                },
                Some(move |pcm: &[i16], ts_us: u64, speaking: bool| {
                    if tap_tx.receiver_count() > 0 {
                        let _ = tap_tx.send(RoomAudioChunk {
                            speaker_id: "self".to_string(),
                            ts_us,
                            speaking,
                            pcm_48k_mono: Arc::from(pcm),
                        });
                    }
                }),
            )
            .ok_or_else(|| "Không mở được micro (kiểm tra quyền / thiết bị thu âm).".to_string())?;
            mic.set_muted(false);
            local.mic = Some(mic);
            local.mic_on = true;
        } else if !want_mic {
            local.mic = None;
            local.mic_on = false;
        } else if let Some(ref mic) = local.mic {
            mic.set_dsp(local.noise_filter, local.agc, local.vad_gate);
        }

        let cam_dev_changed = req
            .cam_device
            .as_ref()
            .is_some_and(|d| d.trim() != local.cam_device);
        if let Some(ref d) = req.cam_device {
            local.cam_device = d.trim().to_string();
        }
        let mut cam_cfg_changed = cam_dev_changed;
        if let Some(w) = req.cam_width {
            if w > 0 && w != local.cam_w {
                local.cam_w = w;
                cam_cfg_changed = true;
            }
        }
        if let Some(h) = req.cam_height {
            if h > 0 && h != local.cam_h {
                local.cam_h = h;
                cam_cfg_changed = true;
            }
        }
        if let Some(fps) = req.cam_fps {
            if fps > 0 && fps != local.cam_fps {
                local.cam_fps = fps;
                cam_cfg_changed = true;
            }
        }
        if let Some(br) = req.cam_bitrate {
            if br > 0 && br != local.cam_bitrate {
                local.cam_bitrate = br;
                cam_cfg_changed = true;
            }
        }

        let want_cam = req.cam_on.unwrap_or(local.cam_on);
        if want_cam && (!local.cam_on || cam_cfg_changed || local.cam.is_none()) {
            local.cam = None;
            let chosen_dev = if !local.cam_device.is_empty() {
                local.cam_device.clone()
            } else {
                lantern_client::list_cam_devices()
                    .into_iter()
                    .next()
                    .map(|d| d.id)
                    .ok_or_else(|| "Không tìm thấy webcam nào trên máy.".to_string())?
            };
            local.cam_device = chosen_dev.clone();
            let tx_h264 = self.local_cam_tx.clone();
            let preview_cell = Arc::clone(&self.local_cam_rgba);
            let self_weak = Arc::downgrade(self);
            let cam = CamCapture::start(
                &chosen_dev,
                local.cam_w,
                local.cam_h,
                local.cam_fps,
                local.cam_bitrate,
                move |pkt: &[u8], is_key: bool, ts_us: u64| {
                    let _ = tx_h264.send(MeshMediaPacket {
                        kind: 3,
                        flags: if is_key { 1 } else { 0 },
                        codec: 1,
                        ts_us,
                        data: Arc::from(pkt),
                    });
                },
                Some(move |rgba: &[u8], w: u32, h: u32, _ts_us: u64| {
                    let seq = self_weak
                        .upgrade()
                        .map(|s| s.local_cam_seq.fetch_add(1, Ordering::Relaxed) + 1)
                        .unwrap_or(1);
                    *preview_cell.lock().unwrap() = Some((w, h, seq, rgba.to_vec()));
                }),
            )
            .ok_or_else(|| "Không mở được camera (thiết bị bận hoặc không hỗ trợ).".to_string())?;
            local.cam = Some(cam);
            local.cam_on = true;
        } else if !want_cam {
            local.cam = None;
            local.cam_on = false;
            *self.local_cam_rgba.lock().unwrap() = None;
        }

        let msg = serde_json::json!({
            "type": "media_state",
            "mic_on": local.mic_on,
            "cam_on": local.cam_on,
            "hand_raised": local.hand_raised,
            "noise_filter": local.noise_filter,
        });
        if let Some(tx) = ws_tx {
            let _ = tx.try_send(msg.to_string());
        }
        Ok(serde_json::json!({
            "ok": true,
            "mic_on": local.mic_on,
            "cam_on": local.cam_on,
            "hand_raised": local.hand_raised,
            "noise_filter": local.noise_filter,
            "mic_device": local.mic_device,
            "cam_device": local.cam_device,
        }))
    }

    pub fn shutdown(&self) {
        {
            let mut local = self.local.lock().unwrap();
            local.mic = None;
            local.cam = None;
            local.mic_on = false;
            local.cam_on = false;
        }
        *self.local_cam_rgba.lock().unwrap() = None;
        self.peer_cam_frames.lock().unwrap().clear();
        self.peer_rtts.lock().unwrap().clear();
        *self.voice_mixer.lock().unwrap() = None;
    }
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
    pub mesh: Arc<RoomMeshContext>,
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

#[derive(Serialize)]
struct RoomP2pFailed {
    #[serde(rename = "type")]
    kind: String,
    target_id: String,
    session_token_hex: String,
    error: String,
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

type PresenterPeersMap = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

#[allow(clippy::too_many_arguments)]
fn spawn_room_presenter_p2p_peer(
    state: AppState,
    coord_url: &str,
    room_code: &str,
    viewer_id: String,
    hello: RoomP2pHello,
    ws_text_tx: mpsc::Sender<String>,
    presenter_peers: &PresenterPeersMap,
    session_cancel: Arc<AtomicBool>,
) {
    let token_bytes = match hex::decode(&hello.session_token_hex) {
        Ok(b) if b.len() == 16 => b,
        _ => return,
    };
    let mut token = [0u8; 16];
    token.copy_from_slice(&token_bytes);
    let key = derive_room_p2p_key(room_code, &hello.session_token_hex);

    let peer_cancel = Arc::new(AtomicBool::new(false));
    {
        let mut peers = presenter_peers.lock().unwrap();
        if let Some(prev) = peers.remove(&viewer_id) {
            prev.store(true, Ordering::Release);
        }
        if peers.len() >= 16 {
            return;
        }
        peers.insert(viewer_id.clone(), Arc::clone(&peer_cancel));
    }

    let local_only = is_local_coord(coord_url);
    let peers_map = Arc::clone(presenter_peers);
    let peer_cancel_bg = Arc::clone(&peer_cancel);

    tokio::spawn(async move {
        let sockets = match PunchSockets::bind(local_only).await {
            Ok(s) => s,
            Err(_) => {
                let mut peers = peers_map.lock().unwrap();
                if peers.get(&viewer_id).is_some_and(|c| Arc::ptr_eq(c, &peer_cancel_bg)) {
                    peers.remove(&viewer_id);
                }
                return;
            }
        };
        let consent = state.consent.lock().unwrap().clone();
        let udp_candidates = if hello.udp_candidates.is_empty() {
            Vec::new()
        } else {
            gather_udp_candidates(&sockets, local_only, &consent).await
        };

        let offer = RoomP2pOffer {
            kind: "room_p2p_offer".to_string(),
            target_id: viewer_id.clone(),
            from_id: None,
            session_token_hex: hello.session_token_hex.clone(),
            udp_candidates,
        };
        if let Ok(txt) = serde_json::to_string(&offer) {
            let _ = ws_text_tx.send(txt).await;
        }

        let punch = if !hello.udp_candidates.is_empty()
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            let res = punch_dual_stack_candidates(
                sockets,
                &hello.udp_candidates,
                &token,
                Duration::from_millis(5500),
                !local_only,
            )
            .await
            .ok();
            tracing::info!(
                viewer_id = %viewer_id,
                cands = hello.udp_candidates.len(),
                success = res.is_some(),
                "room presenter P2P punch finished"
            );
            res
        } else {
            None
        };

        let Some(punch) = punch else {
            let fail = RoomP2pFailed {
                kind: "room_p2p_failed".to_string(),
                target_id: viewer_id.clone(),
                session_token_hex: hello.session_token_hex,
                error: "Không đục lỗ P2P UDP trực tiếp tới người xem (NAT chặn).".to_string(),
            };
            if let Ok(txt) = serde_json::to_string(&fail) {
                let _ = ws_text_tx.send(txt).await;
            }
            let mut peers = peers_map.lock().unwrap();
            if peers.get(&viewer_id).is_some_and(|c| Arc::ptr_eq(c, &peer_cancel_bg)) {
                peers.remove(&viewer_id);
            }
            return;
        };
        let sock = punch.socket;

        let ready = RoomP2pReady {
            kind: "room_p2p_ready".to_string(),
            target_id: viewer_id.clone(),
            from_id: None,
            session_token_hex: hello.session_token_hex,
            transport: "p2p-udp".to_string(),
            rtt_ms: punch.rtt_ms,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_text_tx.send(txt).await;
        }

        if let Some(host) = state.host.lock().unwrap().as_ref() {
            if host.telemetry().session_active {
                host.request_idr();
            }
        }

        let mut rx = state.web_tx.subscribe();
        let tx_seq = AtomicU64::new(1);
        let mut frame_id = 1u32;
        let mut awaiting_idr = true;
        let mut last_idr_req = tokio::time::Instant::now() - Duration::from_secs(5);
        let mut buf = [0u8; 2048];
        let mut keepalive = tokio::time::interval(Duration::from_secs(2));

        while !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let pkt = &buf[..n];
                    if n >= 25 && &pkt[..8] == b"LNTPUNCH" && pkt[8] == 0x01 {
                        let mut ack = pkt[..n.min(29)].to_vec();
                        ack[8] = 0x02;
                        let _ = sock.send_to(&ack, from).await;
                    }
                }
                frame_res = rx.recv() => match frame_res {
                    Ok(frame) => {
                        if frame.kind == 2 && !state.policy.lock().unwrap().allow_audio {
                            continue;
                        }
                        if frame.kind == 1 {
                            if (frame.flags & 1) != 0 {
                                awaiting_idr = false;
                            } else if awaiting_idr {
                                continue;
                            }
                        }
                        let fid = frame_id;
                        frame_id = frame_id.wrapping_add(1);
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
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                                let _ = sock.send_to(&enc, punch.peer_addr).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        awaiting_idr = true;
                        if last_idr_req.elapsed() >= Duration::from_millis(400) {
                            last_idr_req = tokio::time::Instant::now();
                            if let Some(host) = state.host.lock().unwrap().as_ref() {
                                host.request_idr();
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = keepalive.tick() => {
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                    if let Some(enc) = encrypt_udp_packet(&key, DIR_HOST_TO_CLIENT, seq, &lp) {
                        let _ = sock.send_to(&enc, punch.peer_addr).await;
                    }
                }
            }
        }

        let mut peers = peers_map.lock().unwrap();
        if peers.get(&viewer_id).is_some_and(|c| Arc::ptr_eq(c, &peer_cancel_bg)) {
            peers.remove(&viewer_id);
        }
    });
}

#[derive(Default)]
struct MeshSignalSlot {
    buffered: VecDeque<String>,
    tx: Option<mpsc::UnboundedSender<String>>,
}

type PendingMeshOffers = Arc<Mutex<HashMap<String, (String, oneshot::Sender<RoomP2pOffer>)>>>;
type MeshSignalMap = Arc<Mutex<HashMap<(String, String), MeshSignalSlot>>>;
type MeshPeersMap = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

fn push_mesh_signal(map: &MeshSignalMap, peer_id: String, tok: String, val: String) {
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

fn subscribe_mesh_signal(
    map: &MeshSignalMap,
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
async fn send_lp_chunks(
    sock: &UdpSocket,
    peer_addr: SocketAddr,
    key: &[u8; 16],
    send_dir: u32,
    tx_seq: &AtomicU64,
    frame_id: &mut u32,
    kind: u8,
    flags: u8,
    codec: u8,
    ts_us: u64,
    data: &[u8],
    fec_pct: u8,
    is_turn: bool,
) {
    let fid = *frame_id;
    *frame_id = frame_id.wrapping_add(1).max(1);
    let chunks: Vec<&[u8]> = data.chunks(MAX_UDP_CHUNK_PAYLOAD).collect();
    let total = chunks.len().max(1) as u16;
    let timed_pace = kind == 1 && (is_turn || chunks.len() > 16);
    let yield_pace = kind == 1 && !timed_pace && chunks.len() > 8;
    for (idx, chunk) in chunks.iter().enumerate() {
        let lp = build_lp_packet(
            PKT_MEDIA,
            flags,
            fid,
            idx as u16,
            total,
            kind,
            codec,
            ts_us,
            chunk,
        );
        let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
        if let Some(enc) = encrypt_udp_packet(key, send_dir, seq, &lp) {
            let _ = sock.send_to(&enc, peer_addr).await;
        }
        if idx + 1 < chunks.len() {
            if timed_pace && (idx % 6) == 5 {
                tokio::time::sleep(Duration::from_micros(450)).await;
            } else if yield_pace && (idx & 7) == 7 {
                tokio::task::yield_now().await;
            }
        }
    }
    if fec_pct > 0 && kind == 1 {
        let m = lantern_net::fec::parity_count_for_frame(
            chunks.len(),
            fec_pct,
            (flags & 1) != 0,
            false,
        );
        if m > 0 {
            let shard_len = chunks.iter().map(|c| c.len()).max().unwrap_or(0);
            let parities = lantern_net::fec::rs_encode_parity(&chunks, shard_len, m);
            let orig_len_le = (data.len() as u32).to_le_bytes();
            let parity_len = parities.len();
            for (p_idx, parity) in parities.into_iter().enumerate() {
                let mut fec_pl = Vec::with_capacity(
                    lantern_net::fec::FEC_SUBHDR_LEN + parity.len(),
                );
                fec_pl.push(m as u8);
                fec_pl.push(0);
                fec_pl.extend_from_slice(&orig_len_le);
                fec_pl.extend_from_slice(&parity);
                let lp = build_lp_packet(
                    PKT_FEC,
                    flags,
                    fid,
                    p_idx as u16,
                    total,
                    kind,
                    codec,
                    ts_us,
                    &fec_pl,
                );
                let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                if let Some(enc) = encrypt_udp_packet(key, send_dir, seq, &lp) {
                    let _ = sock.send_to(&enc, peer_addr).await;
                }
                if is_turn && parity_len > 4 && (p_idx & 3) == 3 && p_idx + 1 < parity_len {
                    tokio::time::sleep(Duration::from_micros(450)).await;
                }
            }
        }
    }
}

async fn send_mesh_packet(
    sock: &UdpSocket,
    peer_addr: SocketAddr,
    key: &[u8; 16],
    send_dir: u32,
    tx_seq: &AtomicU64,
    frame_id: &mut u32,
    pkt: &MeshMediaPacket,
) {
    send_lp_chunks(
        sock,
        peer_addr,
        key,
        send_dir,
        tx_seq,
        frame_id,
        pkt.kind,
        pkt.flags,
        pkt.codec,
        pkt.ts_us,
        &pkt.data,
        0,
        false,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
fn spawn_room_mesh_peer(
    state: AppState,
    mesh: Arc<RoomMeshContext>,
    coord_url: &str,
    room_code: &str,
    peer_id: String,
    incoming_hello: Option<RoomP2pHello>,
    ws_text_tx: mpsc::Sender<String>,
    from_room_tx: broadcast::Sender<RemoteWsMsg>,
    pending_offers: &PendingMeshOffers,
    turn_signals: &MeshSignalMap,
    ready_signals: &MeshSignalMap,
    mesh_peers: &MeshPeersMap,
    session_cancel: Arc<AtomicBool>,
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

    let local_only = is_local_coord(coord_url);
    let room_code_owned = room_code.to_string();
    let pending_owned = Arc::clone(pending_offers);
    let turn_sigs_owned = Arc::clone(turn_signals);
    let ready_sigs_owned = Arc::clone(ready_signals);
    let peers_map = Arc::clone(mesh_peers);
    let peer_cancel_bg = Arc::clone(&peer_cancel);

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

        if mesh.peer_rtts.lock().unwrap().is_empty() {
            let _ = from_room_tx.send(RemoteWsMsg::Text(
                serde_json::json!({
                    "type": "room_media_transport",
                    "transport": "p2p-connecting",
                    "peer_id": peer_id,
                })
                .to_string(),
            ));
        }

        let consent = state.consent.lock().unwrap().clone();
        let turn_cfg = state.turn_config.lock().unwrap().clone();
        let mut connected: Option<(Arc<UdpSocket>, String, u32, SocketAddr)> = None;
        let mut used_turn = false;
        let mut active_turn_cancel: Option<Arc<AtomicBool>> = None;
        let mut turn_token_hex: Option<String> = None;
        let mut fail_err = "Không nối được P2P UDP phòng họp trực tiếp (NAT chặn).".to_string();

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
                    fail_err = format!("Không mở được UDP socket P2P: {e}");
                    if mesh.peer_rtts.lock().unwrap().is_empty() {
                        let _ = from_room_tx.send(RemoteWsMsg::Text(
                            serde_json::json!({
                                "type": "room_media_transport",
                                "transport": "p2p-failed",
                                "error": fail_err,
                            })
                            .to_string(),
                        ));
                    }
                    cleanup_peer(None, None);
                    return;
                }
            };
            let cands = if hello.udp_candidates.is_empty() {
                Vec::new()
            } else {
                gather_udp_candidates(&sockets, local_only, &consent).await
            };
            let offer = RoomP2pOffer {
                kind: "room_mesh_offer".to_string(),
                target_id: peer_id.clone(),
                from_id: None,
                session_token_hex: hello.session_token_hex.clone(),
                udp_candidates: cands,
            };
            if let Ok(txt) = serde_json::to_string(&offer) {
                let _ = ws_text_tx.send(txt).await;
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
            let mut tok = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut tok);
            let tok_hex = hex::encode(tok);
            let sockets = match PunchSockets::bind(local_only).await {
                Ok(s) => Some(s),
                Err(e) => {
                    fail_err = format!("Không mở được UDP socket P2P: {e}");
                    None
                }
            };
            if let Some(sockets) = sockets {
                let cands = gather_udp_candidates(&sockets, local_only, &consent).await;
                let (otx, orx) = oneshot::channel::<RoomP2pOffer>();
                pending_owned
                    .lock()
                    .unwrap()
                    .insert(peer_id.clone(), (tok_hex.clone(), otx));
                let hello = RoomP2pHello {
                    kind: "room_mesh_hello".to_string(),
                    target_id: peer_id.clone(),
                    from_id: None,
                    session_token_hex: tok_hex.clone(),
                    udp_candidates: cands,
                };
                if let Ok(txt) = serde_json::to_string(&hello) {
                    if ws_text_tx.send(txt).await.is_err() {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        cleanup_peer(Some(&tok_hex), None);
                        return;
                    }
                }
                match tokio::time::timeout(Duration::from_secs(7), orx).await {
                    Ok(Ok(offer)) => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        if peer_cancel_bg.load(Ordering::Acquire) || session_cancel.load(Ordering::Acquire) {
                            cleanup_peer(Some(&tok_hex), None);
                            return;
                        }
                        if let Ok(DualPunchSuccess { socket, peer_addr, rtt_ms }) = punch_dual_stack_candidates(
                            sockets,
                            &offer.udp_candidates,
                            &tok,
                            Duration::from_millis(3500),
                            !local_only,
                        )
                        .await
                        {
                            connected = Some((socket, tok_hex, rtt_ms, peer_addr));
                        } else {
                            turn_token_hex = Some(tok_hex);
                        }
                    }
                    _ => {
                        pending_owned.lock().unwrap().remove(&peer_id);
                        fail_err = "Hết thời gian chờ ứng viên P2P UDP từ thành viên phòng.".to_string();
                    }
                }
            }
        }

        if connected.is_none()
            && crate::wan_tunnel::turn_allowed_for_coord(local_only, &turn_cfg)
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Some(tok_hex) = turn_token_hex.take() {
                if let Ok(tb) = hex::decode(&tok_hex) {
                    if tb.len() == 16 {
                        let mut tok = [0u8; 16];
                        tok.copy_from_slice(&tb);
                        if turn_cfg.relay_enabled() && mesh.peer_rtts.lock().unwrap().is_empty() {
                            let _ = from_room_tx.send(RemoteWsMsg::Text(
                                serde_json::json!({
                                    "type": "room_media_transport",
                                    "transport": "turn-connecting",
                                    "peer_id": peer_id,
                                })
                                .to_string(),
                            ));
                        }
                        let mut turn_rx = subscribe_mesh_signal(&turn_sigs_owned, &peer_id, &tok_hex);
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
                                if let Ok(txt) = serde_json::to_string(&turn_msg) {
                                    let _ = ws_text_tx.send(txt).await;
                                }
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
                                        fail_err = "Kết nối TURN Relay thất bại.".to_string();
                                    }
                                } else {
                                    fail_err = "Không nhận được địa chỉ TURN Relay từ thành viên.".to_string();
                                }
                            } else {
                                fail_err = "Không khởi tạo được UDP relay qua TURN của bạn.".to_string();
                            }
                        } else {
                            fail_err = turn_cfg.connection_failure_message().to_string();
                        }
                        if connected.is_none() {
                            let fail = RoomP2pFailed {
                                kind: "room_mesh_failed".to_string(),
                                target_id: peer_id.clone(),
                                session_token_hex: tok_hex.clone(),
                                error: fail_err.clone(),
                            };
                            if let Ok(txt) = serde_json::to_string(&fail) {
                                let _ = ws_text_tx.send(txt).await;
                            }
                            cleanup_peer(Some(&tok_hex), active_turn_cancel.take());
                            if mesh.peer_rtts.lock().unwrap().is_empty() {
                                let _ = from_room_tx.send(RemoteWsMsg::Text(
                                    serde_json::json!({
                                        "type": "room_media_transport",
                                        "transport": "p2p-failed",
                                        "error": fail_err,
                                    })
                                    .to_string(),
                                ));
                            }
                            return;
                        }
                    }
                }
            }
        }

        let Some((mut sock, token_hex, mut rtt_ms, mut peer_addr)) = connected else {
            tracing::info!(peer_id = %peer_id, initiator = is_initiator, "room mesh P2P/TURN failed: {fail_err}");
            if mesh.peer_rtts.lock().unwrap().is_empty() {
                let _ = from_room_tx.send(RemoteWsMsg::Text(
                    serde_json::json!({
                        "type": "room_media_transport",
                        "transport": "p2p-failed",
                        "error": fail_err,
                    })
                    .to_string(),
                ));
            }
            cleanup_peer(None, active_turn_cancel.take());
            return;
        };

        // Cross-region Smart Path Probing (only when Direct P2P RTT >= 60 ms).
        if !used_turn
            && crate::wan_tunnel::turn_allowed_for_coord(local_only, &turn_cfg)
            && !peer_cancel_bg.load(Ordering::Acquire)
            && !session_cancel.load(Ordering::Acquire)
        {
            if let Ok(tb) = hex::decode(&token_hex) {
                if tb.len() == 16 {
                    let mut tok = [0u8; 16];
                    tok.copy_from_slice(&tb);
                    let mut turn_rx = subscribe_mesh_signal(&turn_sigs_owned, &peer_id, &token_hex);
                    let mut ready_rx = subscribe_mesh_signal(&ready_sigs_owned, &peer_id, &token_hex);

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
                            if let Ok(txt) = serde_json::to_string(&start_msg) {
                                let _ = ws_text_tx.send(txt).await;
                            }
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
                                if let Ok(txt) = serde_json::to_string(&turn_msg) {
                                    let _ = ws_text_tx.send(txt).await;
                                }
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
                            if let Ok(txt) = serde_json::to_string(&abort_msg) {
                                let _ = ws_text_tx.send(txt).await;
                            }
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
        let key = derive_room_p2p_key(&format!("mesh:{room_code_owned}"), &token_hex);
        mesh.peer_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);
        mesh.request_cam_idr();
        let ready = RoomP2pReady {
            kind: "room_mesh_ready".to_string(),
            target_id: peer_id.clone(),
            from_id: None,
            session_token_hex: token_hex.clone(),
            transport: tr_name.to_string(),
            rtt_ms,
        };
        if let Ok(txt) = serde_json::to_string(&ready) {
            let _ = ws_text_tx.send(txt).await;
        }
        let _ = from_room_tx.send(RemoteWsMsg::Text(
            serde_json::json!({
                "type": "room_media_transport",
                "transport": tr_name,
                "rtt_ms": rtt_ms,
                "peer_id": peer_id,
            })
            .to_string(),
        ));
        let turn_cap = if used_turn {
            Some(turn_cfg.effective_turn_bitrate_cap())
        } else {
            None
        };
        if mesh.active_presenter_id.lock().unwrap().as_deref() == Some(peer_id.as_str()) {
            let _ = ws_text_tx.send(r#"{"t":"idr"}"#.to_string()).await;
            if let Some(cap) = turn_cap {
                let _ = ws_text_tx.send(format!(r#"{{"t":"abr","kbps":{cap}}}"#)).await;
            }
        }
        if mesh.is_presenting.load(Ordering::Acquire) {
            if let Some(host) = state.host.lock().unwrap().as_ref() {
                if let Some(cap) = turn_cap {
                    host.set_web_bitrate(cap);
                }
                if host.telemetry().session_active {
                    host.request_idr();
                }
            }
        }
        tracing::info!(peer_id = %peer_id, rtt_ms = rtt_ms, peer_addr = %peer_addr, initiator = is_initiator, "room mesh P2P connected");

        let (send_dir, recv_dir) = if is_initiator {
            (DIR_CLIENT_TO_HOST, DIR_HOST_TO_CLIENT)
        } else {
            (DIR_HOST_TO_CLIENT, DIR_CLIENT_TO_HOST)
        };
        let tx_seq = AtomicU64::new(1);
        let mut frame_ids = [1u32; 8];
        let mut mic_rx = mesh.local_mic_tx.subscribe();
        let mut cam_rx = mesh.local_cam_tx.subscribe();
        let mut screen_rx = state.web_tx.subscribe();
        let mut reasm = UdpFrameReassembler::new();
        let mut abr = lantern_net::abr::AbrController::new(turn_cap.unwrap_or(6_000));
        let ping_base = Instant::now();
        let mut pending_ping: Option<(u64, Instant)> = None;
        let mut peer_fec_pct = 0u8;
        let (peer_ctrl_tx, mut peer_ctrl_rx) = mpsc::channel::<String>(64);
        mesh.peer_ctrl_txs
            .lock()
            .unwrap()
            .insert(peer_id.clone(), peer_ctrl_tx);
        let (cam_dec_tx, cam_dec_rx) = std::sync::mpsc::sync_channel::<(bool, i32, Vec<u8>)>(2);
        {
            let mesh_cam = Arc::clone(&mesh);
            let peer_cam_id = peer_id.clone();
            std::thread::spawn(move || {
                let mut cam_dec: Option<MemVideoDecoder> = None;
                let mut awaiting_cam_idr = true;
                let mut cam_frame_seq = 1u64;
                while let Ok((is_key, raw_codec, payload)) = cam_dec_rx.recv() {
                    if awaiting_cam_idr && !is_key {
                        continue;
                    }
                    // Desktop & Android room cameras send H.264 with codec=1; MemVideoDecoder uses 0=H.264, 1=HEVC.
                    let dec_codec = if raw_codec == 1 { 0 } else { raw_codec };
                    if cam_dec.as_ref().map(|d| d.codec_id() != dec_codec).unwrap_or(true) {
                        cam_dec = MemVideoDecoder::new(dec_codec);
                    }
                    if let Some(ref mut d) = cam_dec {
                        if let Some((w, h, rgba)) = d.decode_rgba(&payload) {
                            awaiting_cam_idr = false;
                            mesh_cam.peer_cam_frames.lock().unwrap().insert(
                                peer_cam_id.clone(),
                                (w, h, cam_frame_seq, rgba),
                            );
                            cam_frame_seq = cam_frame_seq.wrapping_add(1);
                        }
                    }
                }
            });
        }
        let mut awaiting_screen_idr = true;
        let mut was_presenting = mesh.is_presenting.load(Ordering::Acquire);
        let mut last_screen_idr_req = tokio::time::Instant::now() - Duration::from_secs(5);
        let mut last_rx = Instant::now();
        let mut buf = [0u8; 4096];
        let mut keepalive = tokio::time::interval(Duration::from_secs(3));
        let mut abr_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_millis(500),
        );
        let (dummy_reply_tx, _dummy_reply_rx) = mpsc::channel::<String>(4);

        while !peer_cancel_bg.load(Ordering::Acquire) && !session_cancel.load(Ordering::Acquire) {
            tokio::select! {
                res = sock.recv_from(&mut buf) => {
                    let Ok((n, from)) = res else { break; };
                    let pkt = &buf[..n];
                    if n >= 25 && &pkt[..8] == b"LNTPUNCH" && pkt[8] == 0x01 {
                        let mut ack = pkt[..n.min(29)].to_vec();
                        ack[8] = 0x02;
                        let _ = sock.send_to(&ack, from).await;
                        continue;
                    }
                    if let Some(pt) = decrypt_udp_packet(&key, recv_dir, pkt) {
                        last_rx = Instant::now();
                        if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && pt[2] == PKT_CTRL {
                            if let Ok(txt) = std::str::from_utf8(&pt[LP_HEADER_LEN..]) {
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(txt) {
                                    match v.get("t").and_then(|x| x.as_str()) {
                                        Some("ping") => {
                                            if let Some(ts) = v.get("ts").and_then(|x| {
                                                x.as_u64().or_else(|| x.as_f64().map(|f| f as u64))
                                            }) {
                                                let pong = format!(r#"{{"t":"pong","ts":{ts}}}"#);
                                                let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, pong.as_bytes());
                                                let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                                                if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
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
                                                        mesh.peer_rtts.lock().unwrap().insert(peer_id.clone(), rtt_ms);
                                                        pending_ping = None;
                                                    }
                                                }
                                            }
                                        }
                                        Some("fec") => {
                                            if let Some(pct) = v.get("pct").and_then(|x| x.as_u64()) {
                                                peer_fec_pct = pct.min(35) as u8;
                                            }
                                        }
                                        Some("idr") => {
                                            if mesh.is_presenting.load(Ordering::Acquire)
                                                && last_screen_idr_req.elapsed() >= Duration::from_millis(400)
                                            {
                                                last_screen_idr_req = tokio::time::Instant::now();
                                                if let Some(host) = state.host.lock().unwrap().as_ref() {
                                                    host.request_idr();
                                                }
                                            }
                                        }
                                        Some("abr") => {
                                            if mesh.is_presenting.load(Ordering::Acquire) {
                                                if let Some(kbps) = v.get("kbps").and_then(|x| x.as_u64()) {
                                                    let capped = match turn_cap {
                                                        Some(c) => (kbps as u32).min(c),
                                                        None => kbps as u32,
                                                    };
                                                    let now = Instant::now();
                                                    let eff_min = {
                                                        let mut targets = mesh.peer_abr_targets.lock().unwrap();
                                                        targets.insert(peer_id.clone(), (capped, now));
                                                        targets.retain(|_, (_, ts)| now.duration_since(*ts) < Duration::from_secs(10));
                                                        targets.values().map(|(k, _)| *k).min().unwrap_or(capped)
                                                    };
                                                    if let Some(host) = state.host.lock().unwrap().as_ref() {
                                                        host.set_web_bitrate(eff_min.max(400));
                                                    }
                                                }
                                            }
                                        }
                                        Some("abs" | "rel" | "btn" | "key" | "wheel" | "text" | "clip" | "pad") => {
                                            if mesh.is_presenting.load(Ordering::Acquire) {
                                                let room_mode = mesh.room_mode.lock().unwrap().clone();
                                                let assist_id = mesh.remote_assist_member_id.lock().unwrap().clone();
                                                let allow_control = room_mode == "remote_control"
                                                    || assist_id.as_deref() == Some(peer_id.as_str());
                                                let view_only = !allow_control || state.policy.lock().unwrap().strict_mode;
                                                crate::ws::handle_browser_cmd(&state, txt, &dummy_reply_tx, view_only);
                                            }
                                        }
                                        Some("start") => {
                                            if mesh.is_presenting.load(Ordering::Acquire) {
                                                crate::ws::handle_browser_cmd(&state, txt, &dummy_reply_tx, true);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        } else if pt.len() >= LP_HEADER_LEN && &pt[..2] == LP_MAGIC && (pt[2] == PKT_MEDIA || pt[2] == PKT_FEC) {
                            let frame_opt = if pt[2] == PKT_MEDIA {
                                reasm.push_media_chunk_wire(&pt)
                            } else {
                                reasm.push_fec_chunk_wire(&pt)
                            };
                            if let Some(frame_bytes) = frame_opt {
                                if frame_bytes.len() > 12 {
                                    let kind = frame_bytes[0];
                                    let flags = frame_bytes[1];
                                    let codec = frame_bytes[2] as i32;
                                    let ts_us = u64::from_le_bytes(frame_bytes[4..12].try_into().unwrap_or([0; 8]));
                                    if kind == 1 || kind == 2 {
                                        if mesh.active_presenter_id.lock().unwrap().as_deref() == Some(peer_id.as_str()) {
                                            let _ = from_room_tx.send(RemoteWsMsg::Binary(frame_bytes));
                                        }
                                    } else if kind == 4 {
                                        let payload = &frame_bytes[12..];
                                        if let Some(slot) = mesh.slot_for_peer(&peer_id) {
                                            if let Some(ref mixer) = *mesh.voice_mixer.lock().unwrap() {
                                                let _ = mixer.push_opus(slot, payload, ts_us);
                                            }
                                        }
                                    } else if kind == 3 {
                                        let is_key = (flags & 1) != 0;
                                        let _ = cam_dec_tx.try_send((is_key, codec, frame_bytes[12..].to_vec()));
                                    }
                                }
                            }
                        }
                    }
                }
                ctrl_opt = peer_ctrl_rx.recv() => {
                    if let Some(txt) = ctrl_opt {
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, txt.as_bytes());
                        let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                        if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                            let _ = sock.send_to(&enc, peer_addr).await;
                        }
                    }
                }
                mic_res = mic_rx.recv() => match mic_res {
                    Ok(pkt) => {
                        let slot = (pkt.kind as usize).min(frame_ids.len() - 1);
                        send_mesh_packet(&sock, peer_addr, &key, send_dir, &tx_seq, &mut frame_ids[slot], &pkt).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                cam_res = cam_rx.recv() => match cam_res {
                    Ok(pkt) => {
                        let slot = (pkt.kind as usize).min(frame_ids.len() - 1);
                        send_mesh_packet(&sock, peer_addr, &key, send_dir, &tx_seq, &mut frame_ids[slot], &pkt).await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        mesh.request_cam_idr();
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                screen_res = screen_rx.recv() => match screen_res {
                    Ok(frame) => {
                        if !mesh.is_presenting.load(Ordering::Acquire) {
                            was_presenting = false;
                            continue;
                        }
                        if !was_presenting {
                            was_presenting = true;
                            awaiting_screen_idr = true;
                            if let Some(host) = state.host.lock().unwrap().as_ref() {
                                if let Some(cap) = turn_cap {
                                    host.set_web_bitrate(cap);
                                }
                                host.request_idr();
                            }
                        }
                        if frame.kind == 2 && !state.policy.lock().unwrap().allow_audio {
                            continue;
                        }
                        if frame.kind == 1 {
                            if (frame.flags & 1) != 0 {
                                awaiting_screen_idr = false;
                            } else if awaiting_screen_idr {
                                continue;
                            }
                        }
                        let slot = (frame.kind as usize).min(frame_ids.len() - 1);
                        send_lp_chunks(
                            &sock,
                            peer_addr,
                            &key,
                            send_dir,
                            &tx_seq,
                            &mut frame_ids[slot],
                            frame.kind,
                            frame.flags,
                            frame.codec,
                            frame.ts_us,
                            &frame.data,
                            peer_fec_pct,
                            used_turn,
                        )
                        .await;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        awaiting_screen_idr = true;
                        if mesh.is_presenting.load(Ordering::Acquire)
                            && last_screen_idr_req.elapsed() >= Duration::from_millis(400)
                        {
                            last_screen_idr_req = tokio::time::Instant::now();
                            if let Some(host) = state.host.lock().unwrap().as_ref() {
                                host.request_idr();
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = abr_tick.tick() => {
                    let snap = reasm.take_loss_snapshot();
                    let is_watching_presenter = mesh.active_presenter_id.lock().unwrap().as_deref() == Some(peer_id.as_str());
                    if is_watching_presenter {
                        let now = Instant::now();
                        let ts = ping_base.elapsed().as_millis() as u64;
                        let ping_txt = format!(r#"{{"t":"ping","ts":{ts}}}"#);
                        let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, ping_txt.as_bytes());
                        let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                        if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                            if sock.send_to(&enc, peer_addr).await.is_ok() {
                                pending_ping = Some((ts, now));
                            }
                        }
                        let dec = abr.on_interval(snap, now);
                        if let Some(kbps) = dec.new_bitrate_kbps {
                            let eff = lantern_net::abr::AbrController::video_kbps_for_fec(kbps, dec.fec_pct);
                            let abr_txt = format!(r#"{{"t":"abr","kbps":{eff}}}"#);
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, abr_txt.as_bytes());
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                        if dec.request_idr {
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, br#"{"t":"idr"}"#);
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                        if let Some(fec_pct) = dec.new_fec_pct {
                            let fec_txt = format!(r#"{{"t":"fec","pct":{fec_pct}}}"#);
                            let lp = build_lp_packet(PKT_CTRL, 0, 0, 0, 1, 0, 0, 0, fec_txt.as_bytes());
                            let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                            if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                                let _ = sock.send_to(&enc, peer_addr).await;
                            }
                        }
                    }
                }
                _ = keepalive.tick() => {
                    if last_rx.elapsed() >= Duration::from_secs(25) {
                        break;
                    }
                    let lp = build_lp_packet(PKT_KEEPALIVE, 0, 0, 0, 1, 0, 0, 0, &[]);
                    let seq = tx_seq.fetch_add(1, Ordering::Relaxed);
                    if let Some(enc) = encrypt_udp_packet(&key, send_dir, seq, &lp) {
                        let _ = sock.send_to(&enc, peer_addr).await;
                    }
                }
            }
        }

        mesh.peer_rtts.lock().unwrap().remove(&peer_id);
        mesh.peer_ctrl_txs.lock().unwrap().remove(&peer_id);
        mesh.peer_abr_targets.lock().unwrap().remove(&peer_id);
        cleanup_peer(Some(&token_hex), active_turn_cancel);
    });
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

fn extract_room_member_id(m: &serde_json::Value) -> Option<&str> {
    m.get("id").or_else(|| m.get("member_id")).and_then(|id| id.as_str())
}

pub(crate) fn stop_room_only_host(state: &AppState) {
    let wan_active = state
        .wan_agent_cancel
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|c| !c.load(Ordering::Acquire));
    if wan_active || state.host_device_code.lock().unwrap().is_some() {
        return;
    }
    if !state.room_sessions.lock().unwrap().is_empty() {
        return;
    }
    let taken = state.host.lock().unwrap().take();
    if let Some(host) = taken {
        host.stop_session();
        drop(host);
    }
}

fn ensure_host_started_for_room(state: &AppState, synthetic: bool) {
    let cap_src = match state.host_capture_source.lock().unwrap().as_str() {
        "monitor_pick" => 1,
        "window" => 2,
        "pick" => 3,
        _ => 0,
    };
    let cap = state.host_quality.lock().unwrap().clone();
    let mut guard = state.host.lock().unwrap();
    if guard.is_none() {
        let make_opts = |base_port: Option<u16>| {
            let mut opts = HostOptions::default();
            opts.synthetic = synthetic;
            opts.advertise_mdns = false;
            opts.capture_source = cap_src;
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
            host.set_capture_source(cap_src);
            let _ = host.start_web_stream(cap.max_w, cap.max_h, cap.max_fps, cap.max_bitrate_kbps, 0);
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

    let (from_room_tx, _) = broadcast::channel::<RemoteWsMsg>(512);
    let (to_room_tx, mut to_room_rx) = mpsc::channel::<String>(128);
    let cancel = Arc::new(AtomicBool::new(false));
    let member_id_cell = Arc::new(Mutex::new(initial_member_id));
    let my_role_cell = Arc::new(Mutex::new(initial_role));
    let approved_flag = Arc::new(AtomicBool::new(initial_approved));
    let last_room_cell = Arc::new(Mutex::new(initial_room_val.clone()));
    let mesh = RoomMeshContext::new();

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
        mesh: Arc::clone(&mesh),
    };
    state
        .room_sessions
        .lock()
        .unwrap()
        .insert(session_id.clone(), session);

    let bg_state = state.clone();
    let bg_session_id = session_id.clone();
    let coord_url_bg = coord_url.to_string();
    let room_code_bg = clean_code.clone();
    let synthetic = req.synthetic.unwrap_or(false);
    tokio::spawn(async move {
        let (ws_text_tx, mut ws_text_rx) = mpsc::channel::<String>(64);
        let mut is_presenting = false;
        let mut current_room_mode = initial_mode;
        let mut current_remote_assist: Option<String> = None;
        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));

        let mut last_presenter: Option<String> = None;
        let presenter_peers: PresenterPeersMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_mesh_offers: PendingMeshOffers = Arc::new(Mutex::new(HashMap::new()));
        let mesh_turn_signals: MeshSignalMap = Arc::new(Mutex::new(HashMap::new()));
        let mesh_ready_signals: MeshSignalMap = Arc::new(Mutex::new(HashMap::new()));
        let mesh_peers: MeshPeersMap = Arc::new(Mutex::new(HashMap::new()));
        let mut pending_early_hellos: Vec<(tokio::time::Instant, RoomP2pHello)> = Vec::new();

        if approved_flag.load(Ordering::Acquire) {
            if let Some(ref init_rm) = initial_room_val {
                let my_id = member_id_cell.lock().unwrap().clone();
                let init_pres = init_rm
                    .get("active_presenter_id")
                    .and_then(|x| x.as_str())
                    .map(str::to_string);
                *mesh.active_presenter_id.lock().unwrap() = init_pres.clone();
                if let Some(ref pid) = init_pres {
                    if Some(pid.as_str()) != my_id.as_deref() {
                        last_presenter = Some(pid.clone());
                    }
                }
                if let (Some(mid), Some(arr)) = (
                    my_id.as_deref(),
                    init_rm.get("members").and_then(|x| x.as_array()),
                ) {
                    for m in arr {
                        if !m.get("approved").and_then(|x| x.as_bool()).unwrap_or(true) {
                            continue;
                        }
                        if let Some(pid) = extract_room_member_id(m) {
                            if pid != mid && mid < pid {
                                spawn_room_mesh_peer(
                                    bg_state.clone(),
                                    Arc::clone(&mesh),
                                    &coord_url_bg,
                                    &room_code_bg,
                                    pid.to_string(),
                                    None,
                                    ws_text_tx.clone(),
                                    from_room_tx.clone(),
                                    &pending_mesh_offers,
                                    &mesh_turn_signals,
                                    &mesh_ready_signals,
                                    &mesh_peers,
                                    Arc::clone(&cancel),
                                );
                            }
                        }
                    }
                }
            }
        }

        while !cancel.load(Ordering::Acquire) {
            tokio::select! {
                biased;
                maybe_reply = ws_text_rx.recv() => {
                    if let Some(rep) = maybe_reply {
                        if writer.send_text(&rep).await.is_err() {
                            break;
                        }
                    }
                }
                maybe_out = to_room_rx.recv() => {
                    let Some(txt) = maybe_out else { break; };
                    // Route real-time input / IDR / ABR commands directly over P2P UDP to the active presenter
                    // instead of bouncing through Coordinator WebSocket TCP (+30-180ms saved!).
                    let routed_p2p = if txt.contains("\"t\"") && !txt.contains("\"type\"") {
                        let pres_id = mesh.active_presenter_id.lock().unwrap().clone();
                        if let Some(pid) = pres_id {
                            if let Some(ptx) = mesh.peer_ctrl_txs.lock().unwrap().get(&pid).cloned() {
                                ptx.try_send(txt.clone()).is_ok()
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !routed_p2p && writer.send_text(&txt).await.is_err() {
                        break;
                    }
                }
                ws_evt = ws_in_rx.recv() => match ws_evt {
                    Some(WsMsg::Ping(p)) => {
                        let _ = writer.send_pong(&p).await;
                    }
                    Some(WsMsg::Binary(_)) => {
                        // Zero-Media Coordinator: ignore any stray binary frames from coordinator WS.
                    }
                    Some(WsMsg::Text(txt)) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            let msg_type = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            if msg_type == "room_p2p_hello" {
                                if let Ok(hello) = serde_json::from_value::<RoomP2pHello>(v) {
                                    if is_presenting {
                                        if let Some(viewer_id) = hello.from_id.clone() {
                                            let already_meshed = mesh.peer_rtts.lock().unwrap().contains_key(&viewer_id);
                                            if !already_meshed {
                                                spawn_room_presenter_p2p_peer(
                                                    bg_state.clone(),
                                                    &coord_url_bg,
                                                    &room_code_bg,
                                                    viewer_id,
                                                    hello,
                                                    ws_text_tx.clone(),
                                                    &presenter_peers,
                                                    Arc::clone(&cancel),
                                                );
                                            }
                                        }
                                    } else {
                                        let now = tokio::time::Instant::now();
                                        pending_early_hellos.retain(|(ts, _)| {
                                            now.duration_since(*ts) < Duration::from_secs(6)
                                        });
                                        if pending_early_hellos.len() < 16 {
                                            pending_early_hellos.push((now, hello));
                                        }
                                    }
                                }
                                continue;
                            }
                            if msg_type == "room_p2p_offer" {
                                continue;
                            }
                            if msg_type == "room_closed" {
                                let _ = from_room_tx.send(RemoteWsMsg::Text(txt));
                                break;
                            }
                            if matches!(msg_type, "room_p2p_ready" | "room_p2p_failed" | "room_mesh_failed") {
                                continue;
                            }
                            if msg_type == "room_mesh_ready" {
                                if let Ok(r) = serde_json::from_value::<RoomP2pReady>(v) {
                                    if let Some(peer_id) = r.from_id {
                                        push_mesh_signal(
                                            &mesh_ready_signals,
                                            peer_id,
                                            r.session_token_hex,
                                            r.transport,
                                        );
                                    }
                                }
                                continue;
                            }
                            if msg_type == "room_mesh_hello" {
                                if approved_flag.load(Ordering::Acquire) {
                                    if let Ok(hello) = serde_json::from_value::<RoomP2pHello>(v) {
                                        if let Some(peer_id) = hello.from_id.clone() {
                                            spawn_room_mesh_peer(
                                                bg_state.clone(),
                                                Arc::clone(&mesh),
                                                &coord_url_bg,
                                                &room_code_bg,
                                                peer_id,
                                                Some(hello),
                                                ws_text_tx.clone(),
                                                from_room_tx.clone(),
                                                &pending_mesh_offers,
                                                &mesh_turn_signals,
                                                &mesh_ready_signals,
                                                &mesh_peers,
                                                Arc::clone(&cancel),
                                            );
                                        }
                                    }
                                }
                                continue;
                            }
                            if msg_type == "room_mesh_offer" {
                                if let Ok(offer) = serde_json::from_value::<RoomP2pOffer>(v) {
                                    if let Some(peer_id) = offer.from_id.clone() {
                                        let mut guard = pending_mesh_offers.lock().unwrap();
                                        if let Some((expected_tok, tx)) = guard.remove(&peer_id) {
                                            if expected_tok == offer.session_token_hex {
                                                let _ = tx.send(offer);
                                            } else {
                                                guard.insert(peer_id, (expected_tok, tx));
                                            }
                                        }
                                    }
                                }
                                continue;
                            }
                            if msg_type == "room_mesh_turn" {
                                if let Ok(tmsg) = serde_json::from_value::<RoomP2pTurn>(v) {
                                    if let Some(peer_id) = tmsg.from_id {
                                        push_mesh_signal(
                                            &mesh_turn_signals,
                                            peer_id,
                                            tmsg.session_token_hex,
                                            tmsg.relayed_addr,
                                        );
                                    }
                                }
                                continue;
                            }
                            if msg_type == "director_cmd" {
                                match v.get("action").and_then(|x| x.as_str()) {
                                    Some("mute_mic") => {
                                        let _ = mesh.apply_media_req(
                                            &RoomMediaReq {
                                                session_id: bg_session_id.clone(),
                                                mic_on: Some(false),
                                                ..Default::default()
                                            },
                                            Some(&ws_text_tx),
                                        );
                                    }
                                    Some("stop_cam") => {
                                        let _ = mesh.apply_media_req(
                                            &RoomMediaReq {
                                                session_id: bg_session_id.clone(),
                                                cam_on: Some(false),
                                                ..Default::default()
                                            },
                                            Some(&ws_text_tx),
                                        );
                                    }
                                    _ => {}
                                }
                            }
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
                                *mesh.room_mode.lock().unwrap() = current_room_mode.clone();
                                *mesh.remote_assist_member_id.lock().unwrap() = current_remote_assist.clone();
                                let my_id = member_id_cell.lock().unwrap().clone();
                                let presenter_id = room_obj.get("active_presenter_id").and_then(|x| x.as_str());
                                *mesh.active_presenter_id.lock().unwrap() = presenter_id.map(str::to_string);
                                let should_present = my_id.as_deref().is_some() && presenter_id == my_id.as_deref();
                                if should_present && !is_presenting {
                                    is_presenting = true;
                                    mesh.is_presenting.store(true, Ordering::Release);
                                    let st_clone = bg_state.clone();
                                    tokio::task::spawn_blocking(move || {
                                        ensure_host_started_for_room(&st_clone, synthetic);
                                    });
                                    let now = tokio::time::Instant::now();
                                    for (ts, hello) in pending_early_hellos.drain(..) {
                                        if now.duration_since(ts) < Duration::from_secs(6) {
                                            if let Some(viewer_id) = hello.from_id.clone() {
                                                let already_meshed = mesh.peer_rtts.lock().unwrap().contains_key(&viewer_id);
                                                if !already_meshed {
                                                    spawn_room_presenter_p2p_peer(
                                                        bg_state.clone(),
                                                        &coord_url_bg,
                                                        &room_code_bg,
                                                        viewer_id,
                                                        hello,
                                                        ws_text_tx.clone(),
                                                        &presenter_peers,
                                                        Arc::clone(&cancel),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                } else if !should_present && is_presenting {
                                    is_presenting = false;
                                    mesh.is_presenting.store(false, Ordering::Release);
                                    {
                                        let mut peers = presenter_peers.lock().unwrap();
                                        for (_, p_cancel) in peers.drain() {
                                            p_cancel.store(true, Ordering::Release);
                                        }
                                    }
                                    let wan_active = bg_state
                                        .wan_agent_cancel
                                        .lock()
                                        .unwrap()
                                        .as_ref()
                                        .is_some_and(|c| !c.load(Ordering::Acquire));
                                    if !wan_active {
                                        if let Some(host) = bg_state.host.lock().unwrap().as_ref() {
                                            host.stop_session();
                                        }
                                    }
                                }
                                if is_presenting {
                                    if let Some(arr) = room_obj.get("members").and_then(|x| x.as_array()) {
                                        let active_ids: HashSet<&str> = arr
                                            .iter()
                                            .filter_map(extract_room_member_id)
                                            .collect();
                                        let mut peers = presenter_peers.lock().unwrap();
                                        peers.retain(|pid, p_cancel| {
                                            let keep = active_ids.contains(pid.as_str());
                                            if !keep {
                                                p_cancel.store(true, Ordering::Release);
                                            }
                                            keep
                                        });
                                    }
                                }
                                if msg_type == "room_approved" {
                                    approved_flag.store(true, Ordering::Release);
                                }
                                if approved_flag.load(Ordering::Acquire) {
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
                                        let removed_ids: Vec<String> = {
                                            let mut mp = mesh_peers.lock().unwrap();
                                            let mut gone = Vec::new();
                                            mp.retain(|pid, p_cancel| {
                                                let keep = active_approved.contains(pid);
                                                if !keep {
                                                    p_cancel.store(true, Ordering::Release);
                                                    gone.push(pid.clone());
                                                }
                                                keep
                                            });
                                            gone
                                        };
                                        for gid in removed_ids {
                                            mesh.release_peer(&gid);
                                        }
                                        for pid in &active_approved {
                                            if pid != mid && mid < pid.as_str() {
                                                let need_spawn = {
                                                    let mp = mesh_peers.lock().unwrap();
                                                    mp.get(pid).map(|c| c.load(Ordering::Acquire)).unwrap_or(true)
                                                };
                                                if need_spawn {
                                                    spawn_room_mesh_peer(
                                                        bg_state.clone(),
                                                        Arc::clone(&mesh),
                                                        &coord_url_bg,
                                                        &room_code_bg,
                                                        pid.clone(),
                                                        None,
                                                        ws_text_tx.clone(),
                                                        from_room_tx.clone(),
                                                        &pending_mesh_offers,
                                                        &mesh_turn_signals,
                                                        &mesh_ready_signals,
                                                        &mesh_peers,
                                                        Arc::clone(&cancel),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                if approved_flag.load(Ordering::Acquire)
                                    && matches!(presenter_id, Some(pid) if Some(pid) != my_id.as_deref())
                                {
                                    if let Some(pid) = presenter_id {
                                        if last_presenter.as_deref() != Some(pid) {
                                            last_presenter = Some(pid.to_string());
                                            let rtt_opt = mesh.peer_rtts.lock().unwrap().get(pid).copied();
                                            if let Some(rtt_ms) = rtt_opt {
                                                let _ = from_room_tx.send(RemoteWsMsg::Text(
                                                    serde_json::json!({
                                                        "type": "room_media_transport",
                                                        "transport": "p2p-udp",
                                                        "rtt_ms": rtt_ms,
                                                        "presenter_id": pid,
                                                    })
                                                    .to_string(),
                                                ));
                                                let _ = ws_text_tx.send(r#"{"t":"idr"}"#.to_string()).await;
                                            }
                                        }
                                    }
                                } else {
                                    last_presenter = None;
                                }
                            } else if is_presenting && v.get("t").is_some() {
                                let allow_control = current_room_mode == "remote_control"
                                    || current_remote_assist.is_some();
                                let guest_view_only = !allow_control;
                                handle_browser_cmd(&bg_state, &txt, &ws_text_tx, guest_view_only);
                                continue;
                            }
                        }
                        let _ = from_room_tx.send(RemoteWsMsg::Text(txt));
                    }
                    Some(WsMsg::Pong(_)) => {}
                    None => break,
                },
                _ = ping_iv.tick() => {
                    let _ = writer.send_text(r#"{"type":"keepalive"}"#).await;
                }
            }
        }

        let unexpected_close = !cancel.load(Ordering::Acquire);
        cancel.store(true, Ordering::Release);
        if unexpected_close {
            let _ = from_room_tx.send(RemoteWsMsg::Text(
                r#"{"type":"room_closed","reason":"Phòng họp đã kết thúc hoặc mất kết nối"}"#
                    .to_string(),
            ));
        }
        if is_presenting {
            let wan_active = bg_state
                .wan_agent_cancel
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|c| !c.load(Ordering::Acquire));
            if !wan_active {
                if let Some(host) = bg_state.host.lock().unwrap().as_ref() {
                    host.stop_session();
                }
            }
        }
        {
            let mut peers = presenter_peers.lock().unwrap();
            for (_, p_cancel) in peers.drain() {
                p_cancel.store(true, Ordering::Release);
            }
        }
        {
            let mut mp = mesh_peers.lock().unwrap();
            for (_, p_cancel) in mp.drain() {
                p_cancel.store(true, Ordering::Release);
            }
        }
        mesh.shutdown();
        let _ = writer.close().await;
        bg_state.room_sessions.lock().unwrap().remove(&bg_session_id);
        stop_room_only_host(&bg_state);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_member_id_from_id_and_member_id_keys() {
        let worker_member = serde_json::json!({"id": "abc123", "name": "Host"});
        let legacy_member = serde_json::json!({"member_id": "xyz789", "name": "Guest"});
        assert_eq!(extract_room_member_id(&worker_member), Some("abc123"));
        assert_eq!(extract_room_member_id(&legacy_member), Some("xyz789"));
    }

    #[test]
    fn room_mesh_context_initializes_unified_presenter_state() {
        let mesh = RoomMeshContext::new();
        assert!(!mesh.is_presenting.load(Ordering::Acquire));
        assert!(mesh.active_presenter_id.lock().unwrap().is_none());
    }
}

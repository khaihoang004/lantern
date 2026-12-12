use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use lantern_client::{MemVideoDecoder, OpusAudioPlayer};
use serde_json::Value;

use crate::wan_tunnel::RemoteWsMsg;
use crate::{updater, AppState};

#[derive(Clone, Copy, PartialEq, Eq)]
enum NavTab {
    Connect,
    Rooms,
    Devices,
    Dashboard,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShareModeChoice {
    DirectRemoteControl,
    DirectViewOnly,
    MeetingRoom,
}

impl ShareModeChoice {
    fn is_multi_room(self) -> bool {
        matches!(self, Self::MeetingRoom)
    }

    fn summary_vi(self) -> &'static str {
        match self {
            Self::DirectRemoteControl => {
                "Kết nối riêng 1-1 có chuột, bàn phím & âm thanh máy. Có PIN 6 số & vé mời 1 lần."
            }
            Self::DirectViewOnly => {
                "Chia sẻ riêng màn hình cho 1 người xem (không điều khiển). Độ trễ thấp nhất."
            }
            Self::MeetingRoom => {
                "Phòng họp nhiều người (Mic, Camera, Chat). Chủ phòng toàn quyền cấp quyền chia sẻ màn hình, tắt Mic/Cam thành viên."
            }
        }
    }

    fn start_button_label(self) -> &'static str {
        match self {
            Self::DirectRemoteControl => "▶ Bắt đầu chia sẻ 1-1 (Cho điều khiển)",
            Self::DirectViewOnly => "▶ Bắt đầu chia sẻ 1-1 (Chỉ xem)",
            Self::MeetingRoom => "👥 Mở Phòng họp",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureSourceChoice {
    FullScreen,
    AppWindow,
    PickEachTime,
}

impl CaptureSourceChoice {
    fn as_api_str(self) -> &'static str {
        match self {
            Self::FullScreen => "monitor",
            Self::AppWindow => "window",
            Self::PickEachTime => "pick",
        }
    }

    fn label_vi(self) -> &'static str {
        match self {
            Self::FullScreen => "Toàn màn hình",
            Self::AppWindow => "Cửa sổ ứng dụng",
            Self::PickEachTime => "Hỏi mỗi lần phát",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuickQualityChoice {
    Auto,
    Mobile480,
    Balanced720,
    Sharp1080,
    Ultra1080,
    QuadHd1440,
}

impl QuickQualityChoice {
    fn as_preset_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Mobile480 => "480p",
            Self::Balanced720 => "720p",
            Self::Sharp1080 => "1080p",
            Self::Ultra1080 => "1080p_hq",
            Self::QuadHd1440 => "1440p",
        }
    }

    fn label_vi(self) -> &'static str {
        match self {
            Self::Auto => "Tự động (tối đa 1080p · 15 Mbps)",
            Self::Mobile480 => "Tiết kiệm 4G (480p · 30fps · 2 Mbps)",
            Self::Balanced720 => "Cân bằng (720p · 60fps · 6 Mbps)",
            Self::Sharp1080 => "Sắc nét (1080p · 60fps · 10 Mbps)",
            Self::Ultra1080 => "Siêu nét LAN (1080p · 60fps · 20 Mbps)",
            Self::QuadHd1440 => "2K Siêu nét (1440p · 60fps · 30 Mbps)",
        }
    }

    fn params(self) -> (u32, u32, u32, u32) {
        match self {
            Self::Auto => (1920, 1080, 60, 15000),
            Self::Mobile480 => (854, 480, 30, 2000),
            Self::Balanced720 => (1280, 720, 60, 6000),
            Self::Sharp1080 => (1920, 1080, 60, 10000),
            Self::Ultra1080 => (1920, 1080, 60, 20000),
            Self::QuadHd1440 => (2560, 1440, 60, 30000),
        }
    }
}

enum ActiveStage {
    Console,
    WanRemote {
        session_id: String,
        hostname: String,
        transport: String,
        rtt_ms: u32,
    },
    MeetingRoom {
        session_id: String,
        room_code: String,
    },
}

struct DecodedRgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    seq: u64,
}

const SCREEN_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct ScreenFeed {
    pending: Option<DecodedRgbaFrame>,
    last_decoded_at: Option<Instant>,
}

struct StreamFeedState {
    screen: Mutex<ScreenFeed>,
    room_state: Arc<Mutex<Option<Value>>>,
    chat_log: Arc<Mutex<Vec<(String, String)>>>,
    clip_text: Arc<Mutex<String>>,
    toast: Arc<Mutex<Option<String>>>,
    member_id: Arc<Mutex<Option<String>>>,
    my_role: Arc<Mutex<String>>,
    approved: Arc<AtomicBool>,
    waiting_room: Arc<AtomicBool>,
    fps: Arc<std::sync::atomic::AtomicU32>,
    kbps: Arc<std::sync::atomic::AtomicU32>,
    audio_muted: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
}

impl StreamFeedState {
    fn new() -> Self {
        Self {
            screen: Mutex::new(ScreenFeed::default()),
            room_state: Arc::new(Mutex::new(None)),
            chat_log: Arc::new(Mutex::new(Vec::new())),
            clip_text: Arc::new(Mutex::new(String::new())),
            toast: Arc::new(Mutex::new(None)),
            member_id: Arc::new(Mutex::new(None)),
            my_role: Arc::new(Mutex::new("viewer".to_string())),
            approved: Arc::new(AtomicBool::new(true)),
            waiting_room: Arc::new(AtomicBool::new(false)),
            fps: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            kbps: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            audio_muted: Arc::new(AtomicBool::new(false)),
            stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct PendingConsent {
    title: String,
    target: String,
    detail: String,
    on_confirm: ConsentAction,
}

enum ConsentAction {
    ToggleConsentKey(String),
    TailscaleLocal,
    TailscaleApi,
    GithubCheck,
    GithubInstall,
}

enum PendingRoomAction {
    CreateQuick,
    CreateCustom,
    JoinRoom {
        room_code: String,
        room_title: String,
        requires_pin: bool,
        waiting_room: bool,
        participant_count: usize,
        from_quick: bool,
    },
}

struct PendingRoomEntry {
    action: PendingRoomAction,
    display_name: String,
    pin: String,
    auto_share: bool,
}

enum UiEvent {
    StateSnapshot(Value),
    DevicesSnapshot(Value),
    TailscaleSnapshot(Value),
    AccountsSnapshot(Value),
    AutoRecommend(Value),
    DiscoveredHosts(Vec<Value>),
    AppsLoaded(Vec<String>),
    StatusMsg(String, String),
    OpenWanRemote {
        session_id: String,
        hostname: String,
        transport: String,
        rtt_ms: u32,
    },
    ShowRoomPreJoin(PendingRoomEntry),
    OpenMeetingRoom {
        session_id: String,
        room_code: String,
        room_pin: String,
        auto_share: bool,
    },
    StageClosed {
        is_room: bool,
        reason: String,
    },
    ClipboardInvite {
        for_room: bool,
        text: Option<String>,
    },
    RoomDevicesLoaded {
        mics: Vec<String>,
        cams: Vec<(String, String)>,
    },
    RoomMediaError(String),
}

struct LanternDesktopApp {
    state: AppState,
    rt: tokio::runtime::Handle,
    base_url: String,
    evt_tx: mpsc::Sender<UiEvent>,
    evt_rx: mpsc::Receiver<UiEvent>,

    tab: NavTab,
    dark_mode: bool,
    share_mode: ShareModeChoice,
    capture_source: CaptureSourceChoice,
    host_quality: QuickQualityChoice,
    viewer_resolution: QuickQualityChoice,
    viewer_fps: u32,
    stage: ActiveStage,

    // Cached backend snapshots
    snapshot: Option<Value>,
    devices: Vec<Value>,
    tailscale: Option<Value>,
    accounts: Option<Value>,
    auto_rec: Option<Value>,
    discovered: Vec<Value>,
    apps: Vec<String>,
    last_poll: Instant,

    // Form inputs
    quick_target: String,
    quick_pin: String,
    quick_status: String,
    host_status: String,

    room_create_title: String,
    room_create_mode: String,
    room_create_pin: String,
    room_create_name: String,
    room_create_anyone: bool,
    room_create_wait: bool,
    room_create_status: String,

    room_join_code: String,
    room_join_pin: String,
    room_join_name: String,
    room_join_status: String,

    dev_add_name: String,
    dev_add_ip: String,
    dev_add_code: String,
    devices_status: String,

    ts_show_api_form: bool,
    ts_tailnet: String,
    ts_apikey: String,
    ts_prefer_route: bool,
    ts_status: String,

    play_host: String,
    play_app: String,
    play_res: String,
    play_fps: u32,
    play_bitrate: u32,
    play_codec: String,
    play_vsync: bool,
    play_fullscreen: bool,
    play_status: String,

    auto_preset: String,
    auto_status: String,
    guest_name_input: String,
    accounts_status: String,
    coord_url_input: String,
    update_url_input: String,
    policy_status: String,
    update_status: String,
    turn_enabled: bool,
    turn_endpoint: String,
    turn_username: String,
    turn_secret: String,
    turn_max_bitrate_kbps: u32,
    turn_smart_probe: bool,
    turn_secret_visible: bool,
    turn_status: String,
    turn_test_running: bool,

    // Modals
    show_account_modal: bool,
    auth_username: String,
    auth_display: String,
    auth_password: String,
    auth_status: String,
    pending_consent: Option<PendingConsent>,
    pending_room_entry: Option<PendingRoomEntry>,

    // Live stage feed & texture
    feed: Option<Arc<StreamFeedState>>,
    video_tex: Option<egui::TextureHandle>,
    last_tex_seq: u64,
    last_mouse_abs: Option<(i32, i32)>,
    ime_preedit_active: bool,
    active_room_pin: String,
    room_chat_input: String,
    show_clip_modal: bool,
    clip_modal_text: String,

    // Meeting Room A/V (VDO.Ninja-inspired)
    room_mics: Vec<String>,
    room_cams: Vec<(String, String)>,
    room_devices_loaded: bool,
    room_selected_mic: String,
    room_selected_cam: String,
    room_init_mic: bool,
    room_init_cam: bool,
    room_noise_filter: bool,
    room_agc: bool,
    room_cam_preset: u8,
    room_layout_grid: bool,
    room_peer_audio: HashMap<String, (f32, bool)>,
    local_cam_tex: Option<(u64, egui::TextureHandle)>,
    peer_cam_textures: HashMap<String, (u64, egui::TextureHandle)>,
}

fn install_vietnamese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("lantern_ui".to_owned(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "lantern_ui".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("lantern_ui".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn format_9_code(raw: &str) -> String {
    let d: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if d.len() == 9 {
        format!("{} {} {}", &d[0..3], &d[3..6], &d[6..9])
    } else if raw.is_empty() {
        "--- --- ---".to_string()
    } else {
        raw.to_string()
    }
}

impl LanternDesktopApp {
    fn new(cc: &eframe::CreationContext<'_>, state: AppState, rt: tokio::runtime::Handle, base_url: String) -> Self {
        install_vietnamese_fonts(&cc.egui_ctx);
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let (evt_tx, evt_rx) = mpsc::channel();
        let initial_turn = state.turn_config.lock().unwrap().clone();
        let app = Self {
            state,
            rt,
            base_url,
            evt_tx,
            evt_rx,
            tab: NavTab::Connect,
            dark_mode: true,
            share_mode: ShareModeChoice::DirectRemoteControl,
            capture_source: CaptureSourceChoice::FullScreen,
            host_quality: QuickQualityChoice::Auto,
            viewer_resolution: QuickQualityChoice::Balanced720,
            viewer_fps: 60,
            stage: ActiveStage::Console,
            snapshot: None,
            devices: Vec::new(),
            tailscale: None,
            accounts: None,
            auto_rec: None,
            discovered: Vec::new(),
            apps: vec!["Desktop".to_string()],
            last_poll: Instant::now() - Duration::from_secs(5),
            quick_target: String::new(),
            quick_pin: String::new(),
            quick_status: String::new(),
            host_status: "Sẵn sàng chia sẻ với độ trễ phần cứng.".to_string(),
            room_create_title: String::new(),
            room_create_mode: "meeting".to_string(),
            room_create_pin: String::new(),
            room_create_name: String::new(),
            room_create_anyone: true,
            room_create_wait: false,
            room_create_status: String::new(),
            room_join_code: String::new(),
            room_join_pin: String::new(),
            room_join_name: String::new(),
            room_join_status: String::new(),
            dev_add_name: String::new(),
            dev_add_ip: String::new(),
            dev_add_code: String::new(),
            devices_status: String::new(),
            ts_show_api_form: false,
            ts_tailnet: String::new(),
            ts_apikey: String::new(),
            ts_prefer_route: false,
            ts_status: String::new(),
            play_host: String::new(),
            play_app: "Desktop".to_string(),
            play_res: "1920x1080".to_string(),
            play_fps: 60,
            play_bitrate: 25000,
            play_codec: "auto".to_string(),
            play_vsync: false,
            play_fullscreen: false,
            play_status: String::new(),
            auto_preset: "auto".to_string(),
            auto_status: String::new(),
            guest_name_input: String::new(),
            accounts_status: String::new(),
            coord_url_input: crate::default_coord_url(),
            update_url_input: updater::DEFAULT_UPDATE_MANIFEST_URL.to_string(),
            policy_status: String::new(),
            update_status: String::new(),
            turn_enabled: initial_turn.relay_enabled(),
            turn_endpoint: initial_turn.endpoint,
            turn_username: initial_turn.username,
            turn_secret: initial_turn.secret,
            turn_max_bitrate_kbps: initial_turn.turn_max_bitrate_kbps,
            turn_smart_probe: initial_turn.smart_probe_enabled,
            turn_secret_visible: false,
            turn_status: String::new(),
            turn_test_running: false,
            show_account_modal: false,
            auth_username: String::new(),
            auth_display: String::new(),
            auth_password: String::new(),
            auth_status: String::new(),
            pending_consent: None,
            pending_room_entry: None,
            feed: None,
            video_tex: None,
            last_tex_seq: 0,
            last_mouse_abs: None,
            ime_preedit_active: false,
            active_room_pin: String::new(),
            room_chat_input: String::new(),
            show_clip_modal: false,
            clip_modal_text: String::new(),
            room_mics: Vec::new(),
            room_cams: Vec::new(),
            room_devices_loaded: false,
            room_selected_mic: String::new(),
            room_selected_cam: String::new(),
            room_init_mic: false,
            room_init_cam: false,
            room_noise_filter: false,
            room_agc: true,
            room_cam_preset: 0,
            room_layout_grid: false,
            room_peer_audio: HashMap::new(),
            local_cam_tex: None,
            peer_cam_textures: HashMap::new(),
        };
        app.refresh_state();
        app
    }

    fn call_api(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
        on_done: impl FnOnce(Result<Value, String>, &mpsc::Sender<UiEvent>) + Send + 'static,
    ) {
        let url = format!("{}{path}", self.base_url);
        let tx = self.evt_tx.clone();
        self.rt.spawn(async move {
            let payload = body.map(|b| serde_json::to_vec(&b).unwrap_or_default());
            let res = updater::http_fetch_raw(method, &url, payload.as_deref(), Duration::from_secs(20))
                .await
                .and_then(|(st, raw)| {
                    let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                    if (200..300).contains(&st) {
                        Ok(parsed)
                    } else {
                        let msg = parsed
                            .get("error")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("HTTP {st}"));
                        Err(msg)
                    }
                });
            on_done(res, &tx);
        });
    }

    fn refresh_state(&self) {
        self.call_api("GET", "/api/state".into(), None, |res, tx| {
            if let Ok(v) = res {
                let _ = tx.send(UiEvent::StateSnapshot(v));
            }
        });
    }

    fn refresh_devices(&self) {
        self.call_api("GET", "/api/devices".into(), None, |res, tx| {
            if let Ok(v) = res {
                let _ = tx.send(UiEvent::DevicesSnapshot(v));
            }
        });
    }

    fn refresh_tailscale(&self) {
        self.call_api("GET", "/api/tailscale/status".into(), None, |res, tx| {
            if let Ok(v) = res {
                let _ = tx.send(UiEvent::TailscaleSnapshot(v));
            }
        });
    }

    fn refresh_accounts(&self) {
        self.call_api("GET", "/api/accounts".into(), None, |res, tx| {
            if let Ok(v) = res {
                let _ = tx.send(UiEvent::AccountsSnapshot(v));
            }
        });
    }

    fn refresh_auto_rec(&self, preset: &str) {
        self.call_api(
            "GET",
            format!("/api/auto-settings/recommend?preset={preset}"),
            None,
            |res, tx| {
                if let Ok(v) = res {
                    let _ = tx.send(UiEvent::AutoRecommend(v));
                }
            },
        );
    }

    fn start_wan_feed(&mut self, ctx: egui::Context, session_id: &str) {
        self.stop_feed();
        let sess = self.state.remote_sessions.lock().unwrap().get(session_id).cloned();
        let Some(sess) = sess else { return; };
        let feed = Arc::new(StreamFeedState::new());
        self.feed = Some(Arc::clone(&feed));

        let mut rx = sess.from_remote_tx.subscribe();
        let to_tx = sess.to_remote_tx.clone();
        let f_clone = Arc::clone(&feed);
        let evt_tx = self.evt_tx.clone();
        let (vw, vh, vfps, vbr) = self.viewer_params();
        self.rt.spawn(async move {
            let start_cmd = serde_json::json!({
                "t": "start",
                "w": vw,
                "h": vh,
                "fps": vfps,
                "bitrate": vbr,
                "codec": 0
            })
            .to_string();
            let _ = to_tx.send(start_cmd).await;
            let (vid_tx, vid_rx) = std::sync::mpsc::sync_channel::<(i32, bool, Vec<u8>)>(4);
            let f_dec = Arc::clone(&f_clone);
            let ctx_dec = ctx.clone();
            let vid_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let vid_frames_dec = Arc::clone(&vid_frames);
            std::thread::spawn(move || {
                let mut dec: Option<MemVideoDecoder> = None;
                let mut awaiting_key = true;
                let mut seq = 1u64;
                while let Ok((codec, is_key, payload)) = vid_rx.recv() {
                    if f_dec.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if awaiting_key && !is_key {
                        continue;
                    }
                    if dec.as_ref().map(|d| d.codec_id() != codec).unwrap_or(true) {
                        dec = MemVideoDecoder::new(codec);
                    }
                    if let Some(ref mut d) = dec {
                        if let Some((w, h, rgba)) = d.decode_rgba(&payload) {
                            awaiting_key = false;
                            *f_dec.screen.lock().unwrap() = ScreenFeed {
                                pending: Some(DecodedRgbaFrame { width: w, height: h, rgba, seq }),
                                last_decoded_at: Some(Instant::now()),
                            };
                            seq += 1;
                            vid_frames_dec.fetch_add(1, Ordering::Relaxed);
                            ctx_dec.request_repaint();
                        }
                    }
                }
            });
            let mut opus = OpusAudioPlayer::new(48000, 2);
            let mut bytes_sec = 0u64;
            let mut last_tick = Instant::now();
            let mut last_idr_at = Instant::now() - Duration::from_secs(5);

            while !f_clone.stop_flag.load(Ordering::Acquire) {
                match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                    Ok(Ok(RemoteWsMsg::Binary(bin))) => {
                        if bin.len() <= 12 {
                            continue;
                        }
                        bytes_sec += bin.len() as u64;
                        let kind = bin[0];
                        let flags = bin[1];
                        let codec = bin[2] as i32;
                        let payload = &bin[12..];
                        if kind == 1 {
                            let is_key = (flags & 1) != 0;
                            if vid_tx.try_send((codec, is_key, payload.to_vec())).is_err()
                                && last_idr_at.elapsed() >= Duration::from_millis(650)
                            {
                                last_idr_at = Instant::now();
                                let _ = to_tx.try_send(r#"{"t":"idr"}"#.into());
                            }
                        } else if kind == 2 && !f_clone.audio_muted.load(Ordering::Acquire) {
                            if let Some(ref mut ap) = opus {
                                ap.push_packet(payload);
                            }
                        }
                    }
                    Ok(Ok(RemoteWsMsg::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            if v.get("t").and_then(|x| x.as_str()) == Some("clip") {
                                if let Some(t) = v.get("text").and_then(|x| x.as_str()) {
                                    *f_clone.clip_text.lock().unwrap() = t.to_string();
                                    *f_clone.toast.lock().unwrap() = Some("Đã nhận Clipboard từ Host".into());
                                }
                            }
                        }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                        if last_idr_at.elapsed() >= Duration::from_millis(650) {
                            last_idr_at = Instant::now();
                            let _ = to_tx.try_send(r#"{"t":"idr"}"#.into());
                        }
                    }
                    Ok(Err(_)) => {
                        if !f_clone.stop_flag.load(Ordering::Acquire) {
                            log_screen_event("WAN feed closed");
                            let _ = evt_tx.send(UiEvent::StageClosed {
                                is_room: false,
                                reason: "Máy phát đã dừng chia sẻ".into(),
                            });
                            ctx.request_repaint();
                        }
                        break;
                    }
                    Err(_) => {}
                }
                if last_tick.elapsed() >= Duration::from_secs(1) {
                    let fsec = vid_frames.swap(0, Ordering::Relaxed);
                    f_clone.fps.store(fsec, Ordering::Release);
                    f_clone.kbps.store(((bytes_sec * 8) / 1000) as u32, Ordering::Release);
                    bytes_sec = 0;
                    last_tick = Instant::now();
                }
            }
        });
    }

    fn viewer_params(&self) -> (u32, u32, u32, u32) {
        let (width, height, default_fps, default_kbps) = self.viewer_resolution.params();
        let bitrate = default_kbps * self.viewer_fps / default_fps;
        (width, height, self.viewer_fps, bitrate)
    }

    fn start_room_feed(&mut self, ctx: egui::Context, session_id: &str) {
        self.stop_feed();
        let sess = self.state.room_sessions.lock().unwrap().get(session_id).cloned();
        let Some(sess) = sess else { return; };
        let feed = Arc::new(StreamFeedState::new());
        *feed.member_id.lock().unwrap() = sess.member_id.lock().unwrap().clone();
        *feed.my_role.lock().unwrap() = sess.my_role.lock().unwrap().clone();
        feed.approved.store(sess.approved.load(Ordering::Acquire), Ordering::Release);
        feed.waiting_room.store(!sess.approved.load(Ordering::Acquire), Ordering::Release);
        *feed.room_state.lock().unwrap() = sess.last_room_json.lock().unwrap().clone();
        self.feed = Some(Arc::clone(&feed));

        let mut rx = sess.from_room_tx.subscribe();
        let to_tx = sess.to_room_tx.clone();
        let f_clone = Arc::clone(&feed);
        let evt_tx = self.evt_tx.clone();
        let (vw, vh, vfps, vbr) = self.viewer_params();
        self.rt.spawn(async move {
            enum RoomVidMsg {
                Frame(i32, bool, Vec<u8>),
                Reset,
            }
            let (vid_tx, vid_rx) = std::sync::mpsc::sync_channel::<RoomVidMsg>(4);
            let f_dec = Arc::clone(&f_clone);
            let ctx_dec = ctx.clone();
            let vid_frames = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let vid_frames_dec = Arc::clone(&vid_frames);
            std::thread::spawn(move || {
                let mut dec: Option<MemVideoDecoder> = None;
                let mut awaiting_key = true;
                let mut seq = 1u64;
                while let Ok(msg) = vid_rx.recv() {
                    if f_dec.stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    match msg {
                        RoomVidMsg::Reset => {
                            dec = None;
                            awaiting_key = true;
                        }
                        RoomVidMsg::Frame(codec, is_key, payload) => {
                            if awaiting_key && !is_key {
                                continue;
                            }
                            if dec.as_ref().map(|d| d.codec_id() != codec).unwrap_or(true) {
                                dec = MemVideoDecoder::new(codec);
                            }
                            if let Some(ref mut d) = dec {
                                if let Some((w, h, rgba)) = d.decode_rgba(&payload) {
                                    awaiting_key = false;
                                    *f_dec.screen.lock().unwrap() = ScreenFeed {
                                        pending: Some(DecodedRgbaFrame { width: w, height: h, rgba, seq }),
                                        last_decoded_at: Some(Instant::now()),
                                    };
                                    seq += 1;
                                    vid_frames_dec.fetch_add(1, Ordering::Relaxed);
                                    ctx_dec.request_repaint();
                                }
                            }
                        }
                    }
                }
            });
            let mut opus = OpusAudioPlayer::new(48000, 2);
            let mut bytes_sec = 0u64;
            let mut last_tick = Instant::now();
            let mut last_idr_at = Instant::now() - Duration::from_secs(5);
            let mut started_for_presenter: Option<String> = None;

            while !f_clone.stop_flag.load(Ordering::Acquire) {
                match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                    Ok(Ok(RemoteWsMsg::Binary(bin))) => {
                        if bin.len() <= 12 {
                            continue;
                        }
                        bytes_sec += bin.len() as u64;
                        let kind = bin[0];
                        let flags = bin[1];
                        let codec = bin[2] as i32;
                        let payload = &bin[12..];
                        if kind == 1 {
                            if f_clone.room_state.lock().unwrap().as_ref().and_then(|room| room["active_presenter_id"].as_str()).is_none() {
                                continue;
                            }
                            let is_key = (flags & 1) != 0;
                            if vid_tx.try_send(RoomVidMsg::Frame(codec, is_key, payload.to_vec())).is_err()
                                && last_idr_at.elapsed() >= Duration::from_millis(650)
                            {
                                last_idr_at = Instant::now();
                                let _ = to_tx.try_send(r#"{"t":"idr"}"#.into());
                            }
                        } else if kind == 2 && !f_clone.audio_muted.load(Ordering::Acquire) {
                            if let Some(ref mut ap) = opus {
                                ap.push_packet(payload);
                            }
                        }
                    }
                    Ok(Ok(RemoteWsMsg::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                            let tp = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                            match tp {
                                "room_welcome" | "room_state" | "room_approved" => {
                                    let room_obj = v.get("room").unwrap_or(&v).clone();
                                    if tp == "room_welcome" {
                                        if let Some(mid) = v.get("member_id").and_then(|x| x.as_str()) {
                                            *f_clone.member_id.lock().unwrap() = Some(mid.to_string());
                                        }
                                        if let Some(r) = v.get("role").and_then(|x| x.as_str()) {
                                            *f_clone.my_role.lock().unwrap() = r.to_string();
                                        }
                                        let app_ok = v.get("approved").and_then(|x| x.as_bool()).unwrap_or(true);
                                        f_clone.approved.store(app_ok, Ordering::Release);
                                        f_clone.waiting_room.store(!app_ok, Ordering::Release);
                                    } else if tp == "room_approved" {
                                        f_clone.approved.store(true, Ordering::Release);
                                        f_clone.waiting_room.store(false, Ordering::Release);
                                    }
                                    let presenter = room_obj
                                        .get("active_presenter_id")
                                        .and_then(|x| x.as_str())
                                        .map(str::to_string);
                                    let my_id = f_clone.member_id.lock().unwrap().clone();
                                    let previous_presenter = f_clone.room_state.lock().unwrap()
                                        .as_ref()
                                        .and_then(|room| room["active_presenter_id"].as_str())
                                        .map(str::to_owned);
                                    if presenter != previous_presenter {
                                        log_screen_event(if presenter.is_some() {
                                            "room presenter changed; resetting video"
                                        } else {
                                            "room presenter stopped; clearing video"
                                        });
                                        if presenter.is_none() {
                                            *f_clone.toast.lock().unwrap() =
                                                Some("Người trình bày đã dừng chia sẻ.".into());
                                        }
                                        *f_clone.screen.lock().unwrap() = ScreenFeed::default();
                                        let _ = vid_tx.try_send(RoomVidMsg::Reset);
                                    }
                                    *f_clone.room_state.lock().unwrap() = Some(room_obj);
                                    if presenter != started_for_presenter {
                                        started_for_presenter = presenter.clone();
                                        if presenter.is_some() && presenter != my_id {
                                            let start_cmd = serde_json::json!({
                                                "t": "start",
                                                "w": vw,
                                                "h": vh,
                                                "fps": vfps,
                                                "bitrate": vbr,
                                                "codec": 0
                                            })
                                            .to_string();
                                            let _ = to_tx.send(start_cmd).await;
                                        }
                                    }
                                    ctx.request_repaint();
                                }
                                "room_waiting" => {
                                    f_clone.waiting_room.store(true, Ordering::Release);
                                    ctx.request_repaint();
                                }
                                "room_chat" => {
                                    let who = v.get("from_name").and_then(|x| x.as_str()).unwrap_or("Thành viên").to_string();
                                    let msg = v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                    f_clone.chat_log.lock().unwrap().push((who, msg));
                                    ctx.request_repaint();
                                }
                                "share_request" => {
                                    let who = v.get("name").and_then(|x| x.as_str()).unwrap_or("Thành viên");
                                    *f_clone.toast.lock().unwrap() = Some(format!("{who} xin quyền chia sẻ màn hình"));
                                    ctx.request_repaint();
                                }
                                "room_error" => {
                                    let err = v.get("error").and_then(|x| x.as_str()).unwrap_or("Lỗi phòng");
                                    *f_clone.toast.lock().unwrap() = Some(err.to_string());
                                    ctx.request_repaint();
                                }
                                "director_cmd" => {
                                    let by = v.get("by").and_then(|x| x.as_str()).unwrap_or("Chủ phòng");
                                    let msg = match v.get("action").and_then(|x| x.as_str()) {
                                        Some("mute_mic") => format!("{by} đã tắt micro của bạn"),
                                        Some("stop_cam") => format!("{by} đã tắt camera của bạn"),
                                        _ => format!("{by} đã cập nhật trạng thái thiết bị"),
                                    };
                                    *f_clone.toast.lock().unwrap() = Some(msg);
                                    ctx.request_repaint();
                                }
                                "room_closed" => {
                                    let reason = v
                                        .get("reason")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("Chủ phòng đã kết thúc phòng họp")
                                        .to_string();
                                    log_screen_event("coordinator reported room closed");
                                    let _ = evt_tx.send(UiEvent::StageClosed { is_room: true, reason });
                                    ctx.request_repaint();
                                    break;
                                }
                                "room_media_transport" => {
                                    let transport = v.get("transport").and_then(|x| x.as_str()).unwrap_or("");
                                    if transport == "p2p-udp" {
                                        let rtt = v.get("rtt_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                                        *f_clone.toast.lock().unwrap() = Some(format!(
                                            "P2P UDP trực tiếp ({rtt} ms) — 0 media qua Coordinator"
                                        ));
                                    } else if transport == "turn-relay" {
                                        let rtt = v.get("rtt_ms").and_then(|x| x.as_u64()).unwrap_or(0);
                                        *f_clone.toast.lock().unwrap() = Some(format!(
                                            "TURN riêng ({rtt} ms) — Mã hóa đầu cuối E2E"
                                        ));
                                    } else if transport == "turn-connecting" {
                                        *f_clone.toast.lock().unwrap() = Some(
                                            "NAT/tường lửa chặn P2P — đang chuyển sang TURN riêng…".to_string(),
                                        );
                                    } else if transport == "p2p-connecting" {
                                        *f_clone.toast.lock().unwrap() = Some(
                                            "Đang mở kênh P2P UDP phòng họp...".to_string(),
                                        );
                                    } else {
                                        let err = v
                                            .get("error")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or("Không kết nối được P2P UDP trực tiếp");
                                        *f_clone.toast.lock().unwrap() = Some(err.to_string());
                                    }
                                    ctx.request_repaint();
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                        let _ = vid_tx.try_send(RoomVidMsg::Reset);
                        if last_idr_at.elapsed() >= Duration::from_millis(650) {
                            last_idr_at = Instant::now();
                            let _ = to_tx.try_send(r#"{"t":"idr"}"#.into());
                        }
                    }
                    Ok(Err(_)) => {
                        if !f_clone.stop_flag.load(Ordering::Acquire) {
                            log_screen_event("room feed closed");
                            let _ = evt_tx.send(UiEvent::StageClosed {
                                is_room: true,
                                reason: "Phòng họp đã kết thúc".into(),
                            });
                            ctx.request_repaint();
                        }
                        break;
                    }
                    Err(_) => {}
                }
                if last_tick.elapsed() >= Duration::from_secs(1) {
                    let fsec = vid_frames.swap(0, Ordering::Relaxed);
                    f_clone.fps.store(fsec, Ordering::Release);
                    f_clone.kbps.store(((bytes_sec * 8) / 1000) as u32, Ordering::Release);
                    bytes_sec = 0;
                    last_tick = Instant::now();
                }
            }
        });
    }

    fn stop_feed(&mut self) {
        if let Some(f) = self.feed.take() {
            f.stop_flag.store(true, Ordering::Release);
        }
        self.video_tex = None;
        self.last_tex_seq = 0;
        self.last_mouse_abs = None;
        self.local_cam_tex = None;
        self.peer_cam_textures.clear();
        self.room_peer_audio.clear();
    }

    fn cancel_wan_session(&self, session_id: &str) {
        if let Some(sess) = self.state.remote_sessions.lock().unwrap().remove(session_id) {
            sess.cancel.store(true, Ordering::Release);
        }
    }

    fn send_stage_json(&self, is_room: bool, session_id: &str, obj: Value) {
        if is_room {
            self.send_room_json(session_id, obj);
        } else {
            self.send_wan_json(session_id, obj);
        }
    }

    fn forward_stage_input(
        &mut self,
        ctx: &egui::Context,
        ui: &egui::Ui,
        resp: &egui::Response,
        is_room: bool,
        session_id: &str,
    ) {
        let pointer_pos = resp.hover_pos().or_else(|| {
            if resp.dragged() {
                ui.input(|i| i.pointer.interact_pos())
            } else {
                None
            }
        });
        if let Some(pos) = pointer_pos {
            let rect = resp.rect;
            let x = (((pos.x - rect.left()) / rect.width().max(1.0)) * 65535.0)
                .clamp(0.0, 65535.0) as i32;
            let y = (((pos.y - rect.top()) / rect.height().max(1.0)) * 65535.0)
                .clamp(0.0, 65535.0) as i32;
            if self.last_mouse_abs != Some((x, y)) {
                self.last_mouse_abs = Some((x, y));
                self.send_stage_json(is_room, session_id, serde_json::json!({"t": "abs", "x": x, "y": y}));
            }
        }

        let active_pointer = resp.hovered() || resp.dragged();
        if active_pointer {
            let (buttons, scroll_y) = ui.input(|i| {
                let mut btns = Vec::new();
                for (btn, code) in [
                    (egui::PointerButton::Primary, 1),
                    (egui::PointerButton::Middle, 2),
                    (egui::PointerButton::Secondary, 3),
                ] {
                    if i.pointer.button_pressed(btn) {
                        btns.push((code, true));
                    }
                    if i.pointer.button_released(btn) {
                        btns.push((code, false));
                    }
                }
                (btns, i.raw_scroll_delta.y)
            });
            for (code, down) in buttons {
                self.send_stage_json(is_room, session_id, serde_json::json!({"t": "btn", "b": code, "d": down}));
            }
            if scroll_y.abs() >= 1.0 {
                let dy = (scroll_y * 2.0).round().clamp(-2400.0, 2400.0) as i32;
                if dy != 0 {
                    self.send_stage_json(is_room, session_id, serde_json::json!({"t": "wheel", "dy": dy}));
                }
            }
        }

        if !ctx.wants_keyboard_input() && !self.show_clip_modal {
            let key_cmds: Vec<Value> = ui.input(|i| {
                let mut out = Vec::new();
                for ev in &i.events {
                    match ev {
                        egui::Event::Text(txt) if !txt.is_empty() => {
                            out.push(serde_json::json!({"t": "text", "text": txt}));
                        }
                        egui::Event::Key { key, pressed, .. } => {
                            let vk = match key {
                                egui::Key::Enter => Some(0x0D),
                                egui::Key::Backspace => Some(0x08),
                                egui::Key::Tab => Some(0x09),
                                egui::Key::Escape => Some(0x1B),
                                egui::Key::Delete => Some(0x2E),
                                egui::Key::ArrowLeft => Some(0x25),
                                egui::Key::ArrowUp => Some(0x26),
                                egui::Key::ArrowRight => Some(0x27),
                                egui::Key::ArrowDown => Some(0x28),
                                egui::Key::Home => Some(0x24),
                                egui::Key::End => Some(0x23),
                                egui::Key::PageUp => Some(0x21),
                                egui::Key::PageDown => Some(0x22),
                                _ => None,
                            };
                            if let Some(vk) = vk {
                                out.push(serde_json::json!({"t": "key", "vk": vk, "d": *pressed}));
                            }
                        }
                        _ => {}
                    }
                }
                out
            });
            for cmd in key_cmds {
                self.send_stage_json(is_room, session_id, cmd);
            }
        }
    }

    fn refresh_room_devices(&self) {
        self.call_api("GET", "/api/rooms/devices".into(), None, |res, tx| {
            if let Ok(v) = res {
                let mics = v["mics"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let cams = v["cams"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| {
                                let id = x["id"].as_str()?;
                                let label = x["label"].as_str().unwrap_or(id);
                                Some((id.to_string(), label.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let _ = tx.send(UiEvent::RoomDevicesLoaded { mics, cams });
            }
        });
    }

    fn cam_preset_params(preset: u8) -> (i32, i32, i32, i32) {
        match preset {
            1 => (854, 480, 30, 1500),
            2 => (1280, 720, 30, 2500),
            _ => (640, 360, 24, 900),
        }
    }

    fn apply_room_media(
        &self,
        session_id: &str,
        mic_on: Option<bool>,
        cam_on: Option<bool>,
        noise_filter: Option<bool>,
        hand_raised: Option<bool>,
    ) {
        let (cw, ch, cfps, cbr) = Self::cam_preset_params(self.room_cam_preset);
        let mut body = serde_json::json!({
            "session_id": session_id,
            "mic_device": self.room_selected_mic,
            "cam_device": self.room_selected_cam,
            "noise_filter": noise_filter.unwrap_or(self.room_noise_filter),
            "agc": self.room_agc,
            "cam_width": cw,
            "cam_height": ch,
            "cam_fps": cfps,
            "cam_bitrate": cbr,
        });
        if let Some(m) = mic_on {
            body["mic_on"] = serde_json::json!(m);
        }
        if let Some(c) = cam_on {
            body["cam_on"] = serde_json::json!(c);
        }
        if let Some(h) = hand_raised {
            body["hand_raised"] = serde_json::json!(h);
        }
        self.call_api("POST", "/api/rooms/media".into(), Some(body), |res, tx| {
            if let Err(e) = res {
                let _ = tx.send(UiEvent::RoomMediaError(e));
            }
        });
    }

    fn sync_room_cam_textures(&mut self, ctx: &egui::Context, mesh: &crate::rooms::RoomMeshContext) {
        let prev_local_seq = self.local_cam_tex.as_ref().map(|(s, _)| *s);
        let local_update = {
            let guard = mesh.local_cam_rgba.lock().unwrap();
            match guard.as_ref() {
                None => Some(None),
                Some((w, h, seq, rgba)) => {
                    if prev_local_seq != Some(*seq) && rgba.len() == (*w as usize) * (*h as usize) * 4 {
                        Some(Some((*w, *h, *seq, rgba.clone())))
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(opt_frame) = local_update {
            if let Some((w, h, seq, rgba)) = opt_frame {
                let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
                match &mut self.local_cam_tex {
                    Some((s, tex)) => {
                        tex.set(img, egui::TextureOptions::LINEAR);
                        *s = seq;
                    }
                    None => {
                        let tex = ctx.load_texture("room_local_cam", img, egui::TextureOptions::LINEAR);
                        self.local_cam_tex = Some((seq, tex));
                    }
                }
            } else {
                self.local_cam_tex = None;
            }
        }

        let (active_peer_ids, peer_updates): (
            std::collections::HashSet<String>,
            Vec<(String, u32, u32, u64, Vec<u8>)>,
        ) = {
            let guard = mesh.peer_cam_frames.lock().unwrap();
            let mut ids = std::collections::HashSet::with_capacity(guard.len());
            let mut updates = Vec::new();
            for (pid, (w, h, seq, rgba)) in guard.iter() {
                ids.insert(pid.clone());
                let prev_seq = self.peer_cam_textures.get(pid).map(|(s, _)| *s);
                if prev_seq != Some(*seq) && rgba.len() == (*w as usize) * (*h as usize) * 4 {
                    updates.push((pid.clone(), *w, *h, *seq, rgba.clone()));
                }
            }
            (ids, updates)
        };
        self.peer_cam_textures
            .retain(|k, _| active_peer_ids.contains(k));

        for (pid, w, h, seq, rgba) in peer_updates {
            let img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            match self.peer_cam_textures.get_mut(&pid) {
                Some((s, tex)) => {
                    tex.set(img, egui::TextureOptions::LINEAR);
                    *s = seq;
                }
                None => {
                    let tex = ctx.load_texture(
                        format!("room_peer_cam_{pid}"),
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.peer_cam_textures.insert(pid, (seq, tex));
                }
            }
        }
    }

    fn send_room_json(&self, session_id: &str, obj: Value) {
        if let Some(sess) = self.state.room_sessions.lock().unwrap().get(session_id).cloned() {
            let txt = obj.to_string();
            let _ = sess.to_room_tx.try_send(txt);
        }
    }

    fn send_wan_json(&self, session_id: &str, obj: Value) {
        if let Some(sess) = self.state.remote_sessions.lock().unwrap().get(session_id).cloned() {
            let txt = obj.to_string();
            let _ = sess.to_remote_tx.try_send(txt);
        }
    }

    fn spawn_clipboard_paste_join(&mut self, for_room: bool) {
        if for_room {
            self.room_join_status = "Đang đọc clipboard...".into();
        } else {
            self.quick_status = "Đang đọc clipboard...".into();
        }
        let tx = self.evt_tx.clone();
        std::thread::spawn(move || {
            let text = read_clipboard_text();
            let _ = tx.send(UiEvent::ClipboardInvite { for_room, text });
        });
    }

    fn apply_pasted_invite(&mut self, text: Option<String>, for_room: bool) {
        let Some(raw) = text.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
            let msg = "Clipboard trống hoặc chưa copy dòng mời.";
            if for_room {
                self.room_join_status = msg.into();
            } else {
                self.quick_status = msg.into();
            }
            return;
        };
        let Some(inv) = crate::qr::parse_join_invite(&raw) else {
            let msg = "Clipboard chưa có dòng mời (lantern://...) hoặc mã 9 số.";
            if for_room {
                self.room_join_status = msg.into();
            } else {
                self.quick_status = msg.into();
            }
            return;
        };
        if let Some(cu) = inv.coord_url {
            self.coord_url_input = cu;
        }
        if for_room {
            self.room_join_code = format_9_code(&inv.code);
            self.room_join_pin = inv.pin;
            self.trigger_room_join();
        } else {
            self.quick_target = format_9_code(&inv.code);
            self.quick_pin = inv.pin;
            self.trigger_quick_join();
        }
    }

    fn default_room_display_name(&self, preferred: &str) -> String {
        let pref = preferred.trim();
        if !pref.is_empty() {
            return pref.to_string();
        }
        if let Some(ref snap) = self.snapshot {
            if let Some(dn) = snap
                .get("active_account")
                .and_then(|a| a.get("display_name"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return dn.to_string();
            }
            if let Some(gn) = snap
                .get("guest_name")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return gn.to_string();
            }
        }
        let guest = self.guest_name_input.trim();
        if !guest.is_empty() {
            return guest.to_string();
        }
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "Khách".to_string())
    }

    fn open_room_prejoin(&mut self, mut entry: PendingRoomEntry) {
        if entry.display_name.trim().is_empty() {
            entry.display_name = self.default_room_display_name("");
        }
        if !self.room_devices_loaded {
            self.refresh_room_devices();
        }
        self.pending_room_entry = Some(entry);
    }

    fn execute_room_entry(&mut self, entry: PendingRoomEntry) {
        let display_name = entry.display_name.trim().to_string();
        let name_val = if display_name.is_empty() {
            Value::Null
        } else {
            Value::String(display_name.clone())
        };
        let pin = entry.pin.trim().to_string();
        let auto_share = entry.auto_share;
        match entry.action {
            PendingRoomAction::CreateQuick => {
                if !display_name.is_empty() {
                    self.room_create_name = display_name;
                }
                self.host_status = "Đang tạo Phòng họp...".into();
                let cap_src = self.capture_source.as_api_str();
                let hq = self.host_quality.as_preset_str();
                self.call_api("POST", "/api/host/capture-source".into(), Some(serde_json::json!({ "source": cap_src })), |_, _| {});
                self.call_api("POST", "/api/host/quality".into(), Some(serde_json::json!({ "preset": hq })), |_, _| {});
                self.call_api(
                    "POST",
                    "/api/rooms/create".into(),
                    Some(serde_json::json!({
                        "coord_url": self.coord_url_input.trim(),
                        "title": "Phòng họp",
                        "room_mode": "meeting",
                        "allow_anyone_share": true,
                        "display_name": name_val,
                    })),
                    move |res, tx| match res {
                        Ok(v) => {
                            let sid = v["sessionId"].as_str().unwrap_or("").to_string();
                            let code = v["roomCode"].as_str().unwrap_or("").to_string();
                            let _ = tx.send(UiEvent::OpenMeetingRoom {
                                session_id: sid,
                                room_code: code,
                                room_pin: String::new(),
                                auto_share,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::StatusMsg("host".into(), e));
                        }
                    },
                );
            }
            PendingRoomAction::CreateCustom => {
                if !display_name.is_empty() {
                    self.room_create_name = display_name;
                }
                self.room_create_pin = pin.clone();
                self.room_create_status = "Đang tạo phòng...".into();
                let pin_cb = pin.clone();
                self.call_api(
                    "POST",
                    "/api/rooms/create".into(),
                    Some(serde_json::json!({
                        "coord_url": self.coord_url_input.trim(),
                        "title": if self.room_create_title.trim().is_empty() { Value::Null } else { Value::String(self.room_create_title.trim().into()) },
                        "room_mode": self.room_create_mode,
                        "access_pin": pin,
                        "allow_anyone_share": self.room_create_anyone,
                        "waiting_room": self.room_create_wait,
                        "display_name": name_val,
                    })),
                    move |res, tx| match res {
                        Ok(v) => {
                            let _ = tx.send(UiEvent::OpenMeetingRoom {
                                session_id: v["sessionId"].as_str().unwrap_or("").into(),
                                room_code: v["roomCode"].as_str().unwrap_or("").into(),
                                room_pin: pin_cb,
                                auto_share,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::StatusMsg("room_create".into(), e));
                        }
                    },
                );
            }
            PendingRoomAction::JoinRoom {
                room_code,
                from_quick,
                ..
            } => {
                if !display_name.is_empty() {
                    self.room_join_name = display_name;
                }
                self.room_join_pin = pin.clone();
                if from_quick {
                    self.quick_pin = pin.clone();
                    self.quick_status = "Đang vào phòng họp...".into();
                } else {
                    self.room_join_status = "Đang vào phòng...".into();
                }
                let pin_cb = pin.clone();
                let err_key = if from_quick { "quick" } else { "room_join" };
                self.call_api(
                    "POST",
                    "/api/rooms/join".into(),
                    Some(serde_json::json!({
                        "coord_url": self.coord_url_input.trim(),
                        "room_code": room_code,
                        "pin": pin,
                        "display_name": name_val,
                    })),
                    move |res, tx| match res {
                        Ok(v) => {
                            let _ = tx.send(UiEvent::OpenMeetingRoom {
                                session_id: v["sessionId"].as_str().unwrap_or("").into(),
                                room_code: v["roomCode"].as_str().unwrap_or("").into(),
                                room_pin: pin_cb,
                                auto_share: false,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::StatusMsg(err_key.into(), e));
                        }
                    },
                );
            }
        }
    }

    fn trigger_quick_join(&mut self) {
        let raw = self.quick_target.trim().to_string();
        if let Some(inv) = crate::qr::parse_join_invite(&raw).filter(|p| p.structured) {
            self.quick_target = format_9_code(&inv.code);
            self.quick_pin = inv.pin;
            if let Some(cu) = inv.coord_url {
                self.coord_url_input = cu;
            }
        }
        let target = self.quick_target.trim().to_string();
        let digits: String = target.chars().filter(|c| c.is_ascii_digit()).collect();
        let pin = self.quick_pin.trim().to_string();
        if digits.len() == 9 && !target.contains('.') {
            self.quick_status = "Đang dò lộ trình & kết nối...".into();
            let pin_cb = pin.clone();
            self.call_api(
                "POST",
                "/api/smart-join".into(),
                Some(serde_json::json!({
                    "coord_url": self.coord_url_input.trim(),
                    "device_code": digits,
                    "pin": pin,
                    "force_wan": true,
                    "inspect_room_only": true,
                })),
                |res, tx| match res {
                    Ok(v) => {
                        if v["mode"] == "room_preview" {
                            let _ = tx.send(UiEvent::ShowRoomPreJoin(PendingRoomEntry {
                                action: PendingRoomAction::JoinRoom {
                                    room_code: v["roomCode"].as_str().unwrap_or("").into(),
                                    room_title: v["title"].as_str().unwrap_or("").into(),
                                    requires_pin: v["requiresPin"].as_bool().unwrap_or(false),
                                    waiting_room: v["waitingRoom"].as_bool().unwrap_or(false),
                                    participant_count: v["participantCount"].as_u64().unwrap_or(0) as usize,
                                    from_quick: true,
                                },
                                display_name: String::new(),
                                pin: pin_cb,
                                auto_share: false,
                            }));
                        } else if v["mode"] == "room" {
                            let _ = tx.send(UiEvent::OpenMeetingRoom {
                                session_id: v["sessionId"].as_str().unwrap_or("").into(),
                                room_code: v["roomCode"].as_str().unwrap_or("").into(),
                                room_pin: pin_cb,
                                auto_share: false,
                            });
                        } else if v["mode"] == "wan" {
                            let _ = tx.send(UiEvent::OpenWanRemote {
                                session_id: v["sessionId"].as_str().unwrap_or("").into(),
                                hostname: v["hostname"].as_str().unwrap_or("Remote Host").into(),
                                transport: v["transport"].as_str().unwrap_or("wan").into(),
                                rtt_ms: v["rttMs"].as_u64().unwrap_or(0) as u32,
                            });
                        } else {
                            let msg = format!(
                                "Đã ghép {} qua {} ({} ms) — vào Dashboard để mở.",
                                v["hostname"].as_str().unwrap_or(""),
                                v["address"].as_str().unwrap_or(""),
                                v["rttMs"].as_u64().unwrap_or(0)
                            );
                            let _ = tx.send(UiEvent::StatusMsg("quick".into(), msg));
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(UiEvent::StatusMsg("quick".into(), e));
                    }
                },
            );
        } else if !target.is_empty() {
            self.quick_status = "Đang ghép PIN trực tiếp qua LAN/IP...".into();
            self.call_api(
                "POST",
                "/api/pair".into(),
                Some(serde_json::json!({ "host": target, "pin": pin })),
                |res, tx| {
                    let msg = match res {
                        Ok(v) => format!(
                            "Đã ghép với {} ({})",
                            v["hostname"].as_str().unwrap_or(""),
                            v["address"].as_str().unwrap_or("")
                        ),
                        Err(e) => e,
                    };
                    let _ = tx.send(UiEvent::StatusMsg("quick".into(), msg));
                },
            );
        }
    }

    fn trigger_room_join(&mut self) {
        let raw = self.room_join_code.trim().to_string();
        if let Some(inv) = crate::qr::parse_join_invite(&raw).filter(|p| p.structured) {
            self.room_join_code = format_9_code(&inv.code);
            self.room_join_pin = inv.pin;
            if let Some(cu) = inv.coord_url {
                self.coord_url_input = cu;
            }
        }
        let digits: String = self.room_join_code.chars().filter(|c| c.is_ascii_digit()).collect();
        let clean_code = if digits.len() == 9 {
            digits
        } else {
            self.room_join_code.trim().to_string()
        };
        if clean_code.is_empty() {
            self.room_join_status = "Vui lòng nhập Mã phòng 9 số hoặc dán dòng mời.".into();
            return;
        }
        self.room_join_status.clear();
        let display_name = self.default_room_display_name(&self.room_join_name);
        let pin = self.room_join_pin.trim().to_string();
        self.open_room_prejoin(PendingRoomEntry {
            action: PendingRoomAction::JoinRoom {
                room_code: clean_code,
                room_title: String::new(),
                requires_pin: false,
                waiting_room: false,
                participant_count: 0,
                from_quick: false,
            },
            display_name,
            pin,
            auto_share: false,
        });
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        let mut need_state_refresh = false;
        while let Ok(ev) = self.evt_rx.try_recv() {
            ctx.request_repaint();
            match ev {
                UiEvent::StateSnapshot(v) => {
                    if self.guest_name_input.is_empty() {
                        if let Some(g) = v.get("guest_name").and_then(|x| x.as_str()) {
                            self.guest_name_input = g.to_string();
                        }
                    }
                    if self.play_host.is_empty() {
                        if let Some(first) = v
                            .get("paired_hosts")
                            .and_then(|x| x.as_array())
                            .and_then(|a| a.first())
                            .and_then(|h| h.get("name"))
                            .and_then(|n| n.as_str())
                        {
                            self.play_host = first.to_string();
                        }
                    }
                    self.snapshot = Some(v);
                }
                UiEvent::DevicesSnapshot(v) => {
                    self.devices = v
                        .get("devices")
                        .and_then(|x| x.as_array())
                        .cloned()
                        .unwrap_or_default();
                }
                UiEvent::TailscaleSnapshot(v) => {
                    self.tailscale = Some(v);
                }
                UiEvent::AccountsSnapshot(v) => {
                    self.accounts = Some(v);
                }
                UiEvent::AutoRecommend(v) => {
                    self.auto_rec = Some(v);
                }
                UiEvent::DiscoveredHosts(list) => {
                    self.discovered = list;
                }
                UiEvent::AppsLoaded(list) => {
                    if !list.is_empty() {
                        self.play_app = list[0].clone();
                        self.apps = list;
                    }
                }
                UiEvent::StatusMsg(slot, msg) => match slot.as_str() {
                    "quick" => self.quick_status = msg,
                    "host" => {
                        self.host_status = msg;
                        need_state_refresh = true;
                    }
                    "room_create" => self.room_create_status = msg,
                    "room_join" => self.room_join_status = msg,
                    "devices" => self.devices_status = msg,
                    "ts" => self.ts_status = msg,
                    "play" => self.play_status = msg,
                    "auto" => self.auto_status = msg,
                    "accounts" => self.accounts_status = msg,
                    "policy" => self.policy_status = msg,
                    "update" => self.update_status = msg,
                    "turn_test" => {
                        self.turn_test_running = false;
                        self.turn_status = msg;
                    }
                    "auth" => self.auth_status = msg,
                    _ => {}
                },
                UiEvent::OpenWanRemote {
                    session_id,
                    hostname,
                    transport,
                    rtt_ms,
                } => {
                    self.start_wan_feed(ctx.clone(), &session_id);
                    self.stage = ActiveStage::WanRemote {
                        session_id,
                        hostname,
                        transport,
                        rtt_ms,
                    };
                }
                UiEvent::ShowRoomPreJoin(mut entry) => {
                    self.quick_status.clear();
                    if entry.display_name.trim().is_empty() {
                        entry.display_name = self.default_room_display_name(&self.room_join_name);
                    }
                    self.open_room_prejoin(entry);
                }
                UiEvent::OpenMeetingRoom {
                    session_id,
                    room_code,
                    room_pin,
                    auto_share,
                } => {
                    self.active_room_pin = room_pin;
                    self.host_status = "Sẵn sàng chia sẻ với độ trễ phần cứng.".into();
                    self.room_create_status.clear();
                    self.room_join_status.clear();
                    self.start_room_feed(ctx.clone(), &session_id);
                    if !self.room_devices_loaded {
                        self.refresh_room_devices();
                    }
                    let init_mic = self.room_init_mic;
                    let init_cam = self.room_init_cam;
                    if init_mic || init_cam || self.room_noise_filter {
                        self.apply_room_media(
                            &session_id,
                            Some(init_mic),
                            Some(init_cam),
                            Some(self.room_noise_filter),
                            Some(false),
                        );
                    }
                    self.room_init_mic = false;
                    self.room_init_cam = false;
                    if auto_share {
                        self.send_room_json(&session_id, serde_json::json!({"type": "start_share"}));
                    }
                    self.stage = ActiveStage::MeetingRoom {
                        session_id,
                        room_code,
                    };
                }
                UiEvent::RoomDevicesLoaded { mics, cams } => {
                    self.room_mics = mics;
                    self.room_cams = cams;
                    self.room_devices_loaded = true;
                }
                UiEvent::RoomMediaError(err) => {
                    if let Some(ref f) = self.feed {
                        *f.toast.lock().unwrap() = Some(err);
                    }
                }
                UiEvent::StageClosed { is_room, reason } => {
                    if let ActiveStage::WanRemote { ref session_id, .. } = self.stage {
                        let sid = session_id.clone();
                        self.cancel_wan_session(&sid);
                    }
                    self.stop_feed();
                    self.stage = ActiveStage::Console;
                    if is_room {
                        self.host_status = "Sẵn sàng chia sẻ với độ trễ phần cứng.".into();
                        self.room_create_status.clear();
                        self.room_join_status = reason;
                        need_state_refresh = true;
                    } else {
                        self.quick_status = reason;
                    }
                }
                UiEvent::ClipboardInvite { for_room, text } => {
                    self.apply_pasted_invite(text, for_room);
                }
            }
        }
        if need_state_refresh {
            self.refresh_state();
        }
    }

    fn execute_consent_action(&mut self, action: ConsentAction) {
        match action {
            ConsentAction::ToggleConsentKey(key) => {
                let mut cur = self.state.consent.lock().unwrap().clone();
                match key.as_str() {
                    "tailscale_local" => cur.tailscale_local = true,
                    "tailscale_api" => cur.tailscale_api = true,
                    "public_stun" => cur.public_stun = true,
                    "router_portmap" => cur.router_portmap = true,
                    "other_vpn_overlays" => cur.other_vpn_overlays = true,
                    "github_updates" => cur.github_updates = true,
                    _ => {}
                }
                if let Ok(v) = serde_json::to_value(&cur) {
                    self.call_api("POST", "/api/consent".into(), Some(v), |_, _| {});
                }
                cur.save();
                *self.state.consent.lock().unwrap() = cur;
                self.refresh_state();
                self.refresh_tailscale();
            }
            ConsentAction::TailscaleLocal => {
                self.call_api(
                    "POST",
                    "/api/tailscale/link".into(),
                    Some(serde_json::json!({
                        "confirm_consent": true,
                        "mode": "local",
                        "prefer_tailscale_routing": true
                    })),
                    |res, tx| match res {
                        Ok(v) => {
                            let _ = tx.send(UiEvent::TailscaleSnapshot(v));
                            let _ = tx.send(UiEvent::StatusMsg("ts".into(), "Đã liên kết Tailscale cục bộ.".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::StatusMsg("ts".into(), e));
                        }
                    },
                );
                self.refresh_state();
            }
            ConsentAction::TailscaleApi => {
                let local_ok = self.state.consent.lock().unwrap().tailscale_local;
                self.call_api(
                    "POST",
                    "/api/tailscale/link".into(),
                    Some(serde_json::json!({
                        "confirm_consent": true,
                        "mode": if local_ok { "both" } else { "api" },
                        "tailnet": self.ts_tailnet.trim(),
                        "api_key": self.ts_apikey.trim(),
                        "prefer_tailscale_routing": self.ts_prefer_route,
                    })),
                    |res, tx| match res {
                        Ok(v) => {
                            let _ = tx.send(UiEvent::TailscaleSnapshot(v));
                            let _ = tx.send(UiEvent::StatusMsg("ts".into(), "Đã liên kết Tailscale Cloud API.".into()));
                        }
                        Err(e) => {
                            let _ = tx.send(UiEvent::StatusMsg("ts".into(), e));
                        }
                    },
                );
                self.refresh_state();
            }
            ConsentAction::GithubCheck => {
                self.update_status = "Đang kiểm tra phiên bản mới từ GitHub Releases...".into();
                self.call_api(
                    "POST",
                    "/api/update/check".into(),
                    Some(serde_json::json!({
                        "manifest_url": self.update_url_input.trim(),
                        "confirm_consent": true
                    })),
                    |res, tx| {
                        let msg = match res {
                            Ok(v) => {
                                if v["updateAvailable"].as_bool() == Some(true) {
                                    format!(
                                        "Có bản mới v{} (Ed25519={}): {}",
                                        v["latestVersion"].as_str().unwrap_or("?"),
                                        v["signatureVerified"].as_bool().unwrap_or(false),
                                        v["asset"]["url"].as_str().unwrap_or("")
                                    )
                                } else {
                                    format!("Bạn đang dùng bản mới nhất (v{}).", v["currentVersion"].as_str().unwrap_or("?"))
                                }
                            }
                            Err(e) => e,
                        };
                        let _ = tx.send(UiEvent::StatusMsg("update".into(), msg));
                    },
                );
                self.refresh_state();
            }
            ConsentAction::GithubInstall => {
                self.update_status = "Đang tải gói cài đặt & xác minh chữ ký Ed25519 + SHA-256...".into();
                self.call_api(
                    "POST",
                    "/api/update/install".into(),
                    Some(serde_json::json!({
                        "manifest_url": self.update_url_input.trim(),
                        "launch_installer": true,
                        "confirm_consent": true
                    })),
                    |res, tx| {
                        let msg = match res {
                            Ok(v) => {
                                if v["launched"].as_bool() == Some(true) {
                                    format!("Đã xác minh & mở bộ cài v{}", v["version"].as_str().unwrap_or("?"))
                                } else {
                                    format!("Đã tải & xác minh tại: {}", v["savedPath"].as_str().unwrap_or(""))
                                }
                            }
                            Err(e) => e,
                        };
                        let _ = tx.send(UiEvent::StatusMsg("update".into(), msg));
                    },
                );
                self.refresh_state();
            }
        }
    }
}

impl eframe::App for LanternDesktopApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        normalize_ime_events(&mut raw_input.events, &mut self.ime_preedit_active);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events(ctx);
        if self.last_poll.elapsed() >= Duration::from_millis(1200) {
            self.last_poll = Instant::now();
            self.refresh_state();
        }

        // Render stage or main console
        match self.stage.clone() {
            ActiveStage::WanRemote {
                session_id,
                hostname,
                transport,
                rtt_ms,
            } => {
                self.render_wan_stage(ctx, &session_id, &hostname, &transport, rtt_ms);
            }
            ActiveStage::MeetingRoom {
                session_id,
                room_code,
            } => {
                self.render_room_stage(ctx, &session_id, &room_code);
            }
            ActiveStage::Console => {
                self.render_console(ctx);
            }
        }

        self.render_modals(ctx);
    }
}

impl Clone for ActiveStage {
    fn clone(&self) -> Self {
        match self {
            Self::Console => Self::Console,
            Self::WanRemote {
                session_id,
                hostname,
                transport,
                rtt_ms,
            } => Self::WanRemote {
                session_id: session_id.clone(),
                hostname: hostname.clone(),
                transport: transport.clone(),
                rtt_ms: *rtt_ms,
            },
            Self::MeetingRoom {
                session_id,
                room_code,
            } => Self::MeetingRoom {
                session_id: session_id.clone(),
                room_code: room_code.clone(),
            },
        }
    }
}

impl LanternDesktopApp {
    fn update_video_texture(&mut self, ctx: &egui::Context) -> Option<(egui::TextureId, egui::Vec2)> {
        let (frame_opt, last_decoded_at) = self.feed.as_ref().map_or((None, None), |feed| {
            let mut screen = feed.screen.lock().unwrap();
            (screen.pending.take(), screen.last_decoded_at)
        });
        let stalled = last_decoded_at.is_some_and(|last| last.elapsed() >= SCREEN_FRAME_TIMEOUT);
        if stalled || last_decoded_at.is_none() {
            if self.video_tex.take().is_some() && stalled {
                log_screen_event("no decoded screen frames for 5s; hiding stale frame");
            }
            return None;
        }
        if let Some(last) = last_decoded_at {
            ctx.request_repaint_after(SCREEN_FRAME_TIMEOUT.saturating_sub(last.elapsed()));
        }
        if let Some(fr) = frame_opt {
            self.last_tex_seq = fr.seq;
            let img = egui::ColorImage::from_rgba_unmultiplied(
                [fr.width as usize, fr.height as usize],
                &fr.rgba,
            );
            match &mut self.video_tex {
                Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                None => {
                    self.video_tex = Some(ctx.load_texture(
                        "lantern_remote_screen",
                        img,
                        egui::TextureOptions::LINEAR,
                    ));
                }
            }
        }
        self.video_tex.as_ref().map(|t| (t.id(), t.size_vec2()))
    }

    fn render_console(&mut self, ctx: &egui::Context) {
        let snap = self.snapshot.clone().unwrap_or(Value::Null);
        let active_acct = snap.get("active_account").and_then(|x| x.as_str()).map(str::to_string);
        let guest_name = snap
            .get("guest_name")
            .and_then(|x| x.as_str())
            .unwrap_or("Khách")
            .to_string();
        let strict_mode = snap
            .get("policy")
            .and_then(|p| p.get("strict_mode"))
            .and_then(|x| x.as_bool())
            .unwrap_or(false);

        egui::TopBottomPanel::top("topbar").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.heading("Lantern Stream");
                ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                ui.separator();
                for (tab, lbl) in [
                    (NavTab::Connect, "Trang chủ"),
                    (NavTab::Rooms, "Phòng họp"),
                    (NavTab::Devices, "Thiết bị & Tailscale"),
                    (NavTab::Dashboard, "Dashboard"),
                    (NavTab::Settings, "Cài đặt & Tài khoản"),
                ] {
                    if ui.selectable_label(self.tab == tab, lbl).clicked() {
                        self.tab = tab;
                        match tab {
                            NavTab::Rooms => {
                                if !self.room_devices_loaded {
                                    self.refresh_room_devices();
                                }
                            }
                            NavTab::Devices => {
                                self.refresh_devices();
                                self.refresh_tailscale();
                            }
                            NavTab::Settings => {
                                self.refresh_accounts();
                                self.refresh_auto_rec(&self.auto_preset);
                            }
                            _ => {}
                        }
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let theme_lbl = if self.dark_mode { "🌙 Dark" } else { "☀ Light" };
                    if ui.button(theme_lbl).clicked() {
                        self.dark_mode = !self.dark_mode;
                        ctx.set_visuals(if self.dark_mode {
                            egui::Visuals::dark()
                        } else {
                            egui::Visuals::light()
                        });
                    }
                    let acct_lbl = match active_acct {
                        Some(ref u) => format!("🟢 @{u}"),
                        None => format!("👤 {guest_name}"),
                    };
                    if ui.button(acct_lbl).clicked() {
                        self.refresh_accounts();
                        self.show_account_modal = true;
                    }
                    let mode_lbl = if strict_mode { "🛡 Strict" } else { "⚡ Quick" };
                    if ui.button(mode_lbl).clicked() {
                        let mut pol = self.state.policy.lock().unwrap().clone();
                        pol.strict_mode = !strict_mode;
                        pol.host_accept_required = !strict_mode;
                        pol.save();
                        *self.state.policy.lock().unwrap() = pol;
                        self.refresh_state();
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
                NavTab::Connect => self.ui_tab_connect(ui, &snap),
                NavTab::Rooms => self.ui_tab_rooms(ui, &snap),
                NavTab::Devices => self.ui_tab_devices(ui),
                NavTab::Dashboard => self.ui_tab_dashboard(ui, &snap),
                NavTab::Settings => self.ui_tab_settings(ui, &snap),
            });
        });
    }

    fn ui_tab_connect(&mut self, ui: &mut egui::Ui, snap: &Value) {
        let host_running = snap.get("host_running").and_then(|x| x.as_bool()).unwrap_or(false);
        let host_code = snap.get("host_device_code").and_then(|x| x.as_str()).unwrap_or("");
        let host_pin = snap.get("host_pin").and_then(|x| x.as_str()).unwrap_or("------");
        let host_ticket = snap.get("host_one_time_ticket").and_then(|x| x.as_str()).unwrap_or("");

        ui.columns(2, |cols| {
            // Left: Share / Host
            cols[0].group(|ui| {
                ui.horizontal(|ui| {
                    ui.heading("Bắt đầu chia sẻ hoặc Tạo phòng");
                    if host_running {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.colored_label(egui::Color32::from_rgb(63, 185, 80), "⚡ Đang phát 1-1");
                        });
                    }
                });
                ui.label("Chọn đúng chế độ — kết nối riêng 1-1 hoặc Phòng họp nhiều người (không cần đăng nhập).");
                ui.add_space(6.0);
                ui.add_enabled_ui(!host_running, |ui| {
                    ui.group(|ui| {
                        ui.strong("⚡ Kết nối riêng 1-1 (1 người · Độ trễ thấp nhất)");
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(&mut self.share_mode, ShareModeChoice::DirectRemoteControl, "🖱 Điều khiển từ xa");
                            ui.selectable_value(&mut self.share_mode, ShareModeChoice::DirectViewOnly, "👁 Chỉ xem màn hình");
                        });
                        ui.small("Dùng để điều khiển máy tính hoặc chia sẻ nhanh cho 1 người. Không có phòng Mic/Cam/Chat.");
                    });
                    ui.add_space(4.0);
                    ui.group(|ui| {
                        ui.strong("👥 Phòng họp (Nhiều người · Mic · Camera · Chat)");
                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(&mut self.share_mode, ShareModeChoice::MeetingRoom, "👥 Phòng họp (Họp nhóm & Trình chiếu)");
                        });
                        ui.small("Nhiều người cùng vào — Chủ phòng tự điều khiển quyền chia sẻ màn hình, tắt Mic & Camera thành viên.");
                    });
                });
                ui.add_space(4.0);
                let info_color = if self.dark_mode {
                    egui::Color32::from_rgb(88, 166, 255)
                } else {
                    egui::Color32::from_rgb(9, 105, 218)
                };
                ui.colored_label(info_color, format!("ℹ {}", self.share_mode.summary_vi()));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("Nguồn phát:");
                    let prev_src = self.capture_source;
                    ui.selectable_value(&mut self.capture_source, CaptureSourceChoice::FullScreen, "🖥 Toàn màn hình");
                    ui.selectable_value(&mut self.capture_source, CaptureSourceChoice::AppWindow, "🪟 Cửa sổ ứng dụng");
                    ui.selectable_value(&mut self.capture_source, CaptureSourceChoice::PickEachTime, "🎯 Hỏi mỗi lần");
                    if host_running && self.capture_source != prev_src {
                        let mode = self.capture_source.as_api_str();
                        self.call_api("POST", "/api/host/capture-source".into(), Some(serde_json::json!({ "source": mode })), |_, _| {});
                        self.host_status = format!("Đã chuyển nguồn phát: {}", self.capture_source.label_vi());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Chất lượng phát tối đa:");
                    let prev_hq = self.host_quality;
                    egui::ComboBox::from_id_salt("host_quality_cb")
                        .selected_text(self.host_quality.label_vi())
                        .show_ui(ui, |ui| {
                            for q in [
                                QuickQualityChoice::Auto,
                                QuickQualityChoice::Mobile480,
                                QuickQualityChoice::Balanced720,
                                QuickQualityChoice::Sharp1080,
                                QuickQualityChoice::Ultra1080,
                                QuickQualityChoice::QuadHd1440,
                            ] {
                                ui.selectable_value(&mut self.host_quality, q, q.label_vi());
                            }
                        });
                    if host_running && self.host_quality != prev_hq {
                        let preset = self.host_quality.as_preset_str();
                        self.call_api("POST", "/api/host/quality".into(), Some(serde_json::json!({ "preset": preset })), |_, _| {});
                    }
                });
                if !self.share_mode.is_multi_room() {
                    let mut allow_audio = snap
                        .get("policy")
                        .and_then(|p| p.get("allow_audio"))
                        .and_then(|x| x.as_bool())
                        .unwrap_or(true);
                    if ui.checkbox(&mut allow_audio, "🔊 Phát âm thanh hệ thống (Audio)").changed() {
                        let mut pol = self.state.policy.lock().unwrap().clone();
                        pol.allow_audio = allow_audio;
                        pol.save();
                        *self.state.policy.lock().unwrap() = pol;
                        self.refresh_state();
                    }
                } else {
                    ui.small("💡 Bấm nút bên dưới sẽ mở hộp thoại chọn Tên hiển thị, Micro & Camera trước khi vào phòng.");
                }
                ui.add_space(6.0);
                if !host_running {
                    if ui
                        .add(
                            egui::Button::new(self.share_mode.start_button_label())
                                .min_size(egui::vec2(260.0, 32.0)),
                        )
                        .clicked()
                    {
                        match self.share_mode {
                            ShareModeChoice::MeetingRoom => {
                                let display_name = self.default_room_display_name(&self.room_create_name);
                                self.open_room_prejoin(PendingRoomEntry {
                                    action: PendingRoomAction::CreateQuick,
                                    display_name,
                                    pin: String::new(),
                                    auto_share: false,
                                });
                            }
                            ShareModeChoice::DirectRemoteControl | ShareModeChoice::DirectViewOnly => {
                                let mode_str = if self.share_mode == ShareModeChoice::DirectViewOnly {
                                    "present"
                                } else {
                                    "remote_control"
                                };
                                let cap_src = self.capture_source.as_api_str();
                                let hq = self.host_quality.as_preset_str();
                                self.host_status = "Đang khởi động Host 1-1 & đăng ký mã 9 số...".into();
                                self.call_api(
                                    "POST",
                                    "/api/host/quick-share".into(),
                                    Some(serde_json::json!({
                                        "synthetic": false,
                                        "room_mode": mode_str,
                                        "capture_source": cap_src,
                                        "quality": hq,
                                    })),
                                    |res, tx| {
                                        let msg = match res {
                                            Ok(v) => format!(
                                                "Sẵn sàng · Mã P2P: {} · PIN: {}",
                                                v["deviceCode"].as_str().unwrap_or("---"),
                                                v["accessPin"].as_str().unwrap_or("------")
                                            ),
                                            Err(e) => e,
                                        };
                                        let _ = tx.send(UiEvent::StatusMsg("host".into(), msg));
                                    },
                                );
                            }
                        }
                    }
                } else {
                    ui.horizontal(|ui| {
                        if ui.button("⏹ Dừng chia sẻ").clicked() {
                            self.call_api("POST", "/api/host/stop".into(), Some(serde_json::json!({})), |_, tx| {
                                let _ = tx.send(UiEvent::StatusMsg("host".into(), "Đã dừng chia sẻ.".into()));
                            });
                        }
                        if ui.button("🔄 Chọn lại màn hình / cửa sổ").clicked() {
                            self.call_api("POST", "/api/host/capture-source".into(), Some(serde_json::json!({ "source": "pick" })), |_, _| {});
                            self.host_status = "Sẵn sàng mở hộp thoại chọn màn hình / cửa sổ.".into();
                        }
                    });
                    ui.add_space(6.0);
                    ui.group(|ui| {
                        let invite_line = if !host_ticket.is_empty() {
                            crate::qr::build_one_time_invite_payload(
                                host_code,
                                host_ticket,
                                self.coord_url_input.trim(),
                                crate::DEFAULT_COORD_URL,
                            )
                        } else {
                            crate::qr::build_join_qr_payload(
                                host_code,
                                host_pin,
                                self.coord_url_input.trim(),
                                crate::DEFAULT_COORD_URL,
                            )
                        };
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(format!("Mã phòng P2P:  {}", format_9_code(host_code)));
                                ui.label(format!("PIN 6 số:  {host_pin}"));
                                if !host_ticket.is_empty() {
                                    ui.small("Vé mời 1 lần (QR / Link · 5 phút, không lộ PIN)");
                                }
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("📋 Copy dòng mời").clicked() && !host_code.is_empty() {
                                        ctx_copy(ui.ctx(), &invite_line);
                                        self.host_status = "Đã copy dòng mời 1 chạm — gửi để máy kia dán vào là kết nối ngay!".into();
                                    }
                                    if ui.button("Copy mã").clicked() && !host_code.is_empty() {
                                        ctx_copy(ui.ctx(), host_code);
                                        self.host_status = format!("Đã copy mã {}", format_9_code(host_code));
                                    }
                                    if ui.button("Copy Mã + PIN").clicked() && !host_code.is_empty() {
                                        ctx_copy(
                                            ui.ctx(),
                                            &format!("Mã: {} | PIN: {host_pin}", format_9_code(host_code)),
                                        );
                                        self.host_status = "Đã copy Mã + PIN".into();
                                    }
                                });
                            });
                            if !host_code.is_empty() {
                                ui.add_space(10.0);
                                ui.vertical_centered(|ui| {
                                    draw_qr_box(ui, &invite_line, 128.0);
                                    ui.small("Quét QR bằng Android");
                                });
                            }
                        });
                    });
                }
                ui.add_space(4.0);
                ui.label(&self.host_status);

                // Guest Accept Queue
                if let Some(guests) = snap.get("pending_guests").and_then(|x| x.as_array()) {
                    if !guests.is_empty() {
                        ui.separator();
                        ui.strong("🛡 Khách đang xin vào (Strict Accept)");
                        for g in guests {
                            let gid = g["id"].as_str().unwrap_or("").to_string();
                            let gname = g["client_name"].as_str().unwrap_or("Khách");
                            ui.horizontal(|ui| {
                                ui.label(gname);
                                if ui.button("Chỉ xem").clicked() {
                                    self.call_api("POST", "/api/host/guest-decide".into(), Some(serde_json::json!({"request_id": gid, "approve": true, "view_only": true})), |_, _| {});
                                }
                                if ui.button("Cho phép").clicked() {
                                    self.call_api("POST", "/api/host/guest-decide".into(), Some(serde_json::json!({"request_id": gid, "approve": true, "view_only": false})), |_, _| {});
                                }
                                if ui.button("Từ chối").clicked() {
                                    self.call_api("POST", "/api/host/guest-decide".into(), Some(serde_json::json!({"request_id": gid, "approve": false})), |_, _| {});
                                }
                            });
                        }
                    }
                }
            });

            // Right: Smart Join
            cols[1].group(|ui| {
                ui.heading("Tham gia bằng Mã / Link mời");
                ui.label("Dùng chung cho cả Kết nối 1-1 lẫn Phòng họp — app tự nhận diện.");
                ui.add_space(6.0);
                ui.label("Dán dòng mời (lantern://...), Mã 9 số hoặc IP:");
                let target_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.quick_target)
                        .hint_text("VD: lantern://join?c=... hoặc 515 737 209"),
                );
                let mut pasted_auto_join = false;
                if target_resp.changed() {
                    if let Some(inv) = crate::qr::parse_join_invite(&self.quick_target).filter(|p| p.structured) {
                        self.quick_target = format_9_code(&inv.code);
                        self.quick_pin = inv.pin;
                        if let Some(cu) = inv.coord_url {
                            self.coord_url_input = cu;
                        }
                        pasted_auto_join = true;
                    }
                }
                ui.label("PIN (bỏ trống nếu phòng họp mở):");
                let pin_resp = ui.text_edit_singleline(&mut self.quick_pin);
                let pressed_enter = (target_resp.lost_focus() || pin_resp.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    ui.label("Độ phân giải nhận:");
                    egui::ComboBox::from_id_salt("viewer_resolution_cb")
                        .selected_text(self.viewer_resolution.as_preset_str())
                        .show_ui(ui, |ui| {
                            for resolution in [
                                QuickQualityChoice::Mobile480,
                                QuickQualityChoice::Balanced720,
                                QuickQualityChoice::Sharp1080,
                                QuickQualityChoice::QuadHd1440,
                            ] {
                                ui.selectable_value(
                                    &mut self.viewer_resolution, resolution, resolution.as_preset_str(),
                                );
                            }
                        });
                    ui.label("FPS:");
                    egui::ComboBox::from_id_salt("viewer_fps_cb")
                        .selected_text(self.viewer_fps.to_string())
                        .show_ui(ui, |ui| {
                            for fps in [30, 60] {
                                ui.selectable_value(&mut self.viewer_fps, fps, fps.to_string());
                            }
                        });
                    let (_, _, _, kbps) = self.viewer_params();
                    ui.label(format!("Video mục tiêu {:.1} Mbps", kbps as f32 / 1000.0));
                });
                ui.add_space(6.0);
                let mut trigger_now = pasted_auto_join || pressed_enter;
                ui.horizontal_wrapped(|ui| {
                    if ui.button("🔗 Kết nối ngay").clicked() {
                        trigger_now = true;
                    }
                    if ui.button("📋 Dán & Vào ngay").clicked() {
                        self.spawn_clipboard_paste_join(false);
                    }
                    if ui.button("Quét LAN").clicked() {
                        self.quick_status = "Đang quét mạng LAN (mDNS)...".into();
                        self.call_api("POST", "/api/discover".into(), Some(serde_json::json!({})), |res, tx| {
                            if let Ok(Value::Array(arr)) = res {
                                let n = arr.len();
                                let _ = tx.send(UiEvent::DiscoveredHosts(arr));
                                let _ = tx.send(UiEvent::StatusMsg("quick".into(), format!("Tìm thấy {n} máy trên LAN.")));
                            }
                        });
                    }
                });
                if trigger_now {
                    self.trigger_quick_join();
                }
                ui.label(&self.quick_status);

                ui.separator();
                ui.strong("Máy gần đây & Cùng mạng LAN:");
                for d in &self.discovered {
                    let name = d["name"].as_str().unwrap_or("Host");
                    let ip = d["addresses"].as_array().and_then(|a| a.first()).and_then(|x| x.as_str()).unwrap_or("");
                    ui.horizontal(|ui| {
                        ui.label(format!("{name} ({ip})"));
                        if ui.button("Chọn").clicked() {
                            self.quick_target = ip.to_string();
                        }
                    });
                }
            });
        });
    }

    fn ui_tab_rooms(&mut self, ui: &mut egui::Ui, snap: &Value) {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("🎙 Thiết bị Phòng họp (Mic & Camera):");
                if ui.button("🔄 Làm mới").clicked() {
                    self.refresh_room_devices();
                }
                ui.checkbox(&mut self.room_init_mic, "🎤 Bật Mic khi vào");
                ui.checkbox(&mut self.room_init_cam, "📷 Bật Camera khi vào");
                ui.checkbox(&mut self.room_noise_filter, "✨ Lọc tiếng ồn (tuỳ chọn)");
                ui.label("Mic:");
                let mic_lbl = if self.room_selected_mic.is_empty() {
                    "Mặc định hệ thống".to_string()
                } else {
                    self.room_selected_mic.clone()
                };
                egui::ComboBox::from_id_salt("pre_room_mic_cb")
                    .selected_text(mic_lbl)
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.room_selected_mic, String::new(), "Mặc định hệ thống");
                        for m in &self.room_mics {
                            ui.selectable_value(&mut self.room_selected_mic, m.clone(), m);
                        }
                    });
                ui.label("Cam:");
                let cam_lbl = self
                    .room_cams
                    .iter()
                    .find(|(id, _)| id == &self.room_selected_cam)
                    .map(|(_, l)| l.clone())
                    .unwrap_or_else(|| "Tự động".to_string());
                egui::ComboBox::from_id_salt("pre_room_cam_cb")
                    .selected_text(cam_lbl)
                    .width(170.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.room_selected_cam, String::new(), "Tự động");
                        for (id, label) in &self.room_cams {
                            ui.selectable_value(&mut self.room_selected_cam, id.clone(), label);
                        }
                    });
            });
        });
        ui.add_space(6.0);
        ui.columns(2, |cols| {
            cols[0].group(|ui| {
                ui.heading("Tạo Phòng họp mới");
                ui.label("Tên phòng:");
                ui.text_edit_singleline(&mut self.room_create_title);
                ui.label("Chế độ phòng:");
                if self.room_create_mode == "present" {
                    self.room_create_mode = "meeting".into();
                }
                egui::ComboBox::from_id_salt("room_mode_cb")
                    .selected_text(match self.room_create_mode.as_str() {
                        "remote_control" => "🖱 Phòng họp + Hỗ trợ điều khiển từ xa",
                        _ => "👥 Phòng họp (Chuẩn — Mic, Cam, Chat, chia sẻ màn hình)",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.room_create_mode,
                            "meeting".into(),
                            "👥 Phòng họp (Chuẩn — Mic, Cam, Chat, chia sẻ màn hình)",
                        );
                        ui.selectable_value(
                            &mut self.room_create_mode,
                            "remote_control".into(),
                            "🖱 Phòng họp + Hỗ trợ điều khiển từ xa",
                        );
                    });
                ui.small(match self.room_create_mode.as_str() {
                    "remote_control" => "Phòng nhiều người hỗ trợ kỹ thuật — Chủ phòng có thể cấp quyền điều khiển máy và quản lý Mic/Cam.",
                    _ => "Chủ phòng toàn quyền bật/tắt quyền chia sẻ màn hình, tắt Mic & Camera thành viên ngay trong phòng.",
                });
                ui.label("PIN (bỏ trống = phòng mở):");
                ui.text_edit_singleline(&mut self.room_create_pin);
                ui.label("Tên hiển thị của bạn:");
                ui.text_edit_singleline(&mut self.room_create_name);
                ui.checkbox(&mut self.room_create_anyone, "Cho phép thành viên tự chia sẻ màn hình");
                ui.checkbox(&mut self.room_create_wait, "Bật Phòng chờ (Chủ phòng duyệt)");
                if ui.button("🚀 Tạo & Vào phòng ngay").clicked() {
                    self.room_create_status.clear();
                    let display_name = self.default_room_display_name(&self.room_create_name);
                    let pin = self.room_create_pin.trim().to_string();
                    self.open_room_prejoin(PendingRoomEntry {
                        action: PendingRoomAction::CreateCustom,
                        display_name,
                        pin,
                        auto_share: false,
                    });
                }
                ui.label(&self.room_create_status);
            });

            cols[1].group(|ui| {
                ui.heading("Tham gia Phòng họp");
                ui.label("Dán dòng mời (lantern://...) hoặc Mã phòng 9 số:");
                let code_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.room_join_code)
                        .hint_text("VD: lantern://join?c=... hoặc 515 737 209"),
                );
                let mut pasted_room_join = false;
                if code_resp.changed() {
                    if let Some(inv) = crate::qr::parse_join_invite(&self.room_join_code).filter(|p| p.structured) {
                        self.room_join_code = format_9_code(&inv.code);
                        self.room_join_pin = inv.pin;
                        if let Some(cu) = inv.coord_url {
                            self.coord_url_input = cu;
                        }
                        pasted_room_join = true;
                    }
                }
                ui.label("PIN (nếu có):");
                let rpin_resp = ui.text_edit_singleline(&mut self.room_join_pin);
                ui.label("Tên hiển thị:");
                ui.text_edit_singleline(&mut self.room_join_name);
                let enter_room = (code_resp.lost_focus() || rpin_resp.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let mut join_room_now = pasted_room_join || enter_room;
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Vào phòng").clicked() {
                        join_room_now = true;
                    }
                    if ui.button("📋 Dán & Vào ngay").clicked() {
                        self.spawn_clipboard_paste_join(true);
                    }
                });
                if join_room_now {
                    self.trigger_room_join();
                }
                ui.label(&self.room_join_status);
                ui.separator();
                ui.strong("Phòng gần đây:");
                if let Some(rooms) = snap.get("recent_rooms").and_then(|x| x.as_array()) {
                    for r in rooms {
                        let code = r["room_code"].as_str().unwrap_or("");
                        let title = r["title"].as_str().unwrap_or(code);
                        ui.horizontal(|ui| {
                            ui.label(format!("{title} ({})", format_9_code(code)));
                            if ui.button("Chọn mã").clicked() {
                                self.room_join_code = code.to_string();
                            }
                        });
                    }
                }
            });
        });
    }

    fn ui_tab_devices(&mut self, ui: &mut egui::Ui) {
        ui.columns(2, |cols| {
            cols[0].group(|ui| {
                ui.heading("Thiết bị đã lưu (Sync Cloud)");
                ui.horizontal(|ui| {
                    if ui.button("+ Lưu máy này").clicked() {
                        self.call_api("POST", "/api/devices/register-self".into(), Some(serde_json::json!({})), |res, tx| {
                            if let Ok(v) = res {
                                let _ = tx.send(UiEvent::DevicesSnapshot(v));
                                let _ = tx.send(UiEvent::StatusMsg("devices".into(), "Đã lưu máy hiện tại.".into()));
                            }
                        });
                    }
                    if ui.button("↻ Đồng bộ Cloud").clicked() {
                        self.call_api("POST", "/api/devices/sync".into(), Some(serde_json::json!({})), |res, tx| match res {
                            Ok(v) => {
                                let _ = tx.send(UiEvent::DevicesSnapshot(v));
                                let _ = tx.send(UiEvent::StatusMsg("devices".into(), "Đã đồng bộ thiết bị từ tài khoản.".into()));
                            }
                            Err(e) => {
                                let _ = tx.send(UiEvent::StatusMsg("devices".into(), e));
                            }
                        });
                    }
                });
                ui.separator();
                for d in self.devices.clone() {
                    let did = d["device_id"].as_str().unwrap_or("").to_string();
                    let name = d["name"].as_str().unwrap_or("Device");
                    let ts_ip = d["tailscale_ip"].as_str().unwrap_or("");
                    let lan = d["lan_ips"].as_array().and_then(|a| a.first()).and_then(|x| x.as_str()).unwrap_or("");
                    let code = d["active_code"].as_str().unwrap_or("");
                    let target = if !ts_ip.is_empty() { ts_ip } else if !lan.is_empty() { lan } else { code };
                    ui.horizontal(|ui| {
                        ui.label(format!("{name} · {target}"));
                        if ui.button("Kết nối").clicked() {
                            self.quick_target = target.to_string();
                            self.tab = NavTab::Connect;
                        }
                        if ui.button("Xóa").clicked() {
                            self.call_api("POST", "/api/devices/delete".into(), Some(serde_json::json!({"device_id": did})), |res, tx| {
                                if let Ok(v) = res {
                                    let _ = tx.send(UiEvent::DevicesSnapshot(v));
                                }
                            });
                        }
                    });
                }
                ui.separator();
                ui.strong("Thêm thiết bị thủ công:");
                ui.horizontal(|ui| {
                    ui.label("Tên:");
                    ui.text_edit_singleline(&mut self.dev_add_name);
                });
                ui.horizontal(|ui| {
                    ui.label("IP:");
                    ui.text_edit_singleline(&mut self.dev_add_ip);
                });
                ui.horizontal(|ui| {
                    ui.label("Mã 9 số:");
                    ui.text_edit_singleline(&mut self.dev_add_code);
                });
                if ui.button("Lưu thiết bị").clicked() && !self.dev_add_name.trim().is_empty() {
                    let ip = self.dev_add_ip.trim().to_string();
                    let is_ts = ip.starts_with("100.");
                    self.call_api(
                        "POST",
                        "/api/devices/upsert".into(),
                        Some(serde_json::json!({
                            "device_id": "",
                            "name": self.dev_add_name.trim(),
                            "os": "unknown",
                            "lan_ips": if !is_ts && !ip.is_empty() { vec![ip.clone()] } else { Vec::<String>::new() },
                            "tailscale_ip": if is_ts { Value::String(ip) } else { Value::Null },
                            "active_code": if self.dev_add_code.trim().is_empty() { Value::Null } else { Value::String(self.dev_add_code.trim().into()) },
                        })),
                        |res, tx| {
                            if let Ok(v) = res {
                                let _ = tx.send(UiEvent::DevicesSnapshot(v));
                            }
                        },
                    );
                    self.dev_add_name.clear();
                    self.dev_add_ip.clear();
                    self.dev_add_code.clear();
                }
                ui.label(&self.devices_status);
            });

            cols[1].group(|ui| {
                ui.heading("Liên kết Tailscale Mesh (Opt-In)");
                let linked = self
                    .tailscale
                    .as_ref()
                    .and_then(|t| t["linked"].as_bool())
                    .unwrap_or(false);
                if !linked {
                    ui.label("🔒 Chưa cấp quyền đọc Tailscale. App không tự ý chạy lệnh hay đọc tài khoản Tailscale khi chưa được bạn đồng ý.");
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("🔗 Liên kết Tailscale trên máy này").clicked() {
                            self.pending_consent = Some(PendingConsent {
                                title: "Liên kết tài khoản Tailscale trên máy này?".into(),
                                target: "Lệnh cục bộ: tailscale status --json".into(),
                                detail: "Lantern Stream sẽ đọc trạng thái ứng dụng Tailscale đang đăng nhập (IP 100.x, tên Tailnet và danh sách thiết bị đồng cấp) để kết nối trực tiếp P2P.".into(),
                                on_confirm: ConsentAction::TailscaleLocal,
                            });
                        }
                        if ui.button("🔑 Dùng API Key").clicked() {
                            self.ts_show_api_form = !self.ts_show_api_form;
                        }
                    });
                } else {
                    if let Some(ref ts) = self.tailscale {
                        let self_ip = ts["self_ip"].as_str().unwrap_or("?");
                        let tn = ts["tailnet"].as_str().unwrap_or("mặc định");
                        ui.label(format!("Máy này: {self_ip} · Tailnet: {tn}"));
                        ui.horizontal(|ui| {
                            if ui.button("Quét lại").clicked() {
                                self.refresh_tailscale();
                            }
                            if ui.button("Nhập Peer vào Thiết bị").clicked() {
                                self.call_api("POST", "/api/tailscale/import".into(), Some(serde_json::json!({})), |res, tx| {
                                    if let Ok(v) = res {
                                        let n = v["imported"].as_u64().unwrap_or(0);
                                        let _ = tx.send(UiEvent::DevicesSnapshot(v));
                                        let _ = tx.send(UiEvent::StatusMsg("ts".into(), format!("Đã nhập {n} peer Tailscale.")));
                                    }
                                });
                            }
                            if ui.button("🔌 Ngắt liên kết").clicked() {
                                self.call_api("POST", "/api/tailscale/unlink".into(), Some(serde_json::json!({})), |res, tx| {
                                    if let Ok(v) = res {
                                        let _ = tx.send(UiEvent::TailscaleSnapshot(v));
                                        let _ = tx.send(UiEvent::StatusMsg("ts".into(), "Đã ngắt liên kết Tailscale.".into()));
                                    }
                                });
                                self.refresh_state();
                            }
                        });
                        if let Some(peers) = ts["peers"].as_array() {
                            for p in peers {
                                let name = p["hostname"].as_str().unwrap_or("peer");
                                let ip = p["ips"].as_array().and_then(|a| a.first()).and_then(|x| x.as_str()).unwrap_or("");
                                ui.horizontal(|ui| {
                                    ui.label(format!("{name} · {ip}"));
                                    if ui.button("Kết nối IP").clicked() {
                                        self.quick_target = ip.to_string();
                                        self.tab = NavTab::Connect;
                                    }
                                });
                            }
                        }
                    }
                }
                if self.ts_show_api_form || self.tailscale.as_ref().and_then(|t| t["api_consented"].as_bool()).unwrap_or(false) {
                    ui.separator();
                    ui.label("Tailnet:");
                    ui.text_edit_singleline(&mut self.ts_tailnet);
                    ui.label("Tailscale API Key:");
                    ui.add(egui::TextEdit::singleline(&mut self.ts_apikey).password(true));
                    ui.checkbox(&mut self.ts_prefer_route, "Ưu tiên tuyến Tailscale");
                    if ui.button("Xác nhận liên kết & Lưu API").clicked() {
                        self.pending_consent = Some(PendingConsent {
                            title: "Cho phép kết nối Tailscale Cloud API?".into(),
                            target: "HTTPS: https://api.tailscale.com".into(),
                            detail: "App sẽ gửi API Key lên api.tailscale.com để lấy danh sách thiết bị trong Tailnet.".into(),
                            on_confirm: ConsentAction::TailscaleApi,
                        });
                    }
                }
                ui.label(&self.ts_status);
            });
        });
    }

    fn ui_tab_dashboard(&mut self, ui: &mut egui::Ui, snap: &Value) {
        let tel = &snap["telemetry"];
        let streaming = snap["streaming"].as_bool().unwrap_or(false);
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.strong(format!(
                    "Render/Decode: {}/{} FPS · RTT: {} ms · Drop: {}",
                    tel["render_fps"].as_u64().unwrap_or(0),
                    tel["decode_fps"].as_u64().unwrap_or(0),
                    tel["rtt_ms"].as_u64().unwrap_or(0),
                    tel["dropped_frames"].as_u64().unwrap_or(0)
                ));
                if ui.button("⚡ Tối ưu tự động").clicked() {
                    self.call_api("POST", "/api/auto-settings/apply".into(), Some(serde_json::json!({"preset": "auto"})), |res, tx| {
                        if let Ok(v) = res {
                            let r = &v["recommendation"];
                            let _ = tx.send(UiEvent::StatusMsg(
                                "play".into(),
                                format!("Auto-Tune: {}x{} @ {} FPS ({})", r["width"], r["height"], r["fps"], r["network_class"].as_str().unwrap_or("")),
                            ));
                        }
                    });
                }
            });
        });
        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Khởi chạy Native SDL2 Client (LAN / Tailscale)");
            ui.horizontal(|ui| {
                ui.label("Máy đích:");
                ui.text_edit_singleline(&mut self.play_host);
                if ui.button("Tải App").clicked() && !self.play_host.is_empty() {
                    self.call_api("POST", "/api/apps".into(), Some(serde_json::json!({"host": self.play_host})), |res, tx| {
                        if let Ok(Value::Array(arr)) = res {
                            let titles: Vec<String> = arr.into_iter().filter_map(|x| x["title"].as_str().map(str::to_string)).collect();
                            let _ = tx.send(UiEvent::AppsLoaded(titles));
                        }
                    });
                }
            });
            ui.horizontal(|ui| {
                ui.label("Độ phân giải:");
                let res_options = [
                    ("1280x720", "720p (1280×720)"),
                    ("1920x1080", "1080p (1920×1080)"),
                    ("2560x1440", "2K (2560×1440)"),
                    ("3840x2160", "4K (3840×2160)"),
                ];
                let selected_res_lbl = res_options
                    .iter()
                    .find(|(val, _)| *val == self.play_res.as_str())
                    .map(|(_, lbl)| *lbl)
                    .unwrap_or(self.play_res.as_str());
                egui::ComboBox::from_id_salt("play_res_cb")
                    .selected_text(selected_res_lbl)
                    .show_ui(ui, |ui| {
                        for (val, lbl) in res_options {
                            ui.selectable_value(&mut self.play_res, val.to_string(), lbl);
                        }
                    });
                ui.label("Bitrate (kbps):");
                ui.add(egui::DragValue::new(&mut self.play_bitrate).range(2000..=150000));
                ui.label("FPS:");
                ui.add(egui::DragValue::new(&mut self.play_fps).range(30..=240));
                ui.checkbox(&mut self.play_vsync, "VSync");
                ui.checkbox(&mut self.play_fullscreen, "Toàn màn hình");
            });
            ui.horizontal(|ui| {
                if !streaming && ui.button("▶ Bắt đầu Native Stream").clicked() && !self.play_host.is_empty() {
                    let parts: Vec<u32> = self.play_res.split('x').filter_map(|s| s.parse().ok()).collect();
                    let (w, h) = (parts.first().copied().unwrap_or(1920), parts.get(1).copied().unwrap_or(1080));
                    self.call_api(
                        "POST",
                        "/api/play".into(),
                        Some(serde_json::json!({
                            "host": self.play_host,
                            "app": self.play_app,
                            "width": w,
                            "height": h,
                            "fps": self.play_fps,
                            "bitrate_kbps": self.play_bitrate,
                            "codec": self.play_codec,
                            "vsync": self.play_vsync,
                            "fullscreen": self.play_fullscreen,
                        })),
                        |res, tx| {
                            let msg = match res {
                                Ok(_) => "Đã mở cửa sổ Native SDL2 Stream.".into(),
                                Err(e) => e,
                            };
                            let _ = tx.send(UiEvent::StatusMsg("play".into(), msg));
                        },
                    );
                }
                if streaming && ui.button("⏹ Dừng Stream").clicked() {
                    self.call_api("POST", "/api/stop".into(), Some(serde_json::json!({})), |_, _| {});
                }
            });
            ui.label(&self.play_status);
        });
    }

    fn turn_config_draft(&self) -> lantern_net::turn::TurnConfig {
        lantern_net::turn::TurnConfig {
            enabled: Some(self.turn_enabled),
            endpoint: self.turn_endpoint.trim().to_string(),
            username: self.turn_username.trim().to_string(),
            secret: self.turn_secret.trim().to_string(),
            turn_max_bitrate_kbps: self.turn_max_bitrate_kbps,
            smart_probe_enabled: self.turn_smart_probe,
        }
    }

    fn test_turn(&mut self, ctx: egui::Context) {
        let cfg = self.turn_config_draft();
        self.turn_test_running = true;
        self.turn_status = "Đang kiểm tra TURN qua UDP…".into();
        let tx = self.evt_tx.clone();
        self.rt.spawn(async move {
            let check = async {
                let creds = crate::wan_tunnel::fetch_turn_credentials_detailed(&cfg).await?;
                let started = Instant::now();
                let allocation = lantern_net::turn::TurnAllocation::allocate_detailed(
                    &creds.udp_urls,
                    &creds.username,
                    &creds.credential,
                    Duration::from_secs(3),
                )
                .await?;
                let elapsed = started.elapsed().as_millis();
                let release = allocation.build_refresh_req(0);
                let _ = tokio::time::timeout(
                    Duration::from_millis(500),
                    allocation.sock.send_to(&release, allocation.server_addr),
                )
                .await;
                Ok::<String, String>(format!(
                    "TURN UDP hoạt động ({}). Cấp địa chỉ relay trong {elapsed} ms.",
                    allocation.server_addr
                ))
            };
            let message = match tokio::time::timeout(Duration::from_secs(15), check).await {
                Ok(Ok(message)) => message,
                Ok(Err(message)) => message,
                Err(_) => "Hết thời gian kiểm tra TURN UDP (15s).".into(),
            };
            let _ = tx.send(UiEvent::StatusMsg("turn_test".into(), message));
            ctx.request_repaint();
        });
    }

    fn ui_tab_settings(&mut self, ui: &mut egui::Ui, snap: &Value) {
        ui.group(|ui| {
            ui.heading("Cài đặt tự động thông minh (Auto-Settings)");
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("auto_preset_cb")
                    .selected_text(&self.auto_preset)
                    .show_ui(ui, |ui| {
                        for p in ["auto", "meeting", "present", "support", "gaming", "low_bandwidth"] {
                            if ui.selectable_value(&mut self.auto_preset, p.into(), p).clicked() {
                                self.refresh_auto_rec(p);
                            }
                        }
                    });
                if ui.button("Áp dụng tối ưu").clicked() {
                    let preset = self.auto_preset.clone();
                    self.call_api("POST", "/api/auto-settings/apply".into(), Some(serde_json::json!({"preset": preset})), |res, tx| {
                        if let Ok(v) = res {
                            let _ = tx.send(UiEvent::StatusMsg("auto".into(), format!("Đã áp dụng: {}", v["recommendation"]["reason"].as_str().unwrap_or(""))));
                        }
                    });
                }
            });
            if let Some(ref rec) = self.auto_rec {
                ui.label(format!(
                    "{}×{} @ {} FPS · {} kbps · {} ({})",
                    rec["width"], rec["height"], rec["fps"], rec["bitrate_kbps"],
                    rec["codec"].as_str().unwrap_or("h264"),
                    rec["network_class"].as_str().unwrap_or("auto"),
                ));
            }
            ui.label(&self.auto_status);
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Quyền kết nối bên ngoài (STUN P2P mặc định BẬT; dịch vụ khác mặc định TẮT)");
            let c = &snap["consent"];
            for (key, label, target, detail) in [
                ("tailscale_local", "Đọc Tailscale cục bộ (tailscale status --json)", "Lệnh: tailscale status --json", "Đọc IP Tailnet và danh sách thiết bị đồng cấp trên máy."),
                ("tailscale_api", "Gọi Tailscale Cloud API (api.tailscale.com)", "HTTPS: https://api.tailscale.com", "Gửi API Key lên Tailscale Cloud để đồng bộ peer."),
                ("public_stun", "Hỏi STUN công cộng (Google/Cloudflare — Mặc định BẬT, 0 media)", "UDP: stun.l.google.com, stun.cloudflare.com", "Dò IP:Port công cộng để đục lỗ UDP P2P."),
                ("router_portmap", "Mở port Router cục bộ (UPnP IGD / NAT-PMP)", "LAN Gateway: UPnP / NAT-PMP", "Ánh xạ port UDP tạm thời trên Router."),
                ("other_vpn_overlays", "Hiển thị/Quảng bá VPN ngoài (ZeroTier / WireGuard)", "Interface: zt*, wg*", "Cho phép sử dụng IP VPN ngoài."),
                ("github_updates", "Kiểm tra & Tải cập nhật từ GitHub Releases", "HTTPS: https://github.com/khaihoang004/lantern", "Tải manifest & bộ cài có chữ ký Ed25519."),
            ] {
                let mut cur_val = c[key].as_bool().unwrap_or(false);
                if ui.checkbox(&mut cur_val, label).changed() {
                    if cur_val {
                        self.pending_consent = Some(PendingConsent {
                            title: label.into(),
                            target: target.into(),
                            detail: detail.into(),
                            on_confirm: ConsentAction::ToggleConsentKey(key.into()),
                        });
                    } else {
                        let mut updated = self.state.consent.lock().unwrap().clone();
                        match key {
                            "tailscale_local" => updated.tailscale_local = false,
                            "tailscale_api" => updated.tailscale_api = false,
                            "public_stun" => updated.public_stun = false,
                            "router_portmap" => updated.router_portmap = false,
                            "other_vpn_overlays" => updated.other_vpn_overlays = false,
                            "github_updates" => updated.github_updates = false,
                            _ => {}
                        }
                        if let Ok(v) = serde_json::to_value(&updated) {
                            self.call_api("POST", "/api/consent".into(), Some(v), |_, _| {});
                        }
                        updated.save();
                        *self.state.consent.lock().unwrap() = updated;
                        self.refresh_state();
                    }
                }
            }
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Nhập cấu hình TURN");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.turn_enabled, false, "Kết nối trực tiếp");
                ui.selectable_value(&mut self.turn_enabled, true, "Dùng TURN riêng");
            });
            if self.turn_enabled {
                ui.small(
                    "App ưu tiên P2P trực tiếp. Hỗ trợ: turn:host:3478, turn:user:pass@host:3478, turn-secret:SECRET@host:3478, URL API https://... hoặc dán JSON iceServers.",
                );
                ui.label("Địa chỉ TURN / API URL / JSON");
                ui.add(egui::TextEdit::multiline(&mut self.turn_endpoint).desired_rows(2));
                ui.horizontal(|ui| {
                    ui.label("Username (tùy chọn)");
                    ui.text_edit_singleline(&mut self.turn_username);
                });
                ui.horizontal(|ui| {
                    ui.label("Password / API Token (tùy chọn)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.turn_secret)
                            .password(!self.turn_secret_visible),
                    );
                    if ui
                        .button(if self.turn_secret_visible { "Ẩn" } else { "Hiện" })
                        .clicked()
                    {
                        self.turn_secret_visible = !self.turn_secret_visible;
                    }
                });
                ui.checkbox(
                    &mut self.turn_smart_probe,
                    "Smart Probe: tự đo & chuyển sang TURN khi P2P chậm (RTT ≥ 60 ms)",
                );
                ui.small(
                    "Mặc định TẮT — chỉ dùng TURN khi Symmetric NAT / tường lửa chặn P2P hoàn toàn.",
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Giới hạn Bitrate khi chạy qua TURN:");
                    let sel_txt = match self.turn_max_bitrate_kbps {
                        1000 => "1.0 Mbps · Siêu tiết kiệm",
                        1500 => "1.5 Mbps · Tiết kiệm",
                        4000 => "4.0 Mbps · Nét hơn",
                        6000 => "6.0 Mbps · Cao",
                        _ => "2.5 Mbps · Khuyên dùng",
                    };
                    egui::ComboBox::from_id_salt("turn_bitrate_cap_cb")
                        .selected_text(sel_txt)
                        .show_ui(ui, |ui| {
                            for (kbps, lbl) in [
                                (1000, "1.0 Mbps · Siêu tiết kiệm"),
                                (1500, "1.5 Mbps · Tiết kiệm"),
                                (2500, "2.5 Mbps · Khuyên dùng"),
                                (4000, "4.0 Mbps · Nét hơn"),
                                (6000, "6.0 Mbps · Cao"),
                            ] {
                                ui.selectable_value(&mut self.turn_max_bitrate_kbps, kbps, lbl);
                            }
                        });
                });
                ui.add_space(4.0);
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.turn_test_running, egui::Button::new("Lưu cấu hình TURN"))
                    .clicked()
                {
                    let cfg = self.turn_config_draft();
                    if cfg.is_valid() {
                        crate::save_turn_config(&cfg);
                        *self.state.turn_config.lock().unwrap() = cfg;
                        self.turn_status = "Đã lưu cấu hình TURN.".into();
                    } else {
                        self.turn_status =
                            "Nhập địa chỉ TURN/API hợp lệ (kèm Username/Password hoặc Secret nếu cần)."
                                .into();
                    }
                }
                if ui
                    .add_enabled(
                        !self.turn_test_running && self.turn_enabled && self.turn_config_draft().is_valid(),
                        egui::Button::new("Kiểm tra TURN"),
                    )
                    .clicked()
                {
                    self.test_turn(ui.ctx().clone());
                }
            });
            if !self.turn_status.is_empty() {
                ui.label(&self.turn_status);
            }
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Tài khoản & Chế độ Khách");
            ui.horizontal(|ui| {
                ui.label("Tên Khách:");
                ui.text_edit_singleline(&mut self.guest_name_input);
                if ui.button("Dùng Khách").clicked() {
                    self.call_api("POST", "/api/accounts/guest".into(), Some(serde_json::json!({"guest_name": self.guest_name_input.trim()})), |_, _| {});
                    self.refresh_state();
                }
                if ui.button("Quản lý / Đăng nhập").clicked() {
                    self.refresh_accounts();
                    self.show_account_modal = true;
                }
            });
            ui.label(&self.accounts_status);
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Quyền chia sẻ của Host (Audio / Điều khiển / Clipboard)");
            let p = &snap["policy"];
            let mut allow_audio = p["allow_audio"].as_bool().unwrap_or(true);
            let mut allow_input = p["allow_input"].as_bool().unwrap_or(true);
            let mut allow_clip = p["allow_clipboard"].as_bool().unwrap_or(true);
            let mut changed = false;
            changed |= ui.checkbox(&mut allow_audio, "Phát âm thanh hệ thống (Opus 48kHz)").changed();
            changed |= ui.checkbox(&mut allow_input, "Cho phép điều khiển chuột & bàn phím").changed();
            changed |= ui.checkbox(&mut allow_clip, "Đồng bộ Clipboard").changed();
            if changed {
                let mut pol = self.state.policy.lock().unwrap().clone();
                pol.allow_audio = allow_audio;
                pol.allow_input = allow_input;
                pol.allow_clipboard = allow_clip;
                pol.save();
                *self.state.policy.lock().unwrap() = pol;
                self.refresh_state();
            }
        });

        ui.add_space(6.0);
        ui.group(|ui| {
            ui.heading("Cập nhật ứng dụng (Ed25519 + SHA-256)");
            ui.text_edit_singleline(&mut self.update_url_input);
            ui.horizontal(|ui| {
                if ui.button("Kiểm tra cập nhật").clicked() {
                    if self.state.consent.lock().unwrap().github_updates {
                        self.execute_consent_action(ConsentAction::GithubCheck);
                    } else {
                        self.pending_consent = Some(PendingConsent {
                            title: "Cho phép kết nối GitHub Releases?".into(),
                            target: "HTTPS: https://github.com/khaihoang004/lantern/releases".into(),
                            detail: "Kiểm tra phiên bản mới từ GitHub Releases (latest.json).".into(),
                            on_confirm: ConsentAction::GithubCheck,
                        });
                    }
                }
                if ui.button("Tải & Cài bản mới").clicked() {
                    if self.state.consent.lock().unwrap().github_updates {
                        self.execute_consent_action(ConsentAction::GithubInstall);
                    } else {
                        self.pending_consent = Some(PendingConsent {
                            title: "Cho phép tải bộ cài từ GitHub Releases?".into(),
                            target: "HTTPS: https://github.com/khaihoang004/lantern/releases".into(),
                            detail: "Tải bản mới kèm xác minh Ed25519 + SHA-256.".into(),
                            on_confirm: ConsentAction::GithubInstall,
                        });
                    }
                }
            });
            ui.label(&self.update_status);
        });
    }

    fn render_wan_stage(&mut self, ctx: &egui::Context, session_id: &str, hostname: &str, transport: &str, rtt_ms: u32) {
        let video_texture = self.update_video_texture(ctx);
        let (fps, kbps) = self
            .feed
            .as_ref()
            .map(|f| (f.fps.load(Ordering::Acquire), f.kbps.load(Ordering::Acquire)))
            .unwrap_or((0, 0));

        egui::TopBottomPanel::top("wan_hud").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("← Trang chính").clicked() {
                    self.cancel_wan_session(session_id);
                    self.stop_feed();
                    self.stage = ActiveStage::Console;
                    return;
                }
                ui.strong(hostname);
                let badge = match transport {
                    "p2p-udp" => "P2P Direct (UDP)",
                    "turn-relay" => "TURN riêng",
                    _ => "WSS Signaling",
                };
                ui.label(format!("[{badge}] · {fps} FPS · {:.1} Mbps · {rtt_ms} ms", kbps as f32 / 1000.0));
                if ui.button("Sync IDR").clicked() {
                    self.send_wan_json(session_id, serde_json::json!({"t":"idr"}));
                }
                if ui.button("📋 Clipboard").clicked() {
                    self.show_clip_modal = true;
                }
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(texture) = video_texture {
                let resp = draw_shared_screen(ui, texture);
                self.forward_stage_input(ctx, ui, &resp, false, session_id);
            } else {
                ui.centered_and_justified(|ui| {
                    ui.label("Đang chờ hình từ máy phát. Luồng chia sẻ có thể đã bị gián đoạn.");
                });
            }
        });
    }

    fn render_room_stage(&mut self, ctx: &egui::Context, session_id: &str, room_code: &str) {
        ctx.request_repaint_after(Duration::from_millis(40));
        let sess_opt = self
            .state
            .room_sessions
            .lock()
            .unwrap()
            .get(session_id)
            .cloned();
        if let Some(ref sess) = sess_opt {
            self.sync_room_cam_textures(ctx, &sess.mesh);
        }

        let video_texture = self.update_video_texture(ctx);
        let (room_obj, my_id, my_role, waiting, chat, toast, fps, kbps) = {
            if let Some(ref f) = self.feed {
                (
                    f.room_state.lock().unwrap().clone(),
                    f.member_id.lock().unwrap().clone(),
                    f.my_role.lock().unwrap().clone(),
                    f.waiting_room.load(Ordering::Acquire),
                    f.chat_log.lock().unwrap().clone(),
                    f.toast.lock().unwrap().clone(),
                    f.fps.load(Ordering::Acquire),
                    f.kbps.load(Ordering::Acquire),
                )
            } else {
                (None, None, "viewer".into(), false, Vec::new(), None, 0, 0)
            }
        };

        let (local_mic_on, local_cam_on, local_hand, local_noise, local_vu, local_spk) =
            if let Some(ref s) = sess_opt {
                let (mic_on, cam_on, hand, noise) = {
                    let l = s.mesh.local.lock().unwrap();
                    (l.mic_on, l.cam_on, l.hand_raised, l.noise_filter)
                };
                let (vu, spk) = s.mesh.local_mic_level();
                (mic_on, cam_on, hand, noise, vu, spk)
            } else {
                (false, false, false, self.room_noise_filter, 0, false)
            };

        let rm = room_obj.unwrap_or(Value::Null);
        let title = rm["title"].as_str().unwrap_or("Phòng họp Lantern");
        let mode = rm["room_mode"].as_str().unwrap_or("meeting");
        let presenter_id = rm["active_presenter_id"].as_str();
        let assist_id = rm["remote_assist_member_id"].as_str();
        let spotlight_id = rm["spotlight_member_id"].as_str();
        let allow_anyone = rm["allow_anyone_share"].as_bool().unwrap_or(true);
        let is_presenting = my_id.as_deref().is_some() && presenter_id == my_id.as_deref();
        let is_owner = my_role == "owner";
        let can_share = is_owner || my_role == "presenter" || allow_anyone;
        let can_control = !is_presenting
            && presenter_id.is_some()
            && (mode == "remote_control" || (my_id.as_deref().is_some() && assist_id == my_id.as_deref()));

        let invite_payload = crate::qr::build_join_qr_payload(
            room_code,
            &self.active_room_pin,
            self.coord_url_input.trim(),
            crate::DEFAULT_COORD_URL,
        );

        egui::TopBottomPanel::top("room_hud").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let leave_lbl = if is_owner { "⏹ Kết thúc phòng" } else { "← Rời phòng" };
                if ui.button(leave_lbl).clicked() {
                    if is_owner {
                        self.send_room_json(session_id, serde_json::json!({"type": "end_room"}));
                    }
                    self.stop_feed();
                    let done_msg = if is_owner {
                        "Đã kết thúc phòng họp.".to_string()
                    } else {
                        "Đã rời phòng họp.".to_string()
                    };
                    self.host_status = done_msg.clone();
                    self.room_create_status.clear();
                    self.call_api(
                        "POST",
                        "/api/rooms/leave".into(),
                        Some(serde_json::json!({"session_id": session_id, "end_room": is_owner})),
                        move |_, tx| {
                            let _ = tx.send(UiEvent::StatusMsg("host".into(), done_msg));
                        },
                    );
                    self.stage = ActiveStage::Console;
                    return;
                }
                ui.strong(title);
                if ui.button(format!("Mã: {}", format_9_code(room_code))).clicked() {
                    ctx_copy(ctx, room_code);
                    if let Some(ref f) = self.feed {
                        *f.toast.lock().unwrap() = Some("Đã copy mã phòng".into());
                    }
                }
                if ui.button("📋 Copy dòng mời").clicked() {
                    ctx_copy(ctx, &invite_payload);
                    if let Some(ref f) = self.feed {
                        *f.toast.lock().unwrap() = Some("Đã copy dòng mời — gửi để khách dán vào là vào ngay!".into());
                    }
                }
                let mode_lbl = match mode {
                    "remote_control" => "Hỗ trợ điều khiển",
                    "present" => "Trình chiếu · Chỉ xem",
                    _ if can_control => "Bạn được cấp quyền ĐK",
                    _ => "Phòng họp · Chỉ xem",
                };
                ui.label(format!("[{mode_lbl}] · {fps} FPS · {:.1} Mbps", kbps as f32 / 1000.0));
                if let Some(ref f) = self.feed {
                    let muted = f.audio_muted.load(Ordering::Acquire);
                    if ui.button(if muted { "🔇 Bật loa" } else { "🔊 Loa" }).clicked() {
                        let next_muted = !muted;
                        f.audio_muted.store(next_muted, Ordering::Release);
                        if let Some(ref s) = sess_opt {
                            s.mesh.set_master_mute(next_muted);
                        }
                    }
                }
                if let Some(t) = toast {
                    ui.colored_label(egui::Color32::from_rgb(250, 204, 21), t);
                }
            });
        });

        egui::TopBottomPanel::bottom("room_controls").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let mic_btn = if local_mic_on {
                    egui::Button::new("🎤 Mic BẬT").fill(egui::Color32::from_rgb(22, 101, 52))
                } else {
                    egui::Button::new("🔇 Mic TẮT").fill(egui::Color32::from_rgb(127, 29, 29))
                };
                if ui.add(mic_btn).clicked() {
                    self.apply_room_media(session_id, Some(!local_mic_on), None, None, None);
                }

                // Live microphone VU meter
                let (vu_rect, _) = ui.allocate_exact_size(egui::vec2(52.0, 14.0), egui::Sense::hover());
                let vp = ui.painter_at(vu_rect);
                vp.rect_filled(vu_rect, 4.0, egui::Color32::from_rgb(31, 41, 55));
                let frac = (local_vu as f32 / 600.0).clamp(0.0, 1.0);
                if frac > 0.01 {
                    let fill_w = vu_rect.width() * frac;
                    let bar = egui::Rect::from_min_size(vu_rect.min, egui::vec2(fill_w, vu_rect.height()));
                    let col = if local_spk {
                        egui::Color32::from_rgb(34, 197, 94)
                    } else {
                        egui::Color32::from_rgb(100, 116, 139)
                    };
                    vp.rect_filled(bar, 4.0, col);
                }

                let cam_btn = if local_cam_on {
                    egui::Button::new("📷 Cam BẬT").fill(egui::Color32::from_rgb(22, 101, 52))
                } else {
                    egui::Button::new("📷 Cam TẮT")
                };
                if ui.add(cam_btn).clicked() {
                    self.apply_room_media(session_id, None, Some(!local_cam_on), None, None);
                }

                let ns_btn = if local_noise {
                    egui::Button::new("✨ Lọc ồn BẬT").fill(egui::Color32::from_rgb(30, 64, 175))
                } else {
                    egui::Button::new("✨ Lọc ồn (tuỳ chọn)")
                };
                if ui.add(ns_btn).clicked() {
                    let next_ns = !local_noise;
                    self.room_noise_filter = next_ns;
                    self.apply_room_media(session_id, None, None, Some(next_ns), None);
                }

                if !is_presenting && can_share && ui.button("🖥 Chia sẻ màn hình").clicked() {
                    self.send_room_json(session_id, serde_json::json!({"type": "start_share"}));
                }
                if is_presenting && ui.button("⏹ Dừng chiếu").clicked() {
                    self.send_room_json(session_id, serde_json::json!({"type": "stop_share"}));
                }
                if !is_presenting && !can_share && ui.button("✋ Xin chia sẻ").clicked() {
                    self.send_room_json(session_id, serde_json::json!({"type": "request_share"}));
                }

                let hand_btn = if local_hand {
                    egui::Button::new("✋ Hạ tay").fill(egui::Color32::from_rgb(161, 98, 7))
                } else {
                    egui::Button::new("✋ Giơ tay")
                };
                if ui.add(hand_btn).clicked() {
                    self.apply_room_media(session_id, None, None, None, Some(!local_hand));
                }

                let layout_lbl = if self.room_layout_grid { "⊞ Lưới" } else { "▣ Sân khấu" };
                if ui.button(layout_lbl).clicked() {
                    self.room_layout_grid = !self.room_layout_grid;
                }

                ui.separator();
                let prev_mic = self.room_selected_mic.clone();
                let mic_lbl = if self.room_selected_mic.is_empty() {
                    "Mic mặc định".to_string()
                } else {
                    self.room_selected_mic.clone()
                };
                egui::ComboBox::from_id_salt("in_room_mic_cb")
                    .selected_text(mic_lbl)
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.room_selected_mic, String::new(), "Mic mặc định");
                        for m in &self.room_mics {
                            ui.selectable_value(&mut self.room_selected_mic, m.clone(), m);
                        }
                    });
                if self.room_selected_mic != prev_mic && local_mic_on {
                    self.apply_room_media(session_id, Some(true), None, None, None);
                }

                let prev_cam = self.room_selected_cam.clone();
                let cam_lbl = self
                    .room_cams
                    .iter()
                    .find(|(id, _)| id == &self.room_selected_cam)
                    .map(|(_, l)| l.clone())
                    .unwrap_or_else(|| "Cam tự động".to_string());
                egui::ComboBox::from_id_salt("in_room_cam_cb")
                    .selected_text(cam_lbl)
                    .width(120.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.room_selected_cam, String::new(), "Cam tự động");
                        for (id, label) in &self.room_cams {
                            ui.selectable_value(&mut self.room_selected_cam, id.clone(), label);
                        }
                    });
                if self.room_selected_cam != prev_cam && local_cam_on {
                    self.apply_room_media(session_id, None, Some(true), None, None);
                }

                let prev_preset = self.room_cam_preset;
                let preset_lbl = match self.room_cam_preset {
                    1 => "480p",
                    2 => "720p",
                    _ => "360p",
                };
                egui::ComboBox::from_id_salt("in_room_cam_q_cb")
                    .selected_text(preset_lbl)
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.room_cam_preset, 0, "360p · 24fps");
                        ui.selectable_value(&mut self.room_cam_preset, 1, "480p · 30fps");
                        ui.selectable_value(&mut self.room_cam_preset, 2, "720p · 30fps");
                    });
                if self.room_cam_preset != prev_preset && local_cam_on {
                    self.apply_room_media(session_id, None, Some(true), None, None);
                }

                ui.weak("📝 Transcript (Sắp ra mắt)");
            });
            ui.add_space(4.0);
        });

        egui::SidePanel::right("room_sidebar").default_width(310.0).show(ctx, |ui| {
            egui::CollapsingHeader::new("📱 Mã QR & Dòng mời vào phòng")
                .default_open(false)
                .show(ui, |ui| {
                    draw_qr_box(ui, &invite_payload, 124.0);
                    if ui.button("📋 Copy dòng mời (cho PC)").clicked() {
                        ctx_copy(ctx, &invite_payload);
                        if let Some(ref f) = self.feed {
                            *f.toast.lock().unwrap() = Some("Đã copy dòng mời — gửi để khách dán vào là vào ngay!".into());
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.small("Nguồn chiếu:");
                        let prev_src = self.capture_source;
                        ui.selectable_value(&mut self.capture_source, CaptureSourceChoice::FullScreen, "Màn hình");
                        ui.selectable_value(&mut self.capture_source, CaptureSourceChoice::AppWindow, "Cửa sổ");
                        if self.capture_source != prev_src {
                            let mode = self.capture_source.as_api_str();
                            self.call_api("POST", "/api/host/capture-source".into(), Some(serde_json::json!({ "source": mode })), |_, _| {});
                        }
                    });
                    if is_presenting {
                        let mut allow_audio = self.state.policy.lock().unwrap().allow_audio;
                        if ui.checkbox(&mut allow_audio, "🔊 Phát âm thanh hệ thống").changed() {
                            let mut pol = self.state.policy.lock().unwrap().clone();
                            pol.allow_audio = allow_audio;
                            pol.save();
                            *self.state.policy.lock().unwrap() = pol;
                            self.refresh_state();
                        }
                    }
                });
            ui.separator();
            if is_owner {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Director / Chủ phòng");
                    if ui.button("🔇 Tắt mic tất cả").clicked() {
                        self.send_room_json(
                            session_id,
                            serde_json::json!({"type": "director_mute_mic", "member_id": "all"}),
                        );
                    }
                });
                let mut any = allow_anyone;
                if ui.checkbox(&mut any, "Ai cũng có thể tự chiếu").changed() {
                    self.send_room_json(session_id, serde_json::json!({"type": "update_room", "allow_anyone_share": any}));
                }
                let mut wr = rm["waiting_room"].as_bool().unwrap_or(false);
                if ui.checkbox(&mut wr, "Phòng chờ").changed() {
                    self.send_room_json(session_id, serde_json::json!({"type": "update_room", "waiting_room": wr}));
                }
                let mut lk = rm["locked"].as_bool().unwrap_or(false);
                if ui.checkbox(&mut lk, "Khóa phòng").changed() {
                    self.send_room_json(session_id, serde_json::json!({"type": "update_room", "locked": lk}));
                }
                ui.separator();
            }

            if let Some(members) = rm["members"].as_array() {
                ui.strong(format!("Thành viên ({})", members.len()));
                egui::ScrollArea::vertical().max_height(220.0).id_salt("rm_mem_scroll").show(ui, |ui| {
                    for m in members {
                        let mid = m["id"].as_str().unwrap_or("").to_string();
                        let mname = m["name"].as_str().unwrap_or("Khách");
                        let mrole = m["role"].as_str().unwrap_or("viewer");
                        let mappr = m["approved"].as_bool().unwrap_or(true);
                        let is_self = Some(mid.as_str()) == my_id.as_deref();
                        let mmic = if is_self {
                            local_mic_on
                        } else {
                            m["mic_on"].as_bool().unwrap_or(false)
                        };
                        let mcam = if is_self {
                            local_cam_on
                        } else {
                            m["cam_on"].as_bool().unwrap_or(false)
                        };
                        let mhand = if is_self {
                            local_hand
                        } else {
                            m["hand_raised"].as_bool().unwrap_or(false)
                        };
                        let rtt_txt = if !is_self {
                            sess_opt
                                .as_ref()
                                .and_then(|s| s.mesh.peer_rtts.lock().unwrap().get(&mid).copied())
                                .map(|r| format!(" · {r}ms"))
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };

                        ui.group(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                let mic_ico = if mmic { "🎤" } else { "🔇" };
                                let cam_ico = if mcam { "📷" } else { "" };
                                let hand_ico = if mhand { "✋" } else { "" };
                                ui.label(if is_self {
                                    format!("{mic_ico}{cam_ico}{hand_ico} {mname} (Bạn · {mrole})")
                                } else {
                                    format!("{mic_ico}{cam_ico}{hand_ico} {mname} ({mrole}){rtt_txt}")
                                });
                            });
                            if is_owner && !mappr {
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Duyệt").clicked() {
                                        self.send_room_json(session_id, serde_json::json!({"type": "approve_member", "member_id": mid}));
                                    }
                                    if ui.button("Từ chối").clicked() {
                                        self.send_room_json(session_id, serde_json::json!({"type": "deny_member", "member_id": mid}));
                                    }
                                });
                            } else if mappr && !is_self {
                                let (mut gain, mut p_muted) = *self
                                    .room_peer_audio
                                    .entry(mid.clone())
                                    .or_insert((1.0, false));
                                let mut audio_changed = false;
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button(if p_muted { "🔇" } else { "🔊" }).clicked() {
                                        p_muted = !p_muted;
                                        audio_changed = true;
                                    }
                                    if ui.add(egui::Slider::new(&mut gain, 0.0..=2.0).show_value(false)).changed() {
                                        audio_changed = true;
                                    }
                                    if (is_owner || is_presenting) && presenter_id.is_some() && presenter_id != Some(mid.as_str()) {
                                        let granted = assist_id == Some(mid.as_str());
                                        if ui.button(if granted { "Tắt ĐK" } else { "Cấp ĐK" }).clicked() {
                                            self.send_room_json(session_id, serde_json::json!({
                                                "type": if granted { "revoke_control" } else { "grant_control" },
                                                "member_id": mid
                                            }));
                                        }
                                    }
                                    if is_owner && mrole != "owner" {
                                        if mmic && ui.button("Tắt mic").clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "director_mute_mic", "member_id": mid}));
                                        }
                                        if mcam && ui.button("Tắt cam").clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "director_stop_cam", "member_id": mid}));
                                        }
                                        let is_spot = spotlight_id == Some(mid.as_str());
                                        if ui.button(if is_spot { "Bỏ ghim" } else { "⭐ Ghim" }).clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "director_spotlight", "member_id": mid}));
                                        }
                                        if ui.button("Cho chiếu").clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "grant_presenter", "member_id": mid}));
                                        }
                                        if ui.button("Đuổi").clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "kick_member", "member_id": mid}));
                                        }
                                    } else if is_owner {
                                        let is_spot = spotlight_id == Some(mid.as_str());
                                        if ui.button(if is_spot { "Bỏ ghim" } else { "⭐ Ghim" }).clicked() {
                                            self.send_room_json(session_id, serde_json::json!({"type": "director_spotlight", "member_id": mid}));
                                        }
                                    }
                                });
                                if audio_changed {
                                    self.room_peer_audio.insert(mid.clone(), (gain, p_muted));
                                    self.call_api(
                                        "POST",
                                        "/api/rooms/peer-audio".into(),
                                        Some(serde_json::json!({
                                            "session_id": session_id,
                                            "member_id": mid,
                                            "gain": gain,
                                            "muted": p_muted
                                        })),
                                        |_, _| {},
                                    );
                                }
                            }
                        });
                    }
                });
            }

            ui.separator();
            ui.strong("Chat phòng họp");
            egui::ScrollArea::vertical().max_height(200.0).id_salt("rm_chat_scroll").show(ui, |ui| {
                for (who, msg) in &chat {
                    ui.label(format!("{who}: {msg}"));
                }
            });
            ui.horizontal(|ui| {
                let resp = ui.text_edit_singleline(&mut self.room_chat_input);
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.button("Gửi").clicked() || enter) && !self.room_chat_input.trim().is_empty() {
                    let txt = self.room_chat_input.trim().to_string();
                    self.room_chat_input.clear();
                    self.send_room_json(session_id, serde_json::json!({"type": "room_chat", "text": txt}));
                }
                if enter {
                    resp.request_focus();
                }
            });
        });

        struct TileData {
            name: String,
            is_self: bool,
            tex: Option<egui::TextureId>,
            vu: i32,
            mic_on: bool,
            cam_on: bool,
            hand_raised: bool,
            rtt_ms: Option<u32>,
            is_spotlight: bool,
        }
        let mut tiles: Vec<TileData> = Vec::new();
        if let Some(members) = rm["members"].as_array() {
            for m in members {
                if !m["approved"].as_bool().unwrap_or(true) {
                    continue;
                }
                let mid = m["id"].as_str().unwrap_or("").to_string();
                let mname = m["name"].as_str().unwrap_or("Khách").to_string();
                let is_self = Some(mid.as_str()) == my_id.as_deref();
                let (tex, vu, mmic, mcam, mhand, rtt) = if is_self {
                    (
                        self.local_cam_tex.as_ref().map(|(_, t)| t.id()),
                        local_vu,
                        local_mic_on,
                        local_cam_on,
                        local_hand,
                        None,
                    )
                } else {
                    let v = sess_opt
                        .as_ref()
                        .map(|s| s.mesh.peer_mic_level(&mid))
                        .unwrap_or(0);
                    let r = sess_opt
                        .as_ref()
                        .and_then(|s| s.mesh.peer_rtts.lock().unwrap().get(&mid).copied());
                    (
                        self.peer_cam_textures.get(&mid).map(|(_, t)| t.id()),
                        v,
                        m["mic_on"].as_bool().unwrap_or(false),
                        m["cam_on"].as_bool().unwrap_or(false),
                        m["hand_raised"].as_bool().unwrap_or(false),
                        r,
                    )
                };
                tiles.push(TileData {
                    is_spotlight: spotlight_id == Some(mid.as_str()),
                    name: mname,
                    is_self,
                    tex,
                    vu,
                    mic_on: mmic,
                    cam_on: mcam,
                    hand_raised: mhand,
                    rtt_ms: rtt,
                });
            }
        } else {
            tiles.push(TileData {
                name: "Bạn".into(),
                is_self: true,
                tex: self.local_cam_tex.as_ref().map(|(_, t)| t.id()),
                vu: local_vu,
                mic_on: local_mic_on,
                cam_on: local_cam_on,
                hand_raised: local_hand,
                rtt_ms: None,
                is_spotlight: false,
            });
        }
        // Keep local self tile in tiles for consistent display
        tiles.sort_by_key(|t| if t.is_self { 1 } else { 0 });

        egui::CentralPanel::default().show(ctx, |ui| {
            if waiting {
                ui.centered_and_justified(|ui| {
                    ui.heading("🛡 Đang chờ Chủ phòng duyệt bạn vào phòng...");
                });
                return;
            }

            let has_stage = presenter_id.is_some() || spotlight_id.is_some();
            if !self.room_layout_grid && has_stage {
                let total_h = ui.available_height();
                let strip_h = 112.0f32.min((total_h * 0.26).max(88.0));
                let stage_h = (total_h - strip_h - 8.0).max(160.0);

                ui.allocate_ui(egui::vec2(ui.available_width(), stage_h), |ui| {
                    if is_presenting {
                        ui.centered_and_justified(|ui| {
                            ui.heading("🖥 Bạn đang chia sẻ màn hình cho cả phòng");
                        });
                    } else if let Some(texture) = video_texture.filter(|_| presenter_id.is_some()) {
                        let resp = draw_shared_screen(ui, texture);
                        if can_control {
                            self.forward_stage_input(ctx, ui, &resp, true, session_id);
                        }
                    } else if presenter_id.is_some() {
                        ui.centered_and_justified(|ui| {
                            ui.label("Đang chờ hình từ người trình bày. Luồng chia sẻ có thể đã bị gián đoạn.");
                        });
                    } else if let Some(spot) = tiles.iter().find(|t| t.is_spotlight) {
                        let avail = ui.available_rect_before_wrap();
                        draw_participant_tile(
                            ui,
                            avail,
                            &spot.name,
                            spot.is_self,
                            spot.tex,
                            spot.vu,
                            spot.mic_on,
                            spot.cam_on,
                            spot.hand_raised,
                            spot.rtt_ms,
                            true,
                        );
                    }
                });

                ui.add_space(6.0);
                egui::ScrollArea::horizontal().id_salt("room_filmstrip").show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for t in &tiles {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(176.0, strip_h - 6.0), egui::Sense::hover());
                            draw_participant_tile(
                                ui,
                                rect,
                                &t.name,
                                t.is_self,
                                t.tex,
                                t.vu,
                                t.mic_on,
                                t.cam_on,
                                t.hand_raised,
                                t.rtt_ms,
                                t.is_spotlight,
                            );
                        }
                    });
                });
            } else {
                let n = tiles.len().max(1);
                let cols = if n <= 1 { 1 } else if n <= 4 { 2 } else { 3 };
                let rows = n.div_ceil(cols).max(1);
                let avail = ui.available_size();
                let gap = 8.0f32;
                let cell_w = ((avail.x - gap * (cols as f32 - 1.0)) / cols as f32).max(140.0);
                let cell_h = ((avail.y - gap * (rows as f32 - 1.0)) / rows as f32)
                    .clamp(120.0, cell_w * 0.72);

                egui::ScrollArea::vertical().id_salt("room_grid_scroll").show(ui, |ui| {
                    for chunk in tiles.chunks(cols) {
                        ui.horizontal(|ui| {
                            for t in chunk {
                                let (rect, _) = ui.allocate_exact_size(egui::vec2(cell_w, cell_h), egui::Sense::hover());
                                draw_participant_tile(
                                    ui,
                                    rect,
                                    &t.name,
                                    t.is_self,
                                    t.tex,
                                    t.vu,
                                    t.mic_on,
                                    t.cam_on,
                                    t.hand_raised,
                                    t.rtt_ms,
                                    t.is_spotlight,
                                );
                            }
                        });
                        ui.add_space(gap);
                    }
                });
            }
        });
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
        if let Some(mut entry) = self.pending_room_entry.take() {
            let mut confirmed = false;
            let mut cancelled = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            egui::Window::new("🎙 Chuẩn bị vào Phòng họp")
                .collapsible(false)
                .resizable(false)
                .default_width(430.0)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    match &entry.action {
                        PendingRoomAction::CreateQuick | PendingRoomAction::CreateCustom => {
                            ui.label("Tạo phòng họp mới — xác nhận tên hiển thị và thiết bị trước khi vào.");
                        }
                        PendingRoomAction::JoinRoom {
                            room_code,
                            room_title,
                            requires_pin,
                            waiting_room,
                            participant_count,
                            ..
                        } => {
                            let code_fmt = format_9_code(room_code);
                            let header = if room_title.trim().is_empty() {
                                format!("Phòng họp {code_fmt}")
                            } else {
                                format!("{} ({code_fmt})", room_title.trim())
                            };
                            ui.strong(header);
                            let mut notes = Vec::new();
                            if *participant_count > 0 {
                                notes.push(format!("{participant_count} người đang trong phòng"));
                            }
                            if *waiting_room {
                                notes.push("Phòng chờ đang bật (cần chủ phòng duyệt)".to_string());
                            }
                            if *requires_pin {
                                notes.push("Phòng có yêu cầu PIN".to_string());
                            }
                            if !notes.is_empty() {
                                ui.small(notes.join(" · "));
                            }
                        }
                    }

                    ui.add_space(6.0);
                    ui.label("Tên hiển thị trong phòng:");
                    let name_resp = ui.add(
                        egui::TextEdit::singleline(&mut entry.display_name)
                            .hint_text("VD: Nguyễn Văn A")
                            .desired_width(f32::INFINITY),
                    );
                    let mut enter_pressed = name_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if matches!(entry.action, PendingRoomAction::JoinRoom { .. }) {
                        ui.add_space(4.0);
                        ui.label("PIN phòng (bỏ trống nếu phòng mở):");
                        let pin_resp = ui.add(
                            egui::TextEdit::singleline(&mut entry.pin)
                                .hint_text("Nhập PIN nếu phòng yêu cầu")
                                .desired_width(f32::INFINITY),
                        );
                        if pin_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            enter_pressed = true;
                        }
                    }

                    ui.add_space(8.0);
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.strong("Micro & Âm thanh");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("🔄 Làm mới thiết bị").clicked() {
                                    self.refresh_room_devices();
                                }
                            });
                        });
                        ui.checkbox(&mut self.room_init_mic, "🎤 Bật Micro khi vào phòng");
                        ui.horizontal(|ui| {
                            ui.label("Thiết bị Mic:");
                            let mic_lbl = if self.room_selected_mic.is_empty() {
                                "Mặc định hệ thống".to_string()
                            } else {
                                self.room_selected_mic.clone()
                            };
                            egui::ComboBox::from_id_salt("prejoin_mic_cb")
                                .selected_text(mic_lbl)
                                .width(270.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.room_selected_mic, String::new(), "Mặc định hệ thống");
                                    for m in &self.room_mics {
                                        ui.selectable_value(&mut self.room_selected_mic, m.clone(), m);
                                    }
                                });
                        });
                        ui.checkbox(&mut self.room_noise_filter, "✨ Lọc tiếng ồn (tuỳ chọn)");
                    });

                    ui.add_space(6.0);
                    ui.group(|ui| {
                        ui.strong("Camera");
                        ui.checkbox(&mut self.room_init_cam, "📷 Bật Camera khi vào phòng");
                        ui.horizontal(|ui| {
                            ui.label("Thiết bị Cam:");
                            let cam_lbl = self
                                .room_cams
                                .iter()
                                .find(|(id, _)| id == &self.room_selected_cam)
                                .map(|(_, l)| l.clone())
                                .unwrap_or_else(|| "Tự động".to_string());
                            egui::ComboBox::from_id_salt("prejoin_cam_cb")
                                .selected_text(cam_lbl)
                                .width(270.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.room_selected_cam, String::new(), "Tự động");
                                    for (id, label) in &self.room_cams {
                                        ui.selectable_value(&mut self.room_selected_cam, id.clone(), label);
                                    }
                                });
                        });
                        ui.horizontal(|ui| {
                            ui.label("Chất lượng Cam:");
                            let cam_q_lbl = match self.room_cam_preset {
                                1 => "480p · 30fps",
                                2 => "720p · 30fps",
                                _ => "360p · 24fps",
                            };
                            egui::ComboBox::from_id_salt("prejoin_cam_q_cb")
                                .selected_text(cam_q_lbl)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.room_cam_preset, 0, "360p · 24fps");
                                    ui.selectable_value(&mut self.room_cam_preset, 1, "480p · 30fps");
                                    ui.selectable_value(&mut self.room_cam_preset, 2, "720p · 30fps");
                                });
                        });
                    });

                    if matches!(
                        entry.action,
                        PendingRoomAction::CreateQuick | PendingRoomAction::CreateCustom
                    ) {
                        ui.add_space(4.0);
                        ui.checkbox(&mut entry.auto_share, "🖥 Chia sẻ màn hình ngay khi vào phòng");
                    }

                    ui.add_space(8.0);
                    let ok_label = match entry.action {
                        PendingRoomAction::CreateQuick | PendingRoomAction::CreateCustom => "🚀 Tạo & Vào phòng",
                        PendingRoomAction::JoinRoom { .. } => "✅ Vào phòng ngay",
                    };
                    ui.horizontal(|ui| {
                        if ui.button("Hủy").clicked() {
                            cancelled = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(ok_label).clicked() || enter_pressed {
                                confirmed = true;
                            }
                        });
                    });
                });
            if confirmed {
                self.execute_room_entry(entry);
            } else if !cancelled {
                self.pending_room_entry = Some(entry);
            }
        }

        if let Some(pc) = self.pending_consent.as_ref() {
            let mut close_it = false;
            let mut confirmed = false;
            egui::Window::new(&pc.title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.strong(&pc.target);
                    ui.add_space(4.0);
                    ui.label(&pc.detail);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Không đồng ý").clicked() {
                            close_it = true;
                        }
                        if ui.button("✅ Đồng ý cấp quyền").clicked() {
                            close_it = true;
                            confirmed = true;
                        }
                    });
                });
            if close_it {
                if let Some(taken) = self.pending_consent.take() {
                    if confirmed {
                        self.execute_consent_action(taken.on_confirm);
                    }
                }
            }
        }

        if self.show_account_modal {
            let mut open = true;
            egui::Window::new("Tài khoản Lantern Stream")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("Chế độ Khách luôn sẵn sàng không cần đăng nhập.");
                    if let Some(ref accs) = self.accounts {
                        ui.horizontal(|ui| {
                            ui.label(format!("👤 Khách ({})", accs["guest_name"].as_str().unwrap_or("Khách")));
                            if ui.button("Chuyển sang Khách").clicked() {
                                self.call_api("POST", "/api/accounts/switch".into(), Some(serde_json::json!({"username": null})), |res, tx| {
                                    if let Ok(v) = res { let _ = tx.send(UiEvent::AccountsSnapshot(v)); }
                                });
                                self.refresh_state();
                            }
                        });
                        if let Some(list) = accs["accounts"].as_array() {
                            for a in list {
                                let uname = a["username"].as_str().unwrap_or("").to_string();
                                let dname = a["display_name"].as_str().unwrap_or(&uname);
                                ui.horizontal(|ui| {
                                    ui.label(format!("{dname} (@{uname})"));
                                    if ui.button("Chuyển").clicked() {
                                        self.call_api("POST", "/api/accounts/switch".into(), Some(serde_json::json!({"username": uname})), |res, tx| {
                                            if let Ok(v) = res { let _ = tx.send(UiEvent::AccountsSnapshot(v)); }
                                        });
                                        self.refresh_state();
                                    }
                                    if ui.button("Thoát").clicked() {
                                        self.call_api("POST", "/api/accounts/logout".into(), Some(serde_json::json!({"username": uname})), |res, tx| {
                                            if let Ok(v) = res { let _ = tx.send(UiEvent::AccountsSnapshot(v)); }
                                        });
                                        self.refresh_state();
                                    }
                                });
                            }
                        }
                    }
                    ui.separator();
                    ui.label("Tên đăng nhập:");
                    ui.text_edit_singleline(&mut self.auth_username);
                    ui.label("Tên hiển thị (khi đăng ký):");
                    ui.text_edit_singleline(&mut self.auth_display);
                    ui.label("Mật khẩu (>= 6 ký tự):");
                    ui.add(egui::TextEdit::singleline(&mut self.auth_password).password(true));
                    ui.horizontal(|ui| {
                        if ui.button("Đăng nhập").clicked() {
                            self.call_api("POST", "/api/accounts/login".into(), Some(serde_json::json!({
                                "coord_url": self.coord_url_input.trim(),
                                "username": self.auth_username.trim(),
                                "password": self.auth_password,
                            })), |res, tx| match res {
                                Ok(v) => {
                                    let _ = tx.send(UiEvent::AccountsSnapshot(v));
                                    let _ = tx.send(UiEvent::StatusMsg("auth".into(), "Đăng nhập thành công!".into()));
                                }
                                Err(e) => { let _ = tx.send(UiEvent::StatusMsg("auth".into(), e)); }
                            });
                            self.refresh_state();
                        }
                        if ui.button("Tạo tài khoản mới").clicked() {
                            self.call_api("POST", "/api/accounts/register".into(), Some(serde_json::json!({
                                "coord_url": self.coord_url_input.trim(),
                                "username": self.auth_username.trim(),
                                "display_name": self.auth_display.trim(),
                                "password": self.auth_password,
                            })), |res, tx| match res {
                                Ok(v) => {
                                    let _ = tx.send(UiEvent::AccountsSnapshot(v));
                                    let _ = tx.send(UiEvent::StatusMsg("auth".into(), "Đã tạo tài khoản!".into()));
                                }
                                Err(e) => { let _ = tx.send(UiEvent::StatusMsg("auth".into(), e)); }
                            });
                            self.refresh_state();
                        }
                    });
                    ui.label(&self.auth_status);
                });
            self.show_account_modal = open;
        }

        if self.show_clip_modal {
            let mut open = true;
            egui::Window::new("Clipboard 2 chiều")
                .open(&mut open)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.text_edit_multiline(&mut self.clip_modal_text);
                    if let ActiveStage::WanRemote { ref session_id, .. } = self.stage {
                        let sid = session_id.clone();
                        ui.horizontal(|ui| {
                            if ui.button("Gửi sang Host").clicked() {
                                self.send_wan_json(&sid, serde_json::json!({"t": "clip", "text": self.clip_modal_text}));
                            }
                            if ui.button("Lấy từ Host").clicked() {
                                self.send_wan_json(&sid, serde_json::json!({"t": "get_clip"}));
                            }
                        });
                    }
                });
            self.show_clip_modal = open;
        }
    }
}

fn log_screen_event(message: &str) {
    use std::io::Write as _;

    tracing::info!(target: "lantern_screen", "{message}");
    let dir = lantern_protocol::identity::lantern_state_dir();
    let result = std::fs::create_dir_all(&dir).and_then(|()| {
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("screen-share.log"))?;
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        writeln!(log, "{timestamp} {message}")
    });
    if let Err(error) = result {
        tracing::warn!(target: "lantern_screen", %error, "could not write screen-share.log");
    }
}

fn draw_shared_screen(
    ui: &mut egui::Ui,
    (texture_id, frame_size): (egui::TextureId, egui::Vec2),
) -> egui::Response {
    let available = ui.available_rect_before_wrap();
    let scale = (available.width() / frame_size.x)
        .min(available.height() / frame_size.y)
        .max(0.0);
    let size = frame_size * scale;
    let rect = egui::Rect::from_center_size(available.center(), size);
    ui.put(
        rect,
        egui::Image::new((texture_id, size))
            .fit_to_exact_size(size)
            .sense(egui::Sense::click_and_drag()),
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_participant_tile(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    name: &str,
    is_self: bool,
    tex: Option<egui::TextureId>,
    vu: i32,
    mic_on: bool,
    cam_on: bool,
    hand_raised: bool,
    rtt_ms: Option<u32>,
    is_spotlight: bool,
) {
    let painter = ui.painter_at(rect);
    let bg = egui::Color32::from_rgb(20, 26, 36);
    painter.rect_filled(rect, 8.0, bg);

    if cam_on {
        if let Some(tid) = tex {
            let mut img_rect = rect.shrink(2.0);
            let target_aspect = 16.0 / 9.0;
            let cur_aspect = img_rect.width() / img_rect.height().max(1.0);
            if cur_aspect > target_aspect {
                let new_w = img_rect.height() * target_aspect;
                let dx = (img_rect.width() - new_w) * 0.5;
                img_rect = egui::Rect::from_min_max(
                    egui::pos2(img_rect.left() + dx, img_rect.top()),
                    egui::pos2(img_rect.right() - dx, img_rect.bottom()),
                );
            } else {
                let new_h = img_rect.width() / target_aspect;
                let dy = (img_rect.height() - new_h) * 0.5;
                img_rect = egui::Rect::from_min_max(
                    egui::pos2(img_rect.left(), img_rect.top() + dy),
                    egui::pos2(img_rect.right(), img_rect.bottom() - dy),
                );
            }
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            painter.image(tid, img_rect, uv, egui::Color32::WHITE);
        }
    }

    if !cam_on || tex.is_none() {
        let radius = (rect.height().min(rect.width()) * 0.22).clamp(16.0, 42.0);
        let center = egui::pos2(rect.center().x, rect.center().y - 8.0);
        let circle_col = if is_self {
            egui::Color32::from_rgb(37, 99, 235)
        } else {
            egui::Color32::from_rgb(51, 65, 85)
        };
        painter.circle_filled(center, radius, circle_col);
        let initials: String = name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect();
        let initials_lbl = if initials.is_empty() {
            "?".to_string()
        } else {
            initials.to_uppercase()
        };
        painter.text(
            center,
            egui::Align2::CENTER_CENTER,
            initials_lbl,
            egui::FontId::proportional(radius * 0.78),
            egui::Color32::WHITE,
        );
    }

    // Active speaker / Spotlight / Default border
    let speaking = mic_on && vu > 20;
    let border_stroke = if speaking {
        egui::Stroke::new(2.5f32, egui::Color32::from_rgb(34, 197, 94))
    } else if is_spotlight {
        egui::Stroke::new(2.0f32, egui::Color32::from_rgb(245, 158, 11))
    } else {
        egui::Stroke::new(1.0f32, egui::Color32::from_rgb(48, 54, 61))
    };
    painter.rect_stroke(rect, 8.0, border_stroke, egui::StrokeKind::Inside);

    // Top-right badge (hand raised + P2P RTT)
    if hand_raised || rtt_ms.is_some() {
        let mut badge = String::new();
        if hand_raised {
            badge.push_str("✋ ");
        }
        if let Some(rtt) = rtt_ms {
            badge.push_str(&format!("P2P {rtt}ms"));
        }
        let bpos = egui::pos2(rect.right() - 8.0, rect.top() + 8.0);
        painter.text(
            bpos,
            egui::Align2::RIGHT_TOP,
            badge.trim(),
            egui::FontId::proportional(11.0),
            egui::Color32::from_rgb(250, 204, 21),
        );
    }

    // Bottom overlay bar
    let bar_h = 22.0f32.min(rect.height() * 0.35);
    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.bottom() - bar_h),
        rect.max,
    );
    painter.rect_filled(
        bar_rect,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: 8,
            se: 8,
        },
        egui::Color32::from_rgba_unmultiplied(10, 14, 20, 195),
    );
    let mic_ico = if mic_on { "🎤" } else { "🔇" };
    let self_tag = if is_self { " (Bạn)" } else { "" };
    painter.text(
        egui::pos2(bar_rect.left() + 8.0, bar_rect.center().y),
        egui::Align2::LEFT_CENTER,
        format!("{mic_ico} {name}{self_tag}"),
        egui::FontId::proportional(12.0),
        egui::Color32::WHITE,
    );
    if mic_on && vu > 2 {
        let vu_frac = (vu as f32 / 600.0).clamp(0.05, 1.0);
        let vu_w = 28.0 * vu_frac;
        let vrect = egui::Rect::from_min_size(
            egui::pos2(bar_rect.right() - 36.0, bar_rect.center().y - 3.0),
            egui::vec2(vu_w, 6.0),
        );
        painter.rect_filled(vrect, 3.0, egui::Color32::from_rgb(34, 197, 94));
    }
}

fn normalize_ime_events(events: &mut Vec<egui::Event>, preedit_active: &mut bool) {
    let raw = std::mem::take(events);
    events.reserve(raw.len());
    for ev in raw {
        match ev {
            egui::Event::Ime(egui::ImeEvent::Preedit(s)) => {
                if !s.is_empty() {
                    *preedit_active = true;
                    events.push(egui::Event::Ime(egui::ImeEvent::Preedit(s)));
                } else if *preedit_active {
                    *preedit_active = false;
                    events.push(egui::Event::Ime(egui::ImeEvent::Preedit(s)));
                }
            }
            egui::Event::Ime(egui::ImeEvent::Commit(s)) => {
                if *preedit_active {
                    *preedit_active = false;
                    events.push(egui::Event::Ime(egui::ImeEvent::Commit(s)));
                } else if !s.is_empty() && s != "\n" && s != "\r" {
                    events.push(egui::Event::Text(s));
                }
            }
            egui::Event::Ime(egui::ImeEvent::Disabled) => {
                *preedit_active = false;
                events.push(egui::Event::Ime(egui::ImeEvent::Disabled));
            }
            other => events.push(other),
        }
    }
}

fn ctx_copy(ctx: &egui::Context, text: &str) {
    ctx.copy_text(text.to_string());
}

fn read_clipboard_text() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        if is_wayland {
            if let Ok(out) = std::process::Command::new("wl-paste")
                .arg("--no-newline")
                .output()
            {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if let Ok(s) = cb.get_text() {
                let t = s.trim().to_string();
                if !t.is_empty() {
                    return Some(t);
                }
            }
        }
        if is_wayland {
            if let Ok(out) = std::process::Command::new("python3")
                .args([
                    "-c",
                    "import gi; gi.require_version('Gtk','3.0'); from gi.repository import Gtk,Gdk; t=Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD).wait_for_text(); print(t or '', end='')",
                ])
                .output()
            {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        arboard::Clipboard::new()
            .ok()
            .and_then(|mut cb| cb.get_text().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

fn draw_qr_box(ui: &mut egui::Ui, payload: &str, box_px: f32) {
    let Some(qr) = crate::qr::encode_qr(payload) else {
        ui.small("QR quá dài");
        return;
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(box_px, box_px), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, egui::Color32::WHITE);
    let quiet = 2.0f32;
    let total_mods = qr.size as f32 + quiet * 2.0;
    let cell = box_px / total_mods;
    let ox = rect.left() + quiet * cell;
    let oy = rect.top() + quiet * cell;
    for r in 0..qr.size {
        for c in 0..qr.size {
            if qr.get(r, c) {
                let cr = egui::Rect::from_min_size(
                    egui::pos2(ox + c as f32 * cell, oy + r as f32 * cell),
                    egui::vec2(cell + 0.35, cell + 0.35),
                );
                painter.rect_filled(cr, 0.0, egui::Color32::BLACK);
            }
        }
    }
}

pub fn run_native_app(state: AppState, rt: tokio::runtime::Handle, base_url: String) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Lantern Stream")
            .with_inner_size([1120.0, 740.0])
            .with_min_inner_size([820.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Lantern Stream",
        options,
        Box::new(move |cc| Ok(Box::new(LanternDesktopApp::new(cc, state, rt, base_url)))),
    )
    .map_err(|e| anyhow::anyhow!("Native UI error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ime_commit_without_preedit_becomes_text_event() {
        let mut preedit = false;
        let mut events = vec![egui::Event::Ime(egui::ImeEvent::Commit(
            "Xin chào Tiếng Việt".into(),
        ))];
        normalize_ime_events(&mut events, &mut preedit);
        assert!(!preedit);
        assert_eq!(events, vec![egui::Event::Text("Xin chào Tiếng Việt".into())]);
    }

    #[test]
    fn ime_preedit_followed_by_commit_preserves_composition_and_resets() {
        let mut preedit = false;
        let mut events = vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
            egui::Event::Ime(egui::ImeEvent::Commit("á".into())),
        ];
        normalize_ime_events(&mut events, &mut preedit);
        assert!(!preedit);
        assert_eq!(
            events,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
                egui::Event::Ime(egui::ImeEvent::Commit("á".into())),
            ]
        );
    }

    #[test]
    fn stray_empty_preedit_when_not_composing_is_filtered() {
        let mut preedit = false;
        let mut events = vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Text("a".into()),
        ];
        normalize_ime_events(&mut events, &mut preedit);
        assert!(!preedit);
        assert_eq!(events, vec![egui::Event::Text("a".into())]);
    }
}

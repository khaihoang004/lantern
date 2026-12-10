use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast;

use crate::{unix_ms_now, AppState};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Clone, Debug)]
pub struct WebMediaFrame {
    pub kind: u8,
    pub flags: u8,
    pub codec: u8,
    pub ts_us: u64,
    pub data: Arc<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum BrowserCmd {
    Start {
        w: Option<u32>,
        h: Option<u32>,
        fps: Option<u32>,
        bitrate: Option<u32>,
        codec: Option<u32>,
    },
    Ping {
        ts: f64,
    },
    Abr {
        kbps: u32,
    },
    Clip {
        text: String,
    },
    GetClip {},
    Idr {},
    Abs { x: i32, y: i32 },
    Rel { dx: i32, dy: i32 },
    Btn { b: i32, d: bool },
    Wheel { dy: i32 },
    Key { vk: i32, d: bool },
    Text { text: String },
    Pad {
        idx: Option<i32>,
        btns: u16,
        lt: u8,
        rt: u8,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
    },
}

pub unsafe extern "C" fn host_web_frame_trampoline(
    kind: std::os::raw::c_int,
    flags: u8,
    meta: u32,
    ts_us: u64,
    data: *const u8,
    len: u32,
    user: *mut std::ffi::c_void,
) {
    if user.is_null() || data.is_null() || len == 0 {
        return;
    }
    let tx = &*(user as *const broadcast::Sender<WebMediaFrame>);
    if tx.receiver_count() == 0 {
        return;
    }
    let slice = std::slice::from_raw_parts(data, len as usize);
    let _ = tx.send(WebMediaFrame {
        kind: kind as u8,
        flags,
        codec: meta as u8,
        ts_us,
        data: Arc::new(slice.to_vec()),
    });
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
    w.write_all(&hdr[..hdr_len]).await?;
    w.write_all(payload).await?;
    Ok(())
}

pub(crate) async fn read_ws_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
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
    if len > 256 * 1024 {
        return Ok(None);
    }
    let mut mask = [0u8; 4];
    if !masked {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "RFC 6455 client frames must be masked",
        ));
    }
    r.read_exact(&mut mask).await?;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Ok(Some((opcode, payload)))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn origin_matches_host(origin: &str, host: &str) -> bool {
    let rest = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or("");
    let auth = rest.split('/').next().unwrap_or("");
    !auth.is_empty() && auth.eq_ignore_ascii_case(host)
}

pub async fn get_ws(
    State(state): State<AppState>,
    req: Request,
) -> impl IntoResponse {
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !origin_matches_host(origin, host) {
            return (StatusCode::FORBIDDEN, "Origin mismatch").into_response();
        }
    }
    let mut guest_view_only = false;
    if state.require_viewer_token {
        let query = req.uri().query().unwrap_or("");
        let host_accept_required = state.policy.lock().unwrap().host_accept_required;
        let now_ms = unix_ms_now();
        let mut authorized = false;
        let mut has_token_param = false;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" {
                    has_token_param = true;
                    let approved = state
                        .approved_guests
                        .lock()
                        .unwrap()
                        .get(v)
                        .filter(|g| g.expires_at_ms > now_ms)
                        .cloned();
                    if let Some(g) = approved {
                        authorized = true;
                        guest_view_only = g.view_only;
                        break;
                    }
                    if !host_accept_required && ct_eq(v.as_bytes(), state.viewer_token.as_bytes()) {
                        authorized = true;
                        break;
                    }
                } else if k == "pin" && !host_accept_required {
                    if let Some(active_pin) = state.host_pin.lock().unwrap().as_ref() {
                        if !active_pin.is_empty() && ct_eq(v.as_bytes(), active_pin.as_bytes()) {
                            authorized = true;
                            break;
                        }
                    }
                }
            }
        }
        if !authorized {
            let status = if host_accept_required && has_token_param {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNAUTHORIZED
            };
            return (status, "Missing or unapproved viewer token").into_response();
        }
    }
    let Some(key_hdr) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key").into_response();
    };
    let digest = openssl::sha::sha1(format!("{key_hdr}{WS_GUID}").as_bytes());
    let accept = openssl::base64::encode_block(&digest);

    let accept_val = match HeaderValue::from_str(&accept) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            handle_ws_conn(TokioIo::new(upgraded), state, guest_view_only).await;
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

pub(crate) fn handle_browser_cmd(
    state: &AppState,
    text: &str,
    text_tx: &tokio::sync::mpsc::Sender<String>,
    guest_view_only: bool,
) {
    let Ok(cmd) = serde_json::from_str::<BrowserCmd>(text) else {
        return;
    };
    if let BrowserCmd::Ping { ts } = cmd {
        let bitrate_kbps = state
            .host
            .lock()
            .unwrap()
            .as_ref()
            .map(|h| h.telemetry().bitrate_kbps)
            .unwrap_or(0);
        let pong = format!(r#"{{"t":"pong","ts":{ts},"bitrateKbps":{bitrate_kbps}}}"#);
        let _ = text_tx.try_send(pong);
        return;
    }
    if let BrowserCmd::Start { w, h, fps, bitrate, codec } = cmd {
        let cap = state.host_quality.lock().unwrap().clone();
        let (eff_w, eff_h, eff_fps, eff_br) = cap.clamp_start(w, h, fps, bitrate);
        let state_bg = state.clone();
        tokio::task::spawn_blocking(move || {
            let guard = state_bg.host.lock().unwrap();
            let Some(host) = guard.as_ref() else {
                return;
            };
            let _ = host.start_web_stream(
                eff_w,
                eff_h,
                eff_fps,
                eff_br,
                if codec.unwrap_or(0) == 1 { 1 } else { 0 },
            );
            host.request_idr();
        });
        return;
    }
    let policy = state.policy.lock().unwrap().clone();
    let max_br = state.host_quality.lock().unwrap().max_bitrate_kbps.max(500);
    let guard = state.host.lock().unwrap();
    let Some(host) = guard.as_ref() else {
        return;
    };
    match cmd {
        BrowserCmd::Start { .. } | BrowserCmd::Ping { .. } => unreachable!(),
        BrowserCmd::Abr { kbps } => host.set_web_bitrate(kbps.clamp(500, max_br)),
        BrowserCmd::Idr {} => host.request_idr(),
        BrowserCmd::Clip { text } => {
            if !guest_view_only && policy.allow_clipboard {
                host.set_clipboard(&text);
                #[cfg(not(target_os = "windows"))]
                {
                    let clip_txt = text;
                    tokio::task::spawn_blocking(move || {
                        let _ = set_wayland_clipboard(&clip_txt);
                        if let Ok(mut cb) = arboard::Clipboard::new() {
                            let _ = cb.set_text(clip_txt);
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                    });
                }
            }
        }
        BrowserCmd::GetClip {} => {
            if policy.allow_clipboard {
                let (text, seq) = host.get_clipboard();
                let resp = serde_json::json!({ "t": "clip", "text": text, "seq": seq }).to_string();
                let _ = text_tx.try_send(resp);
            }
        }
        BrowserCmd::Abs { x, y } => {
            if !guest_view_only && policy.allow_input {
                host.inject_web_input(1, x, y);
            }
        }
        BrowserCmd::Rel { dx, dy } => {
            if !guest_view_only && policy.allow_input {
                host.inject_web_input(2, dx, dy);
            }
        }
        BrowserCmd::Btn { b, d } => {
            if !guest_view_only && policy.allow_input {
                host.inject_web_input(3, b, if d { 1 } else { 0 });
            }
        }
        BrowserCmd::Wheel { dy } => {
            if !guest_view_only && policy.allow_input {
                host.inject_web_input(4, dy, 0);
            }
        }
        BrowserCmd::Key { vk, d } => {
            if !guest_view_only && policy.allow_input {
                host.inject_web_input(5, vk, if d { 1 } else { 0 });
            }
        }
        BrowserCmd::Text { text } => {
            if !guest_view_only && policy.allow_input && !text.is_empty() {
                let mut end = text.len().min(4096);
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                let bounded = &text[..end];
                if !bounded.is_empty() {
                    #[cfg(target_os = "windows")]
                    {
                        host.inject_text(bounded);
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        let state_bg = state.clone();
                        let text_owned = bounded.to_string();
                        tokio::task::spawn_blocking(move || {
                            inject_utf8_text_linux(&state_bg, &text_owned);
                        });
                    }
                }
            }
        }
        BrowserCmd::Pad { idx, btns, lt, rt, lx, ly, rx, ry } => {
            if !guest_view_only && policy.allow_gamepad {
                host.inject_web_gamepad(idx.unwrap_or(0), btns, lt, rt, lx, ly, rx, ry);
            }
        }
    }
}

pub(crate) fn encode_ws_media_packet(packet_buf: &mut Vec<u8>, frame: &WebMediaFrame) {
    packet_buf.clear();
    packet_buf.push(frame.kind);
    packet_buf.push(frame.flags);
    packet_buf.push(frame.codec);
    packet_buf.push(0);
    packet_buf.extend_from_slice(&frame.ts_us.to_le_bytes());
    packet_buf.extend_from_slice(&frame.data);
}

async fn handle_ws_conn<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    state: AppState,
    guest_view_only: bool,
) {
    let (mut reader, mut writer) = tokio::io::split(io);
    let mut rx = state.web_tx.subscribe();
    let (pong_tx, mut pong_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let (text_tx, mut text_rx) = tokio::sync::mpsc::channel::<String>(16);

    if let Some(host) = state.host.lock().unwrap().as_ref() {
        if host.telemetry().session_active {
            host.request_idr();
        }
    }

    let send_state = state.clone();
    let send_task = tokio::spawn(async move {
        let mut packet_buf = Vec::with_capacity(65536);
        let mut pending_video: Vec<WebMediaFrame> = Vec::with_capacity(16);
        let mut pending_audio: Vec<WebMediaFrame> = Vec::with_capacity(8);
        let mut last_idr_req = tokio::time::Instant::now() - std::time::Duration::from_secs(5);
        let mut awaiting_idr = true;
        let write_budget = std::time::Duration::from_millis(350);
        loop {
            tokio::select! {
                biased;
                maybe_txt = text_rx.recv() => {
                    if let Some(txt) = maybe_txt {
                        if !matches!(
                            tokio::time::timeout(write_budget, write_ws_frame(&mut writer, 0x01, txt.as_bytes())).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
                maybe_pong = pong_rx.recv() => {
                    if let Some(p) = maybe_pong {
                        if !matches!(
                            tokio::time::timeout(
                                write_budget,
                                write_ws_frame(&mut writer, 0x0A, &p),
                            ).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
                res = rx.recv() => match res {
                    Ok(frame) => {
                        if frame.kind == 1 {
                            pending_video.clear();
                            pending_audio.clear();
                            pending_video.push(frame);
                            let audio_ok = send_state.policy.lock().unwrap().allow_audio;
                            while let Ok(newer) = rx.try_recv() {
                                if newer.kind == 2 && audio_ok {
                                    pending_audio.push(newer);
                                } else if newer.kind == 1 {
                                    pending_video.push(newer);
                                }
                            }
                            for af in pending_audio.drain(..) {
                                encode_ws_media_packet(&mut packet_buf, &af);
                                if !matches!(
                                    tokio::time::timeout(
                                        write_budget,
                                        write_ws_frame(&mut writer, 0x02, &packet_buf),
                                    ).await,
                                    Ok(Ok(()))
                                ) {
                                    return;
                                }
                            }
                            // Drop stale non-IDR deltas after lag or whenever a newer keyframe is in the queue.
                            let latest_idr_pos = pending_video.iter().rposition(|vf| (vf.flags & 1) != 0);
                            let start_idx = if let Some(pos) = latest_idr_pos {
                                awaiting_idr = false;
                                pos
                            } else if awaiting_idr {
                                pending_video.len()
                            } else {
                                0
                            };
                            for vf in pending_video.drain(start_idx..) {
                                encode_ws_media_packet(&mut packet_buf, &vf);
                                if !matches!(
                                    tokio::time::timeout(
                                        write_budget,
                                        write_ws_frame(&mut writer, 0x02, &packet_buf),
                                    ).await,
                                    Ok(Ok(()))
                                ) {
                                    return;
                                }
                            }
                        } else {
                            if frame.kind == 2 && !send_state.policy.lock().unwrap().allow_audio {
                                continue;
                            }
                            encode_ws_media_packet(&mut packet_buf, &frame);
                            if !matches!(
                                tokio::time::timeout(
                                    write_budget,
                                    write_ws_frame(&mut writer, 0x02, &packet_buf),
                                ).await,
                                Ok(Ok(()))
                            ) {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        awaiting_idr = true;
                        if last_idr_req.elapsed() >= std::time::Duration::from_millis(400) {
                            last_idr_req = tokio::time::Instant::now();
                            if let Some(host) = send_state.host.lock().unwrap().as_ref() {
                                host.request_idr();
                            }
                        }
                    }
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
                    handle_browser_cmd(&state, txt, &text_tx, guest_view_only);
                }
            }
            _ => {}
        }
    }

    send_task.abort();
}

pub async fn get_remote_ws(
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
    let session = {
        let guard = state.remote_sessions.lock().unwrap();
        guard.get(&id).cloned()
    };
    let Some(session) = session else {
        return (StatusCode::NOT_FOUND, "Remote session not found").into_response();
    };
    let Some(key_hdr) = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()) else {
        return (StatusCode::BAD_REQUEST, "Missing Sec-WebSocket-Key").into_response();
    };
    let digest = openssl::sha::sha1(format!("{key_hdr}{WS_GUID}").as_bytes());
    let accept = openssl::base64::encode_block(&digest);
    let accept_val = match HeaderValue::from_str(&accept) {
        Ok(v) => v,
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    tokio::spawn(async move {
        if let Ok(upgraded) = hyper::upgrade::on(req).await {
            handle_remote_ws_conn(TokioIo::new(upgraded), state, id, session).await;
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

async fn handle_remote_ws_conn<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: S,
    state: AppState,
    session_id: String,
    session: crate::wan_tunnel::RemoteWanSession,
) {
    let (mut reader, mut writer) = tokio::io::split(io);
    let mut rx = session.from_remote_tx.subscribe();
    let (pong_tx, mut pong_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);

    let send_task = tokio::spawn(async move {
        let write_budget = std::time::Duration::from_millis(450);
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
                    Ok(crate::wan_tunnel::RemoteWsMsg::Binary(b)) => {
                        if !matches!(tokio::time::timeout(write_budget, write_ws_frame(&mut writer, 0x02, &b)).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Ok(crate::wan_tunnel::RemoteWsMsg::Text(t)) => {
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
                    if session.to_remote_tx.send(txt.to_string()).await.is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    send_task.abort();
    session.cancel.store(true, std::sync::atomic::Ordering::Release);
    state.remote_sessions.lock().unwrap().remove(&session_id);
}

#[cfg(not(target_os = "windows"))]
fn set_wayland_clipboard(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return false;
    }

    if let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if let Ok(st) = child.wait() {
            if st.success() {
                return true;
            }
        }
    }

    let gtk_script = r#"import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, Gdk, GLib
txt = sys.stdin.read()
w = Gtk.Window()
w.set_decorated(False)
w.set_skip_taskbar_hint(True)
w.set_skip_pager_hint(True)
w.set_default_size(1, 1)
w.show_all()
w.present()
def go():
    cb = Gtk.Clipboard.get(Gdk.SELECTION_CLIPBOARD)
    cb.set_text(txt, -1)
    cb.store()
    GLib.timeout_add(120, Gtk.main_quit)
    return False
GLib.timeout_add(100, go)
Gtk.main()
"#;
    if let Ok(mut child) = Command::new("python3")
        .arg("-c")
        .arg(gtk_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if let Ok(st) = child.wait() {
            return st.success();
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
fn inject_utf8_text_linux(state: &AppState, text: &str) {
    let wl_ok = set_wayland_clipboard(text);
    let x11_cb = arboard::Clipboard::new().ok().and_then(|mut cb| {
        if cb.set_text(text.to_string()).is_ok() {
            Some(cb)
        } else {
            None
        }
    });
    if wl_ok || x11_cb.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(80));
        {
            let guard = state.host.lock().unwrap();
            if let Some(host) = guard.as_ref() {
                host.set_clipboard(text);
                host.inject_web_input(5, 0xA2, 1);
                std::thread::sleep(std::time::Duration::from_millis(15));
                host.inject_web_input(5, 0x56, 1);
                std::thread::sleep(std::time::Duration::from_millis(15));
                host.inject_web_input(5, 0x56, 0);
                std::thread::sleep(std::time::Duration::from_millis(15));
                host.inject_web_input(5, 0xA2, 0);
            }
        }
        // Keep X11 clipboard owner alive until target app reads selection.
        std::thread::sleep(std::time::Duration::from_millis(250));
        drop(x11_cb);
        return;
    }
    let guard = state.host.lock().unwrap();
    if let Some(host) = guard.as_ref() {
        host.inject_text(text);
        inject_ascii_fallback(host, text);
    }
}

#[cfg(not(target_os = "windows"))]
fn inject_ascii_fallback(host: &lantern_host::LanternHostService, text: &str) {
    for ch in text.chars() {
        let (vk, shift): (i32, bool) = match ch {
            'a'..='z' => ((ch as u8 - b'a' + b'A') as i32, false),
            'A'..='Z' => (ch as i32, true),
            '0'..='9' => (ch as i32, false),
            ' ' => (0x20, false),
            '\n' => (0x0D, false),
            '\t' => (0x09, false),
            ';' => (0xBA, false),
            ':' => (0xBA, true),
            '=' => (0xBB, false),
            '+' => (0xBB, true),
            ',' => (0xBC, false),
            '<' => (0xBC, true),
            '-' => (0xBD, false),
            '_' => (0xBD, true),
            '.' => (0xBE, false),
            '>' => (0xBE, true),
            '/' => (0xBF, false),
            '?' => (0xBF, true),
            '`' => (0xC0, false),
            '~' => (0xC0, true),
            '[' => (0xDB, false),
            '{' => (0xDB, true),
            '\\' => (0xDC, false),
            '|' => (0xDC, true),
            ']' => (0xDD, false),
            '}' => (0xDD, true),
            '\'' => (0xDE, false),
            '"' => (0xDE, true),
            '!' => (b'1' as i32, true),
            '@' => (b'2' as i32, true),
            '#' => (b'3' as i32, true),
            '$' => (b'4' as i32, true),
            '%' => (b'5' as i32, true),
            '^' => (b'6' as i32, true),
            '&' => (b'7' as i32, true),
            '*' => (b'8' as i32, true),
            '(' => (b'9' as i32, true),
            ')' => (b'0' as i32, true),
            _ => continue,
        };
        if shift {
            host.inject_web_input(5, 0xA0, 1);
        }
        host.inject_web_input(5, vk, 1);
        host.inject_web_input(5, vk, 0);
        if shift {
            host.inject_web_input(5, 0xA0, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_cmd_text_parses_vietnamese_utf8() {
        let raw = r#"{"t":"text","text":"Xin chào Việt Nam! @2026"}"#;
        let cmd: BrowserCmd = serde_json::from_str(raw).expect("parse BrowserCmd::Text");
        match cmd {
            BrowserCmd::Text { text } => {
                assert_eq!(text, "Xin chào Việt Nam! @2026");
            }
            _ => panic!("expected BrowserCmd::Text"),
        }
    }

    #[test]
    fn host_quality_cap_clamps_viewer_request_by_preset() {
        let cap_720 = crate::HostQualityCap::from_preset("720p");
        assert_eq!(cap_720.clamp_start(Some(1920), Some(1080), Some(60), Some(12000)), (1280, 720, 60, 6000));
        assert_eq!(cap_720.clamp_start(Some(854), Some(480), Some(30), Some(2000)), (854, 480, 30, 2000));

        let cap_480 = crate::HostQualityCap::from_preset("480p");
        assert_eq!(cap_480.clamp_start(Some(1920), Some(1080), Some(60), Some(10000)), (854, 480, 30, 2000));

        let cap_1440 = crate::HostQualityCap::from_preset("1440p");
        assert_eq!(
            cap_1440.clamp_start(Some(2560), Some(1440), Some(60), Some(30000)),
            (2560, 1440, 60, 30000)
        );
        assert_eq!(
            cap_1440.clamp_start(Some(3840), Some(2160), Some(120), Some(50000)),
            (2560, 1440, 60, 30000)
        );

        let cap_auto = crate::HostQualityCap::from_preset("auto");
        assert_eq!(
            cap_auto.clamp_start(Some(2560), Some(1440), Some(60), Some(30000)),
            (1920, 1080, 60, 15000)
        );
    }
}

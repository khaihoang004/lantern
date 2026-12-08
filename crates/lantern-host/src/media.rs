use std::ffi::CString;
use std::net::IpAddr;
use std::os::raw::{c_char, c_int};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::nvhttp::{LaunchSessionParams, StreamBackend};

#[repr(C)]
struct LanternHostConfigC {
    bind_ip: *const c_char,
    rtsp_port: u16,
    video_port: u16,
    control_port: u16,
    audio_port: u16,
    synthetic: bool,
    fec_percentage: c_int,
    portal_token_path: *const c_char,
}

#[repr(C)]
struct LanternHostSessionLaunchC {
    app_id: u32,
    width: u32,
    height: u32,
    fps: u32,
    ri_key: [u8; 16],
    ri_iv: [u8; 16],
    av_ping_payload: [u8; 16],
    control_connect_data: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct HostTelemetry {
    pub server_running: bool,
    pub session_active: bool,
    pub encode_fps: u32,
    pub sent_frames: u32,
    pub width: u32,
    pub height: u32,
    pub bitrate_kbps: u32,
    pub nvenc_active: bool,
    pub pipewire_active: bool,
    pub cuda_zerocopy: bool,
    pub last_encode_us: u32,
    pub last_pack_us: u32,
}

extern "C" {
    fn lantern_host_start(cfg: *const LanternHostConfigC) -> c_int;
    fn lantern_host_set_pending_launch(launch: *const LanternHostSessionLaunchC);
    fn lantern_host_stop_session();
    fn lantern_host_shutdown();
    fn lantern_host_get_telemetry(out: *mut HostTelemetry);
    fn lantern_host_probe_codecs() -> c_int;
}

pub struct NativeHostBackend;

impl NativeHostBackend {
    pub fn start(
        bind_ip: IpAddr,
        base_port: u16,
        synthetic: bool,
        fec_percentage: i32,
        portal_token_path: &str,
    ) -> Result<Arc<Self>, String> {
        let ip_c = CString::new(bind_ip.to_string()).map_err(|e| e.to_string())?;
        let tok_c = CString::new(portal_token_path).map_err(|e| e.to_string())?;
        let cfg = LanternHostConfigC {
            bind_ip: ip_c.as_ptr(),
            rtsp_port: base_port.saturating_add(21),
            video_port: base_port.saturating_add(9),
            control_port: base_port.saturating_add(10),
            audio_port: base_port.saturating_add(11),
            synthetic,
            fec_percentage,
            portal_token_path: tok_c.as_ptr(),
        };
        let rc = unsafe { lantern_host_start(&cfg) };
        if rc != 0 {
            return Err("Failed to bind RTSP/media ports for Lantern Host".into());
        }
        Ok(Arc::new(Self))
    }

    pub fn telemetry() -> HostTelemetry {
        let mut out = HostTelemetry::default();
        unsafe { lantern_host_get_telemetry(&mut out) };
        out
    }

    pub fn shutdown() {
        unsafe { lantern_host_shutdown() };
    }
}

impl StreamBackend for NativeHostBackend {
    fn server_codec_mode_support(&self) -> i32 {
        unsafe { lantern_host_probe_codecs() }
    }

    fn current_game(&self) -> u32 {
        if Self::telemetry().session_active {
            1
        } else {
            0
        }
    }

    fn start_session(&self, params: LaunchSessionParams) -> Result<(), String> {
        let c_launch = LanternHostSessionLaunchC {
            app_id: params.app_id,
            width: params.width,
            height: params.height,
            fps: params.fps,
            ri_key: params.ri_key,
            ri_iv: params.ri_iv,
            av_ping_payload: params.av_ping_payload,
            control_connect_data: params.control_connect_data,
        };
        unsafe { lantern_host_set_pending_launch(&c_launch) };
        Ok(())
    }

    fn stop_session(&self) {
        unsafe { lantern_host_stop_session() };
    }
}

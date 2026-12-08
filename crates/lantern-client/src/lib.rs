use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

static CLIENT_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

struct SessionGuard;

impl Drop for SessionGuard {
    fn drop(&mut self) {
        CLIENT_SESSION_ACTIVE.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecChoice {
    Auto,
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRequest {
    pub address: String,
    pub app_version: String,
    pub gfe_version: String,
    pub rtsp_session_url: String,
    pub server_codec_mode_support: i32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub packet_size: u32,
    pub codec: CodecChoice,
    pub vsync: bool,
    pub fullscreen: bool,
    pub ri_key: [u8; 16],
    pub ri_iv: [u8; 16],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub connected: bool,
    pub hw_accel: bool,
    pub zero_copy: bool,
    pub decode_fps: u32,
    pub render_fps: u32,
    pub dropped_frames: u64,
    pub rtt_ms: u32,
    pub rtt_var_ms: u32,
    pub last_decode_us: u32,
    pub host_latency_tenth_ms: u32,
    pub last_render_us: u32,
    pub frame_p50_us: u32,
    pub frame_p99_us: u32,
    pub last_error: c_int,
}

#[repr(C)]
struct LanternStreamParams {
    address: *const c_char,
    app_version: *const c_char,
    gfe_version: *const c_char,
    rtsp_session_url: *const c_char,
    server_codec_mode_support: c_int,
    width: c_int,
    height: c_int,
    fps: c_int,
    bitrate_kbps: c_int,
    packet_size: c_int,
    codec: c_int,
    vsync: bool,
    fullscreen: bool,
    ri_key: [u8; 16],
    ri_iv: [u8; 16],
}

extern "C" {
    fn lantern_client_run(params: *const LanternStreamParams) -> c_int;
    fn lantern_client_get_telemetry(out: *mut TelemetrySnapshot);
    fn lantern_client_request_stop();
    fn lantern_launch_query_params() -> *const c_char;
    #[allow(dead_code)]
    fn lantern_client_probe_c2_backends(
        out_hw_d3d11_compiled: *mut c_int,
        out_hw_vt_compiled: *mut c_int,
        out_av1_dec_avail: *mut c_int,
        out_vulkan_dlopen: *mut c_int,
        out_placebo_dlopen: *mut c_int,
        out_gl_hdr_fallback: *mut c_int,
    ) -> c_int;
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("Invalid string argument: {0}")]
    InvalidString(#[from] std::ffi::NulError),
    #[error("Invalid stream parameter: {0}")]
    InvalidParam(&'static str),
    #[error("A client stream session is already active")]
    AlreadyRunning,
    #[error("Stream terminated with error code {0}")]
    StreamFailed(i32),
}

/// Additional query parameters required by Sunshine during `/launch` and `/resume`.
pub fn launch_query_params() -> String {
    unsafe {
        let ptr = lantern_launch_query_params();
        if ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Start a hardware-accelerated streaming session in Lantern's native SDL2 window.
pub fn run_stream_session(req: &StreamRequest) -> Result<(), ClientError> {
    if !(16..=8192).contains(&req.width) || !(16..=8192).contains(&req.height) {
        return Err(ClientError::InvalidParam("width/height out of bounds (16..=8192)"));
    }
    if !(1..=1000).contains(&req.fps) {
        return Err(ClientError::InvalidParam("fps out of bounds (1..=1000)"));
    }
    if !(100..=500_000).contains(&req.bitrate_kbps) {
        return Err(ClientError::InvalidParam("bitrate_kbps out of bounds"));
    }
    if !(512..=1500).contains(&req.packet_size) {
        return Err(ClientError::InvalidParam("packet_size out of bounds (512..=1500)"));
    }

    if CLIENT_SESSION_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(ClientError::AlreadyRunning);
    }
    let _guard = SessionGuard;

    let address = CString::new(req.address.as_str())?;
    let app_version = CString::new(req.app_version.as_str())?;
    let gfe_version = CString::new(req.gfe_version.as_str())?;
    let rtsp_session_url = CString::new(req.rtsp_session_url.as_str())?;

    let codec_id = match req.codec {
        CodecChoice::Auto => 0,
        CodecChoice::H264 => 1,
        CodecChoice::Hevc => 2,
        CodecChoice::Av1 => 3,
    };

    let params = LanternStreamParams {
        address: address.as_ptr(),
        app_version: app_version.as_ptr(),
        gfe_version: gfe_version.as_ptr(),
        rtsp_session_url: rtsp_session_url.as_ptr(),
        server_codec_mode_support: req.server_codec_mode_support,
        width: req.width as c_int,
        height: req.height as c_int,
        fps: req.fps as c_int,
        bitrate_kbps: req.bitrate_kbps as c_int,
        packet_size: req.packet_size as c_int,
        codec: codec_id,
        vsync: req.vsync,
        fullscreen: req.fullscreen,
        ri_key: req.ri_key,
        ri_iv: req.ri_iv,
    };

    let rc = unsafe { lantern_client_run(&params) };
    if rc == 0 {
        Ok(())
    } else {
        Err(ClientError::StreamFailed(rc))
    }
}

pub fn telemetry_snapshot() -> TelemetrySnapshot {
    let mut out = TelemetrySnapshot::default();
    unsafe { lantern_client_get_telemetry(&mut out) };
    out
}

pub fn stop_stream_session() {
    unsafe { lantern_client_request_stop() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c2_cross_platform_and_placebo_probe() {
        let (mut d3d11, mut vt, mut av1, mut vk, mut placebo, mut gl_hdr) = (0, 0, 0, 0, 0, 0);
        let rc = unsafe {
            lantern_client_probe_c2_backends(
                &mut d3d11,
                &mut vt,
                &mut av1,
                &mut vk,
                &mut placebo,
                &mut gl_hdr,
            )
        };
        println!(
            "C2 client probe: d3d11va={d3d11}, videotoolbox={vt}, av1_dec={av1}, vulkan_dlopen={vk}, libplacebo_dlopen={placebo}, gl_hdr_fallback={gl_hdr}"
        );
        assert_eq!(rc, 0);
        assert_eq!(av1, 1);
        assert_eq!(gl_hdr, 1);
    }
}

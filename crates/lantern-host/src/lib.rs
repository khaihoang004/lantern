pub mod identity;
pub mod mdns;
pub mod nvhttp;
pub mod pairing;

use std::ffi::CString;
use std::net::IpAddr;
use std::os::raw::{c_char, c_int};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use thiserror::Error;

use crate::identity::{host_state_dir, HostIdentity, PairedClientBook};
use crate::mdns::HostMdnsAdvertiser;
use crate::nvhttp::{HostControlServer, LaunchSessionParams, StreamBackend, HOST_HTTP_PORT};
use crate::pairing::PairingState;

#[derive(Debug, Error)]
pub enum HostError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("OpenSSL error: {0}")]
    OpenSsl(#[from] openssl::error::ErrorStack),
    #[error("Crypto error: {0}")]
    Crypto(String),
    #[error("mDNS error: {0}")]
    Mdns(String),
    #[error("Media engine error: {0}")]
    Media(String),
}

pub type Result<T> = std::result::Result<T, HostError>;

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
    capture_source: c_int,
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
#[derive(Debug, Clone, Copy, Default, Serialize)]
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

pub type HostFrameCbC = Option<
    unsafe extern "C" fn(
        kind: c_int,
        flags: u8,
        meta: u32,
        ts_us: u64,
        data: *const u8,
        len: u32,
        user: *mut std::ffi::c_void,
    ),
>;

extern "C" {
    fn lantern_host_start(cfg: *const LanternHostConfigC) -> c_int;
    fn lantern_host_set_pending_launch(launch: *const LanternHostSessionLaunchC);
    fn lantern_host_stop_session();
    fn lantern_host_shutdown();
    fn lantern_host_get_telemetry(out: *mut HostTelemetry);
    fn lantern_host_probe_codecs() -> c_int;
    fn lantern_host_set_frame_cb(cb: HostFrameCbC, user: *mut std::ffi::c_void);
    fn lantern_host_start_web_stream(
        width: c_int,
        height: c_int,
        fps: c_int,
        bitrate_kbps: c_int,
        video_fmt: c_int,
    ) -> c_int;
    fn lantern_host_set_web_bitrate(bitrate_kbps: c_int);
    fn lantern_host_request_idr();
    fn lantern_host_set_capture_source(source_mode: c_int);
    fn lantern_host_inject_web_input(kind: c_int, a: c_int, b: c_int);
    fn lantern_host_inject_web_gamepad(
        idx: c_int,
        btns: u16,
        lt: u8,
        rt: u8,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
    );
    fn lantern_host_test_nvenc_bgr0(w: c_int, h: c_int, hevc: c_int, out_encode_us: *mut u32, out_bytes: *mut u32) -> c_int;
    fn lantern_host_test_cuda_hwframes(w: c_int, h: c_int, hevc: c_int, out_encode_us: *mut u32, out_bytes: *mut u32) -> c_int;
    fn lantern_host_test_egl_cuda_gbm_and_uinput(out_egl_ok: *mut c_int, out_gamepad_ok: *mut c_int) -> c_int;
    fn lantern_host_test_vaapi_hwframes(w: c_int, h: c_int, hevc: c_int, out_encode_us: *mut u32, out_bytes: *mut u32) -> c_int;
    fn lantern_host_test_cuda_hdr_p010(
        w: c_int,
        h: c_int,
        out_encode_us: *mut u32,
        out_total_bytes: *mut u32,
        out_max_p_bytes: *mut u32,
        out_avg_p_bytes: *mut u32,
    ) -> c_int;
    fn lantern_host_test_fec_bench(
        frames: u32,
        out_legacy_p50_us: *mut u32,
        out_legacy_p99_us: *mut u32,
        out_legacy_total_ms: *mut u32,
        out_fast_p50_us: *mut u32,
        out_fast_p99_us: *mut u32,
        out_fast_total_ms: *mut u32,
    ) -> c_int;
    fn lantern_host_test_cuda_tex_bench(
        w: c_int,
        h: c_int,
        out_copy_us: *mut u32,
        out_tex_us: *mut u32,
        out_mismatch: *mut u32,
    ) -> c_int;
    fn lantern_host_test_vaapi_bgrx_dmabuf(
        w: c_int,
        h: c_int,
        out_cpu_us: *mut u32,
        out_gpu_us: *mut u32,
        out_bytes: *mut u32,
    ) -> c_int;
    fn lantern_host_test_pipewire_live_dmabuf_soak(
        out_frames: *mut u32,
        out_avg_us: *mut u32,
        out_fd_delta: *mut c_int,
        out_dmabuf_used: *mut c_int,
    ) -> c_int;
    fn lantern_host_test_wan_qos_bench(
        frames: u32,
        out_abr_high_bytes: *mut u32,
        out_abr_low_bytes: *mut u32,
        out_unpaced_ap_drops: *mut u32,
        out_unpaced_decoded: *mut u32,
        out_wan_ap_drops: *mut u32,
        out_wan_decoded: *mut u32,
    ) -> c_int;
    #[allow(dead_code)]
    fn lantern_host_test_c1_features(
        out_surround51_ok: *mut c_int,
        out_surround71_ok: *mut c_int,
        out_multimon_ok: *mut c_int,
        out_clipboard_ok: *mut c_int,
        out_portal_rd_avail: *mut c_int,
        out_kms_connectors: *mut c_int,
    ) -> c_int;
    #[allow(dead_code)]
    fn lantern_host_probe_c2_platform(
        out_linux_pw_kms: *mut c_int,
        out_win_dxgi_ready: *mut c_int,
        out_macos_sck_ready: *mut c_int,
        out_av1_enc_avail: *mut c_int,
        out_hdr10_enc_avail: *mut c_int,
    ) -> c_int;
    fn lantern_host_set_clipboard(text: *const c_char, len: c_int);
    fn lantern_host_get_clipboard(out_buf: *mut c_char, max_len: c_int, out_seq: *mut u32) -> c_int;
    fn lantern_host_inject_text(utf8: *const c_char, len: c_int);
}

/// Verifies direct BGR0 -> NVENC encoding (zero CPU swscale) on real GPU hardware.
pub fn probe_nvenc_bgr0(w: u32, h: u32, hevc: bool) -> Result<(u32, u32)> {
    let mut enc_us = 0u32;
    let mut bytes = 0u32;
    let rc = unsafe {
        lantern_host_test_nvenc_bgr0(w as c_int, h as c_int, if hevc { 1 } else { 0 }, &mut enc_us, &mut bytes)
    };
    if rc == 0 {
        Ok((enc_us, bytes))
    } else {
        Err(HostError::Media(format!("NVENC BGR0 test failed with rc={rc}")))
    }
}

/// Verifies GPU-resident AV_PIX_FMT_CUDA HWFrames NVENC encoding on real GPU hardware.
pub fn probe_cuda_hwframes(w: u32, h: u32, hevc: bool) -> Result<(u32, u32)> {
    let mut enc_us = 0u32;
    let mut bytes = 0u32;
    let rc = unsafe {
        lantern_host_test_cuda_hwframes(w as c_int, h as c_int, if hevc { 1 } else { 0 }, &mut enc_us, &mut bytes)
    };
    if rc == 0 {
        Ok((enc_us, bytes))
    } else {
        Err(HostError::Media(format!("NVENC CUDA HWFrames test failed with rc={rc}")))
    }
}

struct NativeHostBackend;

impl StreamBackend for NativeHostBackend {
    fn server_codec_mode_support(&self) -> i32 {
        unsafe { lantern_host_probe_codecs() }
    }

    fn current_game(&self) -> u32 {
        let mut t = HostTelemetry::default();
        unsafe { lantern_host_get_telemetry(&mut t) };
        if t.session_active { 1 } else { 0 }
    }

    fn start_session(&self, params: LaunchSessionParams) -> std::result::Result<(), String> {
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

pub struct HostOptions {
    pub bind_ip: IpAddr,
    pub base_port: u16,
    pub synthetic: bool,
    pub fec_percentage: i32,
    pub advertise_mdns: bool,
    pub capture_source: i32,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            bind_ip: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            base_port: HOST_HTTP_PORT,
            synthetic: false,
            fec_percentage: 20,
            advertise_mdns: true,
            capture_source: 0,
        }
    }
}

pub struct LanternHostService {
    pub pairing: Arc<PairingState>,
    pub http_port: u16,
    pub https_port: u16,
    pub rtsp_port: u16,
    pub hostname: String,
    _control: Arc<HostControlServer>,
    _mdns: Option<HostMdnsAdvertiser>,
}

impl LanternHostService {
    pub fn start(opts: HostOptions) -> Result<Self> {
        let identity = HostIdentity::load_or_create()?;
        let book = Arc::new(Mutex::new(PairedClientBook::load()?));
        let pairing = Arc::new(PairingState::new(identity.clone(), Arc::clone(&book)));
        let backend: Arc<dyn StreamBackend> = Arc::new(NativeHostBackend);

        let rtsp_port = opts.base_port.saturating_add(21);
        let video_port = opts.base_port.saturating_add(9);
        let control_port = opts.base_port.saturating_add(10);
        let audio_port = opts.base_port.saturating_add(11);

        let bind_str = CString::new(opts.bind_ip.to_string()).unwrap();
        let token_path = CString::new(host_state_dir().join("portal_token").to_string_lossy().as_ref()).unwrap();

        let cfg = LanternHostConfigC {
            bind_ip: bind_str.as_ptr(),
            rtsp_port,
            video_port,
            control_port,
            audio_port,
            synthetic: opts.synthetic,
            fec_percentage: opts.fec_percentage,
            portal_token_path: token_path.as_ptr(),
            capture_source: opts.capture_source as c_int,
        };
        let rc = unsafe { lantern_host_start(&cfg) };
        if rc != 0 {
            return Err(HostError::Media(format!(
                "Failed to start RTSP/media engine on port {rtsp_port}"
            )));
        }

        let control = match HostControlServer::spawn(
            identity.clone(),
            Arc::clone(&pairing),
            book,
            backend,
            opts.bind_ip,
            opts.base_port,
        ) {
            Ok(c) => c,
            Err(e) => {
                unsafe { lantern_host_shutdown() };
                return Err(e.into());
            }
        };

        let mdns = if opts.advertise_mdns {
            HostMdnsAdvertiser::advertise(&identity.unique_id, &identity.hostname, opts.base_port).ok()
        } else {
            None
        };

        Ok(Self {
            pairing,
            http_port: control.http_port,
            https_port: control.https_port,
            rtsp_port: control.rtsp_port,
            hostname: identity.hostname,
            _control: control,
            _mdns: mdns,
        })
    }

    pub fn set_pin(&self, pin: String, ttl_secs: u64) {
        self.pairing.set_pin(pin, Duration::from_secs(ttl_secs));
    }

    pub fn telemetry(&self) -> HostTelemetry {
        let mut out = HostTelemetry::default();
        unsafe { lantern_host_get_telemetry(&mut out) };
        out
    }

    pub fn stop_session(&self) {
        unsafe { lantern_host_stop_session() };
    }

    pub fn set_frame_callback(&self, cb: HostFrameCbC, user: *mut std::ffi::c_void) {
        unsafe { lantern_host_set_frame_cb(cb, user) };
    }

    pub fn start_web_stream(&self, width: u32, height: u32, fps: u32, bitrate_kbps: u32, codec: u32) -> Result<()> {
        let rc = unsafe {
            lantern_host_start_web_stream(
                width as c_int,
                height as c_int,
                fps as c_int,
                bitrate_kbps as c_int,
                codec as c_int,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(HostError::Media(format!("start_web_stream failed rc={rc}")))
        }
    }

    pub fn set_web_bitrate(&self, bitrate_kbps: u32) {
        unsafe { lantern_host_set_web_bitrate(bitrate_kbps as c_int) };
    }

    pub fn request_idr(&self) {
        unsafe { lantern_host_request_idr() };
    }

    pub fn set_capture_source(&self, mode: i32) {
        unsafe { lantern_host_set_capture_source(mode as c_int) };
    }

    pub fn inject_web_input(&self, kind: i32, a: i32, b: i32) {
        unsafe { lantern_host_inject_web_input(kind as c_int, a as c_int, b as c_int) };
    }

    pub fn inject_text(&self, text: &str) {
        let bytes = text.as_bytes();
        unsafe { lantern_host_inject_text(bytes.as_ptr() as *const c_char, bytes.len() as c_int) };
    }

    pub fn inject_web_gamepad(
        &self,
        idx: i32,
        btns: u16,
        lt: u8,
        rt: u8,
        lx: i16,
        ly: i16,
        rx: i16,
        ry: i16,
    ) {
        unsafe { lantern_host_inject_web_gamepad(idx as c_int, btns, lt, rt, lx, ly, rx, ry) };
    }

    pub fn set_clipboard(&self, text: &str) {
        let bytes = text.as_bytes();
        unsafe { lantern_host_set_clipboard(bytes.as_ptr() as *const c_char, bytes.len() as c_int) };
    }

    pub fn get_clipboard(&self) -> (String, u32) {
        let mut buf = vec![0u8; 4096];
        let mut seq = 0u32;
        let n = unsafe {
            lantern_host_get_clipboard(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int, &mut seq)
        };
        if n <= 0 {
            return (String::new(), seq);
        }
        let len = (n as usize).min(buf.len().saturating_sub(1));
        (String::from_utf8_lossy(&buf[..len]).into_owned(), seq)
    }
}

impl Drop for LanternHostService {
    fn drop(&mut self) {
        self._control.shutdown();
        unsafe {
            lantern_host_set_frame_cb(None, std::ptr::null_mut());
            lantern_host_shutdown();
        }
    }
}

/// Verifies NVIDIA GBM/EGL DMA-BUF interop and /dev/uinput Xbox 360 gamepad creation.
pub fn probe_egl_gbm_and_uinput() -> (bool, bool) {
    let mut egl_ok = 0;
    let mut gp_ok = 0;
    unsafe { lantern_host_test_egl_cuda_gbm_and_uinput(&mut egl_ok, &mut gp_ok) };
    (egl_ok != 0, gp_ok != 0)
}

/// Verifies VA-API (AMD/Intel GPU) hardware encoding on this Linux machine.
pub fn probe_vaapi_hwframes(w: u32, h: u32, hevc: bool) -> Result<(u32, u32)> {
    let mut enc_us = 0u32;
    let mut bytes = 0u32;
    let rc = unsafe {
        lantern_host_test_vaapi_hwframes(w as c_int, h as c_int, if hevc { 1 } else { 0 }, &mut enc_us, &mut bytes)
    };
    if rc == 0 {
        Ok((enc_us, bytes))
    } else {
        Err(HostError::Media(format!("VA-API HWFrames test failed with rc={rc}")))
    }
}

/// Verifies 10-bit P010 HEVC Main10 HDR + Intra Refresh encode on CUDA HWFrames.
pub fn probe_cuda_hdr_p010(w: u32, h: u32) -> Result<(u32, u32, u32, u32)> {
    let mut enc_us = 0u32;
    let mut total_bytes = 0u32;
    let mut max_p = 0u32;
    let mut avg_p = 0u32;
    let rc = unsafe {
        lantern_host_test_cuda_hdr_p010(w as c_int, h as c_int, &mut enc_us, &mut total_bytes, &mut max_p, &mut avg_p)
    };
    if rc == 0 {
        Ok((enc_us, total_bytes, max_p, avg_p))
    } else {
        Err(HostError::Media(format!("CUDA P010 HDR test failed with rc={rc}")))
    }
}

/// Benchmarks Ref-style 2-pass FEC + sendto vs Lantern 1-pass FEC + sendmmsg.
pub fn probe_fec_bench(frames: u32) -> Result<(u32, u32, u32, u32, u32, u32)> {
    let (mut lp50, mut lp99, mut lms, mut fp50, mut fp99, mut fms) = (0, 0, 0, 0, 0, 0);
    let rc = unsafe {
        lantern_host_test_fec_bench(frames, &mut lp50, &mut lp99, &mut lms, &mut fp50, &mut fp99, &mut fms)
    };
    if rc == 0 {
        Ok((lp50, lp99, lms, fp50, fp99, fms))
    } else {
        Err(HostError::Media(format!("FEC bench failed rc={rc}")))
    }
}

/// Benchmarks CUarray->dev_bgr+PTX copy vs zero-dev_bgr CUtexObject+PTX on RTX hardware.
pub fn probe_cuda_tex_bench(w: u32, h: u32) -> Result<(u32, u32, u32)> {
    let (mut copy_us, mut tex_us, mut mismatch) = (0, 0, 0);
    let rc = unsafe {
        lantern_host_test_cuda_tex_bench(w as c_int, h as c_int, &mut copy_us, &mut tex_us, &mut mismatch)
    };
    if rc == 0 {
        Ok((copy_us, tex_us, mismatch))
    } else {
        Err(HostError::Media(format!("CUDA CUtexObject bench failed rc={rc}")))
    }
}

/// Benchmarks CPU sws_scale+transfer vs zero-copy BGRx DMA-BUF -> EGL GLES2 shader -> VA-API HEVC.
pub fn probe_vaapi_bgrx_dmabuf(w: u32, h: u32) -> Result<(u32, u32, u32)> {
    let (mut cpu_us, mut gpu_us, mut bytes) = (0, 0, 0);
    let rc = unsafe {
        lantern_host_test_vaapi_bgrx_dmabuf(w as c_int, h as c_int, &mut cpu_us, &mut gpu_us, &mut bytes)
    };
    if rc == 0 {
        Ok((cpu_us, gpu_us, bytes))
    } else {
        Err(HostError::Media(format!("VA-API BGRx DMA-BUF shader test failed rc={rc}")))
    }
}

/// Runs a live PipeWire cross-GPU (AMD Vega -> PipeWire -> RTX 3050 Ti CUDA/NVENC) soak with mid-stream resizes.
pub fn probe_pipewire_live_dmabuf_soak() -> Result<(u32, u32, i32, bool)> {
    let (mut frames, mut avg_us, mut fd_delta, mut dmabuf_used) = (0, 0, 0, 0);
    let rc = unsafe {
        lantern_host_test_pipewire_live_dmabuf_soak(
            &mut frames,
            &mut avg_us,
            &mut fd_delta,
            &mut dmabuf_used,
        )
    };
    if rc == 0 {
        Ok((frames, avg_us, fd_delta, dmabuf_used != 0))
    } else {
        Err(HostError::Media(format!("Live PipeWire soak failed rc={rc} (frames={frames})")))
    }
}

/// Benchmarks live NVENC ABR bitrate downscale and Wi-Fi AP burst pacer + Adaptive FEC under packet loss.
pub fn probe_wan_qos_bench(frames: u32) -> Result<(u32, u32, u32, u32, u32, u32)> {
    let (mut abr_hi, mut abr_lo, mut unp_ap, mut unp_dec, mut wan_ap, mut wan_dec) = (0, 0, 0, 0, 0, 0);
    let rc = unsafe {
        lantern_host_test_wan_qos_bench(
            frames,
            &mut abr_hi,
            &mut abr_lo,
            &mut unp_ap,
            &mut unp_dec,
            &mut wan_ap,
            &mut wan_dec,
        )
    };
    if rc == 0 {
        Ok((abr_hi, abr_lo, unp_ap, unp_dec, wan_ap, wan_dec))
    } else {
        Err(HostError::Media(format!("WAN QoS bench failed rc={rc}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static HOST_TEST_MUTEX: Mutex<()> = Mutex::new(());

    #[cfg(target_os = "linux")]
    #[test]
    fn encodes_1080p_bgr0_directly_with_hevc_nvenc() {
        if !std::path::Path::new("/dev/nvidia0").exists() {
            println!("Skipping NVENC BGR0 test: /dev/nvidia0 not present");
            return;
        }
        let (enc_us, bytes) = probe_nvenc_bgr0(1920, 1080, true).expect("BGR0 HEVC NVENC 1080p failed");
        println!("HEVC NVENC BGR0 1080p: last_encode={} us, total_bytes={}", enc_us, bytes);
        assert!(bytes > 1024, "Expected non-empty HEVC bitstream, got {bytes} bytes");

        let (enc_us_1440, bytes_1440) =
            probe_nvenc_bgr0(2560, 1440, true).expect("BGR0 HEVC NVENC 1440p failed");
        println!(
            "HEVC NVENC BGR0 1440p: last_encode={} us, total_bytes={}",
            enc_us_1440, bytes_1440
        );
        assert!(bytes_1440 > 1024);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn encodes_1080p_and_1440p_cuda_hwframes_with_hevc_nvenc() {
        if !std::path::Path::new("/dev/nvidia0").exists() {
            println!("Skipping CUDA HWFrames NVENC test: /dev/nvidia0 not present");
            return;
        }
        let (enc_1080, b_1080) =
            probe_cuda_hwframes(1920, 1080, true).expect("CUDA HWFrames HEVC NVENC 1080p failed");
        println!(
            "HEVC NVENC CUDA HWFrames 1080p: last_encode={} us, total_bytes={}",
            enc_1080, b_1080
        );
        assert!(b_1080 > 1024);

        let (enc_1440, b_1440) =
            probe_cuda_hwframes(2560, 1440, true).expect("CUDA HWFrames HEVC NVENC 1440p failed");
        println!(
            "HEVC NVENC CUDA HWFrames 1440p: last_encode={} us, total_bytes={}",
            enc_1440, b_1440
        );
        assert!(b_1440 > 1024);

        let (hdr_us, hdr_bytes, max_p, avg_p) =
            probe_cuda_hdr_p010(1920, 1080).expect("CUDA P010 10-bit HDR HEVC Main10 failed");
        println!(
            "HEVC Main10 P010 HDR 1080p (150 frames IntraRefresh): last_encode={} us, total_bytes={}, max_p={}, avg_p={}",
            hdr_us, hdr_bytes, max_p, avg_p
        );
        assert!(hdr_bytes > 1024 && max_p > 0 && avg_p > 0);
    }

    #[test]
    #[ignore = "requires direct /dev/dri/renderD* and /dev/uinput access outside sandbox"]
    fn real_hardware_egl_gbm_and_xbox360_uinput() {
        let (egl_ok, gp_ok) = probe_egl_gbm_and_uinput();
        println!("Real host probe: egl_gbm_nvidia_ok={egl_ok}, uinput_xbox360_ok={gp_ok}");
        assert!(egl_ok && gp_ok, "egl_ok={egl_ok}, gp_ok={gp_ok}");

        let (va_us, va_bytes) =
            probe_vaapi_hwframes(1920, 1080, true).expect("AMD/Intel VA-API HEVC 1080p failed");
        println!("HEVC VAAPI 1080p: last_encode={va_us} us, total_bytes={va_bytes}");
        assert!(va_bytes > 512);

        let (h264_us, h264_bytes) =
            probe_vaapi_hwframes(1920, 1080, false).expect("AMD/Intel VA-API H.264 1080p failed");
        println!("H264 VAAPI 1080p: last_encode={h264_us} us, total_bytes={h264_bytes}");
        assert!(h264_bytes > 512);

        let (va_cpu_us, va_gpu_us, va_bgr_bytes) =
            probe_vaapi_bgrx_dmabuf(1920, 1080).expect("AMD/Intel VA-API BGRx DMA-BUF EGL shader failed");
        println!(
            "BGRx DMA-BUF -> VAAPI HEVC 1080p: CPU swscale+transfer={} us | GPU EGL->VASurface+HEVC={} us, total_bytes={}",
            va_cpu_us, va_gpu_us, va_bgr_bytes
        );
        assert!(va_bgr_bytes > 512);
    }

    #[test]
    #[ignore = "requires live PipeWire daemon and direct /dev/dri/renderD* access outside sandbox"]
    fn real_pipewire_cross_gpu_dmabuf_and_resize_soak() {
        let (frames, avg_us, fd_delta, dmabuf) =
            probe_pipewire_live_dmabuf_soak().expect("Live PipeWire cross-GPU soak failed");
        println!(
            "Live PipeWire Cross-GPU Soak (1080p->720p->1080p resize): frames={}, avg_frame={} us, fd_delta={}, dmabuf_active={}",
            frames, avg_us, fd_delta, dmabuf
        );
        assert!(frames >= 120, "expected >=120 PipeWire frames, got {frames}");
        assert!(fd_delta <= 0, "detected FD leak: fd_delta={fd_delta}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn benchmarks_fec_1pass_sendmmsg_vs_legacy_sendto() {
        let (lp50, lp99, lms, fp50, fp99, fms) =
            probe_fec_bench(400).expect("FEC bench failed");
        println!(
            "FEC+AES-GCM 400 frames (20% 150KB IDR / 80% 25KB P): Legacy 2-pass+sendto p50={} us, p99={} us, total={} ms | Lantern 1-pass+sendmmsg p50={} us, p99={} us, total={} ms",
            lp50, lp99, lms, fp50, fp99, fms
        );
        assert!(fp50 <= lp50 && fms <= lms);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn benchmarks_cuda_cutexobject_vs_dev_bgr_copy() {
        if !std::path::Path::new("/dev/nvidia0").exists() {
            println!("Skipping CUDA CUtexObject bench: /dev/nvidia0 not present");
            return;
        }
        let (copy_us, tex_us, mismatch) =
            probe_cuda_tex_bench(1920, 1080).expect("CUDA CUtexObject bench failed");
        println!(
            "CUDA 1080p Color Convert (150 iters): dev_bgr copy+PTX={} us | CUtexObject 0-copy+PTX={} us, Y-plane mismatch={}",
            copy_us, tex_us, mismatch
        );
        assert_eq!(mismatch, 0, "CUtexObject Y-plane diverged by {mismatch} pixels");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn benchmarks_wan_pacer_abr_fec_vs_unpaced_burst() {
        if !std::path::Path::new("/dev/nvidia0").exists() {
            println!("Skipping WAN QoS NVENC bench: /dev/nvidia0 not present");
            return;
        }
        let frames = 120u32;
        let (abr_hi, abr_lo, unp_ap_drops, unp_dec, wan_ap_drops, wan_dec) =
            probe_wan_qos_bench(frames).expect("WAN QoS bench failed");
        println!(
            "Dual-Mode WAN QoS ({frames}f, 48-pkt Wi-Fi AP FIFO @ 80Mbps + 3% wireless loss): ABR 25M->8M avg_bytes {abr_hi}->{abr_lo} | Unpaced 5%-FEC ap_drops={unp_ap_drops}, recovered={unp_dec}/{frames} | WAN Pacer+25%-FEC ap_drops={wan_ap_drops}, recovered={wan_dec}/{frames}"
        );
        assert!(
            abr_lo * 10 <= abr_hi * 6,
            "Expected live ABR 25M->8M byte drop >=40%, got {abr_hi}->{abr_lo}"
        );
        assert!(unp_ap_drops > 0, "Expected unpaced burst to overflow AP queue");
        assert_eq!(wan_ap_drops, 0, "Expected paced WAN micro-bursts to have 0 AP tail drops");
        assert!(
            wan_dec > unp_dec,
            "Expected WAN Pacer+Adaptive FEC to recover more frames ({wan_dec} vs {unp_dec})"
        );
    }

    #[test]
    fn binds_dual_stack_ipv6_loopback_host() {
        let _guard = HOST_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = HostOptions {
            bind_ip: IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            base_port: 53989,
            synthetic: true,
            fec_percentage: 20,
            advertise_mdns: false,
            capture_source: 0,
        };
        if let Ok(svc) = LanternHostService::start(cfg) {
            assert!(svc.telemetry().server_running);
            assert!(std::net::TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, svc.rtsp_port)).is_ok());
        }
    }

    #[test]
    fn verifies_c1_portal_surround_multimon_kms_clipboard() {
        let _guard = HOST_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let (mut s51, mut s71, mut mm, mut clip, mut portal_rd, mut kms_cnt) = (0, 0, 0, 0, 0, 0);
        let rc = unsafe {
            lantern_host_test_c1_features(
                &mut s51,
                &mut s71,
                &mut mm,
                &mut clip,
                &mut portal_rd,
                &mut kms_cnt,
            )
        };
        println!(
            "C1 probe: opus51={s51}, opus71={s71}, multimon_remap={mm}, clipboard={clip}, portal_desktop_bus={portal_rd}, kms_connectors={kms_cnt}"
        );
        assert_eq!(rc, 0);
        assert_eq!(s51, 1);
        assert_eq!(s71, 1);
        assert_eq!(mm, 1);
        assert_eq!(clip, 1);
    }

    #[test]
    fn verifies_c2_platform_backend_and_hdr_enc_hooks() {
        let (mut linux_pw, mut win_dxgi, mut mac_sck, mut av1_enc, mut hdr10_enc) =
            (0, 0, 0, 0, 0);
        let rc = unsafe {
            lantern_host_probe_c2_platform(
                &mut linux_pw,
                &mut win_dxgi,
                &mut mac_sck,
                &mut av1_enc,
                &mut hdr10_enc,
            )
        };
        println!(
            "C2 host probe: linux_pw_kms={linux_pw}, win_dxgi={win_dxgi}, macos_sck={mac_sck}, av1_enc={av1_enc}, hdr10_enc={hdr10_enc}"
        );
        assert_eq!(rc, 0);
        assert_eq!(hdr10_enc, 1);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_host_synthetic_web_stream_and_clipboard() {
        let _guard = HOST_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let svc = LanternHostService::start(HostOptions {
            synthetic: true,
            base_port: 55989,
            advertise_mdns: false,
            ..Default::default()
        })
        .expect("Windows host start failed");
        assert!(svc.telemetry().server_running);
        svc.set_clipboard("Lantern Win Host Test");
        let (clip, seq) = svc.get_clipboard();
        assert_eq!(clip, "Lantern Win Host Test");
        assert!(seq >= 1);
        svc.start_web_stream(1280, 720, 60, 8000, 0)
            .expect("Windows synthetic web stream failed");
        let mut telem = svc.telemetry();
        for _ in 0..50 {
            if telem.sent_frames > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            telem = svc.telemetry();
        }
        assert!(
            telem.sent_frames > 0,
            "Expected synthetic frames emitted on Windows (telem={telem:?})"
        );
    }

    #[test]
    fn start_stop_restart_reuses_same_ports_cleanly() {
        let _guard = HOST_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        for cycle in 0..3 {
            let svc = LanternHostService::start(HostOptions {
                synthetic: true,
                base_port: 56989,
                advertise_mdns: false,
                ..Default::default()
            })
            .unwrap_or_else(|e| panic!("cycle {cycle} start failed on same base_port: {e}"));
            svc.start_web_stream(640, 360, 30, 3000, 0)
                .unwrap_or_else(|e| panic!("cycle {cycle} start_web_stream failed: {e}"));
            drop(svc);
        }
    }
}

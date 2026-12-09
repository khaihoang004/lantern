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
    fn lantern_mem_decoder_create(codec_id: c_int) -> *mut std::ffi::c_void;
    fn lantern_mem_decoder_decode(
        dec: *mut std::ffi::c_void,
        data: *const u8,
        len: c_int,
        out_rgba: *mut *mut u8,
        out_w: *mut c_int,
        out_h: *mut c_int,
    ) -> c_int;
    fn lantern_mem_decoder_destroy(dec: *mut std::ffi::c_void);
    fn lantern_opus_sink_create(sample_rate: c_int, channels: c_int) -> *mut std::ffi::c_void;
    fn lantern_opus_sink_push(sink: *mut std::ffi::c_void, data: *const u8, len: c_int);
    fn lantern_opus_sink_destroy(sink: *mut std::ffi::c_void);

    fn lantern_voice_dsp_init(dsp: *mut VoiceDspState);
    fn lantern_voice_dsp_process(
        dsp: *mut VoiceDspState,
        pcm: *mut i16,
        samples: c_int,
        noise_suppress: c_int,
        agc: c_int,
        vad_gate: c_int,
        out_level: *mut c_int,
    ) -> c_int;
    fn lantern_mic_list_devices(out_buf: *mut c_char, buf_len: c_int) -> c_int;
    fn lantern_cam_list_devices(out_buf: *mut c_char, buf_len: c_int) -> c_int;

    fn lantern_mic_create(
        device_name: *const c_char,
        noise_suppress: c_int,
        agc: c_int,
        vad_gate: c_int,
        opus_cb: Option<extern "C" fn(*const u8, c_int, u64, c_int, *mut std::ffi::c_void)>,
        pcm_cb: Option<extern "C" fn(*const i16, c_int, u64, c_int, *mut std::ffi::c_void)>,
        user_data: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn lantern_mic_set_dsp(
        ctx: *mut std::ffi::c_void,
        noise_suppress: c_int,
        agc: c_int,
        vad_gate: c_int,
    );
    fn lantern_mic_set_muted(ctx: *mut std::ffi::c_void, muted: c_int);
    fn lantern_mic_get_level(ctx: *mut std::ffi::c_void) -> c_int;
    fn lantern_mic_is_speaking(ctx: *mut std::ffi::c_void) -> c_int;
    fn lantern_mic_destroy(ctx: *mut std::ffi::c_void);

    fn lantern_voice_mixer_create(
        pcm_tap_cb: Option<
            extern "C" fn(c_int, *const i16, c_int, u64, c_int, *mut std::ffi::c_void),
        >,
        user_data: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn lantern_voice_mixer_push(
        mixer: *mut std::ffi::c_void,
        slot: c_int,
        opus_data: *const u8,
        len: c_int,
        ts_us: u64,
    ) -> c_int;
    fn lantern_voice_mixer_set_slot_audio(
        mixer: *mut std::ffi::c_void,
        slot: c_int,
        gain: f32,
        muted: c_int,
    );
    fn lantern_voice_mixer_get_slot_level(mixer: *mut std::ffi::c_void, slot: c_int) -> c_int;
    fn lantern_voice_mixer_set_master_mute(mixer: *mut std::ffi::c_void, muted: c_int);
    fn lantern_voice_mixer_clear_slot(mixer: *mut std::ffi::c_void, slot: c_int);
    fn lantern_voice_mixer_destroy(mixer: *mut std::ffi::c_void);

    fn lantern_cam_create(
        device_id: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
        bitrate_kbps: c_int,
        h264_cb: Option<extern "C" fn(*const u8, c_int, c_int, u64, *mut std::ffi::c_void)>,
        rgba_cb: Option<extern "C" fn(*const u8, c_int, c_int, u64, *mut std::ffi::c_void)>,
        user_data: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn lantern_cam_request_idr(ctx: *mut std::ffi::c_void);
    fn lantern_cam_destroy(ctx: *mut std::ffi::c_void);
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

/// Thread-safe in-process H.264 / HEVC -> RGBA8888 decoder for native `egui` desktop rendering.
pub struct MemVideoDecoder {
    raw: *mut std::ffi::c_void,
    codec_id: i32,
}

unsafe impl Send for MemVideoDecoder {}

impl MemVideoDecoder {
    pub fn new(codec_id: i32) -> Option<Self> {
        let raw = unsafe { lantern_mem_decoder_create(codec_id) };
        if raw.is_null() {
            None
        } else {
            Some(Self { raw, codec_id })
        }
    }

    pub fn codec_id(&self) -> i32 {
        self.codec_id
    }

    /// Decode an Annex-B compressed packet; returns `Some((width, height, rgba_bytes))` when a frame is ready.
    pub fn decode_rgba(&mut self, data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
        if self.raw.is_null() || data.is_empty() {
            return None;
        }
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut w: c_int = 0;
        let mut h: c_int = 0;
        let rc = unsafe {
            lantern_mem_decoder_decode(
                self.raw,
                data.as_ptr(),
                data.len() as c_int,
                &mut ptr,
                &mut w,
                &mut h,
            )
        };
        if rc == 1 && !ptr.is_null() && w > 0 && h > 0 {
            let len = (w as usize) * (h as usize) * 4;
            let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
            Some((w as u32, h as u32, slice.to_vec()))
        } else {
            None
        }
    }
}

impl Drop for MemVideoDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { lantern_mem_decoder_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// Thread-safe in-process Opus audio decoder & SDL2 audio output sink.
pub struct OpusAudioPlayer {
    raw: *mut std::ffi::c_void,
}

unsafe impl Send for OpusAudioPlayer {}

impl OpusAudioPlayer {
    pub fn new(sample_rate: i32, channels: i32) -> Option<Self> {
        let raw = unsafe { lantern_opus_sink_create(sample_rate, channels) };
        if raw.is_null() {
            None
        } else {
            Some(Self { raw })
        }
    }

    pub fn push_packet(&mut self, data: &[u8]) {
        if !self.raw.is_null() && !data.is_empty() {
            unsafe { lantern_opus_sink_push(self.raw, data.as_ptr(), data.len() as c_int) };
        }
    }
}

impl Drop for OpusAudioPlayer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { lantern_opus_sink_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VoiceDspState {
    pub hp_x: f32,
    pub hp_y: f32,
    pub noise_floor: f32,
    pub gate_gain: f32,
    pub agc_gain: f32,
    pub initialized: c_int,
}

impl VoiceDspState {
    pub fn new() -> Self {
        let mut s = Self::default();
        unsafe { lantern_voice_dsp_init(&mut s) };
        s
    }

    pub fn process(
        &mut self,
        pcm: &mut [i16],
        noise_suppress: bool,
        agc: bool,
        vad_gate: bool,
    ) -> (bool, i32) {
        let mut level: c_int = 0;
        let spk = unsafe {
            lantern_voice_dsp_process(
                self,
                pcm.as_mut_ptr(),
                pcm.len() as c_int,
                if noise_suppress { 1 } else { 0 },
                if agc { 1 } else { 0 },
                if vad_gate { 1 } else { 0 },
                &mut level,
            )
        };
        (spk != 0, level as i32)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CamDeviceInfo {
    pub id: String,
    pub label: String,
}

pub fn list_mic_devices() -> Vec<String> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { lantern_mic_list_devices(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int) };
    if n <= 0 {
        return Vec::new();
    }
    let s = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }.to_string_lossy();
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn list_cam_devices() -> Vec<CamDeviceInfo> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { lantern_cam_list_devices(buf.as_mut_ptr() as *mut c_char, buf.len() as c_int) };
    if n <= 0 {
        return Vec::new();
    }
    let s = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) }.to_string_lossy();
    s.lines()
        .filter_map(|l| {
            let (id, label) = l.split_once('\t')?;
            let id = id.trim();
            let label = label.trim();
            if id.is_empty() {
                None
            } else {
                Some(CamDeviceInfo {
                    id: id.to_string(),
                    label: label.to_string(),
                })
            }
        })
        .collect()
}

struct MicCallbacks {
    on_opus: Box<dyn Fn(&[u8], u64, bool) + Send + Sync>,
    on_pcm: Option<Box<dyn Fn(&[i16], u64, bool) + Send + Sync>>,
}

extern "C" fn mic_opus_trampoline(
    data: *const u8,
    len: c_int,
    ts_us: u64,
    speaking: c_int,
    ud: *mut std::ffi::c_void,
) {
    if ud.is_null() || data.is_null() || len <= 0 {
        return;
    }
    let cb = unsafe { &*(ud as *const MicCallbacks) };
    let slice = unsafe { std::slice::from_raw_parts(data, len as usize) };
    (cb.on_opus)(slice, ts_us, speaking != 0);
}

extern "C" fn mic_pcm_trampoline(
    pcm: *const i16,
    samples: c_int,
    ts_us: u64,
    speaking: c_int,
    ud: *mut std::ffi::c_void,
) {
    if ud.is_null() || pcm.is_null() || samples <= 0 {
        return;
    }
    let cb = unsafe { &*(ud as *const MicCallbacks) };
    if let Some(ref f) = cb.on_pcm {
        let slice = unsafe { std::slice::from_raw_parts(pcm, samples as usize) };
        f(slice, ts_us, speaking != 0);
    }
}

/// Live microphone capture + optional Voice DSP + Opus VoIP encoder with pre-encode PCM tap.
pub struct MicCapture {
    raw: *mut std::ffi::c_void,
    cb_ptr: *mut MicCallbacks,
}

unsafe impl Send for MicCapture {}
unsafe impl Sync for MicCapture {}

impl MicCapture {
    pub fn start<F, P>(
        device_name: Option<&str>,
        noise_suppress: bool,
        agc: bool,
        vad_gate: bool,
        on_opus: F,
        on_pcm: Option<P>,
    ) -> Option<Self>
    where
        F: Fn(&[u8], u64, bool) + Send + Sync + 'static,
        P: Fn(&[i16], u64, bool) + Send + Sync + 'static,
    {
        let c_dev = device_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| CString::new(s).ok());
        let cb_box = Box::new(MicCallbacks {
            on_opus: Box::new(on_opus),
            on_pcm: on_pcm.map(|f| Box::new(f) as Box<dyn Fn(&[i16], u64, bool) + Send + Sync>),
        });
        let cb_ptr = Box::into_raw(cb_box);
        let raw = unsafe {
            lantern_mic_create(
                c_dev.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null()),
                if noise_suppress { 1 } else { 0 },
                if agc { 1 } else { 0 },
                if vad_gate { 1 } else { 0 },
                Some(mic_opus_trampoline),
                Some(mic_pcm_trampoline),
                cb_ptr as *mut std::ffi::c_void,
            )
        };
        if raw.is_null() {
            unsafe { drop(Box::from_raw(cb_ptr)) };
            None
        } else {
            Some(Self { raw, cb_ptr })
        }
    }

    pub fn set_dsp(&self, noise_suppress: bool, agc: bool, vad_gate: bool) {
        if !self.raw.is_null() {
            unsafe {
                lantern_mic_set_dsp(
                    self.raw,
                    if noise_suppress { 1 } else { 0 },
                    if agc { 1 } else { 0 },
                    if vad_gate { 1 } else { 0 },
                );
            }
        }
    }

    pub fn set_muted(&self, muted: bool) {
        if !self.raw.is_null() {
            unsafe { lantern_mic_set_muted(self.raw, if muted { 1 } else { 0 }) };
        }
    }

    pub fn level(&self) -> i32 {
        if self.raw.is_null() {
            0
        } else {
            unsafe { lantern_mic_get_level(self.raw) as i32 }
        }
    }

    pub fn is_speaking(&self) -> bool {
        !self.raw.is_null() && unsafe { lantern_mic_is_speaking(self.raw) != 0 }
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { lantern_mic_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.cb_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.cb_ptr)) };
            self.cb_ptr = std::ptr::null_mut();
        }
    }
}

struct MixerCallbacks {
    on_peer_pcm: Option<Box<dyn Fn(i32, &[i16], u64, bool) + Send + Sync>>,
}

extern "C" fn mixer_pcm_trampoline(
    slot: c_int,
    pcm: *const i16,
    samples: c_int,
    ts_us: u64,
    speaking: c_int,
    ud: *mut std::ffi::c_void,
) {
    if ud.is_null() || pcm.is_null() || samples <= 0 {
        return;
    }
    let cb = unsafe { &*(ud as *const MixerCallbacks) };
    if let Some(ref f) = cb.on_peer_pcm {
        let slice = unsafe { std::slice::from_raw_parts(pcm, samples as usize) };
        f(slot as i32, slice, ts_us, speaking != 0);
    }
}

/// Multi-peer Opus decoder + mixer + speaker PCM tap for future transcription.
pub struct VoiceMixer {
    raw: *mut std::ffi::c_void,
    cb_ptr: *mut MixerCallbacks,
}

unsafe impl Send for VoiceMixer {}
unsafe impl Sync for VoiceMixer {}

impl VoiceMixer {
    pub fn new<P>(on_peer_pcm: Option<P>) -> Option<Self>
    where
        P: Fn(i32, &[i16], u64, bool) + Send + Sync + 'static,
    {
        let cb_box = Box::new(MixerCallbacks {
            on_peer_pcm: on_peer_pcm
                .map(|f| Box::new(f) as Box<dyn Fn(i32, &[i16], u64, bool) + Send + Sync>),
        });
        let cb_ptr = Box::into_raw(cb_box);
        let raw = unsafe {
            lantern_voice_mixer_create(
                Some(mixer_pcm_trampoline),
                cb_ptr as *mut std::ffi::c_void,
            )
        };
        if raw.is_null() {
            unsafe { drop(Box::from_raw(cb_ptr)) };
            None
        } else {
            Some(Self { raw, cb_ptr })
        }
    }

    pub fn push_opus(&self, slot: i32, opus: &[u8], ts_us: u64) -> i32 {
        if self.raw.is_null() || opus.is_empty() {
            return -1;
        }
        unsafe { lantern_voice_mixer_push(self.raw, slot as c_int, opus.as_ptr(), opus.len() as c_int, ts_us) as i32 }
    }

    pub fn set_slot_audio(&self, slot: i32, gain: f32, muted: bool) {
        if !self.raw.is_null() {
            unsafe {
                lantern_voice_mixer_set_slot_audio(
                    self.raw,
                    slot as c_int,
                    gain,
                    if muted { 1 } else { 0 },
                );
            }
        }
    }

    pub fn slot_level(&self, slot: i32) -> i32 {
        if self.raw.is_null() {
            0
        } else {
            unsafe { lantern_voice_mixer_get_slot_level(self.raw, slot as c_int) as i32 }
        }
    }

    pub fn set_master_mute(&self, muted: bool) {
        if !self.raw.is_null() {
            unsafe { lantern_voice_mixer_set_master_mute(self.raw, if muted { 1 } else { 0 }) };
        }
    }

    pub fn clear_slot(&self, slot: i32) {
        if !self.raw.is_null() {
            unsafe { lantern_voice_mixer_clear_slot(self.raw, slot as c_int) };
        }
    }
}

impl Drop for VoiceMixer {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { lantern_voice_mixer_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.cb_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.cb_ptr)) };
            self.cb_ptr = std::ptr::null_mut();
        }
    }
}

struct CamCallbacks {
    on_h264: Box<dyn Fn(&[u8], bool, u64) + Send + Sync>,
    on_rgba: Option<Box<dyn Fn(&[u8], u32, u32, u64) + Send + Sync>>,
}

extern "C" fn cam_h264_trampoline(
    data: *const u8,
    len: c_int,
    is_key: c_int,
    ts_us: u64,
    ud: *mut std::ffi::c_void,
) {
    if ud.is_null() || data.is_null() || len <= 0 {
        return;
    }
    let cb = unsafe { &*(ud as *const CamCallbacks) };
    let slice = unsafe { std::slice::from_raw_parts(data, len as usize) };
    (cb.on_h264)(slice, is_key != 0, ts_us);
}

extern "C" fn cam_rgba_trampoline(
    rgba: *const u8,
    w: c_int,
    h: c_int,
    ts_us: u64,
    ud: *mut std::ffi::c_void,
) {
    if ud.is_null() || rgba.is_null() || w <= 0 || h <= 0 {
        return;
    }
    let cb = unsafe { &*(ud as *const CamCallbacks) };
    if let Some(ref f) = cb.on_rgba {
        let slice = unsafe { std::slice::from_raw_parts(rgba, (w as usize) * (h as usize) * 4) };
        f(slice, w as u32, h as u32, ts_us);
    }
}

/// Webcam capture + H.264 encoder + local RGBA preview callback.
pub struct CamCapture {
    raw: *mut std::ffi::c_void,
    cb_ptr: *mut CamCallbacks,
}

unsafe impl Send for CamCapture {}
unsafe impl Sync for CamCapture {}

impl CamCapture {
    pub fn start<F, R>(
        device_id: &str,
        width: i32,
        height: i32,
        fps: i32,
        bitrate_kbps: i32,
        on_h264: F,
        on_rgba: Option<R>,
    ) -> Option<Self>
    where
        F: Fn(&[u8], bool, u64) + Send + Sync + 'static,
        R: Fn(&[u8], u32, u32, u64) + Send + Sync + 'static,
    {
        let c_dev = CString::new(device_id.trim()).ok()?;
        let cb_box = Box::new(CamCallbacks {
            on_h264: Box::new(on_h264),
            on_rgba: on_rgba.map(|f| Box::new(f) as Box<dyn Fn(&[u8], u32, u32, u64) + Send + Sync>),
        });
        let cb_ptr = Box::into_raw(cb_box);
        let raw = unsafe {
            lantern_cam_create(
                c_dev.as_ptr(),
                width as c_int,
                height as c_int,
                fps as c_int,
                bitrate_kbps as c_int,
                Some(cam_h264_trampoline),
                Some(cam_rgba_trampoline),
                cb_ptr as *mut std::ffi::c_void,
            )
        };
        if raw.is_null() {
            unsafe { drop(Box::from_raw(cb_ptr)) };
            None
        } else {
            Some(Self { raw, cb_ptr })
        }
    }

    pub fn request_idr(&self) {
        if !self.raw.is_null() {
            unsafe { lantern_cam_request_idr(self.raw) };
        }
    }
}

impl Drop for CamCapture {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { lantern_cam_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
        if !self.cb_ptr.is_null() {
            unsafe { drop(Box::from_raw(self.cb_ptr)) };
            self.cb_ptr = std::ptr::null_mut();
        }
    }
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

    #[test]
    fn voice_dsp_attenuates_noise_and_passes_speech() {
        let mut dsp = VoiceDspState::new();
        // Low-level steady background hum (~100 amplitude) should be suppressed
        let mut suppressed_rms = 0.0f64;
        for _ in 0..8 {
            let mut noise: Vec<i16> = (0..960)
                .map(|i| (((i as f32 * 0.08).sin()) * 110.0) as i16)
                .collect();
            let (spk, _vu) = dsp.process(&mut noise, true, false, false);
            assert!(!spk);
            let sq: f64 = noise.iter().map(|&s| (s as f64) * (s as f64)).sum();
            suppressed_rms = (sq / 960.0).sqrt();
        }
        assert!(
            suppressed_rms < 25.0,
            "expected suppressed steady noise < 25 RMS, got {suppressed_rms}"
        );

        // Clear speech-band tone (~3500 amplitude @ 440 Hz) should detect speaking & pass cleanly
        let mut speech_rms = 0.0f64;
        let mut detected_speech = false;
        for _ in 0..6 {
            let mut speech: Vec<i16> = (0..960)
                .map(|i| (((i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48000.0).sin()) * 3500.0) as i16)
                .collect();
            let (spk, vu) = dsp.process(&mut speech, true, true, false);
            if spk && vu > 50 {
                detected_speech = true;
            }
            let sq: f64 = speech.iter().map(|&s| (s as f64) * (s as f64)).sum();
            speech_rms = (sq / 960.0).sqrt();
        }
        assert!(detected_speech);
        assert!(speech_rms > 1200.0, "expected speech RMS > 1200, got {speech_rms}");
    }

    #[test]
    fn voice_mixer_and_synthetic_camera_work() {
        use std::sync::{Arc, Mutex};
        let tapped = Arc::new(Mutex::new(0usize));
        let tapped_cb = Arc::clone(&tapped);
        let mixer = VoiceMixer::new(Some(move |slot: i32, pcm: &[i16], _ts: u64, _spk: bool| {
            assert_eq!(slot, 2);
            if !pcm.is_empty() {
                *tapped_cb.lock().unwrap() += pcm.len();
            }
        }))
        .expect("mixer create");
        mixer.set_slot_audio(2, 1.25, false);
        // Opus DTX/silence TOC packet (0xF8 = 20ms CELT/Hybrid/SILK valid TOC byte 0x08 1-byte)
        let _ = mixer.push_opus(2, &[0xF8, 0xFF, 0xFE], 1000);
        mixer.clear_slot(2);
        drop(mixer);

        let rgba_frames = Arc::new(Mutex::new(0usize));
        let h264_pkts = Arc::new(Mutex::new(0usize));
        let rgba_cb = Arc::clone(&rgba_frames);
        let h264_cb = Arc::clone(&h264_pkts);
        let cam = CamCapture::start(
            "synthetic",
            320,
            240,
            30,
            500,
            move |_pkt, _key, _ts| {
                *h264_cb.lock().unwrap() += 1;
            },
            Some(move |rgba: &[u8], w: u32, h: u32, _ts: u64| {
                assert_eq!(rgba.len(), (w * h * 4) as usize);
                *rgba_cb.lock().unwrap() += 1;
            }),
        )
        .expect("synthetic cam start");
        cam.request_idr();
        std::thread::sleep(std::time::Duration::from_millis(250));
        drop(cam);
        assert!(*rgba_frames.lock().unwrap() >= 2, "expected RGBA preview frames from synthetic cam");
    }
}

#ifndef LANTERN_HOST_MEDIA_H
#define LANTERN_HOST_MEDIA_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LanternHostConfig {
    const char* bind_ip;
    uint16_t rtsp_port;
    uint16_t video_port;
    uint16_t control_port;
    uint16_t audio_port;
    bool synthetic;
    int fec_percentage;
    const char* portal_token_path;
    int capture_source;
} LanternHostConfig;

typedef struct LanternHostSessionLaunch {
    uint32_t app_id;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint8_t ri_key[16];
    uint8_t ri_iv[16];
    uint8_t av_ping_payload[16];
    uint32_t control_connect_data;
} LanternHostSessionLaunch;

typedef struct LanternHostTelemetry {
    bool server_running;
    bool session_active;
    uint32_t encode_fps;
    uint32_t sent_frames;
    uint32_t width;
    uint32_t height;
    uint32_t bitrate_kbps;
    bool nvenc_active;
    bool pipewire_active;
    bool cuda_zerocopy;
    uint32_t last_encode_us;
    uint32_t last_pack_us;
} LanternHostTelemetry;

typedef void (*LanternHostFrameCb)(
    int kind, uint8_t flags, uint32_t meta, uint64_t ts_us, const uint8_t* data, uint32_t len, void* user
);

int lantern_host_start(const LanternHostConfig* cfg);
void lantern_host_set_pending_launch(const LanternHostSessionLaunch* launch);
void lantern_host_stop_session(void);
void lantern_host_shutdown(void);
void lantern_host_get_telemetry(LanternHostTelemetry* out);
int lantern_host_probe_codecs(void);
void lantern_host_set_frame_cb(LanternHostFrameCb cb, void* user);
int lantern_host_start_web_stream(int width, int height, int fps, int bitrate_kbps, int video_fmt);
void lantern_host_set_web_bitrate(int bitrate_kbps);
void lantern_host_request_idr(void);
void lantern_host_set_capture_source(int source_mode);
void lantern_host_set_clipboard(const char* utf8, int len);
int lantern_host_get_clipboard(char* out_buf, int out_cap, uint32_t* out_seq);
void lantern_host_inject_web_input(int kind, int a, int b);
void lantern_host_inject_text(const char* utf8, int len);
void lantern_host_inject_web_gamepad(
    int idx, uint16_t btns, uint8_t lt, uint8_t rt, int16_t lx, int16_t ly, int16_t rx, int16_t ry
);
int lantern_host_test_nvenc_bgr0(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes);
int lantern_host_test_cuda_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes);
int lantern_host_test_egl_cuda_gbm_and_uinput(int* out_egl_ok, int* out_gamepad_ok);
int lantern_host_test_vaapi_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes);
int lantern_host_test_cuda_hdr_p010(
    int w, int h, uint32_t* out_encode_us, uint32_t* out_total_bytes, uint32_t* out_max_p_bytes, uint32_t* out_avg_p_bytes
);
int lantern_host_test_fec_bench(
    uint32_t frames,
    uint32_t* out_legacy_p50_us,
    uint32_t* out_legacy_p99_us,
    uint32_t* out_legacy_total_ms,
    uint32_t* out_fast_p50_us,
    uint32_t* out_fast_p99_us,
    uint32_t* out_fast_total_ms
);

int lantern_host_test_vaapi_bgrx_dmabuf(
    int w, int h, uint32_t* out_cpu_us, uint32_t* out_gpu_us, uint32_t* out_bytes
);
int lantern_host_test_pipewire_live_dmabuf_soak(
    uint32_t* out_frames, uint32_t* out_avg_us, int* out_fd_delta, int* out_dmabuf_used
);
int lantern_host_test_wan_qos_bench(
    uint32_t frames,
    uint32_t* out_abr_high_bytes,
    uint32_t* out_abr_low_bytes,
    uint32_t* out_unpaced_ap_drops,
    uint32_t* out_unpaced_decoded,
    uint32_t* out_wan_ap_drops,
    uint32_t* out_wan_decoded
);
int lantern_host_test_c1_features(
    int* out_surround51_ok,
    int* out_surround71_ok,
    int* out_multimon_ok,
    int* out_clipboard_ok,
    int* out_portal_rd_avail,
    int* out_kms_connectors
);
int lantern_host_probe_c2_platform(
    int* out_linux_pw_kms,
    int* out_win_dxgi_ready,
    int* out_macos_sck_ready,
    int* out_av1_enc_avail,
    int* out_hdr10_enc_avail
);

#ifdef __cplusplus
}
#endif

#endif

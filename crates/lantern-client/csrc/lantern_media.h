#ifndef LANTERN_MEDIA_H
#define LANTERN_MEDIA_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum LanternCodec {
    LANTERN_CODEC_AUTO = 0,
    LANTERN_CODEC_H264 = 1,
    LANTERN_CODEC_HEVC = 2,
    LANTERN_CODEC_AV1  = 3,
} LanternCodec;

typedef struct LanternStreamParams {
    const char* address;
    const char* app_version;
    const char* gfe_version;
    const char* rtsp_session_url;
    int server_codec_mode_support;

    int width;
    int height;
    int fps;
    int bitrate_kbps;
    int packet_size;
    int codec;
    bool vsync;
    bool fullscreen;

    uint8_t ri_key[16];
    uint8_t ri_iv[16];
} LanternStreamParams;

typedef struct LanternTelemetrySnapshot {
    bool connected;
    bool hw_accel;
    bool zero_copy;
    uint32_t decode_fps;
    uint32_t render_fps;
    uint64_t dropped_frames;
    uint32_t rtt_ms;
    uint32_t rtt_var_ms;
    uint32_t last_decode_us;
    uint32_t host_latency_tenth_ms;
    uint32_t last_render_us;
    uint32_t frame_p50_us;
    uint32_t frame_p99_us;
    int last_error;
} LanternTelemetrySnapshot;

/**
 * Run a full blocking streaming session inside a native hardware-accelerated SDL2 window.
 * Returns 0 on graceful termination, or negative error code on failure.
 */
int lantern_client_run(const LanternStreamParams* params);

/**
 * Read a thread-safe snapshot of the active (or most recent) stream telemetry.
 */
void lantern_client_get_telemetry(LanternTelemetrySnapshot* out);

/**
 * Request graceful termination from another thread.
 */
void lantern_client_request_stop(void);

/**
 * Return query string additions required by Sunshine for /launch and /resume.
 */
const char* lantern_launch_query_params(void);

/**
 * Probe cross-platform decode paths (D3D11VA / VideoToolbox / AV1) and runtime
 * Vulkan + libplacebo HDR10/VRR availability with OpenGL BT.2020 PQ fallback.
 */
int lantern_client_probe_c2_backends(
    int* out_hw_d3d11_compiled,
    int* out_hw_vt_compiled,
    int* out_av1_dec_avail,
    int* out_vulkan_dlopen,
    int* out_placebo_dlopen,
    int* out_gl_hdr_fallback
);

typedef struct LanternMemDecoder LanternMemDecoder;
LanternMemDecoder* lantern_mem_decoder_create(int codec_id);
int lantern_mem_decoder_decode(
    LanternMemDecoder* dec,
    const uint8_t* data,
    int len,
    uint8_t** out_rgba,
    int* out_w,
    int* out_h
);
void lantern_mem_decoder_destroy(LanternMemDecoder* dec);

typedef struct LanternOpusSink LanternOpusSink;
LanternOpusSink* lantern_opus_sink_create(int sample_rate, int channels);
void lantern_opus_sink_push(LanternOpusSink* sink, const uint8_t* data, int len);
void lantern_opus_sink_destroy(LanternOpusSink* sink);

#ifdef __cplusplus
}
#endif

#endif

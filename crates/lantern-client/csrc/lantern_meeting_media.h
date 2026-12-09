#ifndef LANTERN_MEETING_MEDIA_H
#define LANTERN_MEETING_MEDIA_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct LanternVoiceDsp {
    float hp_x;
    float hp_y;
    float noise_floor;
    float gate_gain;
    float agc_gain;
    int initialized;
} LanternVoiceDsp;

void lantern_voice_dsp_init(LanternVoiceDsp* dsp);

/**
 * Process one 48 kHz mono S16 PCM frame in-place.
 * Returns 1 if speech is detected, 0 otherwise.
 * Outputs smoothed VU level in 0..1000 via out_level (optional).
 */
int lantern_voice_dsp_process(
    LanternVoiceDsp* dsp,
    int16_t* pcm,
    int samples,
    int noise_suppress,
    int agc,
    int vad_gate,
    int* out_level
);

/**
 * List available microphone capture devices (newline-separated UTF-8 names).
 * Returns count of devices written.
 */
int lantern_mic_list_devices(char* out_buf, int buf_len);

/**
 * List available camera capture devices (newline-separated "id\tlabel" lines).
 * Returns count of devices written.
 */
int lantern_cam_list_devices(char* out_buf, int buf_len);

typedef void (*LanternMicOpusCb)(
    const uint8_t* opus_data,
    int len,
    uint64_t ts_us,
    int speaking,
    void* user_data
);

typedef void (*LanternMicPcmCb)(
    const int16_t* pcm,
    int samples,
    uint64_t ts_us,
    int speaking,
    void* user_data
);

typedef struct LanternMicCapture LanternMicCapture;

LanternMicCapture* lantern_mic_create(
    const char* device_name,
    int noise_suppress,
    int agc,
    int vad_gate,
    LanternMicOpusCb opus_cb,
    LanternMicPcmCb pcm_cb,
    void* user_data
);
void lantern_mic_set_dsp(LanternMicCapture* ctx, int noise_suppress, int agc, int vad_gate);
void lantern_mic_set_muted(LanternMicCapture* ctx, int muted);
int lantern_mic_get_level(LanternMicCapture* ctx);
int lantern_mic_is_speaking(LanternMicCapture* ctx);
void lantern_mic_destroy(LanternMicCapture* ctx);

typedef void (*LanternPeerPcmCb)(
    int slot,
    const int16_t* pcm,
    int samples,
    uint64_t ts_us,
    int speaking,
    void* user_data
);

typedef struct LanternVoiceMixer LanternVoiceMixer;

LanternVoiceMixer* lantern_voice_mixer_create(LanternPeerPcmCb pcm_tap_cb, void* user_data);
int lantern_voice_mixer_push(
    LanternVoiceMixer* mixer,
    int slot,
    const uint8_t* opus_data,
    int len,
    uint64_t ts_us
);
void lantern_voice_mixer_set_slot_audio(LanternVoiceMixer* mixer, int slot, float gain, int muted);
int lantern_voice_mixer_get_slot_level(LanternVoiceMixer* mixer, int slot);
void lantern_voice_mixer_set_master_mute(LanternVoiceMixer* mixer, int muted);
void lantern_voice_mixer_clear_slot(LanternVoiceMixer* mixer, int slot);
void lantern_voice_mixer_destroy(LanternVoiceMixer* mixer);

typedef void (*LanternCamH264Cb)(
    const uint8_t* h264_annexb,
    int len,
    int is_key,
    uint64_t ts_us,
    void* user_data
);

typedef void (*LanternCamRgbaCb)(
    const uint8_t* rgba,
    int width,
    int height,
    uint64_t ts_us,
    void* user_data
);

typedef struct LanternCamCapture LanternCamCapture;

LanternCamCapture* lantern_cam_create(
    const char* device_id,
    int width,
    int height,
    int fps,
    int bitrate_kbps,
    LanternCamH264Cb h264_cb,
    LanternCamRgbaCb rgba_cb,
    void* user_data
);
void lantern_cam_request_idr(LanternCamCapture* ctx);
void lantern_cam_destroy(LanternCamCapture* ctx);

#ifdef __cplusplus
}
#endif

#endif

#define SDL_MAIN_HANDLED
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef COBJMACROS
#define COBJMACROS
#endif
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <mferror.h>
#endif

#include "lantern_meeting_media.h"

#include <SDL2/SDL.h>
#include <libavcodec/avcodec.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <opus/opus.h>

#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifdef __linux__
#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>
#endif

#define VOICE_RATE 48000
#define VOICE_FRAME_SAMPLES 960
#define MIXER_SLOTS 16
#define MIXER_RING_CAP (VOICE_RATE / 2)
#define MIXER_MAX_BACKLOG ((VOICE_RATE * 60) / 1000)

static uint64_t now_us_monotonic(void) {
    uint64_t freq = SDL_GetPerformanceFrequency();
    if (freq == 0) return 0;
    return (uint64_t)(((__uint128_t)SDL_GetPerformanceCounter() * 1000000ULL) / freq);
}

static void sleep_ms_portable(int ms) {
    if (ms <= 0) return;
#ifdef _WIN32
    Sleep((DWORD)ms);
#else
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
#endif
}

/* ---------- Voice DSP (85 Hz HPF + Adaptive Noise Suppression + AGC + Soft Gate) ---------- */

void lantern_voice_dsp_init(LanternVoiceDsp* dsp) {
    if (!dsp) return;
    dsp->hp_x = 0.0f;
    dsp->hp_y = 0.0f;
    dsp->noise_floor = 180.0f;
    dsp->gate_gain = 0.05f;
    dsp->agc_gain = 1.0f;
    dsp->initialized = 1;
}

int lantern_voice_dsp_process(
    LanternVoiceDsp* dsp,
    int16_t* pcm,
    int samples,
    int noise_suppress,
    int agc,
    int vad_gate,
    int* out_level
) {
    if (!dsp || !pcm || samples <= 0) {
        if (out_level) *out_level = 0;
        return 0;
    }
    if (!dsp->initialized) {
        lantern_voice_dsp_init(dsp);
    }

    /* 1st-order high-pass at ~85 Hz @ 48 kHz to strip AC hum / desk rumble */
    const float hp_alpha = 0.989f;
    double sq_sum = 0.0;
    for (int i = 0; i < samples; i++) {
        float x = (float)pcm[i];
        float y = hp_alpha * (dsp->hp_y + x - dsp->hp_x);
        dsp->hp_x = x;
        dsp->hp_y = y;
        if (noise_suppress) {
            if (y > 32767.0f) y = 32767.0f;
            if (y < -32767.0f) y = -32767.0f;
            pcm[i] = (int16_t)y;
            sq_sum += (double)(y * y);
        } else {
            sq_sum += (double)(x * x);
        }
    }

    float rms = (float)sqrt(sq_sum / (double)samples);
    int raw_vu = (int)(rms / 14.0f);
    if (raw_vu > 1000) raw_vu = 1000;
    if (raw_vu < 0) raw_vu = 0;

    if (noise_suppress) {
        if (rms < dsp->noise_floor * 2.4f) {
            dsp->noise_floor = 0.94f * dsp->noise_floor + 0.06f * rms;
        } else {
            dsp->noise_floor = 0.9985f * dsp->noise_floor + 0.0015f * rms;
        }
        if (dsp->noise_floor < 40.0f) dsp->noise_floor = 40.0f;
        if (dsp->noise_floor > 3500.0f) dsp->noise_floor = 3500.0f;
    }

    float thresh = noise_suppress ? fmaxf(240.0f, dsp->noise_floor * 2.5f) : 220.0f;
    int speaking = (rms >= thresh) ? 1 : 0;

    float target_gate = 1.0f;
    if (noise_suppress || vad_gate) {
        float low_t = thresh * 0.78f;
        float high_t = thresh * 1.35f;
        if (rms <= low_t) {
            target_gate = vad_gate ? 0.0f : 0.05f;
        } else if (rms < high_t) {
            float frac = (rms - low_t) / (high_t - low_t);
            float base = vad_gate ? 0.0f : 0.05f;
            target_gate = base + frac * (1.0f - base);
        }
    }

    float smooth = (target_gate > dsp->gate_gain) ? 0.50f : 0.14f;
    dsp->gate_gain = dsp->gate_gain + smooth * (target_gate - dsp->gate_gain);

    if (agc && speaking) {
        float desired = 3200.0f / fmaxf(rms, 200.0f);
        if (desired < 0.75f) desired = 0.75f;
        if (desired > 3.2f) desired = 3.2f;
        dsp->agc_gain = 0.92f * dsp->agc_gain + 0.08f * desired;
    } else if (!agc) {
        dsp->agc_gain = 1.0f;
    }

    float total_gain = dsp->gate_gain * dsp->agc_gain;
    if (noise_suppress || agc || vad_gate) {
        for (int i = 0; i < samples; i++) {
            float v = (float)pcm[i] * total_gain;
            /* Soft knee limiter near full scale */
            if (v > 28000.0f) {
                v = 28000.0f + (v - 28000.0f) * 0.25f;
            } else if (v < -28000.0f) {
                v = -28000.0f + (v + 28000.0f) * 0.25f;
            }
            if (v > 32767.0f) v = 32767.0f;
            if (v < -32767.0f) v = -32767.0f;
            pcm[i] = (int16_t)v;
        }
    }

    if (out_level) {
        int adj_vu = (int)((float)raw_vu * total_gain);
        if (adj_vu > 1000) adj_vu = 1000;
        if (adj_vu < 0) adj_vu = 0;
        *out_level = adj_vu;
    }
    return speaking;
}

/* ---------- Device Enumeration ---------- */

static int append_line(char* dst, int cap, int* pos, const char* line) {
    if (!dst || !pos || !line || !line[0]) return 0;
    int len = (int)strlen(line);
    if (*pos + len + 2 >= cap) return 0;
    memcpy(dst + *pos, line, (size_t)len);
    *pos += len;
    dst[*pos] = '\n';
    (*pos)++;
    dst[*pos] = '\0';
    return 1;
}

int lantern_mic_list_devices(char* out_buf, int buf_len) {
    if (!out_buf || buf_len <= 0) return 0;
    out_buf[0] = '\0';
    if (SDL_WasInit(SDL_INIT_AUDIO) == 0) {
        if (SDL_InitSubSystem(SDL_INIT_AUDIO) != 0) {
            return 0;
        }
    }
    int n = SDL_GetNumAudioDevices(1);
    int pos = 0;
    int written = 0;
    for (int i = 0; i < n; i++) {
        const char* name = SDL_GetAudioDeviceName(i, 1);
        if (name && name[0]) {
            if (append_line(out_buf, buf_len, &pos, name)) {
                written++;
            }
        }
    }
    return written;
}

int lantern_cam_list_devices(char* out_buf, int buf_len) {
    if (!out_buf || buf_len <= 0) return 0;
    out_buf[0] = '\0';
    int pos = 0;
    int written = 0;

#ifdef __linux__
    for (int idx = 0; idx < 16; idx++) {
        char path[64];
        snprintf(path, sizeof(path), "/dev/video%d", idx);
        int fd = open(path, O_RDONLY | O_NONBLOCK);
        if (fd < 0) continue;
        struct v4l2_capability cap;
        memset(&cap, 0, sizeof(cap));
        if (ioctl(fd, VIDIOC_QUERYCAP, &cap) == 0) {
            uint32_t caps = (cap.capabilities & V4L2_CAP_DEVICE_CAPS)
                ? cap.device_caps
                : cap.capabilities;
            if ((caps & V4L2_CAP_VIDEO_CAPTURE) && (caps & V4L2_CAP_STREAMING)) {
                char line[256];
                char label[96];
                snprintf(label, sizeof(label), "%s", (const char*)cap.card);
                for (int k = 0; label[k]; k++) {
                    if (label[k] == '\t' || label[k] == '\n' || label[k] == '\r') {
                        label[k] = ' ';
                    }
                }
                snprintf(line, sizeof(line), "%s\t%s (%s)", path, label[0] ? label : "Webcam", path);
                if (append_line(out_buf, buf_len, &pos, line)) {
                    written++;
                }
            }
        }
        close(fd);
    }
#elif defined(_WIN32)
    HRESULT hr_com = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    HRESULT hr_mf = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    if (SUCCEEDED(hr_mf)) {
        IMFAttributes* attr = NULL;
        IMFActivate** devs = NULL;
        UINT32 count = 0;
        if (SUCCEEDED(MFCreateAttributes(&attr, 1)) && attr) {
            if (SUCCEEDED(IMFAttributes_SetGUID(
                    attr,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                    &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID))) {
                if (SUCCEEDED(MFEnumDeviceSources(attr, &devs, &count)) && devs) {
                    for (UINT32 i = 0; i < count; i++) {
                        WCHAR* wname = NULL;
                        UINT32 wlen = 0;
                        char utf8[192];
                        utf8[0] = '\0';
                        if (SUCCEEDED(IMFActivate_GetAllocatedString(
                                devs[i],
                                &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                                &wname,
                                &wlen)) && wname) {
                            WideCharToMultiByte(CP_UTF8, 0, wname, -1, utf8, (int)sizeof(utf8), NULL, NULL);
                            CoTaskMemFree(wname);
                        }
                        if (!utf8[0]) {
                            snprintf(utf8, sizeof(utf8), "Camera %u", (unsigned)i);
                        }
                        for (int k = 0; utf8[k]; k++) {
                            if (utf8[k] == '\t' || utf8[k] == '\n' || utf8[k] == '\r') {
                                utf8[k] = ' ';
                            }
                        }
                        char line[256];
                        snprintf(line, sizeof(line), "mf:%u\t%s", (unsigned)i, utf8);
                        if (append_line(out_buf, buf_len, &pos, line)) {
                            written++;
                        }
                        IMFActivate_Release(devs[i]);
                    }
                    CoTaskMemFree(devs);
                }
            }
            IMFAttributes_Release(attr);
        }
        MFShutdown();
    }
    if (SUCCEEDED(hr_com)) {
        CoUninitialize();
    }
#endif
    return written;
}

/* ---------- Microphone Capture + Voice DSP + Opus Encoder ---------- */

struct LanternMicCapture {
    SDL_AudioDeviceID dev;
    OpusEncoder* enc;
    LanternVoiceDsp dsp;
    atomic_int noise_suppress;
    atomic_int agc;
    atomic_int vad_gate;
    atomic_int muted;
    atomic_int level;
    atomic_int speaking;
    LanternMicOpusCb opus_cb;
    LanternMicPcmCb pcm_cb;
    void* user_data;
    int16_t accum[VOICE_FRAME_SAMPLES];
    int accum_len;
    uint64_t last_opus_emit_us;
    pthread_mutex_t lock;
};

static void mic_sdl_callback(void* userdata, Uint8* stream, int len) {
    LanternMicCapture* c = (LanternMicCapture*)userdata;
    if (!c || !stream || len <= 0) return;

    int in_samples = len / (int)sizeof(int16_t);
    const int16_t* in_pcm = (const int16_t*)stream;

    pthread_mutex_lock(&c->lock);
    int pos = 0;
    while (pos < in_samples) {
        int need = VOICE_FRAME_SAMPLES - c->accum_len;
        int take = in_samples - pos;
        if (take > need) take = need;
        memcpy(c->accum + c->accum_len, in_pcm + pos, (size_t)take * sizeof(int16_t));
        c->accum_len += take;
        pos += take;

        if (c->accum_len == VOICE_FRAME_SAMPLES) {
            uint64_t ts = now_us_monotonic();
            if (atomic_load_explicit(&c->muted, memory_order_acquire)) {
                memset(c->accum, 0, sizeof(c->accum));
                atomic_store_explicit(&c->level, 0, memory_order_release);
                atomic_store_explicit(&c->speaking, 0, memory_order_release);
                if (c->pcm_cb) {
                    c->pcm_cb(c->accum, VOICE_FRAME_SAMPLES, ts, 0, c->user_data);
                }
            } else {
                int ns = atomic_load_explicit(&c->noise_suppress, memory_order_acquire);
                int agc = atomic_load_explicit(&c->agc, memory_order_acquire);
                int vad = atomic_load_explicit(&c->vad_gate, memory_order_acquire);
                int vu = 0;
                int spk = lantern_voice_dsp_process(
                    &c->dsp, c->accum, VOICE_FRAME_SAMPLES, ns, agc, vad, &vu);
                atomic_store_explicit(&c->level, vu, memory_order_release);
                atomic_store_explicit(&c->speaking, spk, memory_order_release);
                if (c->pcm_cb) {
                    c->pcm_cb(c->accum, VOICE_FRAME_SAMPLES, ts, spk, c->user_data);
                }
                if (c->opus_cb && c->enc) {
                    uint8_t pkt[512];
                    int enc_len = opus_encode(
                        c->enc, c->accum, VOICE_FRAME_SAMPLES, pkt, (opus_int32)sizeof(pkt));
                    if (enc_len > 0 && (enc_len > 2 || (ts - c->last_opus_emit_us >= 1000000ULL))) {
                        c->opus_cb(pkt, enc_len, ts, spk, c->user_data);
                        c->last_opus_emit_us = ts;
                    }
                }
            }
            c->accum_len = 0;
        }
    }
    pthread_mutex_unlock(&c->lock);
}

LanternMicCapture* lantern_mic_create(
    const char* device_name,
    int noise_suppress,
    int agc,
    int vad_gate,
    LanternMicOpusCb opus_cb,
    LanternMicPcmCb pcm_cb,
    void* user_data
) {
    if (SDL_WasInit(SDL_INIT_AUDIO) == 0) {
        if (SDL_InitSubSystem(SDL_INIT_AUDIO) != 0) {
            return NULL;
        }
    }
    int err = 0;
    OpusEncoder* enc = opus_encoder_create(VOICE_RATE, 1, OPUS_APPLICATION_VOIP, &err);
    if (!enc || err != OPUS_OK) {
        if (enc) opus_encoder_destroy(enc);
        return NULL;
    }
    opus_encoder_ctl(enc, OPUS_SET_BITRATE(32000));
    opus_encoder_ctl(enc, OPUS_SET_INBAND_FEC(1));
    opus_encoder_ctl(enc, OPUS_SET_PACKET_LOSS_PERC(10));
    opus_encoder_ctl(enc, OPUS_SET_DTX(1));
    opus_encoder_ctl(enc, OPUS_SET_SIGNAL(OPUS_SIGNAL_VOICE));

    LanternMicCapture* c = (LanternMicCapture*)calloc(1, sizeof(LanternMicCapture));
    if (!c) {
        opus_encoder_destroy(enc);
        return NULL;
    }
    c->enc = enc;
    lantern_voice_dsp_init(&c->dsp);
    atomic_init(&c->noise_suppress, noise_suppress ? 1 : 0);
    atomic_init(&c->agc, agc ? 1 : 0);
    atomic_init(&c->vad_gate, vad_gate ? 1 : 0);
    atomic_init(&c->muted, 0);
    atomic_init(&c->level, 0);
    atomic_init(&c->speaking, 0);
    c->opus_cb = opus_cb;
    c->pcm_cb = pcm_cb;
    c->user_data = user_data;
    pthread_mutex_init(&c->lock, NULL);

    SDL_AudioSpec want;
    SDL_zero(want);
    want.freq = VOICE_RATE;
    want.format = AUDIO_S16SYS;
    want.channels = 1;
    want.samples = VOICE_FRAME_SAMPLES;
    want.callback = mic_sdl_callback;
    want.userdata = c;

    const char* req_dev = (device_name && device_name[0]) ? device_name : NULL;
    SDL_AudioDeviceID dev = SDL_OpenAudioDevice(req_dev, 1, &want, NULL, 0);
    if (dev == 0 && req_dev != NULL) {
        dev = SDL_OpenAudioDevice(NULL, 1, &want, NULL, 0);
    }
    if (dev == 0) {
        pthread_mutex_destroy(&c->lock);
        opus_encoder_destroy(enc);
        free(c);
        return NULL;
    }
    c->dev = dev;
    SDL_PauseAudioDevice(dev, 0);
    return c;
}

void lantern_mic_set_dsp(LanternMicCapture* ctx, int noise_suppress, int agc, int vad_gate) {
    if (!ctx) return;
    atomic_store_explicit(&ctx->noise_suppress, noise_suppress ? 1 : 0, memory_order_release);
    atomic_store_explicit(&ctx->agc, agc ? 1 : 0, memory_order_release);
    atomic_store_explicit(&ctx->vad_gate, vad_gate ? 1 : 0, memory_order_release);
}

void lantern_mic_set_muted(LanternMicCapture* ctx, int muted) {
    if (!ctx) return;
    atomic_store_explicit(&ctx->muted, muted ? 1 : 0, memory_order_release);
    if (muted) {
        atomic_store_explicit(&ctx->level, 0, memory_order_release);
        atomic_store_explicit(&ctx->speaking, 0, memory_order_release);
    }
}

int lantern_mic_get_level(LanternMicCapture* ctx) {
    return ctx ? atomic_load_explicit(&ctx->level, memory_order_acquire) : 0;
}

int lantern_mic_is_speaking(LanternMicCapture* ctx) {
    return ctx ? atomic_load_explicit(&ctx->speaking, memory_order_acquire) : 0;
}

void lantern_mic_destroy(LanternMicCapture* ctx) {
    if (!ctx) return;
    if (ctx->dev != 0) {
        SDL_PauseAudioDevice(ctx->dev, 1);
        SDL_CloseAudioDevice(ctx->dev);
        ctx->dev = 0;
    }
    pthread_mutex_lock(&ctx->lock);
    if (ctx->enc) {
        opus_encoder_destroy(ctx->enc);
        ctx->enc = NULL;
    }
    pthread_mutex_unlock(&ctx->lock);
    pthread_mutex_destroy(&ctx->lock);
    free(ctx);
}

/* ---------- Multi-Peer Opus Voice Mixer ---------- */

typedef struct VoiceSlot {
    pthread_mutex_t dec_lock;
    OpusDecoder* dec;
    int16_t ring[MIXER_RING_CAP];
    int r_pos;
    int w_pos;
    int count;
    float gain;
    int muted;
    atomic_int level;
} VoiceSlot;

struct LanternVoiceMixer {
    SDL_AudioDeviceID dev;
    pthread_mutex_t lock;
    VoiceSlot slots[MIXER_SLOTS];
    atomic_int master_mute;
    LanternPeerPcmCb pcm_tap_cb;
    void* user_data;
};

static void mixer_sdl_callback(void* userdata, Uint8* stream, int len) {
    LanternVoiceMixer* m = (LanternVoiceMixer*)userdata;
    if (!stream || len <= 0) return;
    int nsamples = len / (int)sizeof(int16_t);
    int16_t* out = (int16_t*)stream;

    if (!m || atomic_load_explicit(&m->master_mute, memory_order_acquire)) {
        memset(out, 0, (size_t)len);
        return;
    }

    int32_t acc[2048];
    if (nsamples > 2048) nsamples = 2048;
    memset(acc, 0, (size_t)nsamples * sizeof(int32_t));

    pthread_mutex_lock(&m->lock);
    for (int s = 0; s < MIXER_SLOTS; s++) {
        VoiceSlot* vs = &m->slots[s];
        if (vs->count <= 0) continue;
        int avail = vs->count < nsamples ? vs->count : nsamples;
        int muted = vs->muted;
        float gain = vs->gain;
        for (int i = 0; i < avail; i++) {
            int16_t sample = vs->ring[vs->r_pos];
            vs->r_pos = (vs->r_pos + 1) % MIXER_RING_CAP;
            vs->count--;
            if (!muted && gain > 0.001f) {
                acc[i] += (int32_t)((float)sample * gain);
            }
        }
    }
    pthread_mutex_unlock(&m->lock);

    for (int i = 0; i < nsamples; i++) {
        int32_t v = acc[i];
        if (v > 32767) v = 32767;
        if (v < -32768) v = -32768;
        out[i] = (int16_t)v;
    }
}

LanternVoiceMixer* lantern_voice_mixer_create(LanternPeerPcmCb pcm_tap_cb, void* user_data) {
    LanternVoiceMixer* m = (LanternVoiceMixer*)calloc(1, sizeof(LanternVoiceMixer));
    if (!m) return NULL;
    pthread_mutex_init(&m->lock, NULL);
    atomic_init(&m->master_mute, 0);
    m->pcm_tap_cb = pcm_tap_cb;
    m->user_data = user_data;
    for (int i = 0; i < MIXER_SLOTS; i++) {
        pthread_mutex_init(&m->slots[i].dec_lock, NULL);
        m->slots[i].gain = 1.0f;
        m->slots[i].muted = 0;
        atomic_init(&m->slots[i].level, 0);
    }

    if (SDL_WasInit(SDL_INIT_AUDIO) == 0) {
        (void)SDL_InitSubSystem(SDL_INIT_AUDIO);
    }
    SDL_AudioSpec want;
    SDL_zero(want);
    want.freq = VOICE_RATE;
    want.format = AUDIO_S16SYS;
    want.channels = 1;
    want.samples = 480;
    want.callback = mixer_sdl_callback;
    want.userdata = m;
    SDL_AudioDeviceID dev = SDL_OpenAudioDevice(NULL, 0, &want, NULL, 0);
    if (dev != 0) {
        m->dev = dev;
        SDL_PauseAudioDevice(dev, 0);
    }
    return m;
}

int lantern_voice_mixer_push(
    LanternVoiceMixer* mixer,
    int slot,
    const uint8_t* opus_data,
    int len,
    uint64_t ts_us
) {
    if (!mixer || slot < 0 || slot >= MIXER_SLOTS || !opus_data || len <= 0) return -1;

    int16_t pcm[VOICE_FRAME_SAMPLES * 2];
    int decoded = 0;
    VoiceSlot* vs = &mixer->slots[slot];

    pthread_mutex_lock(&vs->dec_lock);
    if (!vs->dec) {
        int err = 0;
        vs->dec = opus_decoder_create(VOICE_RATE, 1, &err);
        if (!vs->dec || err != OPUS_OK) {
            if (vs->dec) {
                opus_decoder_destroy(vs->dec);
                vs->dec = NULL;
            }
            pthread_mutex_unlock(&vs->dec_lock);
            return -1;
        }
    }
    decoded = opus_decode(vs->dec, opus_data, len, pcm, VOICE_FRAME_SAMPLES * 2, 0);
    if (decoded > 0) {
        double sq = 0.0;
        for (int i = 0; i < decoded; i++) {
            float x = (float)pcm[i];
            sq += (double)(x * x);
        }
        float rms = (float)sqrt(sq / (double)decoded);
        int vu = (int)(rms / 14.0f);
        if (vu > 1000) vu = 1000;
        atomic_store_explicit(&vs->level, vu, memory_order_release);
    }
    pthread_mutex_unlock(&vs->dec_lock);

    if (decoded > 0) {
        pthread_mutex_lock(&mixer->lock);
        for (int i = 0; i < decoded; i++) {
            if (vs->count >= MIXER_RING_CAP) {
                vs->r_pos = (vs->r_pos + 1) % MIXER_RING_CAP;
                vs->count--;
            }
            vs->ring[vs->w_pos] = pcm[i];
            vs->w_pos = (vs->w_pos + 1) % MIXER_RING_CAP;
            vs->count++;
        }
        if (vs->count > MIXER_MAX_BACKLOG) {
            int drop = vs->count - MIXER_MAX_BACKLOG;
            vs->r_pos = (vs->r_pos + drop) % MIXER_RING_CAP;
            vs->count -= drop;
        }
        pthread_mutex_unlock(&mixer->lock);
    }

    if (decoded > 0 && mixer->pcm_tap_cb) {
        int vu = atomic_load_explicit(&mixer->slots[slot].level, memory_order_acquire);
        mixer->pcm_tap_cb(slot, pcm, decoded, ts_us, vu > 18 ? 1 : 0, mixer->user_data);
    }
    return decoded;
}

void lantern_voice_mixer_set_slot_audio(LanternVoiceMixer* mixer, int slot, float gain, int muted) {
    if (!mixer || slot < 0 || slot >= MIXER_SLOTS) return;
    if (gain < 0.0f) gain = 0.0f;
    if (gain > 2.5f) gain = 2.5f;
    pthread_mutex_lock(&mixer->lock);
    mixer->slots[slot].gain = gain;
    mixer->slots[slot].muted = muted ? 1 : 0;
    pthread_mutex_unlock(&mixer->lock);
}

int lantern_voice_mixer_get_slot_level(LanternVoiceMixer* mixer, int slot) {
    if (!mixer || slot < 0 || slot >= MIXER_SLOTS) return 0;
    return atomic_load_explicit(&mixer->slots[slot].level, memory_order_acquire);
}

void lantern_voice_mixer_set_master_mute(LanternVoiceMixer* mixer, int muted) {
    if (!mixer) return;
    atomic_store_explicit(&mixer->master_mute, muted ? 1 : 0, memory_order_release);
}

void lantern_voice_mixer_clear_slot(LanternVoiceMixer* mixer, int slot) {
    if (!mixer || slot < 0 || slot >= MIXER_SLOTS) return;
    VoiceSlot* vs = &mixer->slots[slot];
    pthread_mutex_lock(&vs->dec_lock);
    if (vs->dec) {
        opus_decoder_destroy(vs->dec);
        vs->dec = NULL;
    }
    pthread_mutex_unlock(&vs->dec_lock);

    pthread_mutex_lock(&mixer->lock);
    vs->r_pos = 0;
    vs->w_pos = 0;
    vs->count = 0;
    vs->gain = 1.0f;
    vs->muted = 0;
    atomic_store_explicit(&vs->level, 0, memory_order_release);
    pthread_mutex_unlock(&mixer->lock);
}

void lantern_voice_mixer_destroy(LanternVoiceMixer* mixer) {
    if (!mixer) return;
    if (mixer->dev != 0) {
        SDL_PauseAudioDevice(mixer->dev, 1);
        SDL_CloseAudioDevice(mixer->dev);
        mixer->dev = 0;
    }
    for (int i = 0; i < MIXER_SLOTS; i++) {
        pthread_mutex_lock(&mixer->slots[i].dec_lock);
        if (mixer->slots[i].dec) {
            opus_decoder_destroy(mixer->slots[i].dec);
            mixer->slots[i].dec = NULL;
        }
        pthread_mutex_unlock(&mixer->slots[i].dec_lock);
        pthread_mutex_destroy(&mixer->slots[i].dec_lock);
    }
    pthread_mutex_destroy(&mixer->lock);
    free(mixer);
}

/* ---------- Webcam Capture + H.264 Low-Latency Encoder ---------- */

struct LanternCamCapture {
    char device_id[256];
    int width;
    int height;
    int fps;
    int bitrate_kbps;
    LanternCamH264Cb h264_cb;
    LanternCamRgbaCb rgba_cb;
    void* user_data;
    atomic_int stop_flag;
    atomic_int force_idr;
    pthread_t thread;
    int thread_started;
};

static void apply_cam_h264_opts(AVCodecContext* ctx, const char* name) {
    if (!ctx || !name) return;
    if (strcmp(name, "h264_nvenc") == 0) {
        av_opt_set(ctx->priv_data, "preset", "p1", 0);
        av_opt_set(ctx->priv_data, "tune", "ull", 0);
        av_opt_set(ctx->priv_data, "rc", "vbr", 0);
        av_opt_set(ctx->priv_data, "zerolatency", "1", 0);
        av_opt_set(ctx->priv_data, "delay", "0", 0);
        av_opt_set(ctx->priv_data, "rc-lookahead", "0", 0);
        av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
    } else if (strcmp(name, "h264_amf") == 0) {
        av_opt_set(ctx->priv_data, "usage", "ultralowlatency", 0);
        av_opt_set(ctx->priv_data, "rc", "vbr_latency", 0);
        av_opt_set(ctx->priv_data, "quality", "speed", 0);
    } else if (strcmp(name, "h264_qsv") == 0) {
        av_opt_set(ctx->priv_data, "async_depth", "1", 0);
        av_opt_set(ctx->priv_data, "low_delay_brc", "1", 0);
        av_opt_set(ctx->priv_data, "preset", "veryfast", 0);
    } else if (strcmp(name, "h264_mf") == 0) {
        av_opt_set(ctx->priv_data, "scenario", "live_streaming", 0);
    } else if (strcmp(name, "libx264") == 0) {
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
        av_opt_set(ctx->priv_data, "profile", "main", 0);
        av_opt_set(ctx->priv_data, "repeat-headers", "1", 0);
    }
}

static AVCodecContext* open_cam_h264_encoder(int w, int h, int fps, int bitrate_kbps) {
    static const char* names[] = {
        "h264_nvenc", "h264_amf", "h264_qsv", "h264_vaapi", "h264_mf", "libx264", "libopenh264", NULL
    };
    int safe_fps = fps > 0 ? fps : 24;
    for (int i = 0; names[i]; i++) {
        const AVCodec* codec = avcodec_find_encoder_by_name(names[i]);
        if (!codec) continue;
        AVCodecContext* ctx = avcodec_alloc_context3(codec);
        if (!ctx) continue;
        ctx->width = w;
        ctx->height = h;
        ctx->time_base = (AVRational){1, safe_fps};
        ctx->framerate = (AVRational){safe_fps, 1};
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->bit_rate = (int64_t)bitrate_kbps * 1000LL;
        ctx->rc_max_rate = ctx->bit_rate;
        int vbv = (int)(ctx->bit_rate / safe_fps) * 2;
        ctx->rc_buffer_size = vbv > 32768 ? vbv : 32768;
        ctx->gop_size = safe_fps * 2;
        ctx->max_b_frames = 0;
        ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
        apply_cam_h264_opts(ctx, names[i]);
        if (avcodec_open2(ctx, codec, NULL) == 0) {
            return ctx;
        }
        avcodec_free_context(&ctx);
    }

    const AVCodec* fallback = avcodec_find_encoder(AV_CODEC_ID_H264);
    if (!fallback) return NULL;
    AVCodecContext* ctx = avcodec_alloc_context3(fallback);
    if (!ctx) return NULL;
    ctx->width = w;
    ctx->height = h;
    ctx->time_base = (AVRational){1, safe_fps};
    ctx->framerate = (AVRational){safe_fps, 1};
    ctx->pix_fmt = AV_PIX_FMT_YUV420P;
    ctx->bit_rate = (int64_t)bitrate_kbps * 1000LL;
    ctx->rc_max_rate = ctx->bit_rate;
    int vbv = (int)(ctx->bit_rate / safe_fps) * 2;
    ctx->rc_buffer_size = vbv > 32768 ? vbv : 32768;
    ctx->gop_size = safe_fps * 2;
    ctx->max_b_frames = 0;
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (fallback->name) apply_cam_h264_opts(ctx, fallback->name);
    if (avcodec_open2(ctx, fallback, NULL) < 0) {
        avcodec_free_context(&ctx);
        return NULL;
    }
    return ctx;
}

static void encode_cam_yuv(
    LanternCamCapture* cam,
    AVCodecContext* enc,
    AVFrame* yuv,
    AVPacket* pkt,
    int64_t pts,
    uint64_t ts_us
) {
    if (!enc || !yuv || !pkt || !cam->h264_cb) return;
    if (atomic_exchange_explicit(&cam->force_idr, 0, memory_order_acq_rel) != 0) {
        yuv->pict_type = AV_PICTURE_TYPE_I;
    } else {
        yuv->pict_type = AV_PICTURE_TYPE_NONE;
    }
    yuv->pts = pts;
    if (avcodec_send_frame(enc, yuv) == 0) {
        while (avcodec_receive_packet(enc, pkt) == 0) {
            int is_key = (pkt->flags & AV_PKT_FLAG_KEY) ? 1 : 0;
            cam->h264_cb(pkt->data, pkt->size, is_key, ts_us, cam->user_data);
            av_packet_unref(pkt);
        }
    }
}

static void fill_synthetic_rgba(uint8_t* rgba, int w, int h, int frame_idx) {
    int phase = (frame_idx * 5) & 255;
    for (int y = 0; y < h; y++) {
        uint8_t* row = rgba + (size_t)y * (size_t)w * 4;
        uint8_t g = (uint8_t)(((y * 255) / (h > 0 ? h : 1)) & 255);
        for (int x = 0; x < w; x++) {
            uint8_t r = (uint8_t)((((x * 255) / (w > 0 ? w : 1)) + phase) & 255);
            uint8_t b = (uint8_t)(255 - g);
            row[x * 4 + 0] = r;
            row[x * 4 + 1] = g;
            row[x * 4 + 2] = b;
            row[x * 4 + 3] = 255;
        }
    }
}

static void* cam_thread_main(void* arg) {
    LanternCamCapture* cam = (LanternCamCapture*)arg;
    int w = cam->width;
    int h = cam->height;
    int fps = cam->fps > 0 ? cam->fps : 30;
    int frame_interval_ms = 1000 / fps;
    if (frame_interval_ms < 5) frame_interval_ms = 5;

    AVCodecContext* enc = open_cam_h264_encoder(w, h, fps, cam->bitrate_kbps);
    AVFrame* yuv = av_frame_alloc();
    AVFrame* dec_frame = av_frame_alloc();
    AVPacket* pkt = av_packet_alloc();
    uint8_t* rgba_buf = (uint8_t*)malloc((size_t)w * (size_t)h * 4);
    if (!yuv || !dec_frame || !pkt || !rgba_buf) {
        if (enc) avcodec_free_context(&enc);
        if (yuv) av_frame_free(&yuv);
        if (dec_frame) av_frame_free(&dec_frame);
        if (pkt) av_packet_free(&pkt);
        free(rgba_buf);
        return NULL;
    }

    yuv->format = AV_PIX_FMT_YUV420P;
    yuv->width = w;
    yuv->height = h;
    if (av_frame_get_buffer(yuv, 32) < 0) {
        if (enc) avcodec_free_context(&enc);
        av_frame_free(&yuv);
        av_frame_free(&dec_frame);
        av_packet_free(&pkt);
        free(rgba_buf);
        return NULL;
    }

    if (strcmp(cam->device_id, "synthetic") == 0) {
        struct SwsContext* sws = sws_getContext(
            w, h, AV_PIX_FMT_RGBA, w, h, AV_PIX_FMT_YUV420P, SWS_BILINEAR, NULL, NULL, NULL);
        int64_t pts = 0;
        while (!atomic_load_explicit(&cam->stop_flag, memory_order_acquire)) {
            uint64_t ts = now_us_monotonic();
            fill_synthetic_rgba(rgba_buf, w, h, (int)pts);
            if (cam->rgba_cb) {
                cam->rgba_cb(rgba_buf, w, h, ts, cam->user_data);
            }
            if (sws && enc) {
                av_frame_make_writable(yuv);
                const uint8_t* src_slices[1] = {rgba_buf};
                int src_stride[1] = {w * 4};
                sws_scale(sws, src_slices, src_stride, 0, h, yuv->data, yuv->linesize);
                encode_cam_yuv(cam, enc, yuv, pkt, pts++, ts);
            }
            sleep_ms_portable(frame_interval_ms);
        }
        if (sws) sws_freeContext(sws);
    }
#ifdef __linux__
    else {
        const char* dev_path = cam->device_id[0] ? cam->device_id : "/dev/video0";
        int fd = open(dev_path, O_RDWR | O_NONBLOCK);
        if (fd >= 0) {
            struct v4l2_format fmt;
            memset(&fmt, 0, sizeof(fmt));
            fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            fmt.fmt.pix.width = (uint32_t)w;
            fmt.fmt.pix.height = (uint32_t)h;
            fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_MJPEG;
            fmt.fmt.pix.field = V4L2_FIELD_NONE;
            if (ioctl(fd, VIDIOC_S_FMT, &fmt) < 0 ||
                (fmt.fmt.pix.pixelformat != V4L2_PIX_FMT_MJPEG &&
                 fmt.fmt.pix.pixelformat != V4L2_PIX_FMT_YUYV)) {
                memset(&fmt, 0, sizeof(fmt));
                fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                fmt.fmt.pix.width = (uint32_t)w;
                fmt.fmt.pix.height = (uint32_t)h;
                fmt.fmt.pix.pixelformat = V4L2_PIX_FMT_YUYV;
                fmt.fmt.pix.field = V4L2_FIELD_NONE;
                (void)ioctl(fd, VIDIOC_S_FMT, &fmt);
            }
            int cw = (int)fmt.fmt.pix.width;
            int ch = (int)fmt.fmt.pix.height;
            uint32_t pfmt = fmt.fmt.pix.pixelformat;

            struct v4l2_streamparm sp;
            memset(&sp, 0, sizeof(sp));
            sp.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            sp.parm.capture.timeperframe.numerator = 1;
            sp.parm.capture.timeperframe.denominator = (uint32_t)fps;
            (void)ioctl(fd, VIDIOC_S_PARM, &sp);

            struct v4l2_requestbuffers req;
            memset(&req, 0, sizeof(req));
            req.count = 4;
            req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            req.memory = V4L2_MEMORY_MMAP;
            void* bufs[4] = {0};
            size_t buf_lens[4] = {0};
            int nbufs = 0;

            if (cw > 0 && ch > 0 && ioctl(fd, VIDIOC_REQBUFS, &req) == 0 && req.count > 0) {
                nbufs = req.count > 4 ? 4 : (int)req.count;
                for (int i = 0; i < nbufs; i++) {
                    struct v4l2_buffer vb;
                    memset(&vb, 0, sizeof(vb));
                    vb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                    vb.memory = V4L2_MEMORY_MMAP;
                    vb.index = (uint32_t)i;
                    if (ioctl(fd, VIDIOC_QUERYBUF, &vb) == 0) {
                        void* mp = mmap(NULL, vb.length, PROT_READ | PROT_WRITE, MAP_SHARED, fd, vb.m.offset);
                        if (mp != MAP_FAILED) {
                            bufs[i] = mp;
                            buf_lens[i] = vb.length;
                            (void)ioctl(fd, VIDIOC_QBUF, &vb);
                        }
                    }
                }
            }

            AVCodecContext* mjpeg_dec = NULL;
            AVPacket* mjpeg_pkt = NULL;
            if (pfmt == V4L2_PIX_FMT_MJPEG) {
                const AVCodec* jc = avcodec_find_decoder(AV_CODEC_ID_MJPEG);
                if (jc) {
                    mjpeg_dec = avcodec_alloc_context3(jc);
                    if (mjpeg_dec && avcodec_open2(mjpeg_dec, jc, NULL) < 0) {
                        avcodec_free_context(&mjpeg_dec);
                    }
                }
                mjpeg_pkt = av_packet_alloc();
            }

            struct SwsContext* sws_rgba = NULL;
            struct SwsContext* sws_yuv = NULL;
            enum AVPixelFormat last_src_fmt = AV_PIX_FMT_NONE;
            int last_sw = 0, last_sh = 0;

            enum v4l2_buf_type btype = V4L2_BUF_TYPE_VIDEO_CAPTURE;
            int streaming = (nbufs > 0 && ioctl(fd, VIDIOC_STREAMON, &btype) == 0) ? 1 : 0;
            int64_t pts = 0;

            while (streaming && !atomic_load_explicit(&cam->stop_flag, memory_order_acquire)) {
                struct pollfd pfd;
                pfd.fd = fd;
                pfd.events = POLLIN;
                int pr = poll(&pfd, 1, 80);
                if (pr <= 0) continue;

                struct v4l2_buffer vb;
                memset(&vb, 0, sizeof(vb));
                vb.type = V4L2_BUF_TYPE_VIDEO_CAPTURE;
                vb.memory = V4L2_MEMORY_MMAP;
                if (ioctl(fd, VIDIOC_DQBUF, &vb) < 0) continue;
                if ((int)vb.index < nbufs && bufs[vb.index] && vb.bytesused > 0) {
                    uint64_t ts = now_us_monotonic();
                    const uint8_t* raw = (const uint8_t*)bufs[vb.index];
                    int have_src = 0;
                    const uint8_t* src_slices[4] = {0};
                    int src_lines[4] = {0};
                    enum AVPixelFormat src_fmt = AV_PIX_FMT_YUYV422;
                    int src_w = cw, src_h = ch;

                    if (pfmt == V4L2_PIX_FMT_MJPEG && mjpeg_dec && mjpeg_pkt) {
                        av_packet_unref(mjpeg_pkt);
                        if (av_new_packet(mjpeg_pkt, (int)vb.bytesused) == 0) {
                            memcpy(mjpeg_pkt->data, raw, vb.bytesused);
                            if (avcodec_send_packet(mjpeg_dec, mjpeg_pkt) == 0 &&
                                avcodec_receive_frame(mjpeg_dec, dec_frame) == 0) {
                                have_src = 1;
                                for (int k = 0; k < 4; k++) {
                                    src_slices[k] = dec_frame->data[k];
                                    src_lines[k] = dec_frame->linesize[k];
                                }
                                src_fmt = (enum AVPixelFormat)dec_frame->format;
                                src_w = dec_frame->width;
                                src_h = dec_frame->height;
                            }
                        }
                    } else if (pfmt == V4L2_PIX_FMT_YUYV) {
                        have_src = 1;
                        src_slices[0] = raw;
                        src_lines[0] = cw * 2;
                        src_fmt = AV_PIX_FMT_YUYV422;
                    }

                    if (have_src && src_w > 0 && src_h > 0) {
                        if (src_fmt != last_src_fmt || src_w != last_sw || src_h != last_sh) {
                            if (sws_rgba) sws_freeContext(sws_rgba);
                            if (sws_yuv) sws_freeContext(sws_yuv);
                            sws_rgba = sws_getContext(
                                src_w, src_h, src_fmt, w, h, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL);
                            sws_yuv = sws_getContext(
                                src_w, src_h, src_fmt, w, h, AV_PIX_FMT_YUV420P, SWS_BILINEAR, NULL, NULL, NULL);
                            last_src_fmt = src_fmt;
                            last_sw = src_w;
                            last_sh = src_h;
                        }
                        if (sws_rgba && cam->rgba_cb) {
                            uint8_t* dst[1] = {rgba_buf};
                            int dstride[1] = {w * 4};
                            sws_scale(sws_rgba, src_slices, src_lines, 0, src_h, dst, dstride);
                            cam->rgba_cb(rgba_buf, w, h, ts, cam->user_data);
                        }
                        if (sws_yuv && enc) {
                            av_frame_make_writable(yuv);
                            sws_scale(sws_yuv, src_slices, src_lines, 0, src_h, yuv->data, yuv->linesize);
                            encode_cam_yuv(cam, enc, yuv, pkt, pts++, ts);
                        }
                    }
                }
                (void)ioctl(fd, VIDIOC_QBUF, &vb);
            }

            if (streaming) (void)ioctl(fd, VIDIOC_STREAMOFF, &btype);
            for (int i = 0; i < nbufs; i++) {
                if (bufs[i]) munmap(bufs[i], buf_lens[i]);
            }
            if (sws_rgba) sws_freeContext(sws_rgba);
            if (sws_yuv) sws_freeContext(sws_yuv);
            if (mjpeg_dec) avcodec_free_context(&mjpeg_dec);
            if (mjpeg_pkt) av_packet_free(&mjpeg_pkt);
            close(fd);
        }
    }
#elif defined(_WIN32)
    else {
        UINT32 target_idx = 0;
        if (strncmp(cam->device_id, "mf:", 3) == 0) {
            target_idx = (UINT32)atoi(cam->device_id + 3);
        }
        HRESULT hr_com = CoInitializeEx(NULL, COINIT_MULTITHREADED);
        HRESULT hr_mf = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
        if (SUCCEEDED(hr_mf)) {
            IMFAttributes* attr = NULL;
            IMFActivate** devs = NULL;
            UINT32 count = 0;
            IMFMediaSource* source = NULL;
            IMFSourceReader* reader = NULL;

            if (SUCCEEDED(MFCreateAttributes(&attr, 1)) && attr) {
                if (SUCCEEDED(IMFAttributes_SetGUID(
                        attr,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)) &&
                    SUCCEEDED(MFEnumDeviceSources(attr, &devs, &count)) &&
                    devs && target_idx < count) {
                    (void)IMFActivate_ActivateObject(devs[target_idx], &IID_IMFMediaSource, (void**)&source);
                }
                if (devs) {
                    for (UINT32 i = 0; i < count; i++) IMFActivate_Release(devs[i]);
                    CoTaskMemFree(devs);
                }
                IMFAttributes_Release(attr);
            }

            IMFAttributes* r_attr = NULL;
#ifdef MF_LOW_LATENCY
            if (SUCCEEDED(MFCreateAttributes(&r_attr, 1)) && r_attr) {
                (void)IMFAttributes_SetUINT32(r_attr, &MF_LOW_LATENCY, TRUE);
            }
#endif
            HRESULT sr_hr = source ? MFCreateSourceReaderFromMediaSource(source, r_attr, &reader) : E_FAIL;
            if (r_attr) IMFAttributes_Release(r_attr);
            if (source && SUCCEEDED(sr_hr) && reader) {
                IMFMediaType* req_mt = NULL;
                enum AVPixelFormat src_fmt = AV_PIX_FMT_YUYV422;
                int ok_mt = 0;
                if (SUCCEEDED(MFCreateMediaType(&req_mt)) && req_mt) {
                    (void)IMFMediaType_SetGUID(req_mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    (void)IMFMediaType_SetGUID(req_mt, &MF_MT_SUBTYPE, &MFVideoFormat_YUY2);
                    UINT64 fsize = ((UINT64)(UINT32)w << 32) | (UINT32)h;
                    (void)IMFMediaType_SetUINT64(req_mt, &MF_MT_FRAME_SIZE, fsize);
                    if (SUCCEEDED(IMFSourceReader_SetCurrentMediaType(
                            reader, (DWORD)MF_SOURCE_READER_FIRST_VIDEO_STREAM, NULL, req_mt))) {
                        ok_mt = 1;
                        src_fmt = AV_PIX_FMT_YUYV422;
                    } else {
                        (void)IMFMediaType_SetGUID(req_mt, &MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                        if (SUCCEEDED(IMFSourceReader_SetCurrentMediaType(
                                reader, (DWORD)MF_SOURCE_READER_FIRST_VIDEO_STREAM, NULL, req_mt))) {
                            ok_mt = 1;
                            src_fmt = AV_PIX_FMT_NV12;
                        }
                    }
                    IMFMediaType_Release(req_mt);
                }

                UINT32 actual_w = (UINT32)w, actual_h = (UINT32)h;
                IMFMediaType* cur_mt = NULL;
                if (SUCCEEDED(IMFSourceReader_GetCurrentMediaType(
                        reader, (DWORD)MF_SOURCE_READER_FIRST_VIDEO_STREAM, &cur_mt)) && cur_mt) {
                    UINT64 fs = 0;
                    if (SUCCEEDED(IMFMediaType_GetUINT64(cur_mt, &MF_MT_FRAME_SIZE, &fs))) {
                        actual_w = (UINT32)(fs >> 32);
                        actual_h = (UINT32)(fs & 0xFFFFFFFFULL);
                    }
                    GUID sub;
                    if (SUCCEEDED(IMFMediaType_GetGUID(cur_mt, &MF_MT_SUBTYPE, &sub))) {
                        if (IsEqualGUID(&sub, &MFVideoFormat_NV12)) src_fmt = AV_PIX_FMT_NV12;
                        else if (IsEqualGUID(&sub, &MFVideoFormat_RGB32)) src_fmt = AV_PIX_FMT_BGRA;
                        else src_fmt = AV_PIX_FMT_YUYV422;
                    }
                    IMFMediaType_Release(cur_mt);
                    ok_mt = 1;
                }

                struct SwsContext* sws_rgba = ok_mt ? sws_getContext(
                    (int)actual_w, (int)actual_h, src_fmt, w, h, AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL, NULL, NULL) : NULL;
                struct SwsContext* sws_yuv = ok_mt ? sws_getContext(
                    (int)actual_w, (int)actual_h, src_fmt, w, h, AV_PIX_FMT_YUV420P, SWS_BILINEAR, NULL, NULL, NULL) : NULL;

                int64_t pts = 0;
                while (ok_mt && !atomic_load_explicit(&cam->stop_flag, memory_order_acquire)) {
                    DWORD sidx = 0, flags = 0;
                    LONGLONG sample_ts = 0;
                    IMFSample* sample = NULL;
                    HRESULT rhr = IMFSourceReader_ReadSample(
                        reader,
                        (DWORD)MF_SOURCE_READER_FIRST_VIDEO_STREAM,
                        0, &sidx, &flags, &sample_ts, &sample);
                    if (FAILED(rhr)) break;
                    if (!sample) {
                        sleep_ms_portable(10);
                        continue;
                    }
                    IMFMediaBuffer* buf = NULL;
                    if (SUCCEEDED(IMFSample_ConvertToContiguousBuffer(sample, &buf)) && buf) {
                        BYTE* ptr = NULL;
                        DWORD blen = 0;
                        if (SUCCEEDED(IMFMediaBuffer_Lock(buf, &ptr, NULL, &blen)) && ptr && blen > 0) {
                            uint64_t ts = now_us_monotonic();
                            const uint8_t* src_slices[4] = {0};
                            int src_lines[4] = {0};
                            src_slices[0] = ptr;
                            if (src_fmt == AV_PIX_FMT_NV12) {
                                src_lines[0] = (int)actual_w;
                                src_slices[1] = ptr + (size_t)actual_w * (size_t)actual_h;
                                src_lines[1] = (int)actual_w;
                            } else if (src_fmt == AV_PIX_FMT_BGRA) {
                                src_lines[0] = (int)actual_w * 4;
                            } else {
                                src_lines[0] = (int)actual_w * 2;
                            }
                            if (sws_rgba && cam->rgba_cb) {
                                uint8_t* dst[1] = {rgba_buf};
                                int dstride[1] = {w * 4};
                                sws_scale(sws_rgba, src_slices, src_lines, 0, (int)actual_h, dst, dstride);
                                cam->rgba_cb(rgba_buf, w, h, ts, cam->user_data);
                            }
                            if (sws_yuv && enc) {
                                av_frame_make_writable(yuv);
                                sws_scale(sws_yuv, src_slices, src_lines, 0, (int)actual_h, yuv->data, yuv->linesize);
                                encode_cam_yuv(cam, enc, yuv, pkt, pts++, ts);
                            }
                            IMFMediaBuffer_Unlock(buf);
                        }
                        IMFMediaBuffer_Release(buf);
                    }
                    IMFSample_Release(sample);
                }
                if (sws_rgba) sws_freeContext(sws_rgba);
                if (sws_yuv) sws_freeContext(sws_yuv);
            }
            if (reader) IMFSourceReader_Release(reader);
            if (source) {
                IMFMediaSource_Shutdown(source);
                IMFMediaSource_Release(source);
            }
            MFShutdown();
        }
        if (SUCCEEDED(hr_com)) CoUninitialize();
    }
#endif

    if (enc) avcodec_free_context(&enc);
    av_frame_free(&yuv);
    av_frame_free(&dec_frame);
    av_packet_free(&pkt);
    free(rgba_buf);
    return NULL;
}

LanternCamCapture* lantern_cam_create(
    const char* device_id,
    int width,
    int height,
    int fps,
    int bitrate_kbps,
    LanternCamH264Cb h264_cb,
    LanternCamRgbaCb rgba_cb,
    void* user_data
) {
    LanternCamCapture* cam = (LanternCamCapture*)calloc(1, sizeof(LanternCamCapture));
    if (!cam) return NULL;
    if (device_id && device_id[0]) {
        snprintf(cam->device_id, sizeof(cam->device_id), "%s", device_id);
    }
    cam->width = width > 0 ? (width & ~1) : 640;
    cam->height = height > 0 ? (height & ~1) : 360;
    cam->fps = fps > 0 ? fps : 30;
    cam->bitrate_kbps = bitrate_kbps > 0 ? bitrate_kbps : 900;
    cam->h264_cb = h264_cb;
    cam->rgba_cb = rgba_cb;
    cam->user_data = user_data;
    atomic_init(&cam->stop_flag, 0);
    atomic_init(&cam->force_idr, 1);

    if (pthread_create(&cam->thread, NULL, cam_thread_main, cam) != 0) {
        free(cam);
        return NULL;
    }
    cam->thread_started = 1;
    return cam;
}

void lantern_cam_request_idr(LanternCamCapture* ctx) {
    if (!ctx) return;
    atomic_store_explicit(&ctx->force_idr, 1, memory_order_release);
}

void lantern_cam_destroy(LanternCamCapture* ctx) {
    if (!ctx) return;
    atomic_store_explicit(&ctx->stop_flag, 1, memory_order_release);
    if (ctx->thread_started) {
        pthread_join(ctx->thread, NULL);
        ctx->thread_started = 0;
    }
    free(ctx);
}

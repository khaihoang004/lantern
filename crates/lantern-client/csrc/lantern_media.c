#include "lantern_media.h"
#include "lantern_cuda_dl.h"
#include "Limelight.h"

#define SDL_MAIN_HANDLED
#include <SDL2/SDL.h>
#include <SDL2/SDL_opengl.h>
#include <SDL2/SDL_opengl_glext.h>
#ifdef __linux__
#define MESA_EGL_NO_X11_HEADERS
#define EGL_NO_X11
#include <dlfcn.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <libdrm/drm_fourcc.h>
#include <libavutil/hwcontext_drm.h>
#endif
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_cuda.h>
#include <libavutil/imgutils.h>
#include <libswscale/swscale.h>
#include <opus/opus_multistream.h>

#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef GL_R8
#define GL_R8 0x8229
#endif
#ifndef GL_RG8
#define GL_RG8 0x822B
#endif
#ifndef GL_R16
#define GL_R16 0x822A
#endif
#ifndef GL_RG16
#define GL_RG16 0x822C
#endif
#ifndef GL_RG
#define GL_RG 0x8227
#endif
#ifndef GL_RED
#define GL_RED 0x1903
#endif
#ifndef DRM_FORMAT_R8
#define DRM_FORMAT_R8 0x20203852U
#endif
#ifndef DRM_FORMAT_GR88
#define DRM_FORMAT_GR88 0x38385247U
#endif
#ifndef DRM_FORMAT_R16
#define DRM_FORMAT_R16 0x20363152U
#endif
#ifndef DRM_FORMAT_GR1616
#define DRM_FORMAT_GR1616 0x36315247U
#endif
#ifndef DRM_FORMAT_MOD_INVALID
#define DRM_FORMAT_MOD_INVALID ((1ULL << 56) - 1)
#endif
#ifndef EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#endif

#define LANTERN_MAX_QUEUED_AUDIO_BYTES (48000 * 2 * 2 * 60 / 1000)
#define LANTERN_PACER_RING_CAP 3

typedef GLuint (*PFN_glCreateShader)(GLenum);
typedef void (*PFN_glShaderSource)(GLuint, GLsizei, const GLchar* const*, const GLint*);
typedef void (*PFN_glCompileShader)(GLuint);
typedef void (*PFN_glGetShaderiv)(GLuint, GLenum, GLint*);
typedef GLuint (*PFN_glCreateProgram)(void);
typedef void (*PFN_glAttachShader)(GLuint, GLuint);
typedef void (*PFN_glLinkProgram)(GLuint);
typedef void (*PFN_glGetProgramiv)(GLuint, GLenum, GLint*);
typedef void (*PFN_glDeleteShader)(GLuint);
typedef void (*PFN_glDeleteProgram)(GLuint);
typedef void (*PFN_glUseProgram)(GLuint);
typedef GLint (*PFN_glGetUniformLocation)(GLuint, const GLchar*);
typedef void (*PFN_glUniform1i)(GLint, GLint);
typedef void (*PFN_glUniform1f)(GLint, GLfloat);
typedef void (*PFN_glActiveTexture)(GLenum);
typedef void (*PFN_glGenBuffers)(GLsizei, GLuint*);
typedef void (*PFN_glDeleteBuffers)(GLsizei, const GLuint*);
typedef void (*PFN_glBindBuffer)(GLenum, GLuint);
typedef void (*PFN_glBufferData)(GLenum, GLsizeiptr, const void*, GLenum);
typedef void (*PFN_glEnableVertexAttribArray)(GLuint);
typedef void (*PFN_glVertexAttribPointer)(GLuint, GLint, GLenum, GLboolean, GLsizei, const void*);
typedef void (*PFN_glGenVertexArrays)(GLsizei, GLuint*);
typedef void (*PFN_glDeleteVertexArrays)(GLsizei, const GLuint*);
typedef void (*PFN_glBindVertexArray)(GLuint);
typedef void (*PFN_glBindAttribLocation)(GLuint, GLuint, const GLchar*);
typedef void (*PFN_glEGLImageTargetTexture2DOES)(GLenum, void*);

typedef struct LanternState {
    SDL_Window* window;
    SDL_Renderer* renderer;
    SDL_Texture* texture;
    int tex_w;
    int tex_h;
    Uint32 tex_fmt;

    // Zero-copy OpenGL + CUDA / DRM_PRIME renderer state
    SDL_GLContext gl_ctx;
    bool gl_zerocopy;
    atomic_bool hw_gl_interop_ok;
    bool gl_is_nvidia;
    bool vsync;
    atomic_bool window_minimized;
    GLuint gl_prog;
    GLuint gl_vao;
    GLuint gl_vbo;
    GLuint gl_tex[3];
    GLuint osd_tex;
    atomic_bool osd_enabled;
    uint8_t osd_pixels[256 * 8];
    atomic_int win_dw;
    atomic_int win_dh;
    pthread_t render_thread;
    bool render_thread_started;
    int gl_tex_w;
    int gl_tex_h;
    int gl_tex_fmt;
    GLint loc_tex_y;
    GLint loc_tex_uv;
    GLint loc_tex_v;
    GLint loc_osd_tex;
    GLint loc_osd_on;
    GLint loc_mode;
    GLint loc_is_hdr;
    PFN_glCreateShader glCreateShader;
    PFN_glShaderSource glShaderSource;
    PFN_glCompileShader glCompileShader;
    PFN_glGetShaderiv glGetShaderiv;
    PFN_glCreateProgram glCreateProgram;
    PFN_glAttachShader glAttachShader;
    PFN_glLinkProgram glLinkProgram;
    PFN_glGetProgramiv glGetProgramiv;
    PFN_glDeleteShader glDeleteShader;
    PFN_glDeleteProgram glDeleteProgram;
    PFN_glUseProgram glUseProgram;
    PFN_glGetUniformLocation glGetUniformLocation;
    PFN_glUniform1i glUniform1i;
    PFN_glUniform1f glUniform1f;
    PFN_glActiveTexture glActiveTexture;
    PFN_glGenBuffers glGenBuffers;
    PFN_glDeleteBuffers glDeleteBuffers;
    PFN_glBindBuffer glBindBuffer;
    PFN_glBufferData glBufferData;
    PFN_glEnableVertexAttribArray glEnableVertexAttribArray;
    PFN_glVertexAttribPointer glVertexAttribPointer;
    PFN_glGenVertexArrays glGenVertexArrays;
    PFN_glDeleteVertexArrays glDeleteVertexArrays;
    PFN_glBindVertexArray glBindVertexArray;
    PFN_glBindAttribLocation glBindAttribLocation;
#ifdef __linux__
    PFN_glEGLImageTargetTexture2DOES glEGLImageTargetTexture2DOES;
    PFNEGLCREATEIMAGEKHRPROC eglCreateImageKHR;
    PFNEGLDESTROYIMAGEKHRPROC eglDestroyImageKHR;
#endif

    struct {
        bool valid;
        uintptr_t va_surface;
        int w;
        int h;
        bool is_10bit;
        void* imgs[2];
        uint64_t last_used;
    } drm_egl_cache[16];
    uint64_t drm_egl_tick;
    int last_vp_w;
    int last_vp_h;
    int last_gl_mode;
    int last_gl_hdr;

    LanternCudaApi cuda_api;
    CUgraphicsResource cuda_res[2];
    bool cuda_res_registered;

    // Video decode state (called from moonlight-common-c video thread)
    const AVCodec* codec;
    AVCodecContext* codec_ctx;
    AVBufferRef* hw_device_ctx;
    enum AVPixelFormat hw_pix_fmt;
    AVPacket* pkt;
    AVFrame* frame;
    AVFrame* decode_sw_frame;
    AVFrame* sw_frame;
    AVFrame* drm_frame;
    AVFrame* render_frame;
    struct SwsContext* sws_ctx;
    int sws_w;
    int sws_h;
    int sws_src_fmt;
    uint8_t* packet_buf;
    size_t packet_buf_cap;

    // Moonlight-style bounded Pacer ring (1 slot in low-latency !vsync mode, up to 3 in vsync mode)
    SDL_mutex* frame_lock;
    SDL_cond* frame_cond;
    AVFrame* pacer_ring[LANTERN_PACER_RING_CAP];
    int pacer_head;
    int pacer_count;

    // Audio state
    OpusMSDecoder* opus;
    SDL_AudioDeviceID audio_dev;
    int audio_channels;
    int audio_samples_per_frame;
    int audio_sample_rate;
    int16_t* pcm_buf;
    int16_t* stretch_buf;
    bool audio_prebuffering;

    // Input & controller state
    SDL_GameController* controllers[4];
    uint16_t controller_mask;
    bool relative_mouse;

    // Lifecycle & telemetry
    atomic_bool running;
    atomic_bool connected;
    atomic_bool hw_accel;
    atomic_bool zero_copy;
    atomic_int last_error;
    atomic_uint decode_fps;
    atomic_uint render_fps;
    atomic_uint_fast64_t dropped_frames;
    atomic_uint last_decode_us;
    atomic_uint host_latency_tenth_ms;
    atomic_uint last_render_us;
    atomic_uint frame_p50_us;
    atomic_uint frame_p99_us;
    atomic_uint cached_rtt_var_ms;

    uint64_t last_present_us;
    uint64_t target_frame_period_us;
    uint32_t frame_hist_us[256];
    uint32_t frame_hist_pos;
    uint32_t frame_hist_cnt;
    uint32_t decode_count_sec;
    uint64_t decode_sec_start_us;
} LanternState;

static LanternState g_state;
static pthread_mutex_t g_telem_lock = PTHREAD_MUTEX_INITIALIZER;

static uint64_t now_us(void) {
    return SDL_GetPerformanceCounter() * 1000000ULL / SDL_GetPerformanceFrequency();
}

static enum AVPixelFormat get_hw_format(AVCodecContext* ctx, const enum AVPixelFormat* pix_fmts) {
    (void)ctx;
    for (const enum AVPixelFormat* p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == g_state.hw_pix_fmt) {
            return *p;
        }
    }
    for (const enum AVPixelFormat* p = pix_fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p == AV_PIX_FMT_NV12 || *p == AV_PIX_FMT_YUV420P || *p == AV_PIX_FMT_P010LE) {
            atomic_store(&g_state.hw_accel, false);
            return *p;
        }
    }
    atomic_store(&g_state.hw_accel, false);
    return pix_fmts[0];
}

static bool init_hw_decoder(AVCodecContext* ctx, const AVCodec* codec) {
#ifdef _WIN32
    static const enum AVHWDeviceType win_first[] = {
        AV_HWDEVICE_TYPE_D3D11VA,
        AV_HWDEVICE_TYPE_CUDA,
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_NONE,
    };
    const enum AVHWDeviceType* candidates = win_first;
#elif defined(__APPLE__)
    static const enum AVHWDeviceType mac_first[] = {
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_HWDEVICE_TYPE_NONE,
    };
    const enum AVHWDeviceType* candidates = mac_first;
#else
    static const enum AVHWDeviceType cuda_first[] = {
        AV_HWDEVICE_TYPE_CUDA,
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_VDPAU,
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_HWDEVICE_TYPE_D3D11VA,
        AV_HWDEVICE_TYPE_NONE,
    };
    static const enum AVHWDeviceType vaapi_first[] = {
        AV_HWDEVICE_TYPE_VAAPI,
        AV_HWDEVICE_TYPE_CUDA,
        AV_HWDEVICE_TYPE_VDPAU,
        AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        AV_HWDEVICE_TYPE_D3D11VA,
        AV_HWDEVICE_TYPE_NONE,
    };
    const enum AVHWDeviceType* candidates =
        (g_state.gl_zerocopy && !g_state.gl_is_nvidia) ? vaapi_first : cuda_first;
#endif

    for (int i = 0; candidates[i] != AV_HWDEVICE_TYPE_NONE; i++) {
        enum AVHWDeviceType dev_type = candidates[i];
        enum AVPixelFormat found_fmt = AV_PIX_FMT_NONE;
        for (int idx = 0;; idx++) {
            const AVCodecHWConfig* cfg = avcodec_get_hw_config(codec, idx);
            if (!cfg) break;
            if ((cfg->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX) && cfg->device_type == dev_type) {
                found_fmt = cfg->pix_fmt;
                break;
            }
        }
        if (found_fmt == AV_PIX_FMT_NONE) continue;

        AVBufferRef* dev_ctx = NULL;
        int rc = -1;
        if (dev_type == AV_HWDEVICE_TYPE_VAAPI) {
            rc = av_hwdevice_ctx_create(&dev_ctx, dev_type, "/dev/dri/renderD128", NULL, 0);
        }
        if (rc != 0) {
            rc = av_hwdevice_ctx_create(&dev_ctx, dev_type, NULL, NULL, 0);
        }
        if (rc == 0) {
            g_state.hw_device_ctx = dev_ctx;
            g_state.hw_pix_fmt = found_fmt;
            ctx->hw_device_ctx = av_buffer_ref(dev_ctx);
            ctx->get_format = get_hw_format;
            atomic_store(&g_state.hw_accel, true);
            return true;
        }
    }
    atomic_store(&g_state.hw_accel, false);
    return false;
}

static int dr_setup(int videoFormat, int width, int height, int redrawRate, void* context, int drFlags) {
    (void)redrawRate;
    (void)context;
    (void)drFlags;

    enum AVCodecID codec_id = AV_CODEC_ID_H264;
    if (videoFormat & VIDEO_FORMAT_MASK_H265) {
        codec_id = AV_CODEC_ID_HEVC;
    } else if (videoFormat & VIDEO_FORMAT_MASK_AV1) {
        codec_id = AV_CODEC_ID_AV1;
    }

    g_state.codec = avcodec_find_decoder(codec_id);
    if (!g_state.codec) {
        fprintf(stderr, "Lantern: FFmpeg decoder not found for format 0x%x\n", videoFormat);
        return -1;
    }

    g_state.codec_ctx = avcodec_alloc_context3(g_state.codec);
    if (!g_state.codec_ctx) return -1;

    g_state.codec_ctx->width = width;
    g_state.codec_ctx->height = height;
    g_state.codec_ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    g_state.codec_ctx->flags2 |= AV_CODEC_FLAG2_FAST;

    if (!init_hw_decoder(g_state.codec_ctx, g_state.codec)) {
        g_state.codec_ctx->thread_count = 4;
        g_state.codec_ctx->thread_type = FF_THREAD_SLICE;
    } else {
        g_state.codec_ctx->thread_count = 1;
    }

    if (avcodec_open2(g_state.codec_ctx, g_state.codec, NULL) < 0) {
        if (g_state.hw_device_ctx) {
            avcodec_free_context(&g_state.codec_ctx);
            av_buffer_unref(&g_state.hw_device_ctx);
            g_state.hw_pix_fmt = AV_PIX_FMT_NONE;
            atomic_store(&g_state.hw_accel, false);
            g_state.codec_ctx = avcodec_alloc_context3(g_state.codec);
            if (g_state.codec_ctx) {
                g_state.codec_ctx->width = width;
                g_state.codec_ctx->height = height;
                g_state.codec_ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
                g_state.codec_ctx->flags2 |= AV_CODEC_FLAG2_FAST;
                g_state.codec_ctx->thread_count = 4;
                g_state.codec_ctx->thread_type = FF_THREAD_SLICE;
                if (avcodec_open2(g_state.codec_ctx, g_state.codec, NULL) < 0) {
                    avcodec_free_context(&g_state.codec_ctx);
                    return -1;
                }
            } else {
                return -1;
            }
        } else {
            fprintf(stderr, "Lantern: avcodec_open2 failed\n");
            avcodec_free_context(&g_state.codec_ctx);
            return -1;
        }
    }

    g_state.pkt = av_packet_alloc();
    g_state.frame = av_frame_alloc();
    g_state.decode_sw_frame = av_frame_alloc();
    g_state.sw_frame = av_frame_alloc();
    g_state.drm_frame = av_frame_alloc();
    g_state.render_frame = av_frame_alloc();
    for (int i = 0; i < LANTERN_PACER_RING_CAP; i++) {
        g_state.pacer_ring[i] = av_frame_alloc();
    }
    g_state.pacer_head = 0;
    g_state.pacer_count = 0;
    g_state.decode_sec_start_us = now_us();
    g_state.decode_count_sec = 0;

    return 0;
}

static void dr_start(void) {}

static void dr_stop(void) {}

static void dr_cleanup(void) {
    if (g_state.frame_lock) {
        SDL_LockMutex(g_state.frame_lock);
        for (int i = 0; i < LANTERN_PACER_RING_CAP; i++) {
            if (g_state.pacer_ring[i]) av_frame_unref(g_state.pacer_ring[i]);
        }
        g_state.pacer_head = 0;
        g_state.pacer_count = 0;
        SDL_UnlockMutex(g_state.frame_lock);
    }
    if (g_state.sws_ctx) {
        sws_freeContext(g_state.sws_ctx);
        g_state.sws_ctx = NULL;
    }
    if (g_state.pkt) av_packet_free(&g_state.pkt);
    if (g_state.frame) av_frame_free(&g_state.frame);
    if (g_state.decode_sw_frame) av_frame_free(&g_state.decode_sw_frame);
    if (g_state.sw_frame) av_frame_free(&g_state.sw_frame);
    if (g_state.drm_frame) av_frame_free(&g_state.drm_frame);
    if (g_state.render_frame) av_frame_free(&g_state.render_frame);
    for (int i = 0; i < LANTERN_PACER_RING_CAP; i++) {
        if (g_state.pacer_ring[i]) av_frame_free(&g_state.pacer_ring[i]);
    }
    if (g_state.codec_ctx) avcodec_free_context(&g_state.codec_ctx);
    if (g_state.hw_device_ctx) av_buffer_unref(&g_state.hw_device_ctx);
    free(g_state.packet_buf);
    g_state.packet_buf = NULL;
    g_state.packet_buf_cap = 0;
}

static int dr_submit_decode_unit(PDECODE_UNIT du) {
    if (!atomic_load(&g_state.running) || !g_state.codec_ctx) {
        return DR_OK;
    }
    if (!du || du->fullLength <= 0 || (size_t)du->fullLength > 16U * 1024U * 1024U) {
        return DR_NEED_IDR;
    }

    size_t req_cap = (size_t)du->fullLength + AV_INPUT_BUFFER_PADDING_SIZE;
    if (req_cap > g_state.packet_buf_cap) {
        size_t new_cap = req_cap + 4096;
        uint8_t* resized = (uint8_t*)realloc(g_state.packet_buf, new_cap);
        if (!resized) return DR_NEED_IDR;
        g_state.packet_buf = resized;
        g_state.packet_buf_cap = new_cap;
    }

    size_t offset = 0;
    for (PLENTRY entry = du->bufferList; entry != NULL; entry = entry->next) {
        if (!entry->data || entry->length <= 0 || offset + (size_t)entry->length > (size_t)du->fullLength) {
            return DR_NEED_IDR;
        }
        memcpy(g_state.packet_buf + offset, entry->data, (size_t)entry->length);
        offset += (size_t)entry->length;
    }
    if (offset != (size_t)du->fullLength) {
        return DR_NEED_IDR;
    }
    memset(g_state.packet_buf + offset, 0, AV_INPUT_BUFFER_PADDING_SIZE);

    uint64_t t0 = now_us();
    av_packet_unref(g_state.pkt);
    g_state.pkt->data = g_state.packet_buf;
    g_state.pkt->size = du->fullLength;

    if (avcodec_send_packet(g_state.codec_ctx, g_state.pkt) < 0) {
        return DR_NEED_IDR;
    }

    bool emitted = false;
    int ret = 0;
    while ((ret = avcodec_receive_frame(g_state.codec_ctx, g_state.frame)) == 0) {
        if ((g_state.frame->flags & AV_FRAME_FLAG_CORRUPT) || g_state.frame->decode_error_flags != 0) {
            av_frame_unref(g_state.frame);
            return DR_NEED_IDR;
        }

        AVFrame* ready = g_state.frame;
        bool keep_gpu_surface = g_state.gl_zerocopy && atomic_load(&g_state.hw_gl_interop_ok) &&
            (g_state.frame->format == AV_PIX_FMT_CUDA ||
             g_state.frame->format == AV_PIX_FMT_VAAPI ||
             g_state.frame->format == AV_PIX_FMT_DRM_PRIME);

        if (!keep_gpu_surface && g_state.hw_device_ctx && g_state.frame->format == g_state.hw_pix_fmt) {
            av_frame_unref(g_state.decode_sw_frame);
            if (av_hwframe_transfer_data(g_state.decode_sw_frame, g_state.frame, 0) < 0) {
                av_frame_unref(g_state.frame);
                continue;
            }
            ready = g_state.decode_sw_frame;
        }

        uint64_t t1 = now_us();
        uint32_t dec_us = (uint32_t)(t1 - t0);
        atomic_store(&g_state.last_decode_us, dec_us);
        atomic_store(&g_state.host_latency_tenth_ms, du->frameHostProcessingLatency);

        g_state.decode_count_sec++;
        if (t1 - g_state.decode_sec_start_us >= 1000000ULL) {
            atomic_store(&g_state.decode_fps, g_state.decode_count_sec);
            g_state.decode_count_sec = 0;
            g_state.decode_sec_start_us = t1;
        }

        // Moonlight-style bounded Pacer ring: 1 slot in low-latency (!vsync) mode, up to 3 in vsync mode.
        int max_cap = g_state.vsync ? LANTERN_PACER_RING_CAP : 1;
        SDL_LockMutex(g_state.frame_lock);
        if (g_state.pacer_count >= max_cap) {
            int drop_idx = g_state.pacer_head;
            av_frame_unref(g_state.pacer_ring[drop_idx]);
            g_state.pacer_head = (g_state.pacer_head + 1) % LANTERN_PACER_RING_CAP;
            g_state.pacer_count--;
            atomic_fetch_add(&g_state.dropped_frames, 1);
        }
        int write_idx = (g_state.pacer_head + g_state.pacer_count) % LANTERN_PACER_RING_CAP;
        av_frame_unref(g_state.pacer_ring[write_idx]);
        av_frame_move_ref(g_state.pacer_ring[write_idx], ready);
        g_state.pacer_count++;
        if (g_state.frame_cond) SDL_CondSignal(g_state.frame_cond);
        SDL_UnlockMutex(g_state.frame_lock);

        av_frame_unref(g_state.frame);
        emitted = true;
    }

    if (!emitted && ret != AVERROR(EAGAIN) && ret != AVERROR_EOF) {
        return DR_NEED_IDR;
    }
    return DR_OK;
}

static int ar_init(int audioConfiguration, const POPUS_MULTISTREAM_CONFIGURATION opusConfig, void* context, int arFlags) {
    (void)audioConfiguration;
    (void)context;
    (void)arFlags;

    int err = 0;
    g_state.opus = opus_multistream_decoder_create(
        opusConfig->sampleRate,
        opusConfig->channelCount,
        opusConfig->streams,
        opusConfig->coupledStreams,
        opusConfig->mapping,
        &err
    );
    if (!g_state.opus || err != OPUS_OK) {
        return -1;
    }

    g_state.audio_channels = opusConfig->channelCount;
    g_state.audio_samples_per_frame = opusConfig->samplesPerFrame;
    g_state.audio_sample_rate = opusConfig->sampleRate > 0 ? opusConfig->sampleRate : 48000;
    g_state.pcm_buf = (int16_t*)malloc((size_t)opusConfig->samplesPerFrame * (size_t)opusConfig->channelCount * sizeof(int16_t));
    g_state.stretch_buf = (int16_t*)malloc(((size_t)opusConfig->samplesPerFrame + 4) * (size_t)opusConfig->channelCount * sizeof(int16_t));
    if (!g_state.pcm_buf || !g_state.stretch_buf) {
        free(g_state.pcm_buf);
        free(g_state.stretch_buf);
        g_state.pcm_buf = NULL;
        g_state.stretch_buf = NULL;
        opus_multistream_decoder_destroy(g_state.opus);
        g_state.opus = NULL;
        return -1;
    }

    SDL_AudioSpec want;
    SDL_zero(want);
    want.freq = g_state.audio_sample_rate;
    want.format = AUDIO_S16SYS;
    want.channels = (Uint8)opusConfig->channelCount;
    want.samples = (Uint16)(opusConfig->samplesPerFrame > 240 ? opusConfig->samplesPerFrame : 240);

    g_state.audio_dev = SDL_OpenAudioDevice(NULL, 0, &want, NULL, 0);
    if (g_state.audio_dev == 0) {
        free(g_state.pcm_buf);
        free(g_state.stretch_buf);
        g_state.pcm_buf = NULL;
        g_state.stretch_buf = NULL;
        opus_multistream_decoder_destroy(g_state.opus);
        g_state.opus = NULL;
        return -1;
    }
    g_state.audio_prebuffering = true;
    SDL_PauseAudioDevice(g_state.audio_dev, 1);
    return 0;
}

static void ar_start(void) {}

static void ar_stop(void) {
    if (g_state.audio_dev != 0) {
        SDL_PauseAudioDevice(g_state.audio_dev, 1);
        SDL_ClearQueuedAudio(g_state.audio_dev);
        g_state.audio_prebuffering = true;
    }
}

static void ar_cleanup(void) {
    if (g_state.audio_dev != 0) {
        SDL_CloseAudioDevice(g_state.audio_dev);
        g_state.audio_dev = 0;
    }
    if (g_state.opus) {
        opus_multistream_decoder_destroy(g_state.opus);
        g_state.opus = NULL;
    }
    free(g_state.pcm_buf);
    g_state.pcm_buf = NULL;
    free(g_state.stretch_buf);
    g_state.stretch_buf = NULL;
}

static void ar_decode_and_play(char* sampleData, int sampleLength) {
    if (!g_state.opus || g_state.audio_dev == 0 || !g_state.pcm_buf) return;

    int decoded = opus_multistream_decode(
        g_state.opus,
        (const unsigned char*)sampleData,
        sampleLength,
        g_state.pcm_buf,
        g_state.audio_samples_per_frame,
        0
    );
    if (decoded <= 0) return;

    uint32_t rate = g_state.audio_sample_rate > 0 ? (uint32_t)g_state.audio_sample_rate : 48000U;
    uint32_t ch = g_state.audio_channels > 0 ? (uint32_t)g_state.audio_channels : 2U;
    uint32_t bytes_per_ms = (rate * ch * 2U) / 1000U;
    if (bytes_per_ms == 0) bytes_per_ms = 192U;

    uint32_t rtt_var = atomic_load(&g_state.cached_rtt_var_ms);
    uint32_t jitter_pad = rtt_var * 2U;
    if (jitter_pad > 25U) jitter_pad = 25U;
    uint32_t target_ms = 15U + jitter_pad; // 15 ms LAN -> up to 40 ms jittery Wi-Fi/WAN

    uint32_t queued = SDL_GetQueuedAudioSize(g_state.audio_dev);
    if (g_state.audio_prebuffering) {
        if (queued + (uint32_t)(decoded * (int)ch * 2) >= target_ms * bytes_per_ms) {
            g_state.audio_prebuffering = false;
            SDL_PauseAudioDevice(g_state.audio_dev, 0);
        }
    }

    if (queued > 100U * bytes_per_ms) {
        return; // Hard ceiling (>100ms stall)
    }

    const int16_t* out_ptr = g_state.pcm_buf;
    int out_samples = decoded;

    if (g_state.stretch_buf && decoded > 16 && queued > (target_ms + 20U) * bytes_per_ms) {
        // Click-free drift trim: remove 1 sample at frame midpoint via linear blend
        int mid = decoded / 2;
        memcpy(g_state.stretch_buf, g_state.pcm_buf, (size_t)mid * (size_t)ch * sizeof(int16_t));
        for (uint32_t c = 0; c < ch; c++) {
            int32_t s = ((int32_t)g_state.pcm_buf[mid * (int)ch + (int)c] +
                         (int32_t)g_state.pcm_buf[(mid + 1) * (int)ch + (int)c]) / 2;
            g_state.stretch_buf[mid * (int)ch + (int)c] = (int16_t)s;
        }
        int tail = decoded - mid - 2;
        if (tail > 0) {
            memcpy(
                g_state.stretch_buf + (mid + 1) * (int)ch,
                g_state.pcm_buf + (mid + 2) * (int)ch,
                (size_t)tail * (size_t)ch * sizeof(int16_t)
            );
        }
        out_ptr = g_state.stretch_buf;
        out_samples = decoded - 1;
    } else if (g_state.stretch_buf && !g_state.audio_prebuffering && decoded > 16 && queued < 5U * bytes_per_ms) {
        // Click-free underrun cushion: insert 1 interpolated sample at midpoint
        int mid = decoded / 2;
        memcpy(g_state.stretch_buf, g_state.pcm_buf, (size_t)(mid + 1) * (size_t)ch * sizeof(int16_t));
        for (uint32_t c = 0; c < ch; c++) {
            int32_t s = ((int32_t)g_state.pcm_buf[mid * (int)ch + (int)c] +
                         (int32_t)g_state.pcm_buf[(mid + 1) * (int)ch + (int)c]) / 2;
            g_state.stretch_buf[(mid + 1) * (int)ch + (int)c] = (int16_t)s;
        }
        int tail = decoded - mid - 1;
        if (tail > 0) {
            memcpy(
                g_state.stretch_buf + (mid + 2) * (int)ch,
                g_state.pcm_buf + (mid + 1) * (int)ch,
                (size_t)tail * (size_t)ch * sizeof(int16_t)
            );
        }
        out_ptr = g_state.stretch_buf;
        out_samples = decoded + 1;
    }

    SDL_QueueAudio(g_state.audio_dev, out_ptr, (Uint32)(out_samples * (int)ch * (int)sizeof(int16_t)));
}

static void cl_connection_started(void) {
    pthread_mutex_lock(&g_telem_lock);
    atomic_store(&g_state.connected, true);
    pthread_mutex_unlock(&g_telem_lock);
}

static void cl_connection_terminated(int errorCode) {
    pthread_mutex_lock(&g_telem_lock);
    atomic_store(&g_state.connected, false);
    pthread_mutex_unlock(&g_telem_lock);
    atomic_store(&g_state.last_error, errorCode);
    atomic_store(&g_state.running, false);
    if (g_state.frame_cond) SDL_CondBroadcast(g_state.frame_cond);
}

static void cl_rumble(unsigned short controllerNumber, unsigned short lowFreqMotor, unsigned short highFreqMotor) {
    if (controllerNumber < 4 && g_state.controllers[controllerNumber]) {
        SDL_GameControllerRumble(g_state.controllers[controllerNumber], lowFreqMotor, highFreqMotor, 500);
    }
}

static void cl_stage_starting(int stage) {
    fprintf(stderr, "[lantern-client] stage starting: %s (%d)\n", LiGetStageName(stage), stage);
}

static void cl_stage_failed(int stage, int errorCode) {
    fprintf(stderr, "[lantern-client] stage FAILED: %s (%d) err=%d\n", LiGetStageName(stage), stage, errorCode);
}

static void cl_log_message(const char* format, ...) {
    va_list ap;
    va_start(ap, format);
    vfprintf(stderr, format, ap);
    va_end(ap);
}

static short sdl_scancode_to_vk(SDL_Scancode sc, bool* extended) {
    *extended = false;
    switch (sc) {
        case SDL_SCANCODE_BACKSPACE: return 0x08;
        case SDL_SCANCODE_TAB: return 0x09;
        case SDL_SCANCODE_RETURN: return 0x0D;
        case SDL_SCANCODE_KP_ENTER: *extended = true; return 0x0D;
        case SDL_SCANCODE_ESCAPE: return 0x1B;
        case SDL_SCANCODE_SPACE: return 0x20;
        case SDL_SCANCODE_PAGEUP: *extended = true; return 0x21;
        case SDL_SCANCODE_PAGEDOWN: *extended = true; return 0x22;
        case SDL_SCANCODE_END: *extended = true; return 0x23;
        case SDL_SCANCODE_HOME: *extended = true; return 0x24;
        case SDL_SCANCODE_LEFT: *extended = true; return 0x25;
        case SDL_SCANCODE_UP: *extended = true; return 0x26;
        case SDL_SCANCODE_RIGHT: *extended = true; return 0x27;
        case SDL_SCANCODE_DOWN: *extended = true; return 0x28;
        case SDL_SCANCODE_INSERT: *extended = true; return 0x2D;
        case SDL_SCANCODE_DELETE: *extended = true; return 0x2E;
        case SDL_SCANCODE_LSHIFT: return 0xA0;
        case SDL_SCANCODE_RSHIFT: return 0xA1;
        case SDL_SCANCODE_LCTRL: return 0xA2;
        case SDL_SCANCODE_RCTRL: *extended = true; return 0xA3;
        case SDL_SCANCODE_LALT: return 0xA4;
        case SDL_SCANCODE_RALT: *extended = true; return 0xA5;
        case SDL_SCANCODE_LGUI: *extended = true; return 0x5B;
        case SDL_SCANCODE_RGUI: *extended = true; return 0x5C;
        case SDL_SCANCODE_MINUS: return 0xBD;
        case SDL_SCANCODE_EQUALS: return 0xBB;
        case SDL_SCANCODE_LEFTBRACKET: return 0xDB;
        case SDL_SCANCODE_RIGHTBRACKET: return 0xDD;
        case SDL_SCANCODE_BACKSLASH: return 0xDC;
        case SDL_SCANCODE_SEMICOLON: return 0xBA;
        case SDL_SCANCODE_APOSTROPHE: return 0xDE;
        case SDL_SCANCODE_GRAVE: return 0xC0;
        case SDL_SCANCODE_COMMA: return 0xBC;
        case SDL_SCANCODE_PERIOD: return 0xBE;
        case SDL_SCANCODE_SLASH: return 0xBF;
        case SDL_SCANCODE_CAPSLOCK: return 0x14;
        default: break;
    }
    if (sc >= SDL_SCANCODE_A && sc <= SDL_SCANCODE_Z) {
        return (short)(0x41 + (sc - SDL_SCANCODE_A));
    }
    if (sc >= SDL_SCANCODE_1 && sc <= SDL_SCANCODE_9) {
        return (short)(0x31 + (sc - SDL_SCANCODE_1));
    }
    if (sc == SDL_SCANCODE_0) return 0x30;
    if (sc >= SDL_SCANCODE_F1 && sc <= SDL_SCANCODE_F12) {
        return (short)(0x70 + (sc - SDL_SCANCODE_F1));
    }
    return 0;
}

static char sdl_modifiers_to_ml(Uint16 mod) {
    char out = 0;
    if (mod & KMOD_SHIFT) out |= MODIFIER_SHIFT;
    if (mod & KMOD_CTRL) out |= MODIFIER_CTRL;
    if (mod & KMOD_ALT) out |= MODIFIER_ALT;
    if (mod & KMOD_GUI) out |= MODIFIER_META;
    return out;
}

static int sdl_button_to_ml(Uint8 button) {
    switch (button) {
        case SDL_BUTTON_LEFT: return BUTTON_LEFT;
        case SDL_BUTTON_MIDDLE: return BUTTON_MIDDLE;
        case SDL_BUTTON_RIGHT: return BUTTON_RIGHT;
        case SDL_BUTTON_X1: return BUTTON_X1;
        case SDL_BUTTON_X2: return BUTTON_X2;
        default: return 0;
    }
}

static void send_controller_state(int idx) {
    SDL_GameController* gc = g_state.controllers[idx];
    if (!gc) return;

    int flags = 0;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_A)) flags |= A_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_B)) flags |= B_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_X)) flags |= X_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_Y)) flags |= Y_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_DPAD_UP)) flags |= UP_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_DPAD_DOWN)) flags |= DOWN_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_DPAD_LEFT)) flags |= LEFT_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_DPAD_RIGHT)) flags |= RIGHT_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_LEFTSHOULDER)) flags |= LB_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_RIGHTSHOULDER)) flags |= RB_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_START)) flags |= PLAY_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_BACK)) flags |= BACK_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_LEFTSTICK)) flags |= LS_CLK_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_RIGHTSTICK)) flags |= RS_CLK_FLAG;
    if (SDL_GameControllerGetButton(gc, SDL_CONTROLLER_BUTTON_GUIDE)) flags |= SPECIAL_FLAG;

    Uint8 lt = (Uint8)(SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_TRIGGERLEFT) >> 7);
    Uint8 rt = (Uint8)(SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_TRIGGERRIGHT) >> 7);
    Sint16 lx = SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_LEFTX);
    Sint16 ly = (Sint16)(-SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_LEFTY));
    Sint16 rx = SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_RIGHTX);
    Sint16 ry = (Sint16)(-SDL_GameControllerGetAxis(gc, SDL_CONTROLLER_AXIS_RIGHTY));

    LiSendMultiControllerEvent((short)idx, (short)g_state.controller_mask, flags, lt, rt, lx, ly, rx, ry);
}

static const char* k_vert_src =
    "#version 120\n"
    "attribute vec2 a_pos;\n"
    "attribute vec2 a_uv;\n"
    "varying vec2 v_uv;\n"
    "void main() {\n"
    "  v_uv = a_uv;\n"
    "  gl_Position = vec4(a_pos, 0.0, 1.0);\n"
    "}\n";

static const char* k_frag_src =
    "#version 120\n"
    "varying vec2 v_uv;\n"
    "uniform sampler2D u_tex_y;\n"
    "uniform sampler2D u_tex_uv;\n"
    "uniform sampler2D u_tex_v;\n"
    "uniform sampler2D u_osd_tex;\n"
    "uniform int u_osd_on;\n"
    "uniform int u_mode;\n"    /* 0 = NV12/P010 2-plane, 1 = IYUV 3-plane */
    "uniform int u_is_hdr;\n"  /* 1 = BT.2020 PQ ST.2084 tone-mapped to sRGB */
    "vec3 pq_to_linear(vec3 pq) {\n"
    "  const float m1 = 0.1593017578125;\n"
    "  const float m2 = 78.84375;\n"
    "  const float c1 = 0.8359375;\n"
    "  const float c2 = 18.8515625;\n"
    "  const float c3 = 18.6875;\n"
    "  vec3 p = pow(max(pq, vec3(0.0)), vec3(1.0 / m2));\n"
    "  vec3 num = max(p - vec3(c1), vec3(0.0));\n"
    "  vec3 den = vec3(c2) - vec3(c3) * p;\n"
    "  return pow(num / max(den, vec3(1e-6)), vec3(1.0 / m1));\n"
    "}\n"
    "void main() {\n"
    "  float y = texture2D(u_tex_y, v_uv).r;\n"
    "  vec2 uv = (u_mode == 0)\n"
    "    ? texture2D(u_tex_uv, v_uv).rg\n"
    "    : vec2(texture2D(u_tex_uv, v_uv).r, texture2D(u_tex_v, v_uv).r);\n"
    "  vec3 out_rgb;\n"
    "  if (u_is_hdr == 1) {\n"
    "    float yn = (y - 0.06256) * 1.1678;\n"
    "    float u = (uv.x - 0.5) * 1.1417;\n"
    "    float v = (uv.y - 0.5) * 1.1417;\n"
    "    vec3 pq_rgb = clamp(vec3(\n"
    "      yn + 1.4746 * v,\n"
    "      yn - 0.16455 * u - 0.57135 * v,\n"
    "      yn + 1.8814 * u\n"
    "    ), 0.0, 1.0);\n"
    "    vec3 lin2020 = pq_to_linear(pq_rgb) * 12.0;\n"
    "    vec3 lin709 = max(vec3(\n"
    "      1.6605 * lin2020.r - 0.5876 * lin2020.g - 0.0728 * lin2020.b,\n"
    "     -0.1246 * lin2020.r + 1.1329 * lin2020.g - 0.0083 * lin2020.b,\n"
    "     -0.0182 * lin2020.r - 0.1006 * lin2020.g + 1.1187 * lin2020.b\n"
    "    ), 0.0);\n"
    "    vec3 tm = (lin709 * (2.51 * lin709 + 0.03)) / (lin709 * (2.43 * lin709 + 0.59) + 0.14);\n"
    "    out_rgb = pow(clamp(tm, 0.0, 1.0), vec3(1.0 / 2.2));\n"
    "  } else {\n"
    "    float yn = (y - 0.062745) * 1.164383;\n"
    "    float u = uv.x - 0.5;\n"
    "    float v = uv.y - 0.5;\n"
    "    out_rgb = clamp(vec3(\n"
    "      yn + 1.792741 * v,\n"
    "      yn - 0.213249 * u - 0.532909 * v,\n"
    "      yn + 2.112402 * u\n"
    "    ), 0.0, 1.0);\n"
    "  }\n"
    "  if (u_osd_on == 1 && v_uv.x < 0.42 && v_uv.y < 0.04) {\n"
    "    float px = texture2D(u_osd_tex, vec2(v_uv.x / 0.42, v_uv.y / 0.04)).r;\n"
    "    out_rgb = mix(out_rgb * 0.35, vec3(0.25, 1.0, 0.55), px);\n"
    "  }\n"
    "  gl_FragColor = vec4(out_rgb, 1.0);\n"
    "}\n";

static GLuint compile_gl_shader(GLenum type, const char* src) {
    GLuint s = g_state.glCreateShader(type);
    if (!s) return 0;
    g_state.glShaderSource(s, 1, &src, NULL);
    g_state.glCompileShader(s);
    GLint ok = 0;
    g_state.glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        g_state.glDeleteShader(s);
        return 0;
    }
    return s;
}

static bool init_gl_renderer(bool vsync) {
    g_state.gl_ctx = SDL_GL_CreateContext(g_state.window);
    if (!g_state.gl_ctx) return false;
    SDL_GL_MakeCurrent(g_state.window, g_state.gl_ctx);
    const char* vdrv = SDL_GetCurrentVideoDriver();
    bool is_wayland = (vdrv && strcmp(vdrv, "wayland") == 0);
    // On Wayland, SwapInterval(0) prevents compositor swap blocking/occluded hangs while preserving tear-free FIFO.
    SDL_GL_SetSwapInterval((vsync && !is_wayland) ? 1 : 0);

    g_state.glCreateShader = (PFN_glCreateShader)SDL_GL_GetProcAddress("glCreateShader");
    g_state.glShaderSource = (PFN_glShaderSource)SDL_GL_GetProcAddress("glShaderSource");
    g_state.glCompileShader = (PFN_glCompileShader)SDL_GL_GetProcAddress("glCompileShader");
    g_state.glGetShaderiv = (PFN_glGetShaderiv)SDL_GL_GetProcAddress("glGetShaderiv");
    g_state.glCreateProgram = (PFN_glCreateProgram)SDL_GL_GetProcAddress("glCreateProgram");
    g_state.glAttachShader = (PFN_glAttachShader)SDL_GL_GetProcAddress("glAttachShader");
    g_state.glLinkProgram = (PFN_glLinkProgram)SDL_GL_GetProcAddress("glLinkProgram");
    g_state.glGetProgramiv = (PFN_glGetProgramiv)SDL_GL_GetProcAddress("glGetProgramiv");
    g_state.glDeleteShader = (PFN_glDeleteShader)SDL_GL_GetProcAddress("glDeleteShader");
    g_state.glDeleteProgram = (PFN_glDeleteProgram)SDL_GL_GetProcAddress("glDeleteProgram");
    g_state.glUseProgram = (PFN_glUseProgram)SDL_GL_GetProcAddress("glUseProgram");
    g_state.glGetUniformLocation = (PFN_glGetUniformLocation)SDL_GL_GetProcAddress("glGetUniformLocation");
    g_state.glUniform1i = (PFN_glUniform1i)SDL_GL_GetProcAddress("glUniform1i");
    g_state.glUniform1f = (PFN_glUniform1f)SDL_GL_GetProcAddress("glUniform1f");
    g_state.glActiveTexture = (PFN_glActiveTexture)SDL_GL_GetProcAddress("glActiveTexture");
    g_state.glGenBuffers = (PFN_glGenBuffers)SDL_GL_GetProcAddress("glGenBuffers");
    g_state.glDeleteBuffers = (PFN_glDeleteBuffers)SDL_GL_GetProcAddress("glDeleteBuffers");
    g_state.glBindBuffer = (PFN_glBindBuffer)SDL_GL_GetProcAddress("glBindBuffer");
    g_state.glBufferData = (PFN_glBufferData)SDL_GL_GetProcAddress("glBufferData");
    g_state.glEnableVertexAttribArray = (PFN_glEnableVertexAttribArray)SDL_GL_GetProcAddress("glEnableVertexAttribArray");
    g_state.glVertexAttribPointer = (PFN_glVertexAttribPointer)SDL_GL_GetProcAddress("glVertexAttribPointer");
    g_state.glGenVertexArrays = (PFN_glGenVertexArrays)SDL_GL_GetProcAddress("glGenVertexArrays");
    g_state.glDeleteVertexArrays = (PFN_glDeleteVertexArrays)SDL_GL_GetProcAddress("glDeleteVertexArrays");
    g_state.glBindVertexArray = (PFN_glBindVertexArray)SDL_GL_GetProcAddress("glBindVertexArray");
    g_state.glBindAttribLocation = (PFN_glBindAttribLocation)SDL_GL_GetProcAddress("glBindAttribLocation");
#ifdef __linux__
    g_state.glEGLImageTargetTexture2DOES =
        (PFN_glEGLImageTargetTexture2DOES)SDL_GL_GetProcAddress("glEGLImageTargetTexture2DOES");
    g_state.eglCreateImageKHR = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
    g_state.eglDestroyImageKHR = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
#endif

    if (!g_state.glCreateShader || !g_state.glCreateProgram || !g_state.glGenBuffers ||
        !g_state.glActiveTexture || !g_state.glEnableVertexAttribArray) {
        SDL_GL_DeleteContext(g_state.gl_ctx);
        g_state.gl_ctx = NULL;
        return false;
    }

    GLuint vs = compile_gl_shader(GL_VERTEX_SHADER, k_vert_src);
    GLuint fs = compile_gl_shader(GL_FRAGMENT_SHADER, k_frag_src);
    if (!vs || !fs) {
        if (vs) g_state.glDeleteShader(vs);
        if (fs) g_state.glDeleteShader(fs);
        SDL_GL_DeleteContext(g_state.gl_ctx);
        g_state.gl_ctx = NULL;
        return false;
    }

    g_state.gl_prog = g_state.glCreateProgram();
    g_state.glAttachShader(g_state.gl_prog, vs);
    g_state.glAttachShader(g_state.gl_prog, fs);
    if (g_state.glBindAttribLocation) {
        g_state.glBindAttribLocation(g_state.gl_prog, 0, "a_pos");
        g_state.glBindAttribLocation(g_state.gl_prog, 1, "a_uv");
    }
    g_state.glLinkProgram(g_state.gl_prog);
    g_state.glDeleteShader(vs);
    g_state.glDeleteShader(fs);

    GLint linked = 0;
    g_state.glGetProgramiv(g_state.gl_prog, GL_LINK_STATUS, &linked);
    if (!linked) {
        g_state.glDeleteProgram(g_state.gl_prog);
        g_state.gl_prog = 0;
        SDL_GL_DeleteContext(g_state.gl_ctx);
        g_state.gl_ctx = NULL;
        return false;
    }

    g_state.loc_tex_y = g_state.glGetUniformLocation(g_state.gl_prog, "u_tex_y");
    g_state.loc_tex_uv = g_state.glGetUniformLocation(g_state.gl_prog, "u_tex_uv");
    g_state.loc_tex_v = g_state.glGetUniformLocation(g_state.gl_prog, "u_tex_v");
    g_state.loc_osd_tex = g_state.glGetUniformLocation(g_state.gl_prog, "u_osd_tex");
    g_state.loc_osd_on = g_state.glGetUniformLocation(g_state.gl_prog, "u_osd_on");
    g_state.loc_mode = g_state.glGetUniformLocation(g_state.gl_prog, "u_mode");
    g_state.loc_is_hdr = g_state.glGetUniformLocation(g_state.gl_prog, "u_is_hdr");
    const char* gl_vendor = (const char*)glGetString(GL_VENDOR);
    g_state.gl_is_nvidia = (gl_vendor && strstr(gl_vendor, "NVIDIA") != NULL);

    static const float quad_verts[16] = {
        -1.0f,  1.0f, 0.0f, 0.0f,
        -1.0f, -1.0f, 0.0f, 1.0f,
         1.0f,  1.0f, 1.0f, 0.0f,
         1.0f, -1.0f, 1.0f, 1.0f,
    };
    if (g_state.glGenVertexArrays && g_state.glBindVertexArray) {
        g_state.glGenVertexArrays(1, &g_state.gl_vao);
        g_state.glBindVertexArray(g_state.gl_vao);
    }
    g_state.glGenBuffers(1, &g_state.gl_vbo);
    g_state.glBindBuffer(GL_ARRAY_BUFFER, g_state.gl_vbo);
    g_state.glBufferData(GL_ARRAY_BUFFER, sizeof(quad_verts), quad_verts, GL_STATIC_DRAW);
    g_state.glEnableVertexAttribArray(0);
    g_state.glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)0);
    g_state.glEnableVertexAttribArray(1);
    g_state.glVertexAttribPointer(1, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)(2 * sizeof(float)));
    g_state.glUseProgram(g_state.gl_prog);
    g_state.glUniform1i(g_state.loc_tex_y, 0);
    g_state.glUniform1i(g_state.loc_tex_uv, 1);
    g_state.glUniform1i(g_state.loc_tex_v, 2);
    g_state.glUniform1i(g_state.loc_osd_tex, 3);
    g_state.glUniform1i(g_state.loc_osd_on, 0);
    g_state.last_gl_mode = -1;
    g_state.last_gl_hdr = -1;
    g_state.last_vp_w = -1;
    g_state.last_vp_h = -1;
    int dw = 0, dh = 0;
    SDL_GL_GetDrawableSize(g_state.window, &dw, &dh);
    atomic_store(&g_state.win_dw, dw);
    atomic_store(&g_state.win_dh, dh);
    glGenTextures(3, g_state.gl_tex);
    glGenTextures(1, &g_state.osd_tex);
    glBindTexture(GL_TEXTURE_2D, g_state.osd_tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
    memset(g_state.osd_pixels, 0, sizeof(g_state.osd_pixels));
    glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, 256, 8, 0, GL_RED, GL_UNSIGNED_BYTE, g_state.osd_pixels);
    for (int i = 0; i < 3; i++) {
        glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[i]);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    }
    g_state.gl_zerocopy = true;
    atomic_store(&g_state.hw_gl_interop_ok, true);
    SDL_GL_MakeCurrent(g_state.window, NULL);
    return true;
}

static void unregister_cuda_gl_textures(AVCUDADeviceContext* cctx) {
    if (!g_state.cuda_res_registered || !cctx) return;
    CUcontext dummy = NULL;
    if (g_state.cuda_api.cuCtxPushCurrent(cctx->cuda_ctx) == CUDA_SUCCESS) {
        for (int i = 0; i < 2; i++) {
            if (g_state.cuda_res[i]) {
                g_state.cuda_api.cuGraphicsUnregisterResource(g_state.cuda_res[i]);
                g_state.cuda_res[i] = NULL;
            }
        }
        g_state.cuda_api.cuCtxPopCurrent(&dummy);
    }
    g_state.cuda_res_registered = false;
}

static void clear_drm_egl_cache(void) {
#ifdef __linux__
    if (!g_state.eglDestroyImageKHR) return;
    EGLDisplay edpy = eglGetCurrentDisplay();
    for (int i = 0; i < 16; i++) {
        if (g_state.drm_egl_cache[i].valid) {
            if (edpy != EGL_NO_DISPLAY) {
                for (int l = 0; l < 2; l++) {
                    if (g_state.drm_egl_cache[i].imgs[l]) {
                        g_state.eglDestroyImageKHR(edpy, (EGLImageKHR)g_state.drm_egl_cache[i].imgs[l]);
                    }
                }
            }
            memset(&g_state.drm_egl_cache[i], 0, sizeof(g_state.drm_egl_cache[i]));
        }
    }
#endif
}

static void destroy_gl_renderer(void) {
    if (!g_state.gl_ctx) return;
    SDL_GL_MakeCurrent(g_state.window, g_state.gl_ctx);
    clear_drm_egl_cache();
    if (g_state.hw_device_ctx && g_state.cuda_res_registered) {
        AVHWDeviceContext* dctx = (AVHWDeviceContext*)g_state.hw_device_ctx->data;
        if (dctx && dctx->type == AV_HWDEVICE_TYPE_CUDA) {
            unregister_cuda_gl_textures((AVCUDADeviceContext*)dctx->hwctx);
        }
    }
    clear_drm_egl_cache();
    lantern_cuda_unload(&g_state.cuda_api);
    glDeleteTextures(3, g_state.gl_tex);
    if (g_state.osd_tex) glDeleteTextures(1, &g_state.osd_tex);
    if (g_state.gl_vbo) g_state.glDeleteBuffers(1, &g_state.gl_vbo);
    if (g_state.gl_vao && g_state.glDeleteVertexArrays) g_state.glDeleteVertexArrays(1, &g_state.gl_vao);
    if (g_state.gl_prog) g_state.glDeleteProgram(g_state.gl_prog);
    SDL_GL_DeleteContext(g_state.gl_ctx);
    g_state.gl_ctx = NULL;
    g_state.gl_zerocopy = false;
}

static void ensure_gl_textures(int w, int h, int fmt, bool is_10bit) {
    if (g_state.gl_tex_w == w && g_state.gl_tex_h == h && g_state.gl_tex_fmt == fmt) return;
    if (g_state.hw_device_ctx && g_state.cuda_res_registered) {
        AVHWDeviceContext* dctx = (AVHWDeviceContext*)g_state.hw_device_ctx->data;
        if (dctx && dctx->type == AV_HWDEVICE_TYPE_CUDA) {
            unregister_cuda_gl_textures((AVCUDADeviceContext*)dctx->hwctx);
        }
    }
    clear_drm_egl_cache();

    GLint y_ifmt = is_10bit ? GL_R16 : GL_R8;
    GLenum y_type = is_10bit ? GL_UNSIGNED_SHORT : GL_UNSIGNED_BYTE;
    GLint uv_ifmt = is_10bit ? GL_RG16 : GL_RG8;

    glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[0]);
    glTexImage2D(GL_TEXTURE_2D, 0, y_ifmt, w, h, 0, GL_RED, y_type, NULL);

    glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[1]);
    if (fmt == 1) {
        glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, w / 2, h / 2, 0, GL_RED, GL_UNSIGNED_BYTE, NULL);
        glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[2]);
        glTexImage2D(GL_TEXTURE_2D, 0, GL_R8, w / 2, h / 2, 0, GL_RED, GL_UNSIGNED_BYTE, NULL);
    } else {
        glTexImage2D(GL_TEXTURE_2D, 0, uv_ifmt, w / 2, h / 2, 0, GL_RG, y_type, NULL);
    }
    g_state.gl_tex_w = w;
    g_state.gl_tex_h = h;
    g_state.gl_tex_fmt = fmt;
}

static void draw_osd_text(const char* txt) {
    memset(g_state.osd_pixels, 0, sizeof(g_state.osd_pixels));
    // Compact 3x5 digits/letters for zero-alloc GPU OSD strip
    static const uint16_t k_glyphs[128] = {
        ['0'] = 0x7B6F, ['1'] = 0x2497, ['2'] = 0x73E7, ['3'] = 0x739F,
        ['4'] = 0x5BC9, ['5'] = 0x79CF, ['6'] = 0x79EF, ['7'] = 0x7249,
        ['8'] = 0x7BEF, ['9'] = 0x7BC9, ['F'] = 0x79E4, ['P'] = 0x7BE4,
        ['S'] = 0x79CF, ['D'] = 0x6B6E, ['E'] = 0x79E7, ['C'] = 0x7927,
        ['R'] = 0x7BEA, ['T'] = 0x7492, ['Z'] = 0x73E7, ['M'] = 0x5FEF,
        ['U'] = 0x5B6F, ['K'] = 0x5AEA, ['O'] = 0x7B6F, ['.'] = 0x0002,
        [':'] = 0x0410, ['-'] = 0x01C0, ['/'] = 0x1248, ['|'] = 0x2492,
    };
    int cx = 2;
    for (const char* p = txt; *p && cx + 4 < 256; p++) {
        uint8_t ch = (uint8_t)(*p >= 'a' && *p <= 'z' ? *p - 32 : *p);
        if (ch >= 128) continue;
        uint16_t g = k_glyphs[ch];
        for (int row = 0; row < 5; row++) {
            for (int col = 0; col < 3; col++) {
                if (g & (1u << (14 - (row * 3 + col)))) {
                    g_state.osd_pixels[(row + 1) * 256 + cx + col] = 255;
                }
            }
        }
        cx += 4;
    }
    if (g_state.osd_tex) {
        g_state.glActiveTexture(GL_TEXTURE3);
        glBindTexture(GL_TEXTURE_2D, g_state.osd_tex);
        glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 256, 8, GL_RED, GL_UNSIGNED_BYTE, g_state.osd_pixels);
    }
}

static void draw_gl_quad(int mode, bool is_hdr) {
    uint64_t r0 = now_us();
    int cur_dw = atomic_load(&g_state.win_dw);
    int cur_dh = atomic_load(&g_state.win_dh);
    int dw = cur_dw > 0 ? cur_dw : 1;
    int dh = cur_dh > 0 ? cur_dh : 1;
    if (dw != g_state.last_vp_w || dh != g_state.last_vp_h) {
        glViewport(0, 0, dw, dh);
        g_state.last_vp_w = dw;
        g_state.last_vp_h = dh;
    }

    int ihdr = is_hdr ? 1 : 0;
    if (mode != g_state.last_gl_mode) {
        g_state.glUniform1i(g_state.loc_mode, mode);
        g_state.last_gl_mode = mode;
    }
    if (ihdr != g_state.last_gl_hdr) {
        g_state.glUniform1i(g_state.loc_is_hdr, ihdr);
        g_state.last_gl_hdr = ihdr;
    }
    bool osd_on = atomic_load(&g_state.osd_enabled);
    g_state.glUniform1i(g_state.loc_osd_on, osd_on ? 1 : 0);

    g_state.glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[0]);
    g_state.glActiveTexture(GL_TEXTURE1);
    glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[1]);
    if (mode == 1) {
        g_state.glActiveTexture(GL_TEXTURE2);
        glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[2]);
    }
    if (osd_on && g_state.osd_tex) {
        g_state.glActiveTexture(GL_TEXTURE3);
        glBindTexture(GL_TEXTURE_2D, g_state.osd_tex);
    }

    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
    SDL_GL_SwapWindow(g_state.window);

    uint64_t r1 = now_us();
    atomic_store(&g_state.last_render_us, (uint32_t)(r1 - r0));
    if (g_state.last_present_us > 0) {
        uint32_t dt = (uint32_t)(r1 - g_state.last_present_us);
        g_state.frame_hist_us[g_state.frame_hist_pos] = dt;
        g_state.frame_hist_pos = (g_state.frame_hist_pos + 1) & 255u;
        if (g_state.frame_hist_cnt < 256) g_state.frame_hist_cnt++;
    }
    g_state.last_present_us = r1;
}

static bool render_gl_cuda_frame(AVFrame* copy) {
    if (!g_state.hw_device_ctx || lantern_cuda_load(&g_state.cuda_api) != 0) return false;
    AVHWDeviceContext* dctx = (AVHWDeviceContext*)g_state.hw_device_ctx->data;
    if (!dctx || dctx->type != AV_HWDEVICE_TYPE_CUDA) return false;
    AVCUDADeviceContext* cctx = (AVCUDADeviceContext*)dctx->hwctx;

    bool is_10bit = false;
    if (copy->hw_frames_ctx) {
        AVHWFramesContext* fc = (AVHWFramesContext*)copy->hw_frames_ctx->data;
        if (fc && fc->sw_format == AV_PIX_FMT_P010LE) is_10bit = true;
    }

    ensure_gl_textures(copy->width, copy->height, 0, is_10bit);
    CUcontext dummy = NULL;
    if (!g_state.cuda_res_registered) {
        if (g_state.cuda_api.cuCtxPushCurrent(cctx->cuda_ctx) != CUDA_SUCCESS) return false;
        for (int i = 0; i < 2; i++) {
            if (g_state.cuda_api.cuGraphicsGLRegisterImage(
                    &g_state.cuda_res[i], g_state.gl_tex[i], GL_TEXTURE_2D, CU_GRAPHICS_REGISTER_FLAGS_WRITE_DISCARD
                ) != CUDA_SUCCESS) {
                g_state.cuda_api.cuCtxPopCurrent(&dummy);
                unregister_cuda_gl_textures(cctx);
                return false;
            }
        }
        g_state.cuda_api.cuCtxPopCurrent(&dummy);
        g_state.cuda_res_registered = true;
    }

    if (g_state.cuda_api.cuCtxPushCurrent(cctx->cuda_ctx) != CUDA_SUCCESS) return false;
    bool ok = false;
    if (g_state.cuda_api.cuGraphicsMapResources(2, g_state.cuda_res, cctx->stream) == CUDA_SUCCESS) {
        ok = true;
        size_t bpp = is_10bit ? 2 : 1;
        for (int i = 0; i < 2 && ok; i++) {
            CUarray arr = NULL;
            if (g_state.cuda_api.cuGraphicsSubResourceGetMappedArray(&arr, g_state.cuda_res[i], 0, 0) != CUDA_SUCCESS) {
                ok = false;
                break;
            }
            CUDA_MEMCPY2D cu2d = {0};
            cu2d.srcMemoryType = CU_MEMORYTYPE_DEVICE;
            cu2d.srcDevice = (CUdeviceptr)copy->data[i];
            cu2d.srcPitch = (size_t)copy->linesize[i];
            cu2d.dstMemoryType = CU_MEMORYTYPE_ARRAY;
            cu2d.dstArray = arr;
            cu2d.WidthInBytes = (size_t)copy->width * bpp;
            cu2d.Height = (size_t)copy->height >> i;
            CUresult mr = g_state.cuda_api.cuMemcpy2DAsync
                ? g_state.cuda_api.cuMemcpy2DAsync(&cu2d, cctx->stream)
                : g_state.cuda_api.cuMemcpy2D(&cu2d);
            if (mr != CUDA_SUCCESS) {
                ok = false;
            }
        }
        g_state.cuda_api.cuGraphicsUnmapResources(2, g_state.cuda_res, cctx->stream);
    }
    g_state.cuda_api.cuCtxPopCurrent(&dummy);
    if (!ok) return false;

    atomic_store(&g_state.zero_copy, true);
    draw_gl_quad(0, is_10bit || copy->color_trc == AVCOL_TRC_SMPTE2084);
    return true;
}

#ifdef __linux__
static bool render_gl_drm_frame(AVFrame* copy) {
    if (!g_state.eglCreateImageKHR || !g_state.eglDestroyImageKHR || !g_state.glEGLImageTargetTexture2DOES) {
        atomic_store(&g_state.hw_gl_interop_ok, false);
        return false;
    }
    EGLDisplay edpy = eglGetCurrentDisplay();
    if (edpy == EGL_NO_DISPLAY) {
        atomic_store(&g_state.hw_gl_interop_ok, false);
        return false;
    }

    bool is_10bit = (copy->format == AV_PIX_FMT_P010LE);
    if (!is_10bit && copy->hw_frames_ctx && copy->hw_frames_ctx->data) {
        const AVHWFramesContext* fc = (const AVHWFramesContext*)copy->hw_frames_ctx->data;
        if (fc->sw_format == AV_PIX_FMT_P010LE || fc->sw_format == AV_PIX_FMT_P010) {
            is_10bit = true;
        }
    }
    bool is_hdr = is_10bit || copy->color_trc == AVCOL_TRC_SMPTE2084;

    uintptr_t va_surf = (copy->format == AV_PIX_FMT_VAAPI) ? (uintptr_t)copy->data[3] : 0;
    if (va_surf != 0) {
        for (int i = 0; i < 16; i++) {
            if (g_state.drm_egl_cache[i].valid && g_state.drm_egl_cache[i].va_surface == va_surf &&
                g_state.drm_egl_cache[i].w == copy->width && g_state.drm_egl_cache[i].h == copy->height &&
                g_state.drm_egl_cache[i].is_10bit == is_10bit) {
                g_state.drm_egl_cache[i].last_used = ++g_state.drm_egl_tick;
                for (int l = 0; l < 2; l++) {
                    glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[l]);
                    g_state.glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, (GLeglImageOES)g_state.drm_egl_cache[i].imgs[l]);
                }
                atomic_store(&g_state.zero_copy, true);
                draw_gl_quad(0, is_hdr);
                return true;
            }
        }
    }

    AVFrame* drm = copy;
    if (copy->format != AV_PIX_FMT_DRM_PRIME) {
        av_frame_unref(g_state.drm_frame);
        g_state.drm_frame->format = AV_PIX_FMT_DRM_PRIME;
        if (av_hwframe_map(g_state.drm_frame, copy, AV_HWFRAME_MAP_READ) < 0) {
            return false;
        }
        drm = g_state.drm_frame;
    }

    const AVDRMFrameDescriptor* desc = (const AVDRMFrameDescriptor*)drm->data[0];
    if (!desc || desc->nb_layers < 1) {
        if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
        return false;
    }
    bool single_layer_multiplane = (desc->nb_layers == 1);
    if (single_layer_multiplane && desc->layers[0].nb_planes < 2) {
        if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
        return false;
    }

    EGLImageKHR imgs[2] = { EGL_NO_IMAGE_KHR, EGL_NO_IMAGE_KHR };
    for (int l = 0; l < 2; l++) {
        const AVDRMLayerDescriptor* layer = single_layer_multiplane ? &desc->layers[0] : &desc->layers[l];
        int p_idx = single_layer_multiplane ? l : 0;
        if (layer->nb_planes <= p_idx) {
            if (imgs[0] != EGL_NO_IMAGE_KHR) g_state.eglDestroyImageKHR(edpy, imgs[0]);
            if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
            return false;
        }
        const AVDRMPlaneDescriptor* plane = &layer->planes[p_idx];
        if (plane->object_index < 0 || plane->object_index >= desc->nb_objects) {
            if (imgs[0] != EGL_NO_IMAGE_KHR) g_state.eglDestroyImageKHR(edpy, imgs[0]);
            if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
            return false;
        }
        const AVDRMObjectDescriptor* obj = &desc->objects[plane->object_index];
        if (obj->fd < 0) {
            if (imgs[0] != EGL_NO_IMAGE_KHR) g_state.eglDestroyImageKHR(edpy, imgs[0]);
            if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
            return false;
        }
        int pw = l == 0 ? drm->width : drm->width / 2;
        int ph = l == 0 ? drm->height : drm->height / 2;
        uint32_t fourcc = is_10bit
            ? (l == 0 ? DRM_FORMAT_R16 : DRM_FORMAT_GR1616)
            : (l == 0 ? DRM_FORMAT_R8 : DRM_FORMAT_GR88);

        EGLint attrs[24];
        int ai = 0;
        attrs[ai++] = EGL_WIDTH; attrs[ai++] = pw;
        attrs[ai++] = EGL_HEIGHT; attrs[ai++] = ph;
        attrs[ai++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[ai++] = (EGLint)fourcc;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_FD_EXT; attrs[ai++] = obj->fd;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT; attrs[ai++] = (EGLint)plane->offset;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_PITCH_EXT; attrs[ai++] = (EGLint)plane->pitch;
        int mod_idx = ai;
        if (obj->format_modifier != DRM_FORMAT_MOD_INVALID) {
            attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT;
            attrs[ai++] = (EGLint)(obj->format_modifier & 0xFFFFFFFFULL);
            attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT;
            attrs[ai++] = (EGLint)(obj->format_modifier >> 32);
        }
        attrs[ai] = EGL_NONE;
        imgs[l] = g_state.eglCreateImageKHR(edpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        if (imgs[l] == EGL_NO_IMAGE_KHR && obj->format_modifier != DRM_FORMAT_MOD_INVALID) {
            attrs[mod_idx] = EGL_NONE;
            imgs[l] = g_state.eglCreateImageKHR(edpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        }
        if (imgs[l] == EGL_NO_IMAGE_KHR) {
            if (imgs[0] != EGL_NO_IMAGE_KHR) g_state.eglDestroyImageKHR(edpy, imgs[0]);
            if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);
            return false;
        }
        glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[l]);
        g_state.glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, (void*)imgs[l]);
    }

    if (drm == g_state.drm_frame) av_frame_unref(g_state.drm_frame);

    atomic_store(&g_state.zero_copy, true);
    draw_gl_quad(0, is_hdr);

    if (va_surf != 0) {
        int evict = 0;
        for (int i = 0; i < 16; i++) {
            if (!g_state.drm_egl_cache[i].valid) {
                evict = i;
                break;
            }
            if (g_state.drm_egl_cache[i].last_used < g_state.drm_egl_cache[evict].last_used) {
                evict = i;
            }
        }
        if (g_state.drm_egl_cache[evict].valid) {
            for (int l = 0; l < 2; l++) {
                if (g_state.drm_egl_cache[evict].imgs[l]) {
                    g_state.eglDestroyImageKHR(edpy, (EGLImageKHR)g_state.drm_egl_cache[evict].imgs[l]);
                }
            }
        }
        g_state.drm_egl_cache[evict].valid = true;
        g_state.drm_egl_cache[evict].va_surface = va_surf;
        g_state.drm_egl_cache[evict].w = copy->width;
        g_state.drm_egl_cache[evict].h = copy->height;
        g_state.drm_egl_cache[evict].is_10bit = is_10bit;
        g_state.drm_egl_cache[evict].imgs[0] = (void*)imgs[0];
        g_state.drm_egl_cache[evict].imgs[1] = (void*)imgs[1];
        g_state.drm_egl_cache[evict].last_used = ++g_state.drm_egl_tick;
    } else {
        for (int l = 0; l < 2; l++) {
            g_state.eglDestroyImageKHR(edpy, imgs[l]);
        }
    }
    return true;
}
#else
static bool render_gl_drm_frame(AVFrame* copy) {
    (void)copy;
    return false;
}
#endif

static bool render_next_pacer_frame(void) {
    AVFrame* copy = g_state.render_frame;
    if (!copy) return false;
    av_frame_unref(copy);

    bool have = false;
    SDL_LockMutex(g_state.frame_lock);
    if (g_state.pacer_count == 0) {
        SDL_CondWaitTimeout(g_state.frame_cond, g_state.frame_lock, 8);
    }
    if (g_state.pacer_count > 0) {
        if (!g_state.vsync && g_state.pacer_count > 1) {
            while (g_state.pacer_count > 1) {
                av_frame_unref(g_state.pacer_ring[g_state.pacer_head]);
                g_state.pacer_head = (g_state.pacer_head + 1) % LANTERN_PACER_RING_CAP;
                g_state.pacer_count--;
                atomic_fetch_add(&g_state.dropped_frames, 1);
            }
        }
        av_frame_move_ref(copy, g_state.pacer_ring[g_state.pacer_head]);
        g_state.pacer_head = (g_state.pacer_head + 1) % LANTERN_PACER_RING_CAP;
        g_state.pacer_count--;
        have = true;
    }
    SDL_UnlockMutex(g_state.frame_lock);

    if (!have) {
        return false;
    }

    if (g_state.gl_zerocopy) {
        if (atomic_load(&g_state.window_minimized)) {
            av_frame_unref(copy);
            return true;
        }
        if (atomic_load(&g_state.hw_gl_interop_ok)) {
            if (copy->format == AV_PIX_FMT_CUDA && render_gl_cuda_frame(copy)) {
                av_frame_unref(copy);
                return true;
            }
            if ((copy->format == AV_PIX_FMT_VAAPI || copy->format == AV_PIX_FMT_DRM_PRIME) &&
                render_gl_drm_frame(copy)) {
                av_frame_unref(copy);
                return true;
            }
        }
        if (copy->format == AV_PIX_FMT_CUDA || copy->format == AV_PIX_FMT_VAAPI || copy->format == AV_PIX_FMT_DRM_PRIME) {
            av_frame_unref(g_state.sw_frame);
            if (av_hwframe_transfer_data(g_state.sw_frame, copy, 0) == 0) {
                av_frame_unref(copy);
                av_frame_move_ref(copy, g_state.sw_frame);
            } else {
                av_frame_unref(copy);
                atomic_fetch_add(&g_state.dropped_frames, 1);
                return false;
            }
        }
        atomic_store(&g_state.zero_copy, false);
        int w = copy->width;
        int h = copy->height;
        bool is_hdr = copy->color_trc == AVCOL_TRC_SMPTE2084;
        if (copy->format == AV_PIX_FMT_NV12 || copy->format == AV_PIX_FMT_P010LE) {
            bool is_10bit = copy->format == AV_PIX_FMT_P010LE;
            int bpp = is_10bit ? 2 : 1;
            GLenum y_type = is_10bit ? GL_UNSIGNED_SHORT : GL_UNSIGNED_BYTE;
            ensure_gl_textures(w, h, 0, is_10bit);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, copy->linesize[0] / bpp);
            glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[0]);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w, h, GL_RED, y_type, copy->data[0]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, copy->linesize[1] / (2 * bpp));
            glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[1]);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w / 2, h / 2, GL_RG, y_type, copy->data[1]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
            draw_gl_quad(0, is_hdr || is_10bit);
        } else if (copy->format == AV_PIX_FMT_YUV420P) {
            ensure_gl_textures(w, h, 1, false);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, copy->linesize[0]);
            glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[0]);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w, h, GL_RED, GL_UNSIGNED_BYTE, copy->data[0]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, copy->linesize[1]);
            glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[1]);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w / 2, h / 2, GL_RED, GL_UNSIGNED_BYTE, copy->data[1]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, copy->linesize[2]);
            glBindTexture(GL_TEXTURE_2D, g_state.gl_tex[2]);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w / 2, h / 2, GL_RED, GL_UNSIGNED_BYTE, copy->data[2]);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
            draw_gl_quad(1, is_hdr);
        }
        av_frame_unref(copy);
        return true;
    }

    int w = copy->width;
    int h = copy->height;
    Uint32 desired_fmt = (copy->format == AV_PIX_FMT_NV12) ? SDL_PIXELFORMAT_NV12 : SDL_PIXELFORMAT_IYUV;

    if (!g_state.texture || g_state.tex_w != w || g_state.tex_h != h || g_state.tex_fmt != desired_fmt) {
        if (g_state.texture) SDL_DestroyTexture(g_state.texture);
        g_state.texture = SDL_CreateTexture(
            g_state.renderer,
            desired_fmt,
            SDL_TEXTUREACCESS_STREAMING,
            w,
            h
        );
        g_state.tex_w = w;
        g_state.tex_h = h;
        g_state.tex_fmt = desired_fmt;
    }

    if (copy->format == AV_PIX_FMT_NV12) {
        SDL_UpdateNVTexture(
            g_state.texture,
            NULL,
            copy->data[0], copy->linesize[0],
            copy->data[1], copy->linesize[1]
        );
    } else if (copy->format == AV_PIX_FMT_YUV420P) {
        SDL_UpdateYUVTexture(
            g_state.texture,
            NULL,
            copy->data[0], copy->linesize[0],
            copy->data[1], copy->linesize[1],
            copy->data[2], copy->linesize[2]
        );
    } else {
        if (!g_state.sws_ctx || g_state.sws_w != w || g_state.sws_h != h || g_state.sws_src_fmt != copy->format) {
            if (g_state.sws_ctx) sws_freeContext(g_state.sws_ctx);
            g_state.sws_ctx = sws_getContext(
                w, h, (enum AVPixelFormat)copy->format,
                w, h, AV_PIX_FMT_YUV420P,
                SWS_BILINEAR, NULL, NULL, NULL
            );
            g_state.sws_w = w;
            g_state.sws_h = h;
            g_state.sws_src_fmt = copy->format;
        }
        if (g_state.sws_ctx) {
            void* pixels = NULL;
            int pitch = 0;
            if (SDL_LockTexture(g_state.texture, NULL, &pixels, &pitch) == 0) {
                uint8_t* dst_data[3] = {
                    (uint8_t*)pixels,
                    (uint8_t*)pixels + pitch * h,
                    (uint8_t*)pixels + pitch * h + (pitch / 2) * (h / 2),
                };
                int dst_linesize[3] = { pitch, pitch / 2, pitch / 2 };
                sws_scale(
                    g_state.sws_ctx,
                    (const uint8_t* const*)copy->data, copy->linesize,
                    0, h,
                    dst_data, dst_linesize
                );
                SDL_UnlockTexture(g_state.texture);
            }
        }
    }

    SDL_RenderClear(g_state.renderer);
    SDL_RenderCopy(g_state.renderer, g_state.texture, NULL, NULL);
    SDL_RenderPresent(g_state.renderer);

    av_frame_unref(copy);
    return true;
}

static void update_frame_stats_and_osd(uint32_t* render_count, uint64_t* render_sec_start, bool draw_gl_osd) {
    uint64_t now_ms = SDL_GetTicks64();
    if (now_ms - *render_sec_start < 1000) return;

    atomic_store(&g_state.render_fps, *render_count);
    *render_count = 0;
    *render_sec_start = now_ms;

    if (g_state.frame_hist_cnt > 0) {
        uint32_t tmp[256];
        uint32_t n = g_state.frame_hist_cnt;
        memcpy(tmp, g_state.frame_hist_us, n * sizeof(uint32_t));
        for (uint32_t a = 1; a < n; a++) {
            uint32_t v = tmp[a];
            uint32_t b = a;
            while (b > 0 && tmp[b - 1] > v) {
                tmp[b] = tmp[b - 1];
                b--;
            }
            tmp[b] = v;
        }
        atomic_store(&g_state.frame_p50_us, tmp[n / 2]);
        uint32_t idx99 = (n * 99u) / 100u;
        if (idx99 >= n) idx99 = n - 1;
        atomic_store(&g_state.frame_p99_us, tmp[idx99]);
    }

    uint32_t rtt = 0, rtt_var = 0;
    pthread_mutex_lock(&g_telem_lock);
    if (atomic_load(&g_state.connected)) {
        LiGetEstimatedRttInfo(&rtt, &rtt_var);
    }
    pthread_mutex_unlock(&g_telem_lock);
    atomic_store(&g_state.cached_rtt_var_ms, rtt_var);

    if (draw_gl_osd && atomic_load(&g_state.osd_enabled)) {
        char osd[64];
        snprintf(
            osd,
            sizeof(osd),
            "FPS:%u DEC:%uUS RTT:%uMS P99:%uUS",
            atomic_load(&g_state.render_fps),
            atomic_load(&g_state.last_decode_us),
            rtt,
            atomic_load(&g_state.frame_p99_us)
        );
        draw_osd_text(osd);
    }
}

static void* gl_render_thread_fn(void* arg) {
    (void)arg;
    if (SDL_GL_MakeCurrent(g_state.window, g_state.gl_ctx) != 0) {
        return NULL;
    }

    uint32_t render_count = 0;
    uint64_t render_sec_start = SDL_GetTicks64();
    while (atomic_load(&g_state.running)) {
        if (render_next_pacer_frame()) {
            render_count++;
        }
        update_frame_stats_and_osd(&render_count, &render_sec_start, true);
    }

    SDL_GL_MakeCurrent(g_state.window, NULL);
    return NULL;
}

int lantern_client_run(const LanternStreamParams* params) {
    if (!params || !params->address) return -1;
    memset(&g_state, 0, sizeof(g_state));
    atomic_store(&g_state.running, true);
    atomic_store(&g_state.hw_gl_interop_ok, false);
    atomic_store(&g_state.osd_enabled, false);
    atomic_store(&g_state.window_minimized, false);
    g_state.relative_mouse = true;
    g_state.vsync = params->vsync;
    g_state.target_frame_period_us = params->fps > 0 ? (1000000ULL / (uint64_t)params->fps) : 16666ULL;

    if (SDL_Init(SDL_INIT_VIDEO | SDL_INIT_AUDIO | SDL_INIT_GAMECONTROLLER) != 0) {
        fprintf(stderr, "Lantern: SDL_Init failed: %s\n", SDL_GetError());
        return -1;
    }

    g_state.frame_lock = SDL_CreateMutex();
    g_state.frame_cond = SDL_CreateCond();
    const char* drv = SDL_GetCurrentVideoDriver();
    bool try_gl = !(drv && strcmp(drv, "dummy") == 0);

    Uint32 win_flags = SDL_WINDOW_RESIZABLE | SDL_WINDOW_ALLOW_HIGHDPI;
    if (try_gl) {
        SDL_GL_SetAttribute(SDL_GL_DOUBLEBUFFER, 1);
        win_flags |= SDL_WINDOW_OPENGL;
    }
    if (params->fullscreen) {
        win_flags |= SDL_WINDOW_FULLSCREEN_DESKTOP;
    }
    g_state.window = SDL_CreateWindow(
        "Lantern Stream · [F3: OSD]",
        SDL_WINDOWPOS_CENTERED,
        SDL_WINDOWPOS_CENTERED,
        params->width,
        params->height,
        win_flags
    );
    if (!g_state.window && try_gl) {
        try_gl = false;
        win_flags &= ~SDL_WINDOW_OPENGL;
        g_state.window = SDL_CreateWindow(
            "Lantern Stream",
            SDL_WINDOWPOS_CENTERED,
            SDL_WINDOWPOS_CENTERED,
            params->width,
            params->height,
            win_flags
        );
    }
    if (!g_state.window) {
        SDL_DestroyCond(g_state.frame_cond);
        SDL_DestroyMutex(g_state.frame_lock);
        SDL_Quit();
        return -1;
    }

    if (!try_gl || !init_gl_renderer(params->vsync)) {
        Uint32 ren_flags = SDL_RENDERER_ACCELERATED | (params->vsync ? SDL_RENDERER_PRESENTVSYNC : 0);
        g_state.renderer = SDL_CreateRenderer(g_state.window, -1, ren_flags);
        if (!g_state.renderer) {
            g_state.renderer = SDL_CreateRenderer(g_state.window, -1, SDL_RENDERER_SOFTWARE);
        }
    }
    SDL_SetRelativeMouseMode(SDL_TRUE);

    SERVER_INFORMATION server_info;
    LiInitializeServerInformation(&server_info);
    server_info.address = params->address;
    server_info.serverInfoAppVersion = params->app_version;
    server_info.serverInfoGfeVersion = params->gfe_version;
    server_info.rtspSessionUrl = params->rtsp_session_url;
    server_info.serverCodecModeSupport = params->server_codec_mode_support;

    STREAM_CONFIGURATION stream_cfg;
    LiInitializeStreamConfiguration(&stream_cfg);
    stream_cfg.width = params->width;
    stream_cfg.height = params->height;
    stream_cfg.fps = params->fps;
    stream_cfg.bitrate = params->bitrate_kbps;
    stream_cfg.packetSize = params->packet_size > 0 ? params->packet_size : 1024;
    stream_cfg.streamingRemotely = STREAM_CFG_AUTO;
    const char* ch_env = getenv("LANTERN_AUDIO_CHANNELS");
    int req_ch = ch_env ? atoi(ch_env) : 2;
    if (req_ch == 6) stream_cfg.audioConfiguration = AUDIO_CONFIGURATION_51_SURROUND;
    else if (req_ch == 8) stream_cfg.audioConfiguration = AUDIO_CONFIGURATION_71_SURROUND;
    else stream_cfg.audioConfiguration = AUDIO_CONFIGURATION_STEREO;
    stream_cfg.colorSpace = COLORSPACE_REC_709;
    stream_cfg.colorRange = COLOR_RANGE_LIMITED;
    SDL_DisplayMode dm;
    if (SDL_GetCurrentDisplayMode(0, &dm) == 0 && dm.refresh_rate > 0) {
        stream_cfg.clientRefreshRateX100 = dm.refresh_rate * 100;
    }
    stream_cfg.encryptionFlags = ENCFLG_ALL;
    memcpy(stream_cfg.remoteInputAesKey, params->ri_key, 16);
    memcpy(stream_cfg.remoteInputAesIv, params->ri_iv, 16);

    switch (params->codec) {
        case LANTERN_CODEC_HEVC:
            stream_cfg.supportedVideoFormats = VIDEO_FORMAT_H265 | VIDEO_FORMAT_H264;
            break;
        case LANTERN_CODEC_AV1:
            stream_cfg.supportedVideoFormats = VIDEO_FORMAT_AV1_MAIN8 | VIDEO_FORMAT_H265 | VIDEO_FORMAT_H264;
            break;
        case LANTERN_CODEC_H264:
            stream_cfg.supportedVideoFormats = VIDEO_FORMAT_H264;
            break;
        default:
            stream_cfg.supportedVideoFormats = VIDEO_FORMAT_H265 | VIDEO_FORMAT_H264;
            break;
    }

    CONNECTION_LISTENER_CALLBACKS cl_cb;
    LiInitializeConnectionCallbacks(&cl_cb);
    cl_cb.stageStarting = cl_stage_starting;
    cl_cb.stageFailed = cl_stage_failed;
    cl_cb.connectionStarted = cl_connection_started;
    cl_cb.connectionTerminated = cl_connection_terminated;
    cl_cb.rumble = cl_rumble;
    cl_cb.logMessage = cl_log_message;

    DECODER_RENDERER_CALLBACKS dr_cb;
    LiInitializeVideoCallbacks(&dr_cb);
    dr_cb.setup = dr_setup;
    dr_cb.start = dr_start;
    dr_cb.stop = dr_stop;
    dr_cb.cleanup = dr_cleanup;
    dr_cb.submitDecodeUnit = dr_submit_decode_unit;
    dr_cb.capabilities = 0;

    AUDIO_RENDERER_CALLBACKS ar_cb;
    LiInitializeAudioCallbacks(&ar_cb);
    ar_cb.init = ar_init;
    ar_cb.start = ar_start;
    ar_cb.stop = ar_stop;
    ar_cb.cleanup = ar_cleanup;
    ar_cb.decodeAndPlaySample = ar_decode_and_play;
    ar_cb.capabilities = CAPABILITY_SUPPORTS_ARBITRARY_AUDIO_DURATION;

    int rc = LiStartConnection(&server_info, &stream_cfg, &cl_cb, &dr_cb, &ar_cb, NULL, 0, NULL, 0);
    if (rc != 0) {
        atomic_store(&g_state.last_error, rc);
        destroy_gl_renderer();
        if (g_state.texture) SDL_DestroyTexture(g_state.texture);
        if (g_state.renderer) SDL_DestroyRenderer(g_state.renderer);
        if (g_state.window) SDL_DestroyWindow(g_state.window);
        if (g_state.frame_cond) SDL_DestroyCond(g_state.frame_cond);
        if (g_state.frame_lock) SDL_DestroyMutex(g_state.frame_lock);
        SDL_Quit();
        return rc;
    }

    uint32_t render_count = 0;
    uint64_t render_sec_start = SDL_GetTicks64();

    if (g_state.gl_zerocopy) {
        if (pthread_create(&g_state.render_thread, NULL, gl_render_thread_fn, NULL) == 0) {
            g_state.render_thread_started = true;
        }
    }

    while (atomic_load(&g_state.running)) {
        SDL_Event ev;
        bool have_ev = g_state.render_thread_started ? (SDL_WaitEventTimeout(&ev, 8) != 0) : (SDL_PollEvent(&ev) != 0);
        if (have_ev) {
            bool pending_rel = false;
            Sint32 rel_dx = 0, rel_dy = 0;
            bool pending_abs = false;
            Sint32 abs_x = 0, abs_y = 0;
#define FLUSH_COALESCED_MOUSE() \
            do { \
                if (pending_rel && (rel_dx != 0 || rel_dy != 0)) { \
                    if (rel_dx < -32767) rel_dx = -32767; else if (rel_dx > 32767) rel_dx = 32767; \
                    if (rel_dy < -32767) rel_dy = -32767; else if (rel_dy > 32767) rel_dy = 32767; \
                    LiSendMouseMoveEvent((short)rel_dx, (short)rel_dy); \
                } \
                pending_rel = false; rel_dx = 0; rel_dy = 0; \
                if (pending_abs) { \
                    int ww = 1, wh = 1; \
                    SDL_GetWindowSize(g_state.window, &ww, &wh); \
                    LiSendMousePositionEvent((short)abs_x, (short)abs_y, (short)ww, (short)wh); \
                    pending_abs = false; \
                } \
            } while (0)
            do {
                switch (ev.type) {
                    case SDL_QUIT:
                        atomic_store(&g_state.running, false);
                        break;
                    case SDL_WINDOWEVENT:
                        if (ev.window.event == SDL_WINDOWEVENT_SIZE_CHANGED) {
                            int dw = 0, dh = 0;
                            SDL_GL_GetDrawableSize(g_state.window, &dw, &dh);
                            atomic_store(&g_state.win_dw, dw);
                            atomic_store(&g_state.win_dh, dh);
                        } else if (ev.window.event == SDL_WINDOWEVENT_MINIMIZED ||
                                   ev.window.event == SDL_WINDOWEVENT_HIDDEN) {
                            atomic_store(&g_state.window_minimized, true);
                        } else if (ev.window.event == SDL_WINDOWEVENT_RESTORED ||
                                   ev.window.event == SDL_WINDOWEVENT_SHOWN ||
                                   ev.window.event == SDL_WINDOWEVENT_EXPOSED) {
                            atomic_store(&g_state.window_minimized, false);
                        } else if (ev.window.event == SDL_WINDOWEVENT_FOCUS_LOST && g_state.relative_mouse) {
                            SDL_SetRelativeMouseMode(SDL_FALSE);
                        } else if (ev.window.event == SDL_WINDOWEVENT_FOCUS_GAINED && g_state.relative_mouse) {
                            SDL_SetRelativeMouseMode(SDL_TRUE);
                        }
                        break;
                    case SDL_KEYDOWN:
                    case SDL_KEYUP: {
                        FLUSH_COALESCED_MOUSE();
                        bool is_down = (ev.type == SDL_KEYDOWN);
                        Uint16 mod = ev.key.keysym.mod;
                        if (is_down && ev.key.keysym.scancode == SDL_SCANCODE_F3) {
                            atomic_store(&g_state.osd_enabled, !atomic_load(&g_state.osd_enabled));
                            break;
                        }
                        // Ctrl+Alt+Shift+Q quits, Ctrl+Alt+Shift+M toggles relative mouse
                        if (is_down && (mod & KMOD_CTRL) && (mod & KMOD_ALT) && (mod & KMOD_SHIFT)) {
                            if (ev.key.keysym.scancode == SDL_SCANCODE_Q) {
                                atomic_store(&g_state.running, false);
                                break;
                            }
                            if (ev.key.keysym.scancode == SDL_SCANCODE_M) {
                                g_state.relative_mouse = !g_state.relative_mouse;
                                SDL_SetRelativeMouseMode(g_state.relative_mouse ? SDL_TRUE : SDL_FALSE);
                                break;
                            }
                        }
                        bool extended = false;
                        short vk = sdl_scancode_to_vk(ev.key.keysym.scancode, &extended);
                        if (vk != 0) {
                            char ml_mod = sdl_modifiers_to_ml(mod);
                            if (extended) ml_mod |= MODIFIER_EXTENDED;
                            LiSendKeyboardEvent2(vk, is_down ? KEY_ACTION_DOWN : KEY_ACTION_UP, ml_mod, 0);
                        }
                        break;
                    }
                    case SDL_MOUSEMOTION: {
                        if (g_state.relative_mouse) {
                            rel_dx += ev.motion.xrel;
                            rel_dy += ev.motion.yrel;
                            pending_rel = true;
                        } else {
                            abs_x = ev.motion.x;
                            abs_y = ev.motion.y;
                            pending_abs = true;
                        }
                        break;
                    }
                    case SDL_MOUSEBUTTONDOWN:
                    case SDL_MOUSEBUTTONUP: {
                        FLUSH_COALESCED_MOUSE();
                        int btn = sdl_button_to_ml(ev.button.button);
                        if (btn != 0) {
                            LiSendMouseButtonEvent(
                                ev.type == SDL_MOUSEBUTTONDOWN ? BUTTON_ACTION_PRESS : BUTTON_ACTION_RELEASE,
                                btn
                            );
                        }
                        break;
                    }
                    case SDL_MOUSEWHEEL: {
                        FLUSH_COALESCED_MOUSE();
                        Sint32 wv = ev.wheel.y * 120;
                        if (wv < -32767) wv = -32767; else if (wv > 32767) wv = 32767;
                        short amount = (short)wv;
                        if (amount != 0) {
                            LiSendHighResScrollEvent(amount);
                        }
                        break;
                    }
                    case SDL_CONTROLLERDEVICEADDED: {
                        for (int i = 0; i < 4; i++) {
                            if (!g_state.controllers[i]) {
                                SDL_GameController* gc = SDL_GameControllerOpen(ev.cdevice.which);
                                if (gc) {
                                    g_state.controllers[i] = gc;
                                    g_state.controller_mask |= (uint16_t)(1u << i);
                                    LiSendControllerArrivalEvent(
                                        (uint8_t)i,
                                        g_state.controller_mask,
                                        LI_CTYPE_XBOX,
                                        0xFFFF,
                                        LI_CCAP_ANALOG_TRIGGERS | LI_CCAP_RUMBLE
                                    );
                                }
                                break;
                            }
                        }
                        break;
                    }
                    case SDL_CONTROLLERDEVICEREMOVED: {
                        for (int i = 0; i < 4; i++) {
                            if (g_state.controllers[i] &&
                                SDL_JoystickInstanceID(SDL_GameControllerGetJoystick(g_state.controllers[i])) == ev.cdevice.which) {
                                SDL_GameControllerClose(g_state.controllers[i]);
                                g_state.controllers[i] = NULL;
                                g_state.controller_mask &= (uint16_t)~(1u << i);
                                LiSendMultiControllerEvent((short)i, (short)g_state.controller_mask, 0, 0, 0, 0, 0, 0, 0);
                                break;
                            }
                        }
                        break;
                    }
                    case SDL_CONTROLLERAXISMOTION:
                    case SDL_CONTROLLERBUTTONDOWN:
                    case SDL_CONTROLLERBUTTONUP: {
                        for (int i = 0; i < 4; i++) {
                            if (g_state.controllers[i] &&
                                SDL_JoystickInstanceID(SDL_GameControllerGetJoystick(g_state.controllers[i])) == ev.cdevice.which) {
                                send_controller_state(i);
                                break;
                            }
                        }
                        break;
                    }
                    default:
                        break;
                }
            } while (atomic_load(&g_state.running) && SDL_PollEvent(&ev));
            FLUSH_COALESCED_MOUSE();
#undef FLUSH_COALESCED_MOUSE
        }

        if (!g_state.render_thread_started) {
            if (render_next_pacer_frame()) {
                render_count++;
            }
            update_frame_stats_and_osd(&render_count, &render_sec_start, false);
        }
    }

    if (g_state.frame_cond) SDL_CondBroadcast(g_state.frame_cond);
    if (g_state.render_thread_started) {
        pthread_join(g_state.render_thread, NULL);
        g_state.render_thread_started = false;
    }

    pthread_mutex_lock(&g_telem_lock);
    atomic_store(&g_state.connected, false);
    pthread_mutex_unlock(&g_telem_lock);
    LiStopConnection();

    for (int i = 0; i < 4; i++) {
        if (g_state.controllers[i]) {
            SDL_GameControllerClose(g_state.controllers[i]);
            g_state.controllers[i] = NULL;
        }
    }
    destroy_gl_renderer();
    if (g_state.texture) SDL_DestroyTexture(g_state.texture);
    if (g_state.renderer) SDL_DestroyRenderer(g_state.renderer);
    if (g_state.window) SDL_DestroyWindow(g_state.window);
    if (g_state.frame_cond) SDL_DestroyCond(g_state.frame_cond);
    if (g_state.frame_lock) SDL_DestroyMutex(g_state.frame_lock);
    SDL_Quit();

    return atomic_load(&g_state.last_error);
}

void lantern_client_get_telemetry(LanternTelemetrySnapshot* out) {
    if (!out) return;
    uint32_t rtt = 0, rtt_var = 0;
    pthread_mutex_lock(&g_telem_lock);
    bool connected = atomic_load(&g_state.connected);
    if (connected) {
        LiGetEstimatedRttInfo(&rtt, &rtt_var);
    }
    pthread_mutex_unlock(&g_telem_lock);
    out->connected = connected;
    out->hw_accel = atomic_load(&g_state.hw_accel);
    out->zero_copy = atomic_load(&g_state.zero_copy);
    out->decode_fps = atomic_load(&g_state.decode_fps);
    out->render_fps = atomic_load(&g_state.render_fps);
    out->dropped_frames = atomic_load(&g_state.dropped_frames);
    out->rtt_ms = rtt;
    out->rtt_var_ms = rtt_var;
    out->last_decode_us = atomic_load(&g_state.last_decode_us);
    out->host_latency_tenth_ms = atomic_load(&g_state.host_latency_tenth_ms);
    out->last_render_us = atomic_load(&g_state.last_render_us);
    out->frame_p50_us = atomic_load(&g_state.frame_p50_us);
    out->frame_p99_us = atomic_load(&g_state.frame_p99_us);
    out->last_error = atomic_load(&g_state.last_error);
}

void lantern_client_request_stop(void) {
    atomic_store(&g_state.running, false);
    if (g_state.frame_cond) SDL_CondBroadcast(g_state.frame_cond);
}

const char* lantern_launch_query_params(void) {
    return LiGetLaunchUrlQueryParameters();
}

int lantern_client_probe_c2_backends(
    int* out_hw_d3d11_compiled,
    int* out_hw_vt_compiled,
    int* out_av1_dec_avail,
    int* out_vulkan_dlopen,
    int* out_placebo_dlopen,
    int* out_gl_hdr_fallback
) {
    int d3d11_ok = (av_hwdevice_find_type_by_name("d3d11va") != AV_HWDEVICE_TYPE_NONE) ? 1 : 0;
    int vt_ok = (av_hwdevice_find_type_by_name("videotoolbox") != AV_HWDEVICE_TYPE_NONE) ? 1 : 0;
    int av1_ok = (avcodec_find_decoder(AV_CODEC_ID_AV1) != NULL) ? 1 : 0;
    int vk_ok = 0;
    int placebo_ok = 0;

#ifdef __linux__
    void* vk_lib = dlopen("libvulkan.so.1", RTLD_LAZY);
    if (vk_lib) {
        if (dlsym(vk_lib, "vkEnumeratePhysicalDevices") != NULL) {
            vk_ok = 1;
        }
        dlclose(vk_lib);
    }
    const char* placebo_names[] = {"libplacebo.so", "libplacebo.so.349", "libplacebo.so.338", NULL};
    for (int i = 0; placebo_names[i]; i++) {
        void* pl_lib = dlopen(placebo_names[i], RTLD_LAZY);
        if (pl_lib) {
            if (dlsym(pl_lib, "pl_vulkan_create") != NULL) {
                placebo_ok = 1;
            }
            dlclose(pl_lib);
            if (placebo_ok) break;
        }
    }
#endif
    int gl_hdr_fallback = 1; // Built-in GLSL BT.2020 PQ tone-mapper + SwapInterval(0) VRR path

    if (out_hw_d3d11_compiled) *out_hw_d3d11_compiled = d3d11_ok;
    if (out_hw_vt_compiled) *out_hw_vt_compiled = vt_ok;
    if (out_av1_dec_avail) *out_av1_dec_avail = av1_ok;
    if (out_vulkan_dlopen) *out_vulkan_dlopen = vk_ok;
    if (out_placebo_dlopen) *out_placebo_dlopen = placebo_ok;
    if (out_gl_hdr_fallback) *out_gl_hdr_fallback = gl_hdr_fallback;
    return (av1_ok && gl_hdr_fallback) ? 0 : -1;
}

// ---------- In-Process Memory Video + Opus Audio Decoder (for Native Desktop GUI) ----------

struct LanternMemDecoder {
    AVCodecContext* ctx;
    AVPacket* pkt;
    AVFrame* frame;
    AVFrame* latest;
    struct SwsContext* sws;
    uint8_t* rgba_buf;
    int rgba_cap;
};

LanternMemDecoder* lantern_mem_decoder_create(int codec_id) {
    enum AVCodecID cid = (codec_id == 2) ? AV_CODEC_ID_AV1 : ((codec_id == 1) ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
    const AVCodec* codec = avcodec_find_decoder(cid);
    if (!codec && cid == AV_CODEC_ID_AV1) {
        codec = avcodec_find_decoder(AV_CODEC_ID_H264);
    }
    if (!codec) return NULL;
    LanternMemDecoder* dec = (LanternMemDecoder*)calloc(1, sizeof(LanternMemDecoder));
    if (!dec) return NULL;
    dec->ctx = avcodec_alloc_context3(codec);
    dec->pkt = av_packet_alloc();
    dec->frame = av_frame_alloc();
    dec->latest = av_frame_alloc();
    if (!dec->ctx || !dec->pkt || !dec->frame || !dec->latest) {
        lantern_mem_decoder_destroy(dec);
        return NULL;
    }
    dec->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    dec->ctx->flags2 |= AV_CODEC_FLAG2_FAST;
    dec->ctx->thread_type = FF_THREAD_SLICE;
    dec->ctx->thread_count = 2;
    if (avcodec_open2(dec->ctx, codec, NULL) < 0) {
        lantern_mem_decoder_destroy(dec);
        return NULL;
    }
    return dec;
}

int lantern_mem_decoder_decode(
    LanternMemDecoder* dec,
    const uint8_t* data,
    int len,
    uint8_t** out_rgba,
    int* out_w,
    int* out_h
) {
    if (!dec || !data || len <= 0 || !out_rgba || !out_w || !out_h) return -1;
    dec->pkt->data = (uint8_t*)data;
    dec->pkt->size = len;
    if (avcodec_send_packet(dec->ctx, dec->pkt) < 0) {
        return -1;
    }
    bool got_frame = false;
    while (1) {
        int rc = avcodec_receive_frame(dec->ctx, dec->frame);
        if (rc == AVERROR(EAGAIN) || rc == AVERROR_EOF) {
            break;
        }
        if (rc < 0) {
            if (!got_frame) return -1;
            break;
        }
        av_frame_unref(dec->latest);
        av_frame_move_ref(dec->latest, dec->frame);
        got_frame = true;
    }
    if (!got_frame) {
        return 0;
    }

    int w = dec->latest->width;
    int h = dec->latest->height;
    if (w <= 0 || h <= 0) {
        av_frame_unref(dec->latest);
        return 0;
    }
    int need = w * h * 4;
    if (need > dec->rgba_cap) {
        uint8_t* nb = (uint8_t*)realloc(dec->rgba_buf, (size_t)need);
        if (!nb) {
            av_frame_unref(dec->latest);
            return -1;
        }
        dec->rgba_buf = nb;
        dec->rgba_cap = need;
    }
    dec->sws = sws_getCachedContext(
        dec->sws,
        w, h, (enum AVPixelFormat)dec->latest->format,
        w, h, AV_PIX_FMT_RGBA,
        SWS_POINT, NULL, NULL, NULL
    );
    if (!dec->sws) {
        av_frame_unref(dec->latest);
        return -1;
    }
    uint8_t* dst_slices[4] = { dec->rgba_buf, NULL, NULL, NULL };
    int dst_stride[4] = { w * 4, 0, 0, 0 };
    sws_scale(
        dec->sws,
        (const uint8_t* const*)dec->latest->data,
        dec->latest->linesize,
        0,
        h,
        dst_slices,
        dst_stride
    );
    av_frame_unref(dec->latest);
    *out_rgba = dec->rgba_buf;
    *out_w = w;
    *out_h = h;
    return 1;
}

void lantern_mem_decoder_destroy(LanternMemDecoder* dec) {
    if (!dec) return;
    if (dec->sws) sws_freeContext(dec->sws);
    if (dec->latest) av_frame_free(&dec->latest);
    if (dec->frame) av_frame_free(&dec->frame);
    if (dec->pkt) av_packet_free(&dec->pkt);
    if (dec->ctx) avcodec_free_context(&dec->ctx);
    free(dec->rgba_buf);
    free(dec);
}

struct LanternOpusSink {
    OpusDecoder* opus;
    SDL_AudioDeviceID dev;
    int channels;
    int sample_rate;
    bool prebuffering;
    int16_t stretch_buf[5764 * 2];
};

LanternOpusSink* lantern_opus_sink_create(int sample_rate, int channels) {
    if (sample_rate <= 0) sample_rate = 48000;
    if (channels <= 0 || channels > 2) channels = 2;
    int err = 0;
    OpusDecoder* opus = opus_decoder_create(sample_rate, channels, &err);
    if (!opus || err != OPUS_OK) {
        if (opus) opus_decoder_destroy(opus);
        return NULL;
    }
    if (SDL_WasInit(SDL_INIT_AUDIO) == 0) {
        SDL_InitSubSystem(SDL_INIT_AUDIO);
    }
    SDL_AudioSpec want = {0}, have = {0};
    want.freq = sample_rate;
    want.format = AUDIO_S16SYS;
    want.channels = (Uint8)channels;
    want.samples = 480;
    SDL_AudioDeviceID dev = SDL_OpenAudioDevice(NULL, 0, &want, &have, 0);
    if (dev != 0) {
        SDL_PauseAudioDevice(dev, 1);
    }
    LanternOpusSink* sink = (LanternOpusSink*)calloc(1, sizeof(LanternOpusSink));
    if (!sink) {
        if (dev != 0) SDL_CloseAudioDevice(dev);
        opus_decoder_destroy(opus);
        return NULL;
    }
    sink->opus = opus;
    sink->dev = dev;
    sink->channels = channels;
    sink->sample_rate = sample_rate;
    sink->prebuffering = true;
    return sink;
}

void lantern_opus_sink_push(LanternOpusSink* sink, const uint8_t* data, int len) {
    if (!sink || !sink->opus || !data || len <= 0 || sink->dev == 0) return;
    int16_t pcm[5760 * 2];
    int samples = opus_decode(sink->opus, data, len, pcm, 5760, 0);
    if (samples <= 0) return;

    uint32_t rate = sink->sample_rate > 0 ? (uint32_t)sink->sample_rate : 48000U;
    uint32_t ch = sink->channels > 0 ? (uint32_t)sink->channels : 2U;
    uint32_t bytes_per_ms = (rate * ch * 2U) / 1000U;
    if (bytes_per_ms == 0) bytes_per_ms = 192U;

    uint32_t rtt_var = atomic_load(&g_state.cached_rtt_var_ms);
    uint32_t jitter_pad = rtt_var * 2U;
    if (jitter_pad > 25U) jitter_pad = 25U;
    uint32_t target_ms = 15U + jitter_pad; // 15 ms LAN -> up to 40 ms jittery Wi-Fi/WAN

    Uint32 queued = SDL_GetQueuedAudioSize(sink->dev);
    if (sink->prebuffering) {
        if (queued + (Uint32)(samples * (int)ch * 2) >= target_ms * bytes_per_ms) {
            sink->prebuffering = false;
            SDL_PauseAudioDevice(sink->dev, 0);
        }
    }

    if (queued > 100U * bytes_per_ms) {
        return; // Hard ceiling (>100ms stall) without harsh flush click
    }

    const int16_t* out_ptr = pcm;
    int out_samples = samples;

    if (samples > 16 && queued > (target_ms + 20U) * bytes_per_ms) {
        int mid = samples / 2;
        memcpy(sink->stretch_buf, pcm, (size_t)mid * (size_t)ch * sizeof(int16_t));
        for (uint32_t c = 0; c < ch; c++) {
            int32_t s = ((int32_t)pcm[mid * (int)ch + (int)c] +
                         (int32_t)pcm[(mid + 1) * (int)ch + (int)c]) / 2;
            sink->stretch_buf[mid * (int)ch + (int)c] = (int16_t)s;
        }
        int tail = samples - mid - 2;
        if (tail > 0) {
            memcpy(
                sink->stretch_buf + (mid + 1) * (int)ch,
                pcm + (mid + 2) * (int)ch,
                (size_t)tail * (size_t)ch * sizeof(int16_t)
            );
        }
        out_ptr = sink->stretch_buf;
        out_samples = samples - 1;
    } else if (!sink->prebuffering && samples > 16 && queued < 5U * bytes_per_ms) {
        int mid = samples / 2;
        memcpy(sink->stretch_buf, pcm, (size_t)(mid + 1) * (size_t)ch * sizeof(int16_t));
        for (uint32_t c = 0; c < ch; c++) {
            int32_t s = ((int32_t)pcm[mid * (int)ch + (int)c] +
                         (int32_t)pcm[(mid + 1) * (int)ch + (int)c]) / 2;
            sink->stretch_buf[(mid + 1) * (int)ch + (int)c] = (int16_t)s;
        }
        int tail = samples - mid - 1;
        if (tail > 0) {
            memcpy(
                sink->stretch_buf + (mid + 2) * (int)ch,
                pcm + (mid + 1) * (int)ch,
                (size_t)tail * (size_t)ch * sizeof(int16_t)
            );
        }
        out_ptr = sink->stretch_buf;
        out_samples = samples + 1;
    }

    SDL_QueueAudio(sink->dev, out_ptr, (Uint32)(out_samples * (int)ch * 2));
}

void lantern_opus_sink_destroy(LanternOpusSink* sink) {
    if (!sink) return;
    if (sink->dev != 0) SDL_CloseAudioDevice(sink->dev);
    if (sink->opus) opus_decoder_destroy(sink->opus);
    free(sink);
}

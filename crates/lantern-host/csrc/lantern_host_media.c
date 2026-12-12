#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif
#include "lantern_host_media.h"
#include "lantern_cuda_dl.h"
#include "Limelight.h"
#include "Rtsp.h"
#include "Video.h"
#include "Input.h"
#include "rs.h"

#include <enet/enet.h>
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_cuda.h>
#include <libavutil/hwcontext_drm.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <openssl/evp.h>
#include <opus/opus.h>
#include <opus/opus_multistream.h>
#include <pipewire/pipewire.h>
#include <pipewire/link.h>
#include <spa/buffer/buffer.h>
#include <spa/param/buffers.h>
#include <spa/param/video/format-utils.h>
#include <dbus/dbus.h>
#include <pulse/simple.h>
#include <pulse/error.h>
#include <pulse/channelmap.h>
#include <libdrm/drm_fourcc.h>
#include <xf86drm.h>
#include <xf86drmMode.h>
#include <gbm.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>

#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/input.h>
#include <linux/uinput.h>
#if defined(__has_include) && __has_include(<linux/dma-buf.h>)
#include <linux/dma-buf.h>
#define LANTERN_HAS_DMABUF_SYNC 1
#endif
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <netinet/udp.h>
#ifndef SOL_UDP
#define SOL_UDP 17
#endif
#ifndef UDP_SEGMENT
#define UDP_SEGMENT 103
#endif
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

#define SS_ENC_CONTROL_V2 0x01
#define SS_ENC_VIDEO      0x02
#define SS_ENC_AUDIO      0x04

#define IDX_RUMBLE_DATA           0x010b
#define IDX_PERIODIC_PING         0x0200
#define IDX_LOSS_STATS            0x0201
#define IDX_INPUT_DATA            0x0206
#define IDX_REQUEST_IDR_FRAME     0x0302
#define IDX_INVALIDATE_REF_FRAMES 0x0301
#define SS_LTR_FRAME_ACK_PTYPE    0x0350
#define SS_FRAME_FEC_PTYPE        0x5502
#define IDX_ENCRYPTED             0x0001

#define RTPA_DATA_SHARDS 4
#define RTPA_FEC_SHARDS  2
#define RTPA_TOTAL_SHARDS (RTPA_DATA_SHARDS + RTPA_FEC_SHARDS)

#define MAX_FEC_BLOCKS 4
#define FEC_MAX_DATA_SHARDS 255

#pragma pack(push, 1)
typedef struct video_short_frame_header_s {
    uint8_t headerType;
    uint16_t frame_processing_latency;
    uint8_t frameType;
    uint16_t lastPayloadLen;
    uint8_t unknown[2];
} video_short_frame_header_t;

typedef struct video_packet_raw_s {
    RTP_PACKET rtp;
    uint8_t reserved[4];
    NV_VIDEO_PACKET packet;
} video_packet_raw_t;

typedef struct control_header_v2_s {
    uint16_t type;
    uint16_t payloadLength;
} control_header_v2_t;

typedef struct control_encrypted_s {
    uint16_t encryptedHeaderType;
    uint16_t length;
    uint32_t seq;
} control_encrypted_t;

typedef struct audio_fec_header_s {
    uint8_t fecShardIndex;
    uint8_t payloadType;
    uint16_t baseSequenceNumber;
    uint32_t baseTimestamp;
    uint32_t ssrc;
} audio_fec_header_t;

typedef struct audio_fec_packet_s {
    RTP_PACKET rtp;
    audio_fec_header_t fecHeader;
} audio_fec_packet_t;
#pragma pack(pop)

typedef struct LanternHostState {
    LanternHostConfig cfg;
    char bind_ip_buf[64];
    char portal_token_path_buf[512];
    LanternHostSessionLaunch pending_launch;
    LanternHostSessionLaunch active_launch;
    bool has_pending_launch;
    pthread_mutex_t lock;

    atomic_bool server_running;
    atomic_bool session_active;
    atomic_bool idr_requested;
    atomic_int capture_source;
    uint64_t last_idr_req_us;

    int rtsp_listen_fd;
    pthread_t rtsp_thread;

    // Active stream config from RTSP ANNOUNCE
    int width;
    int height;
    int fps;
    int bitrate_kbps;
    int packet_size;
    int video_format; // 0 = H.264, 1 = HEVC, 2 = AV1
    uint32_t encryption_enabled;
    int audio_channels;
    bool audio_high_quality;
    int audio_packet_duration_ms;

    // Multi-monitor stream coordinate layout (#10D)
    int stream_pos_x;
    int stream_pos_y;
    int stream_src_w;
    int stream_src_h;
    int desktop_w;
    int desktop_h;

    // XDG RemoteDesktop Portal D-Bus input fallback (#10A)
    DBusConnection* portal_rd_conn;
    char portal_rd_session[256];
    uint32_t portal_rd_stream_id;
    bool portal_rd_ready;

    // Bidirectional UTF-8 Clipboard (#10C)
    pthread_mutex_t clip_lock;
    char clipboard_buf[4096];
    uint32_t clipboard_len;
    uint32_t clipboard_seq;

    // Peer endpoints learned from SS_PING / ENet
    int video_sock;
    int audio_sock;
    struct sockaddr_storage video_peer;
    socklen_t video_peer_len;
    bool video_peer_ready;

    struct sockaddr_storage audio_peer;
    socklen_t audio_peer_len;
    bool audio_peer_ready;

    ENetHost* control_host;
    ENetPeer* control_peer;
    pthread_mutex_t ctrl_send_lock;
    uint32_t ctrl_gcm_seq;

    uint64_t video_gcm_iv_counter;
    uint32_t av_ri_key_id;

    pthread_t video_thread;
    pthread_t audio_thread;
    pthread_t control_thread;

    // Virtual input devices (/dev/uinput: mouse/keyboard + abs mouse + 4x Xbox 360 gamepads)
    pthread_mutex_t uinput_lock;
    int uinput_fd;
    int uinput_abs_fd;
    int gamepad_fds[4];
    uint16_t active_gamepad_mask;

    // WebCodecs / Browser bridge tap
    bool web_stream_only;
    bool hdr_mode;
    pthread_mutex_t cb_lock;
    LanternHostFrameCb frame_cb;
    void* frame_cb_user;

    // Telemetry
    atomic_uint encode_fps;
    atomic_uint sent_frames;
    atomic_int telem_width;
    atomic_int telem_height;
    atomic_int telem_bitrate_kbps;
    atomic_bool nvenc_active;
    atomic_bool pipewire_active;
    atomic_bool cuda_zerocopy;
    atomic_uint last_encode_us;
    atomic_uint last_pack_us;

    // Dual-Mode QoS & Adaptive Rate Control (B1)
    atomic_uint net_profile;        // 0 = LAN, 1 = WAN_WIFI
    atomic_uint net_rtt_ms;
    atomic_uint net_rtt_var_ms;
    atomic_uint net_loss_pct;       // 0..100
    atomic_int dynamic_fec_pct;     // 5..35
    atomic_int target_bitrate_kbps;
    atomic_uint last_idr_frame_idx;
    uint32_t rtt_window[20];
    uint32_t rtt_win_idx;
    uint32_t rtt_win_count;
    uint64_t last_loss_event_us;
    uint64_t last_abr_down_us;
    uint64_t last_abr_up_us;
    uint64_t wan_hold_until_us;
    uint64_t last_qos_tick_us;
    bool peer_is_private_lan;
    bool gso_disabled;
} LanternHostState;

static LanternHostState g_host = {
    .lock = PTHREAD_MUTEX_INITIALIZER,
    .ctrl_send_lock = PTHREAD_MUTEX_INITIALIZER,
    .uinput_lock = PTHREAD_MUTEX_INITIALIZER,
    .clip_lock = PTHREAD_MUTEX_INITIALIZER,
    .cb_lock = PTHREAD_MUTEX_INITIALIZER,
    .rtsp_listen_fd = -1,
    .video_sock = -1,
    .audio_sock = -1,
    .uinput_fd = -1,
    .uinput_abs_fd = -1,
    .gamepad_fds = {-1, -1, -1, -1},
};

static void emit_web_frame(int kind, uint8_t flags, uint32_t meta, uint64_t ts_us, const uint8_t* data, uint32_t len) {
    pthread_mutex_lock(&g_host.cb_lock);
    LanternHostFrameCb cb = g_host.frame_cb;
    void* user = g_host.frame_cb_user;
    pthread_mutex_unlock(&g_host.cb_lock);
    if (cb) {
        cb(kind, flags, meta, ts_us, data, len, user);
    }
}

static uint64_t mono_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static uint16_t read_le16(const void* p) {
    const uint8_t* b = (const uint8_t*)p;
    return (uint16_t)b[0] | ((uint16_t)b[1] << 8);
}

static uint32_t read_le32(const void* p) {
    const uint8_t* b = (const uint8_t*)p;
    return (uint32_t)b[0] | ((uint32_t)b[1] << 8) | ((uint32_t)b[2] << 16) | ((uint32_t)b[3] << 24);
}

static bool sockaddr_is_private_or_loopback(const struct sockaddr_storage* ss) {
    if (!ss) return true;
    if (ss->ss_family == AF_INET) {
        const struct sockaddr_in* sin = (const struct sockaddr_in*)ss;
        uint32_t ip = ntohl(sin->sin_addr.s_addr);
        if ((ip & 0xFF000000U) == 0x7F000000U) return true; // 127.0.0.0/8 loopback
        if ((ip & 0xFF000000U) == 0x0A000000U) return true; // 10.0.0.0/8
        if ((ip & 0xFFF00000U) == 0xAC100000U) return true; // 172.16.0.0/12
        if ((ip & 0xFFFF0000U) == 0xC0A80000U) return true; // 192.168.0.0/16
        if ((ip & 0xFFFF0000U) == 0xA9FE0000U) return true; // 169.254.0.0/16
        return false;
    }
    if (ss->ss_family == AF_INET6) {
        const struct sockaddr_in6* s6 = (const struct sockaddr_in6*)ss;
        const uint8_t* b = s6->sin6_addr.s6_addr;
        static const uint8_t lo[16] = {0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,1};
        if (memcmp(b, lo, 16) == 0) return true;
        if (b[0] == 0xfe && (b[1] & 0xc0) == 0x80) return true; // fe80::/10
        if ((b[0] & 0xfe) == 0xfc) return true;                 // fc00::/7
        return false;
    }
    return false;
}

static int aes_gcm_encrypt_cached(
    EVP_CIPHER_CTX** pctx,
    const uint8_t* key,
    const uint8_t* iv,
    const uint8_t* pt,
    int pt_len,
    uint8_t* ct,
    uint8_t* tag
) {
    if (!*pctx) {
        *pctx = EVP_CIPHER_CTX_new();
        if (!*pctx) return -1;
        if (EVP_EncryptInit_ex(*pctx, EVP_aes_128_gcm(), NULL, NULL, NULL) != 1 ||
            EVP_CIPHER_CTX_ctrl(*pctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) != 1 ||
            EVP_EncryptInit_ex(*pctx, NULL, NULL, key, NULL) != 1) {
            EVP_CIPHER_CTX_free(*pctx);
            *pctx = NULL;
            return -1;
        }
    }
    int out_len = 0, fin_len = 0;
    int ok = EVP_EncryptInit_ex(*pctx, NULL, NULL, NULL, iv) == 1
        && EVP_EncryptUpdate(*pctx, ct, &out_len, pt, pt_len) == 1
        && EVP_EncryptFinal_ex(*pctx, ct + out_len, &fin_len) == 1
        && EVP_CIPHER_CTX_ctrl(*pctx, EVP_CTRL_GCM_GET_TAG, 16, tag) == 1;
    return ok ? (out_len + fin_len) : -1;
}

static int aes_gcm_decrypt_cached(
    EVP_CIPHER_CTX** pctx,
    const uint8_t* key,
    const uint8_t* iv,
    const uint8_t* tag,
    const uint8_t* ct,
    int ct_len,
    uint8_t* pt
) {
    if (!*pctx) {
        *pctx = EVP_CIPHER_CTX_new();
        if (!*pctx) return -1;
        if (EVP_DecryptInit_ex(*pctx, EVP_aes_128_gcm(), NULL, NULL, NULL) != 1 ||
            EVP_CIPHER_CTX_ctrl(*pctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) != 1 ||
            EVP_DecryptInit_ex(*pctx, NULL, NULL, key, NULL) != 1) {
            EVP_CIPHER_CTX_free(*pctx);
            *pctx = NULL;
            return -1;
        }
    }
    int out_len = 0, fin_len = 0;
    int ok = EVP_DecryptInit_ex(*pctx, NULL, NULL, NULL, iv) == 1
        && EVP_DecryptUpdate(*pctx, pt, &out_len, ct, ct_len) == 1
        && EVP_CIPHER_CTX_ctrl(*pctx, EVP_CTRL_GCM_SET_TAG, 16, (void*)tag) == 1
        && EVP_DecryptFinal_ex(*pctx, pt + out_len, &fin_len) == 1;
    return ok ? (out_len + fin_len) : -1;
}

static int aes_cbc_encrypt_cached(
    EVP_CIPHER_CTX** pctx,
    const uint8_t* key,
    const uint8_t* iv,
    const uint8_t* pt,
    int pt_len,
    uint8_t* ct
) {
    if (!*pctx) {
        *pctx = EVP_CIPHER_CTX_new();
        if (!*pctx) return -1;
        if (EVP_EncryptInit_ex(*pctx, EVP_aes_128_cbc(), NULL, key, iv) != 1) {
            EVP_CIPHER_CTX_free(*pctx);
            *pctx = NULL;
            return -1;
        }
    }
    int out_len = 0, fin_len = 0;
    int ok = EVP_EncryptInit_ex(*pctx, NULL, NULL, NULL, iv) == 1
        && EVP_EncryptUpdate(*pctx, ct, &out_len, pt, pt_len) == 1
        && EVP_EncryptFinal_ex(*pctx, ct + out_len, &fin_len) == 1;
    return ok ? (out_len + fin_len) : -1;
}

static int aes_cbc_decrypt_cached(
    EVP_CIPHER_CTX** pctx,
    const uint8_t* key,
    const uint8_t* iv,
    const uint8_t* ct,
    int ct_len,
    uint8_t* pt
) {
    if (!*pctx) {
        *pctx = EVP_CIPHER_CTX_new();
        if (!*pctx) return -1;
        if (EVP_DecryptInit_ex(*pctx, EVP_aes_128_cbc(), NULL, key, iv) != 1) {
            EVP_CIPHER_CTX_free(*pctx);
            *pctx = NULL;
            return -1;
        }
    }
    int out_len = 0, fin_len = 0;
    int ok = EVP_DecryptInit_ex(*pctx, NULL, NULL, NULL, iv) == 1
        && EVP_DecryptUpdate(*pctx, pt, &out_len, ct, ct_len) == 1
        && EVP_DecryptFinal_ex(*pctx, pt + out_len, &fin_len) == 1;
    return ok ? (out_len + fin_len) : -1;
}

// ---------- Linux /dev/uinput virtual mouse & keyboard injection ----------

static int vk_to_linux_key(short vk) {
    if (vk >= 0x41 && vk <= 0x5A) {
        static const int alpha[26] = {
            KEY_A, KEY_B, KEY_C, KEY_D, KEY_E, KEY_F, KEY_G, KEY_H, KEY_I,
            KEY_J, KEY_K, KEY_L, KEY_M, KEY_N, KEY_O, KEY_P, KEY_Q, KEY_R,
            KEY_S, KEY_T, KEY_U, KEY_V, KEY_W, KEY_X, KEY_Y, KEY_Z
        };
        return alpha[vk - 0x41];
    }
    if (vk >= 0x30 && vk <= 0x39) {
        static const int digits[10] = {
            KEY_0, KEY_1, KEY_2, KEY_3, KEY_4, KEY_5, KEY_6, KEY_7, KEY_8, KEY_9
        };
        return digits[vk - 0x30];
    }
    if (vk >= 0x70 && vk <= 0x7B) {
        return KEY_F1 + (vk - 0x70);
    }
    switch (vk) {
        case 0x08: return KEY_BACKSPACE;
        case 0x09: return KEY_TAB;
        case 0x0D: return KEY_ENTER;
        case 0x1B: return KEY_ESC;
        case 0x20: return KEY_SPACE;
        case 0x21: return KEY_PAGEUP;
        case 0x22: return KEY_PAGEDOWN;
        case 0x23: return KEY_END;
        case 0x24: return KEY_HOME;
        case 0x25: return KEY_LEFT;
        case 0x26: return KEY_UP;
        case 0x27: return KEY_RIGHT;
        case 0x28: return KEY_DOWN;
        case 0x2D: return KEY_INSERT;
        case 0x2E: return KEY_DELETE;
        case 0xA0: return KEY_LEFTSHIFT;
        case 0xA1: return KEY_RIGHTSHIFT;
        case 0xA2: return KEY_LEFTCTRL;
        case 0xA3: return KEY_RIGHTCTRL;
        case 0xA4: return KEY_LEFTALT;
        case 0xA5: return KEY_RIGHTALT;
        case 0x5B: return KEY_LEFTMETA;
        case 0x5C: return KEY_RIGHTMETA;
        case 0x14: return KEY_CAPSLOCK;
        case 0xBA: return KEY_SEMICOLON;
        case 0xBB: return KEY_EQUAL;
        case 0xBC: return KEY_COMMA;
        case 0xBD: return KEY_MINUS;
        case 0xBE: return KEY_DOT;
        case 0xBF: return KEY_SLASH;
        case 0xC0: return KEY_GRAVE;
        case 0xDB: return KEY_LEFTBRACE;
        case 0xDC: return KEY_BACKSLASH;
        case 0xDD: return KEY_RIGHTBRACE;
        case 0xDE: return KEY_APOSTROPHE;
        default: return 0;
    }
}

static void uinput_emit(int fd, uint16_t type, uint16_t code, int32_t val) {
    if (fd < 0) return;
    struct input_event ev = {0};
    ev.type = type;
    ev.code = code;
    ev.value = val;
    for (int attempt = 0; attempt < 2; attempt++) {
        ssize_t written = write(fd, &ev, sizeof(ev));
        if (written == (ssize_t)sizeof(ev)) return;
        if (written < 0 && errno == EINTR) {
            attempt--;
            continue;
        }
        if (written < 0 && errno == EAGAIN) {
            struct pollfd pfd = { .fd = fd, .events = POLLOUT };
            poll(&pfd, 1, 1);
            continue;
        }
        break;
    }
}

static void uinput_sync(int fd) {
    uinput_emit(fd, EV_SYN, SYN_REPORT, 0);
}

static int uinput_open_virtual_input(void) {
    int fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK);
    if (fd < 0) return -1;

    ioctl(fd, UI_SET_EVBIT, EV_KEY);
    ioctl(fd, UI_SET_EVBIT, EV_REL);
    ioctl(fd, UI_SET_RELBIT, REL_X);
    ioctl(fd, UI_SET_RELBIT, REL_Y);
    ioctl(fd, UI_SET_RELBIT, REL_WHEEL);
    ioctl(fd, UI_SET_RELBIT, REL_HWHEEL);

    for (int k = 1; k <= 88; k++) {
        ioctl(fd, UI_SET_KEYBIT, k);
    }
    for (int k = 96; k <= 111; k++) {
        if (k == 99) continue; // exclude KEY_SYSRQ
        ioctl(fd, UI_SET_KEYBIT, k);
    }
    for (int k = 125; k <= 127; k++) {
        ioctl(fd, UI_SET_KEYBIT, k);
    }
    ioctl(fd, UI_SET_KEYBIT, BTN_LEFT);
    ioctl(fd, UI_SET_KEYBIT, BTN_RIGHT);
    ioctl(fd, UI_SET_KEYBIT, BTN_MIDDLE);
    ioctl(fd, UI_SET_KEYBIT, BTN_SIDE);
    ioctl(fd, UI_SET_KEYBIT, BTN_EXTRA);

    struct uinput_setup setup = {0};
    setup.id.bustype = BUS_VIRTUAL;
    setup.id.vendor = 0x1209;
    setup.id.product = 0x4C54;
    snprintf(setup.name, UINPUT_MAX_NAME_SIZE, "Lantern Virtual Input");

    if (ioctl(fd, UI_DEV_SETUP, &setup) < 0 || ioctl(fd, UI_DEV_CREATE) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int uinput_open_abs_mouse(void) {
    int fd = open("/dev/uinput", O_WRONLY | O_NONBLOCK);
    if (fd < 0) return -1;
    ioctl(fd, UI_SET_EVBIT, EV_KEY);
    ioctl(fd, UI_SET_KEYBIT, BTN_LEFT);
    ioctl(fd, UI_SET_KEYBIT, BTN_RIGHT);
    ioctl(fd, UI_SET_KEYBIT, BTN_MIDDLE);
    ioctl(fd, UI_SET_EVBIT, EV_ABS);

    struct uinput_abs_setup abs = {0};
    abs.absinfo.minimum = 0;
    abs.absinfo.maximum = 65535;
    abs.code = ABS_X;
    ioctl(fd, UI_ABS_SETUP, &abs);
    abs.code = ABS_Y;
    ioctl(fd, UI_ABS_SETUP, &abs);

    struct uinput_setup setup = {0};
    setup.id.bustype = BUS_VIRTUAL;
    setup.id.vendor = 0x1209;
    setup.id.product = 0x4C55;
    snprintf(setup.name, UINPUT_MAX_NAME_SIZE, "Lantern Absolute Pointer");
    if (ioctl(fd, UI_DEV_SETUP, &setup) < 0 || ioctl(fd, UI_DEV_CREATE) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int uinput_open_gamepad(int idx) {
    int fd = open("/dev/uinput", O_RDWR | O_NONBLOCK);
    if (fd < 0) return -1;

    ioctl(fd, UI_SET_EVBIT, EV_KEY);
    static const int btns[] = {
        BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR,
        BTN_SELECT, BTN_START, BTN_MODE, BTN_THUMBL, BTN_THUMBR
    };
    for (size_t i = 0; i < sizeof(btns) / sizeof(btns[0]); i++) {
        ioctl(fd, UI_SET_KEYBIT, btns[i]);
    }

    ioctl(fd, UI_SET_EVBIT, EV_ABS);
    struct uinput_abs_setup abs = {0};
    static const uint16_t stick_axes[] = { ABS_X, ABS_Y, ABS_RX, ABS_RY };
    for (size_t i = 0; i < 4; i++) {
        memset(&abs, 0, sizeof(abs));
        abs.code = stick_axes[i];
        abs.absinfo.minimum = -32768;
        abs.absinfo.maximum = 32767;
        abs.absinfo.flat = 128;
        ioctl(fd, UI_ABS_SETUP, &abs);
    }
    static const uint16_t trig_axes[] = { ABS_Z, ABS_RZ };
    for (size_t i = 0; i < 2; i++) {
        memset(&abs, 0, sizeof(abs));
        abs.code = trig_axes[i];
        abs.absinfo.minimum = 0;
        abs.absinfo.maximum = 255;
        ioctl(fd, UI_ABS_SETUP, &abs);
    }
    static const uint16_t hat_axes[] = { ABS_HAT0X, ABS_HAT0Y };
    for (size_t i = 0; i < 2; i++) {
        memset(&abs, 0, sizeof(abs));
        abs.code = hat_axes[i];
        abs.absinfo.minimum = -1;
        abs.absinfo.maximum = 1;
        ioctl(fd, UI_ABS_SETUP, &abs);
    }

    ioctl(fd, UI_SET_EVBIT, EV_FF);
    ioctl(fd, UI_SET_FFBIT, FF_RUMBLE);

    struct uinput_setup setup = {0};
    setup.id.bustype = BUS_USB;
    setup.id.vendor = 0x045e;
    setup.id.product = 0x028e;
    setup.id.version = 0x0114;
    setup.ff_effects_max = 16;
    snprintf(setup.name, UINPUT_MAX_NAME_SIZE, "Lantern Xbox 360 Pad %d", idx + 1);
    if (ioctl(fd, UI_DEV_SETUP, &setup) < 0 || ioctl(fd, UI_DEV_CREATE) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static void emit_gamepad_state_locked(
    int idx,
    uint16_t button_flags,
    uint8_t lt,
    uint8_t rt,
    int16_t lx,
    int16_t ly,
    int16_t rx,
    int16_t ry
) {
    if (idx < 0 || idx >= 4) return;
    if (g_host.gamepad_fds[idx] < 0) {
        g_host.gamepad_fds[idx] = uinput_open_gamepad(idx);
    }
    int fd = g_host.gamepad_fds[idx];
    if (fd < 0) return;

    uinput_emit(fd, EV_KEY, BTN_A, (button_flags & A_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_B, (button_flags & B_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_X, (button_flags & X_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_Y, (button_flags & Y_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_TL, (button_flags & LB_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_TR, (button_flags & RB_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_START, (button_flags & PLAY_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_SELECT, (button_flags & BACK_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_MODE, (button_flags & SPECIAL_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_THUMBL, (button_flags & LS_CLK_FLAG) != 0);
    uinput_emit(fd, EV_KEY, BTN_THUMBR, (button_flags & RS_CLK_FLAG) != 0);

    int hat_x = ((button_flags & RIGHT_FLAG) ? 1 : 0) - ((button_flags & LEFT_FLAG) ? 1 : 0);
    int hat_y = ((button_flags & DOWN_FLAG) ? 1 : 0) - ((button_flags & UP_FLAG) ? 1 : 0);
    uinput_emit(fd, EV_ABS, ABS_HAT0X, hat_x);
    uinput_emit(fd, EV_ABS, ABS_HAT0Y, hat_y);

    uinput_emit(fd, EV_ABS, ABS_Z, lt);
    uinput_emit(fd, EV_ABS, ABS_RZ, rt);
    uinput_emit(fd, EV_ABS, ABS_X, lx);
    uinput_emit(fd, EV_ABS, ABS_Y, ly == -32768 ? 32767 : -ly);
    uinput_emit(fd, EV_ABS, ABS_RX, rx);
    uinput_emit(fd, EV_ABS, ABS_RY, ry == -32768 ? 32767 : -ry);
    uinput_sync(fd);
}

static void emit_gamepad_state(
    int idx,
    uint16_t button_flags,
    uint8_t lt,
    uint8_t rt,
    int16_t lx,
    int16_t ly,
    int16_t rx,
    int16_t ry
) {
    pthread_mutex_lock(&g_host.uinput_lock);
    emit_gamepad_state_locked(idx, button_flags, lt, rt, lx, ly, rx, ry);
    pthread_mutex_unlock(&g_host.uinput_lock);
}

static void remap_abs_to_desktop_norm(
    int x, int y, int src_w, int src_h,
    int mon_x, int mon_y, int mon_w, int mon_h,
    int desk_w, int desk_h,
    int* out_nx, int* out_ny
) {
    if (src_w <= 0 || src_h <= 0) {
        if (out_nx) *out_nx = 0;
        if (out_ny) *out_ny = 0;
        return;
    }
    int mw = mon_w > 0 ? mon_w : src_w;
    int mh = mon_h > 0 ? mon_h : src_h;
    int dw = desk_w > 0 ? desk_w : (mon_x + mw);
    int dh = desk_h > 0 ? desk_h : (mon_y + mh);
    if (dw <= 0) dw = mw;
    if (dh <= 0) dh = mh;
    int64_t vx = (int64_t)mon_x + ((int64_t)x * (int64_t)mw) / (int64_t)src_w;
    int64_t vy = (int64_t)mon_y + ((int64_t)y * (int64_t)mh) / (int64_t)src_h;
    int nx = (int)((vx * 65535LL) / dw);
    int ny = (int)((vy * 65535LL) / dh);
    if (nx < 0) nx = 0; else if (nx > 65535) nx = 65535;
    if (ny < 0) ny = 0; else if (ny > 65535) ny = 65535;
    if (out_nx) *out_nx = nx;
    if (out_ny) *out_ny = ny;
}

static bool init_portal_remotedesktop(void) {
    if (g_host.portal_rd_ready && g_host.portal_rd_conn && g_host.portal_rd_session[0]) {
        return true;
    }
    const char* dbus_env = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!dbus_env || !dbus_env[0]) return false;

    DBusError err;
    dbus_error_init(&err);
    DBusConnection* conn = dbus_bus_get(DBUS_BUS_SESSION, &err);
    if (!conn || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        return false;
    }

    static atomic_uint rd_seq = 1;
    uint32_t s = atomic_fetch_add(&rd_seq, 1);
    char req_tok[64], ses_tok[64];
    snprintf(req_tok, sizeof(req_tok), "lantern_rd_req_%u_%u", (unsigned)getpid(), s);
    snprintf(ses_tok, sizeof(ses_tok), "lantern_rd_ses_%u_%u", (unsigned)getpid(), s);

    dbus_bus_add_match(
        conn,
        "type='signal',sender='org.freedesktop.portal.Desktop',interface='org.freedesktop.portal.Request',member='Response'",
        &err
    );
    dbus_connection_flush(conn);

    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "CreateSession"
    );
    if (!msg) return false;
    DBusMessageIter iter, dict, entry, var;
    dbus_message_iter_init_append(msg, &iter);
    dbus_message_iter_open_container(&iter, DBUS_TYPE_ARRAY, "{sv}", &dict);
    const char* k_ht = "handle_token";
    const char* v_ht = req_tok;
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_ht);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &v_ht);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);

    const char* k_st = "session_handle_token";
    const char* v_st = ses_tok;
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_st);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &v_st);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);
    dbus_message_iter_close_container(&iter, &dict);

    DBusMessage* reply = dbus_connection_send_with_reply_and_block(conn, msg, 1500, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return false;
    }
    const char* req_path = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &req_path, DBUS_TYPE_INVALID);
    char expected_req[256];
    snprintf(expected_req, sizeof(expected_req), "%s", req_path ? req_path : "");
    dbus_message_unref(reply);

    char ses_handle[256] = {0};
    uint64_t deadline = mono_us() + 1500000ULL;
    while (mono_us() < deadline && !ses_handle[0]) {
        dbus_connection_read_write(conn, 50);
        DBusMessage* sig;
        while ((sig = dbus_connection_pop_message(conn)) != NULL) {
            if (dbus_message_is_signal(sig, "org.freedesktop.portal.Request", "Response") &&
                strcmp(dbus_message_get_path(sig), expected_req) == 0) {
                DBusMessageIter si, arr, e, v;
                uint32_t code = 1;
                dbus_message_iter_init(sig, &si);
                dbus_message_iter_get_basic(&si, &code);
                dbus_message_iter_next(&si);
                if (code == 0 && dbus_message_iter_get_arg_type(&si) == DBUS_TYPE_ARRAY) {
                    dbus_message_iter_recurse(&si, &arr);
                    while (dbus_message_iter_get_arg_type(&arr) == DBUS_TYPE_DICT_ENTRY) {
                        const char* k = NULL;
                        dbus_message_iter_recurse(&arr, &e);
                        dbus_message_iter_get_basic(&e, &k);
                        dbus_message_iter_next(&e);
                        if (k && strcmp(k, "session_handle") == 0) {
                            dbus_message_iter_recurse(&e, &v);
                            const char* sh = NULL;
                            dbus_message_iter_get_basic(&v, &sh);
                            if (sh) snprintf(ses_handle, sizeof(ses_handle), "%s", sh);
                        }
                        dbus_message_iter_next(&arr);
                    }
                }
            }
            dbus_message_unref(sig);
        }
    }
    if (!ses_handle[0]) return false;

    // SelectDevices (keyboard | pointer = 3)
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "SelectDevices"
    );
    const char* sh_ptr = ses_handle;
    dbus_message_iter_init_append(msg, &iter);
    dbus_message_iter_append_basic(&iter, DBUS_TYPE_OBJECT_PATH, &sh_ptr);
    dbus_message_iter_open_container(&iter, DBUS_TYPE_ARRAY, "{sv}", &dict);
    const char* k_ty = "types";
    uint32_t v_ty = 3; // KEYBOARD (1) | POINTER (2)
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_ty);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v_ty);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);
    dbus_message_iter_close_container(&iter, &dict);

    reply = dbus_connection_send_with_reply_and_block(conn, msg, 1500, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return false;
    }
    dbus_message_unref(reply);

    g_host.portal_rd_conn = conn;
    snprintf(g_host.portal_rd_session, sizeof(g_host.portal_rd_session), "%s", ses_handle);
    g_host.portal_rd_ready = true;
    return true;
}

static void close_portal_session(const char* session_handle);

static void close_portal_remotedesktop(void) {
    if (g_host.portal_rd_ready && g_host.portal_rd_session[0]) {
        close_portal_session(g_host.portal_rd_session);
    }
    g_host.portal_rd_conn = NULL;
    g_host.portal_rd_session[0] = '\0';
    g_host.portal_rd_ready = false;
}

static void portal_emit_pointer_motion(double dx, double dy) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerMotion"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &dx);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &dy);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void portal_emit_pointer_abs(double x, double y) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerMotionAbsolute"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    uint32_t stream_id = g_host.portal_rd_stream_id;
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &stream_id);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &x);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_DOUBLE, &y);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void portal_emit_pointer_button(int32_t btn, uint32_t pressed) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerButton"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &btn);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &pressed);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void portal_emit_pointer_axis(int32_t steps) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyPointerAxisDiscrete"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    uint32_t axis = 0; // vertical
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &axis);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &steps);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void portal_emit_keyboard_keycode(int32_t keycode, uint32_t pressed) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyKeyboardKeycode"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &keycode);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &pressed);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void portal_emit_keyboard_keysym(int32_t keysym, uint32_t pressed) {
    if (!g_host.portal_rd_ready || !g_host.portal_rd_conn) return;
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop", "NotifyKeyboardKeysym"
    );
    if (!msg) return;
    const char* sh = g_host.portal_rd_session;
    DBusMessageIter it, opt;
    dbus_message_iter_init_append(msg, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_OBJECT_PATH, &sh);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &opt);
    dbus_message_iter_close_container(&it, &opt);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &keysym);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &pressed);
    dbus_connection_send(g_host.portal_rd_conn, msg, NULL);
    dbus_connection_flush(g_host.portal_rd_conn);
    dbus_message_unref(msg);
}

static void handle_input_packet(const uint8_t* data, int len) {
    if (len < (int)sizeof(NV_INPUT_HEADER)) return;
    const NV_INPUT_HEADER* hdr = (const NV_INPUT_HEADER*)data;
    uint32_t magic = hdr->magic;

    pthread_mutex_lock(&g_host.uinput_lock);
    if ((magic == MOUSE_MOVE_REL_MAGIC || magic == MOUSE_MOVE_REL_MAGIC_GEN5) &&
        len >= (int)sizeof(NV_REL_MOUSE_MOVE_PACKET)) {
        const NV_REL_MOUSE_MOVE_PACKET* p = (const NV_REL_MOUSE_MOVE_PACKET*)data;
        int16_t dx = (int16_t)ntohs((uint16_t)p->deltaX);
        int16_t dy = (int16_t)ntohs((uint16_t)p->deltaY);
        if (g_host.uinput_fd >= 0) {
            uinput_emit(g_host.uinput_fd, EV_REL, REL_X, dx);
            uinput_emit(g_host.uinput_fd, EV_REL, REL_Y, dy);
            uinput_sync(g_host.uinput_fd);
        } else if (g_host.portal_rd_ready) {
            portal_emit_pointer_motion((double)dx, (double)dy);
        }
    } else if (magic == MOUSE_MOVE_ABS_MAGIC && len >= (int)sizeof(NV_ABS_MOUSE_MOVE_PACKET)) {
        const NV_ABS_MOUSE_MOVE_PACKET* p = (const NV_ABS_MOUSE_MOVE_PACKET*)data;
        int16_t x = (int16_t)ntohs((uint16_t)p->x);
        int16_t y = (int16_t)ntohs((uint16_t)p->y);
        int16_t w = (int16_t)ntohs((uint16_t)p->width);
        int16_t h = (int16_t)ntohs((uint16_t)p->height);
        if (w > 0 && h > 0) {
            if (g_host.uinput_abs_fd >= 0) {
                int ax = 0, ay = 0;
                remap_abs_to_desktop_norm(
                    x, y, w, h,
                    g_host.stream_pos_x, g_host.stream_pos_y,
                    g_host.stream_src_w, g_host.stream_src_h,
                    g_host.desktop_w, g_host.desktop_h,
                    &ax, &ay
                );
                uinput_emit(g_host.uinput_abs_fd, EV_ABS, ABS_X, ax);
                uinput_emit(g_host.uinput_abs_fd, EV_ABS, ABS_Y, ay);
                uinput_sync(g_host.uinput_abs_fd);
            } else if (g_host.portal_rd_ready) {
                int mw = g_host.stream_src_w > 0 ? g_host.stream_src_w : g_host.width;
                int mh = g_host.stream_src_h > 0 ? g_host.stream_src_h : g_host.height;
                portal_emit_pointer_abs(((double)x * mw) / w, ((double)y * mh) / h);
            }
        }
    } else if ((magic == MOUSE_BUTTON_DOWN_EVENT_MAGIC_GEN5 || magic == MOUSE_BUTTON_UP_EVENT_MAGIC_GEN5) &&
               len >= (int)sizeof(NV_MOUSE_BUTTON_PACKET)) {
        const NV_MOUSE_BUTTON_PACKET* p = (const NV_MOUSE_BUTTON_PACKET*)data;
        int btn = 0;
        switch (p->button) {
            case 1: btn = BTN_LEFT; break;
            case 2: btn = BTN_MIDDLE; break;
            case 3: btn = BTN_RIGHT; break;
            case 4: btn = BTN_SIDE; break;
            case 5: btn = BTN_EXTRA; break;
            default: break;
        }
        if (btn != 0) {
            int val = (magic == MOUSE_BUTTON_DOWN_EVENT_MAGIC_GEN5) ? 1 : 0;
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_KEY, (uint16_t)btn, val);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_pointer_button(btn, (uint32_t)val);
            }
        }
    } else if ((magic == KEY_DOWN_EVENT_MAGIC || magic == KEY_UP_EVENT_MAGIC) &&
               len >= (int)sizeof(NV_KEYBOARD_PACKET)) {
        const NV_KEYBOARD_PACKET* p = (const NV_KEYBOARD_PACKET*)data;
        int linux_key = vk_to_linux_key((short)(p->keyCode & 0xFF));
        if (linux_key != 0) {
            int pressed = (magic == KEY_DOWN_EVENT_MAGIC) ? 1 : 0;
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_KEY, (uint16_t)linux_key, pressed);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_keyboard_keycode(linux_key, (uint32_t)pressed);
            }
        }
    } else if ((magic == SCROLL_MAGIC || magic == SCROLL_MAGIC_GEN5) &&
               len >= (int)sizeof(NV_SCROLL_PACKET)) {
        const NV_SCROLL_PACKET* p = (const NV_SCROLL_PACKET*)data;
        int16_t amt = (int16_t)ntohs((uint16_t)p->scrollAmt1);
        int clicks = amt / 120;
        if (clicks == 0 && amt != 0) clicks = amt > 0 ? 1 : -1;
        if (clicks != 0) {
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_REL, REL_WHEEL, clicks);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_pointer_axis(clicks);
            }
        }
    } else if ((magic == MULTI_CONTROLLER_MAGIC || magic == MULTI_CONTROLLER_MAGIC_GEN5) &&
               len >= (int)(sizeof(NV_INPUT_HEADER) + 20)) {
        const NV_MULTI_CONTROLLER_PACKET* p = (const NV_MULTI_CONTROLLER_PACKET*)data;
        int pad = (int)read_le16(&p->controllerNumber);
        g_host.active_gamepad_mask = read_le16(&p->activeGamepadMask);
        if (pad >= 0 && pad < 4 && ((g_host.active_gamepad_mask & (1U << pad)) != 0 || pad == 0)) {
            emit_gamepad_state_locked(
                pad,
                read_le16(&p->buttonFlags),
                p->leftTrigger,
                p->rightTrigger,
                (int16_t)read_le16(&p->leftStickX),
                (int16_t)read_le16(&p->leftStickY),
                (int16_t)read_le16(&p->rightStickX),
                (int16_t)read_le16(&p->rightStickY)
            );
        }
    } else if (magic == CONTROLLER_MAGIC && len >= (int)sizeof(NV_CONTROLLER_PACKET)) {
        const NV_CONTROLLER_PACKET* p = (const NV_CONTROLLER_PACKET*)data;
        emit_gamepad_state_locked(
            0,
            read_le16(&p->buttonFlags),
            p->leftTrigger,
            p->rightTrigger,
            (int16_t)read_le16(&p->leftStickX),
            (int16_t)read_le16(&p->leftStickY),
            (int16_t)read_le16(&p->rightStickX),
            (int16_t)read_le16(&p->rightStickY)
        );
    }
    pthread_mutex_unlock(&g_host.uinput_lock);
}

// ---------- XDG ScreenCast Portal + PipeWire Capture ----------

#include "lantern_host_pw_capture.inc"
#include "lantern_host_cuda_egl.inc"
#include "lantern_host_vaapi_egl.inc"
typedef struct VideoSendScratch {
    uint8_t* raw_buf;
    size_t raw_buf_cap;
    uint8_t* parity_mem;
    size_t parity_cap;
    uint8_t** shard_ptrs;
    size_t shard_ptrs_cap;
    uint8_t* send_pkt;
    size_t send_pkt_cap;
    reed_solomon* rs;
    int rs_k;
    int rs_m;
    EVP_CIPHER_CTX* gcm_ctx;
} VideoSendScratch;

static void destroy_video_send_scratch(VideoSendScratch* sc) {
    if (!sc) return;
    free(sc->raw_buf);
    free(sc->parity_mem);
    free(sc->shard_ptrs);
    free(sc->send_pkt);
    if (sc->rs) reed_solomon_release(sc->rs);
    if (sc->gcm_ctx) EVP_CIPHER_CTX_free(sc->gcm_ctx);
    memset(sc, 0, sizeof(*sc));
}

static void send_video_frame_fec_ex(
    VideoSendScratch* sc,
    const uint8_t* frame_bytes,
    size_t frame_len,
    bool is_idr,
    uint32_t frame_index,
    uint16_t* lowseq,
    uint16_t proc_latency_tenth_ms,
    uint32_t rtp_ts,
    int sock,
    const struct sockaddr* peer,
    socklen_t peer_len,
    int pkt_size,
    int req_fec_pct,
    bool encrypt_video,
    const uint8_t* ri_key,
    uint64_t* iv_counter,
    int net_profile,
    int pacing_kbps,
    bool* gso_disabled
) {
    if (pkt_size <= 0) pkt_size = 1024;
    size_t blocksize = (size_t)pkt_size + MAX_RTP_HEADER_SIZE;
    size_t payload_blocksize = blocksize - sizeof(video_packet_raw_t);

    video_short_frame_header_t fhdr = {0};
    fhdr.headerType = 0x01;
    fhdr.frame_processing_latency = proc_latency_tenth_ms;
    fhdr.frameType = is_idr ? 2 : 1;
    size_t per_pkt_net = (size_t)pkt_size - sizeof(NV_VIDEO_PACKET);
    uint16_t rem = (uint16_t)((frame_len + sizeof(fhdr)) % per_pkt_net);
    fhdr.lastPayloadLen = rem == 0 ? (uint16_t)per_pkt_net : rem;

    size_t combined_len = sizeof(fhdr) + frame_len;
    size_t num_pkts = (combined_len + payload_blocksize - 1) / payload_blocksize;
    if (num_pkts == 0) num_pkts = 1;

    size_t raw_buf_len = num_pkts * blocksize;
    if (raw_buf_len > sc->raw_buf_cap) {
        size_t ncap = raw_buf_len + blocksize * 16;
        uint8_t* nb = (uint8_t*)realloc(sc->raw_buf, ncap);
        if (!nb) return;
        sc->raw_buf = nb;
        sc->raw_buf_cap = ncap;
    }

    // Direct 1-pass scatter into packet slots without intermediate combined buffer or full-buffer memset.
    size_t f_off = 0;
    for (size_t i = 0; i < num_pkts; i++) {
        uint8_t* slot = sc->raw_buf + i * blocksize;
        memset(slot, 0, sizeof(video_packet_raw_t));
        uint8_t* dst = slot + sizeof(video_packet_raw_t);
        size_t dst_cap = payload_blocksize;
        if (i == 0) {
            memcpy(dst, &fhdr, sizeof(fhdr));
            dst += sizeof(fhdr);
            dst_cap -= sizeof(fhdr);
        }
        size_t avail = frame_len - f_off;
        size_t copy_n = avail < dst_cap ? avail : dst_cap;
        if (copy_n > 0) {
            memcpy(dst, frame_bytes + f_off, copy_n);
            f_off += copy_n;
        }
        if (copy_n < dst_cap) {
            memset(dst + copy_n, 0, dst_cap - copy_n);
        }
    }

    int fec_pct = req_fec_pct > 0 ? req_fec_pct : 0;
    if (fec_pct > 40) fec_pct = 40;
    size_t max_data_shards = fec_pct > 0
        ? (FEC_MAX_DATA_SHARDS * 100) / (100 + (size_t)fec_pct)
        : FEC_MAX_DATA_SHARDS;
    if (max_data_shards == 0) max_data_shards = 1;
    size_t fec_blocks = (num_pkts + max_data_shards - 1) / max_data_shards;
    if (fec_blocks > MAX_FEC_BLOCKS) {
        fec_blocks = MAX_FEC_BLOCKS;
    }

    size_t pkts_per_block = (num_pkts + fec_blocks - 1) / fec_blocks;
    size_t send_stride = blocksize + sizeof(ENC_VIDEO_HEADER);

    size_t pkt_cursor = 0;
    for (size_t b = 0; b < fec_blocks && pkt_cursor < num_pkts; b++) {
        size_t data_shards = num_pkts - pkt_cursor;
        if (b + 1 < fec_blocks && data_shards > pkts_per_block) {
            data_shards = pkts_per_block;
        }
        if (data_shards > 255) {
            data_shards = 255;
        }
        int eff_pct = fec_pct;
        if (fec_pct > 0 && data_shards > 0) {
            if (eff_pct > 200) eff_pct = 200;
            while (eff_pct > 0 && data_shards + ((data_shards * (size_t)eff_pct + 99) / 100) > 255) {
                eff_pct--;
            }
        } else {
            eff_pct = 0;
        }
        size_t parity_shards = eff_pct > 0 ? (data_shards * (size_t)eff_pct + 99) / 100 : 0;
        size_t total_shards = data_shards + parity_shards;

        if (encrypt_video) {
            size_t batch_need = (total_shards > 256 ? total_shards : 256) * send_stride;
            if (batch_need > sc->send_pkt_cap) {
                uint8_t* nb = (uint8_t*)realloc(sc->send_pkt, batch_need);
                if (!nb) return;
                sc->send_pkt = nb;
                sc->send_pkt_cap = batch_need;
            }
        }

        for (size_t x = 0; x < data_shards; x++) {
            video_packet_raw_t* vp = (video_packet_raw_t*)(sc->raw_buf + (pkt_cursor + x) * blocksize);
            vp->rtp.header = 0x80 | FLAG_EXTENSION;
            vp->rtp.packetType = 0;
            vp->rtp.sequenceNumber = htons((uint16_t)(*lowseq + (uint16_t)x));
            vp->rtp.timestamp = htonl(rtp_ts);
            vp->rtp.ssrc = 0;
            vp->packet.streamPacketIndex = (uint32_t)(*lowseq + x) << 8;
            vp->packet.frameIndex = frame_index;
            vp->packet.flags = FLAG_CONTAINS_PIC_DATA;
            if (x == 0) vp->packet.flags |= FLAG_SOF;
            if (x + 1 == data_shards) vp->packet.flags |= FLAG_EOF;
            vp->packet.multiFecFlags = 0x10;
            vp->packet.multiFecBlocks = (uint8_t)((b << 4) | ((fec_blocks - 1) << 6));
            vp->packet.fecInfo = (uint32_t)((x << 12) | (data_shards << 22) | ((size_t)eff_pct << 4));
        }

        if (parity_shards > 0) {
            size_t p_need = parity_shards * blocksize;
            if (p_need > sc->parity_cap) {
                uint8_t* np = (uint8_t*)realloc(sc->parity_mem, p_need);
                if (!np) return;
                sc->parity_mem = np;
                sc->parity_cap = p_need;
            }
        }
        if (total_shards > sc->shard_ptrs_cap) {
            uint8_t** ns = (uint8_t**)realloc(sc->shard_ptrs, total_shards * sizeof(uint8_t*));
            if (!ns) return;
            sc->shard_ptrs = ns;
            sc->shard_ptrs_cap = total_shards;
        }
        for (size_t x = 0; x < data_shards; x++) {
            sc->shard_ptrs[x] = sc->raw_buf + (pkt_cursor + x) * blocksize;
        }
        for (size_t x = 0; x < parity_shards; x++) {
            sc->shard_ptrs[data_shards + x] = sc->parity_mem + x * blocksize;
        }

        if (parity_shards > 0) {
            if (!sc->rs || sc->rs_k != (int)data_shards || sc->rs_m != (int)parity_shards) {
                if (sc->rs) reed_solomon_release(sc->rs);
                sc->rs = reed_solomon_new((int)data_shards, (int)parity_shards);
                sc->rs_k = (int)data_shards;
                sc->rs_m = (int)parity_shards;
            }
            if (sc->rs) {
                reed_solomon_encode(sc->rs, sc->shard_ptrs, (int)total_shards, (int)blocksize);
            }
            for (size_t x = data_shards; x < total_shards; x++) {
                video_packet_raw_t* vp = (video_packet_raw_t*)sc->shard_ptrs[x];
                vp->rtp.header = 0x80 | FLAG_EXTENSION;
                vp->rtp.sequenceNumber = htons((uint16_t)(*lowseq + (uint16_t)x));
                vp->rtp.timestamp = htonl(rtp_ts);
                vp->packet.frameIndex = frame_index;
                vp->packet.multiFecBlocks = (uint8_t)((b << 4) | ((fec_blocks - 1) << 6));
                vp->packet.fecInfo = (uint32_t)((x << 12) | (data_shards << 22) | ((size_t)eff_pct << 4));
            }
        }

#ifdef __linux__
        for (size_t base = 0; base < total_shards; base += 256) {
            struct mmsghdr msgs[256];
            struct iovec iovs[256];
            unsigned int msg_cnt = 0;
            size_t chunk = total_shards - base;
            if (chunk > 256) chunk = 256;
            for (size_t k = 0; k < chunk; k++) {
                size_t x = base + k;
                if (encrypt_video) {
                    uint8_t iv[12] = {0};
                    uint64_t c = (*iv_counter)++;
                    memcpy(iv, &c, sizeof(c));
                    iv[11] = 'V';
                    uint8_t* out_pkt = sc->send_pkt + x * send_stride;
                    ENC_VIDEO_HEADER* hdr = (ENC_VIDEO_HEADER*)out_pkt;
                    memcpy(hdr->iv, iv, 12);
                    hdr->frameNumber = frame_index;
                    if (aes_gcm_encrypt_cached(&sc->gcm_ctx, ri_key, iv,
                                               sc->shard_ptrs[x], (int)blocksize,
                                               out_pkt + sizeof(ENC_VIDEO_HEADER), hdr->tag) > 0) {
                        iovs[msg_cnt].iov_base = out_pkt;
                        iovs[msg_cnt].iov_len = send_stride;
                        memset(&msgs[msg_cnt], 0, sizeof(struct mmsghdr));
                        msgs[msg_cnt].msg_hdr.msg_name = (void*)peer;
                        msgs[msg_cnt].msg_hdr.msg_namelen = peer_len;
                        msgs[msg_cnt].msg_hdr.msg_iov = &iovs[msg_cnt];
                        msgs[msg_cnt].msg_hdr.msg_iovlen = 1;
                        msg_cnt++;
                    }
                } else {
                    iovs[msg_cnt].iov_base = sc->shard_ptrs[x];
                    iovs[msg_cnt].iov_len = blocksize;
                    memset(&msgs[msg_cnt], 0, sizeof(struct mmsghdr));
                    msgs[msg_cnt].msg_hdr.msg_name = (void*)peer;
                    msgs[msg_cnt].msg_hdr.msg_namelen = peer_len;
                    msgs[msg_cnt].msg_hdr.msg_iov = &iovs[msg_cnt];
                    msgs[msg_cnt].msg_hdr.msg_iovlen = 1;
                    msg_cnt++;
                }
            }

            unsigned int sent = 0;
            // LAN mode: opportunistically coalesce contiguous encrypted datagrams via Linux UDP_SEGMENT GSO.
            if (net_profile == 0 && encrypt_video && msg_cnt >= 4 && msg_cnt == (unsigned int)chunk &&
                (!gso_disabled || !*gso_disabled)) {
                while (sent < msg_cnt) {
                    unsigned int batch = msg_cnt - sent;
                    if (batch > 64) batch = 64;
                    if (batch < 4) break;
                    struct iovec gso_iov = {
                        .iov_base = iovs[sent].iov_base,
                        .iov_len = (size_t)batch * send_stride,
                    };
                    char cbuf[CMSG_SPACE(sizeof(uint16_t))];
                    memset(cbuf, 0, sizeof(cbuf));
                    struct msghdr gso_msg = {0};
                    gso_msg.msg_name = (void*)peer;
                    gso_msg.msg_namelen = peer_len;
                    gso_msg.msg_iov = &gso_iov;
                    gso_msg.msg_iovlen = 1;
                    gso_msg.msg_control = cbuf;
                    gso_msg.msg_controllen = sizeof(cbuf);
                    struct cmsghdr* cm = CMSG_FIRSTHDR(&gso_msg);
                    cm->cmsg_level = SOL_UDP;
                    cm->cmsg_type = UDP_SEGMENT;
                    cm->cmsg_len = CMSG_LEN(sizeof(uint16_t));
                    uint16_t gso_sz = (uint16_t)send_stride;
                    memcpy(CMSG_DATA(cm), &gso_sz, sizeof(uint16_t));
                    ssize_t gn = sendmsg(sock, &gso_msg, 0);
                    if (gn < 0) {
                        if (errno == EINTR) continue;
                        if (gso_disabled) *gso_disabled = true;
                        break;
                    }
                    sent += batch;
                }
            }

            // Wi-Fi / WAN mode: micro-burst pacer (8-pkt bursts) prevents overflowing router/AP queues on large IDRs.
            unsigned int burst_cap = (net_profile == 1 && total_shards > 16) ? 8U : msg_cnt;
            bool retried_eagain = false;
            while (sent < msg_cnt) {
                unsigned int want = msg_cnt - sent;
                if (want > burst_cap) want = burst_cap;
                int n = sendmmsg(sock, &msgs[sent], want, 0);
                if (n < 0) {
                    if (errno == EINTR) continue;
                    if ((errno == EAGAIN || errno == EWOULDBLOCK) && !retried_eagain) {
                        retried_eagain = true;
                        struct pollfd pfd = { .fd = sock, .events = POLLOUT };
                        if (poll(&pfd, 1, 2) > 0) continue;
                    }
                    break;
                }
                if (n == 0) break;
                sent += (unsigned int)n;
                retried_eagain = false;
                if (net_profile == 1 && (sent < msg_cnt || base + chunk < total_shards)) {
                    size_t wire_bytes = (size_t)n * (encrypt_video ? send_stride : blocksize);
                    int eff_kbps = pacing_kbps > 2000 ? pacing_kbps : 2000;
                    uint64_t pace_us = (wire_bytes * 8ULL * 1000ULL) / (uint64_t)(eff_kbps * 2);
                    if (pace_us < 50ULL) pace_us = 50ULL;
                    if (pace_us > 1200ULL) pace_us = 1200ULL;
                    struct timespec ts_p = { .tv_sec = 0, .tv_nsec = (long)(pace_us * 1000ULL) };
                    clock_nanosleep(CLOCK_MONOTONIC, 0, &ts_p, NULL);
                }
            }
        }
#else
        for (size_t x = 0; x < total_shards; x++) {
            if (encrypt_video) {
                uint8_t iv[12] = {0};
                uint64_t c = (*iv_counter)++;
                memcpy(iv, &c, sizeof(c));
                iv[11] = 'V';
                ENC_VIDEO_HEADER* hdr = (ENC_VIDEO_HEADER*)sc->send_pkt;
                memcpy(hdr->iv, iv, 12);
                hdr->frameNumber = frame_index;
                if (aes_gcm_encrypt_cached(&sc->gcm_ctx, ri_key, iv,
                                           sc->shard_ptrs[x], (int)blocksize,
                                           sc->send_pkt + sizeof(ENC_VIDEO_HEADER), hdr->tag) > 0) {
                    sendto(sock, sc->send_pkt, send_stride, 0, peer, peer_len);
                }
            } else {
                sendto(sock, sc->shard_ptrs[x], blocksize, 0, peer, peer_len);
            }
        }
#endif

        *lowseq = (uint16_t)(*lowseq + (uint16_t)total_shards);
        pkt_cursor += data_shards;
    }
}

static void send_video_frame_fec_fast(
    VideoSendScratch* sc,
    const uint8_t* frame_bytes,
    size_t frame_len,
    bool is_idr,
    uint32_t frame_index,
    uint16_t* lowseq,
    uint16_t proc_latency_tenth_ms,
    uint32_t rtp_ts
) {
    int fec_pct = atomic_load(&g_host.dynamic_fec_pct);
    if (fec_pct <= 0) {
        fec_pct = g_host.cfg.fec_percentage > 0 ? g_host.cfg.fec_percentage : 20;
    }
    int net_profile = (int)atomic_load(&g_host.net_profile);
    int pacing_kbps = atomic_load(&g_host.target_bitrate_kbps);
    if (pacing_kbps <= 0) pacing_kbps = g_host.bitrate_kbps > 0 ? g_host.bitrate_kbps : 20000;
    send_video_frame_fec_ex(
        sc,
        frame_bytes,
        frame_len,
        is_idr,
        frame_index,
        lowseq,
        proc_latency_tenth_ms,
        rtp_ts,
        g_host.video_sock,
        (const struct sockaddr*)&g_host.video_peer,
        g_host.video_peer_len,
        g_host.packet_size,
        fec_pct,
        (g_host.encryption_enabled & SS_ENC_VIDEO) != 0,
        g_host.active_launch.ri_key,
        &g_host.video_gcm_iv_counter,
        net_profile,
        pacing_kbps,
        &g_host.gso_disabled
    );
}

static AVCodecContext* open_video_encoder_cuda(
    int w, int h, int fps, int bitrate_kbps, int video_fmt, AVBufferRef* hw_frames_ctx
) {
    const char* names[4] = {NULL, NULL, NULL, NULL};
    if (video_fmt == 1) {
        names[0] = "hevc_nvenc";
        names[1] = "h264_nvenc";
    } else if (video_fmt == 2) {
        names[0] = "av1_nvenc";
        names[1] = "hevc_nvenc";
        names[2] = "h264_nvenc";
    } else {
        names[0] = "h264_nvenc";
    }

    for (int i = 0; i < 4 && names[i] != NULL; i++) {
        const AVCodec* codec = avcodec_find_encoder_by_name(names[i]);
        if (!codec) continue;
        AVCodecContext* ctx = avcodec_alloc_context3(codec);
        if (!ctx) continue;

        ctx->width = w;
        ctx->height = h;
        ctx->time_base = (AVRational){1, fps};
        ctx->framerate = (AVRational){fps, 1};
        ctx->pix_fmt = AV_PIX_FMT_CUDA;
        ctx->hw_frames_ctx = av_buffer_ref(hw_frames_ctx);
        ctx->bit_rate = (int64_t)bitrate_kbps * 1000LL;
        ctx->rc_max_rate = ctx->bit_rate;
        int vbv = (int)(ctx->bit_rate / fps) * 4;
        ctx->rc_buffer_size = vbv > 65536 ? vbv : 65536;
        ctx->gop_size = fps * 2;
        ctx->max_b_frames = 0;
        ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;

        bool is_p010 = false;
        if (hw_frames_ctx) {
            AVHWFramesContext* fc = (AVHWFramesContext*)hw_frames_ctx->data;
            if (fc && fc->sw_format == AV_PIX_FMT_P010LE) is_p010 = true;
        }
        if (is_p010 && strstr(names[i], "hevc_nvenc")) {
            ctx->profile = AV_PROFILE_HEVC_MAIN_10;
            ctx->color_primaries = AVCOL_PRI_BT2020;
            ctx->color_trc = AVCOL_TRC_SMPTE2084;
            ctx->colorspace = AVCOL_SPC_BT2020_NCL;
            ctx->color_range = AVCOL_RANGE_MPEG;
        }

        apply_nvenc_ull_opts(ctx);

        if (avcodec_open2(ctx, codec, NULL) == 0) {
            return ctx;
        }
        avcodec_free_context(&ctx);
    }
    return NULL;
}

static void* video_worker_fn(void* arg) {
    (void)arg;
    reed_solomon_init();

    // Wait up to 10s for SS_PING on UDP video socket (unless running direct WebCodecs stream)
    if (!g_host.web_stream_only) {
        uint64_t wait_end = mono_us() + 10000000ULL;
        while (atomic_load(&g_host.session_active) && !g_host.video_peer_ready && mono_us() < wait_end) {
            uint8_t buf[128];
            struct sockaddr_storage from;
            socklen_t from_len = sizeof(from);
            ssize_t n = recvfrom(g_host.video_sock, buf, sizeof(buf), 0, (struct sockaddr*)&from, &from_len);
            if (n >= (ssize_t)sizeof(SS_PING)) {
                const SS_PING* ping = (const SS_PING*)buf;
                if (memcmp(ping->payload, g_host.active_launch.av_ping_payload, 16) == 0) {
                    g_host.video_peer = from;
                    g_host.video_peer_len = from_len;
                    g_host.peer_is_private_lan = sockaddr_is_private_or_loopback(&from);
                    if (!g_host.peer_is_private_lan) {
                        atomic_store(&g_host.net_profile, 1u);
                        atomic_store(&g_host.dynamic_fec_pct, 15);
                    }
                    g_host.video_peer_ready = true;
                    break;
                }
            }
            usleep(2000);
        }

        if (!g_host.video_peer_ready || !atomic_load(&g_host.session_active)) {
            return NULL;
        }
    }

    int w = g_host.width > 0 ? g_host.width : 1920;
    int h = g_host.height > 0 ? g_host.height : 1080;
    int fps = g_host.fps > 0 ? g_host.fps : 60;
    int bitrate = g_host.bitrate_kbps > 0 ? g_host.bitrate_kbps : 20000;

    PwCaptureCtx* pw_ctx = NULL;
    enum AVPixelFormat preferred_pix_fmt = AV_PIX_FMT_YUV420P;
    bool pw_has_dmabuf = false;
    if (!g_host.cfg.synthetic) {
        pw_ctx = start_pipewire_capture(g_host.cfg.portal_token_path);
        if (pw_ctx) {
            for (int wait_i = 0; wait_i < 40 && atomic_load(&g_host.session_active); wait_i++) {
                pthread_mutex_lock(&pw_ctx->frame_lock);
                int fw = pw_ctx->frame_w;
                int fh = pw_ctx->frame_h;
                uint32_t sfmt = pw_ctx->spa_format;
                bool dmabuf = pw_ctx->dmabuf_fd >= 0;
                pthread_mutex_unlock(&pw_ctx->frame_lock);
                if (fw > 0 && fh > 0) {
                    if (fw == w && fh == h) {
                        preferred_pix_fmt = spa_to_av_pix_fmt(sfmt);
                        pw_has_dmabuf = dmabuf;
                    }
                    break;
                }
                usleep(10000);
            }
        }
    }

    HostCudaEgl cuda_egl = {0};
    cuda_egl.drm_fd = -1;
    cuda_egl.egl_dpy = EGL_NO_DISPLAY;
    cuda_egl.egl_ctx = EGL_NO_CONTEXT;

    HostVaapiEgl vaapi_egl = {0};
    vaapi_egl.drm_fd = -1;
    vaapi_egl.fb_y_fd = -1;
    vaapi_egl.fb_uv_fd = -1;
    vaapi_egl.egl_dpy = EGL_NO_DISPLAY;
    vaapi_egl.egl_ctx = EGL_NO_CONTEXT;

    bool is_nvenc = false;
    AVBufferRef* va_dev_ctx = NULL;
    AVBufferRef* va_frames_ctx = NULL;
    AVCodecContext* enc = NULL;
    enum AVPixelFormat cuda_sw_fmt = (pw_ctx == NULL)
        ? AV_PIX_FMT_NV12
        : ((preferred_pix_fmt == AV_PIX_FMT_NV12 || preferred_pix_fmt == AV_PIX_FMT_BGR0 ||
            preferred_pix_fmt == AV_PIX_FMT_RGB0 || preferred_pix_fmt == AV_PIX_FMT_X2BGR10LE)
               ? preferred_pix_fmt
               : AV_PIX_FMT_BGR0);
    bool want_egl = pw_has_dmabuf &&
        (cuda_sw_fmt == AV_PIX_FMT_BGR0 || cuda_sw_fmt == AV_PIX_FMT_RGB0 || cuda_sw_fmt == AV_PIX_FMT_X2BGR10LE);

    bool want_hdr = g_host.hdr_mode && (g_host.video_format >= 1);
    enum AVPixelFormat target_hw_swfmt = want_hdr ? AV_PIX_FMT_P010LE : AV_PIX_FMT_NV12;

    // Prefer NV12/P010 CUDA HWFrames (via GPU PTX BGR0->NV12/P010 kernel when source is BGR0/RGB0/xBGR210),
    // falling back cleanly to 8-bit NV12 or native BGR0 CUDA HWFrames if PTX/P010 is unavailable.
    if (init_host_cuda_egl(&cuda_egl, w, h, target_hw_swfmt, want_egl)) {
        bool kernel_ok = want_hdr ? cuda_egl.p010_kernel_ready : cuda_egl.nv12_kernel_ready;
        if (want_hdr && !kernel_ok) {
            destroy_host_cuda_egl(&cuda_egl);
            target_hw_swfmt = AV_PIX_FMT_NV12;
            init_host_cuda_egl(&cuda_egl, w, h, target_hw_swfmt, want_egl);
        }
        if ((cuda_sw_fmt == AV_PIX_FMT_BGR0 || cuda_sw_fmt == AV_PIX_FMT_RGB0 || cuda_sw_fmt == AV_PIX_FMT_X2BGR10LE) &&
            !cuda_egl.nv12_kernel_ready) {
            destroy_host_cuda_egl(&cuda_egl);
            init_host_cuda_egl(&cuda_egl, w, h, AV_PIX_FMT_BGR0, want_egl);
        } else if (cuda_egl.cuda_ready) {
            cuda_sw_fmt = target_hw_swfmt;
        }
        if (cuda_egl.cuda_ready) {
            enc = open_video_encoder_cuda(w, h, fps, bitrate, g_host.video_format, cuda_egl.hw_frames_ctx);
            if (!enc && target_hw_swfmt == AV_PIX_FMT_P010LE) {
                destroy_host_cuda_egl(&cuda_egl);
                if (init_host_cuda_egl(&cuda_egl, w, h, AV_PIX_FMT_NV12, want_egl)) {
                    cuda_sw_fmt = AV_PIX_FMT_NV12;
                    enc = open_video_encoder_cuda(w, h, fps, bitrate, g_host.video_format, cuda_egl.hw_frames_ctx);
                }
            }
            if (enc) {
                is_nvenc = true;
            } else {
                destroy_host_cuda_egl(&cuda_egl);
            }
        }
    }

    if (!enc) {
        enc = open_video_encoder_nvenc_only(w, h, fps, bitrate, g_host.video_format, preferred_pix_fmt, &is_nvenc);
    }
    if (!enc) {
        enc = open_video_encoder_vaapi(w, h, fps, bitrate, g_host.video_format, &va_dev_ctx, &va_frames_ctx);
        if (enc) {
            is_nvenc = true; // Hardware encode active (VA-API)
            init_host_vaapi_egl(&vaapi_egl);
        }
    }
    if (!enc) {
        enc = open_video_encoder_x264(w, h, fps, bitrate, &is_nvenc);
    }
    if (!enc) {
        destroy_host_cuda_egl(&cuda_egl);
        if (pw_ctx) stop_pipewire_capture(pw_ctx);
        atomic_store(&g_host.session_active, false);
        return NULL;
    }
    atomic_store(&g_host.nvenc_active, is_nvenc);
    atomic_store(&g_host.cuda_zerocopy, enc->pix_fmt == AV_PIX_FMT_CUDA);

    if (enc->pix_fmt == AV_PIX_FMT_CUDA && cuda_egl.dmabuf_interop_ready &&
        cuda_egl.egl_dpy != EGL_NO_DISPLAY && cuda_egl.egl_ctx != EGL_NO_CONTEXT) {
        eglMakeCurrent(cuda_egl.egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, cuda_egl.egl_ctx);
    }

    AVFrame* enc_frame = av_frame_alloc();
    AVFrame* va_sw_frame = NULL;
    AVFrame* va_mapped = NULL;
    if (enc->pix_fmt == AV_PIX_FMT_CUDA) {
        av_hwframe_get_buffer(cuda_egl.hw_frames_ctx, enc_frame, 0);
        size_t need = (cuda_sw_fmt == AV_PIX_FMT_NV12 && !cuda_egl.nv12_kernel_ready)
            ? ((size_t)w * (size_t)h * 3 / 2)
            : ((size_t)w * (size_t)h * 4);
        ensure_cuda_pinned(&cuda_egl, need);
    } else if (enc->pix_fmt == AV_PIX_FMT_VAAPI) {
        av_hwframe_get_buffer(va_frames_ctx, enc_frame, 0);
        va_mapped = av_frame_alloc();
        va_sw_frame = av_frame_alloc();
        va_sw_frame->format = AV_PIX_FMT_NV12;
        va_sw_frame->width = w;
        va_sw_frame->height = h;
        av_frame_get_buffer(va_sw_frame, 32);
    } else {
        enc_frame->format = enc->pix_fmt;
        enc_frame->width = w;
        enc_frame->height = h;
        av_frame_get_buffer(enc_frame, 32);
    }

    AVPacket* pkt = av_packet_alloc();
    VideoSendScratch scratch = {0};
    struct SwsContext* sws = NULL;
    int sws_w = 0, sws_h = 0;
    enum AVPixelFormat sws_src_fmt = AV_PIX_FMT_NONE;

    uint32_t frame_idx = 1;
    uint16_t lowseq = 0;
    uint64_t epoch_us = mono_us();
    uint64_t frame_period_us = 1000000ULL / (uint64_t)fps;
    uint64_t sec_start = mono_us();
    uint32_t sec_frames = 0;
    uint32_t seen_format_gen = pw_ctx ? atomic_load(&pw_ctx->format_gen) : 0;
    bool have_real_frame = false;
    bool has_encoded_once = false;
    bool force_next_idr = false;
    uint64_t last_change_us = 0;
    uint64_t last_emit_us = 0;

    int applied_bitrate_kbps = bitrate;
    while (atomic_load(&g_host.session_active)) {
        uint64_t t_start = mono_us();
        bool va_frame_populated = false;
        bool va_direct_mapped = false;
        bool idr_now = (frame_idx == 1) || force_next_idr || atomic_exchange(&g_host.idr_requested, false);
        AVFrame* fill_target = enc_frame;
        enum AVPixelFormat fill_fmt = (enc->pix_fmt == AV_PIX_FMT_VAAPI) ? AV_PIX_FMT_NV12 : enc->pix_fmt;

        if (pw_ctx) {
            uint32_t cur_gen = atomic_load(&pw_ctx->format_gen);
            if (cur_gen != seen_format_gen) {
                seen_format_gen = cur_gen;
                clear_dmabuf_cache(&cuda_egl);
                clear_vaapi_egl_src_cache(&vaapi_egl);
                have_real_frame = false;
            }

            pthread_mutex_lock(&pw_ctx->frame_lock);
            if (!pw_ctx->frame_updated && !pw_ctx->dmabuf_updated) {
                struct timespec ts_wait;
                clock_gettime(CLOCK_MONOTONIC, &ts_wait);
                uint64_t add_ns = frame_period_us * 1000ULL;
                ts_wait.tv_nsec += (long)(add_ns % 1000000000ULL);
                ts_wait.tv_sec += (time_t)(add_ns / 1000000000ULL) + (ts_wait.tv_nsec >= 1000000000L ? 1 : 0);
                if (ts_wait.tv_nsec >= 1000000000L) ts_wait.tv_nsec -= 1000000000L;
                pthread_cond_timedwait(&pw_ctx->frame_cond, &pw_ctx->frame_lock, &ts_wait);
                t_start = mono_us();
            }

            bool has_new_pw = (pw_ctx->dmabuf_fd >= 0) ||
                              (pw_ctx->frame_updated && pw_ctx->frame_buf && pw_ctx->frame_w > 0 && pw_ctx->frame_h > 0);
            if (has_new_pw) {
                last_change_us = t_start;
            } else if (!idr_now) {
                idr_now = atomic_exchange(&g_host.idr_requested, false);
            }
            if (!g_host.cfg.synthetic && !has_new_pw && has_encoded_once && !idr_now &&
                (t_start - last_change_us) >= 100000ULL && (t_start - last_emit_us) < 750000ULL) {
                pthread_mutex_unlock(&pw_ctx->frame_lock);
                continue;
            }
            if (!has_new_pw && have_real_frame && enc_frame->buf[0] != NULL) {
                pthread_mutex_unlock(&pw_ctx->frame_lock);
                va_frame_populated = true;
            } else {
                if (enc->pix_fmt == AV_PIX_FMT_CUDA) {
                    av_frame_unref(enc_frame);
                    if (av_hwframe_get_buffer(cuda_egl.hw_frames_ctx, enc_frame, 0) < 0) {
                        pthread_mutex_unlock(&pw_ctx->frame_lock);
                        usleep(1000);
                        continue;
                    }
                } else if (enc->pix_fmt == AV_PIX_FMT_VAAPI) {
                    av_frame_unref(enc_frame);
                    if (av_hwframe_get_buffer(va_frames_ctx, enc_frame, 0) < 0) {
                        pthread_mutex_unlock(&pw_ctx->frame_lock);
                        usleep(1000);
                        continue;
                    }
                    if (va_mapped) {
                        av_frame_unref(va_mapped);
                        va_mapped->format = AV_PIX_FMT_NV12;
                        if (av_hwframe_map(va_mapped, enc_frame, AV_HWFRAME_MAP_WRITE) == 0) {
                            fill_target = va_mapped;
                            va_direct_mapped = true;
                        }
                    }
                    if (!va_direct_mapped) {
                        av_frame_make_writable(va_sw_frame);
                        fill_target = va_sw_frame;
                    }
                } else {
                    av_frame_make_writable(enc_frame);
                }

                if (enc->pix_fmt == AV_PIX_FMT_CUDA && pw_ctx->dmabuf_fd >= 0) {
                    int dfd = pw_ctx->dmabuf_fd;
                    pw_ctx->dmabuf_fd = -1;
                    pw_ctx->dmabuf_updated = false;
                    int dw = pw_ctx->dmabuf_w;
                    int dh = pw_ctx->dmabuf_h;
                    int dstride = pw_ctx->dmabuf_stride;
                    int doff = pw_ctx->dmabuf_offset;
                    uint32_t dfourcc = pw_ctx->dmabuf_fourcc;
                    uint64_t dmod = pw_ctx->dmabuf_modifier;
                    pthread_mutex_unlock(&pw_ctx->frame_lock);

                    bool zc = false;
                    if (cuda_ingest_dmabuf_frame(&cuda_egl, dfd, dw, dh, dstride, doff, dfourcc, dmod,
                                                 cuda_sw_fmt, w, h, enc_frame, &zc) == 0) {
                        atomic_store(&g_host.cuda_zerocopy, zc);
                        have_real_frame = true;
                    } else {
                        atomic_store(&g_host.cuda_zerocopy, false);
                    }
                    close(dfd);
                } else if (enc->pix_fmt == AV_PIX_FMT_CUDA && pw_ctx->frame_buf && pw_ctx->frame_w > 0 && pw_ctx->frame_h > 0) {
                    enum AVPixelFormat src_fmt = spa_to_av_pix_fmt(pw_ctx->spa_format);
                    int fw = pw_ctx->frame_w;
                    int fh = pw_ctx->frame_h;
                    int fstride = pw_ctx->frame_stride;
                    if (src_fmt == AV_PIX_FMT_NV12 && cuda_sw_fmt == AV_PIX_FMT_NV12) {
                        uint8_t* pin = ensure_cuda_pinned(&cuda_egl, (size_t)w * (size_t)h * 3 / 2);
                        if (pin) {
                            const uint8_t* src_y = pw_ctx->frame_buf;
                            const uint8_t* src_uv = pw_ctx->frame_buf + (size_t)fh * (size_t)fstride;
                            uint8_t* pin_uv = pin + (size_t)w * (size_t)h;
                            if (fw == w && fh == h) {
                                for (int y = 0; y < h; y++) {
                                    memcpy(pin + (size_t)y * (size_t)w, src_y + (size_t)y * (size_t)fstride, (size_t)w);
                                }
                                for (int y = 0; y < h / 2; y++) {
                                    memcpy(pin_uv + (size_t)y * (size_t)w, src_uv + (size_t)y * (size_t)fstride, (size_t)w);
                                }
                            } else {
                                int fit_w = w, fit_h = h, off_x = 0, off_y = 0;
                                compute_aspect_fit(fw, fh, w, h, &fit_w, &fit_h, &off_x, &off_y);
                                if (off_x > 0 || off_y > 0 || fit_w < w || fit_h < h) {
                                    memset(pin, 16, (size_t)w * (size_t)h);
                                    memset(pin_uv, 128, (size_t)w * (size_t)h / 2);
                                }
                                if (!cuda_egl.scale_sws || cuda_egl.scale_sws_sw != fw || cuda_egl.scale_sws_sh != fh ||
                                    cuda_egl.scale_sws_dw != fit_w || cuda_egl.scale_sws_dh != fit_h ||
                                    cuda_egl.scale_sws_src_fmt != AV_PIX_FMT_NV12 || cuda_egl.scale_sws_dst_fmt != AV_PIX_FMT_NV12) {
                                    if (cuda_egl.scale_sws) sws_freeContext(cuda_egl.scale_sws);
                                    cuda_egl.scale_sws = sws_getContext(
                                        fw, fh, AV_PIX_FMT_NV12, fit_w, fit_h, AV_PIX_FMT_NV12,
                                        SWS_FAST_BILINEAR, NULL, NULL, NULL
                                    );
                                    cuda_egl.scale_sws_sw = fw; cuda_egl.scale_sws_sh = fh;
                                    cuda_egl.scale_sws_dw = fit_w; cuda_egl.scale_sws_dh = fit_h;
                                    cuda_egl.scale_sws_src_fmt = AV_PIX_FMT_NV12; cuda_egl.scale_sws_dst_fmt = AV_PIX_FMT_NV12;
                                }
                                if (cuda_egl.scale_sws) {
                                    const uint8_t* src_sl[2] = { src_y, src_uv };
                                    int src_st[2] = { fstride, fstride };
                                    uint8_t* dst_sl[2] = {
                                        pin + (size_t)off_y * (size_t)w + (size_t)off_x,
                                        pin_uv + (size_t)(off_y / 2) * (size_t)w + (size_t)off_x
                                    };
                                    int dst_st[2] = { w, w };
                                    sws_scale(cuda_egl.scale_sws, src_sl, src_st, 0, fh, dst_sl, dst_st);
                                }
                            }
                            pw_ctx->frame_updated = false;
                            pthread_mutex_unlock(&pw_ctx->frame_lock);
                            upload_pinned_to_cuda_frame(&cuda_egl, pin, w, pin_uv, w, w, h, true, enc_frame);
                            have_real_frame = true;
                        } else {
                            pw_ctx->frame_updated = false;
                            pthread_mutex_unlock(&pw_ctx->frame_lock);
                        }
                    } else {
                        uint8_t* pin = ensure_cuda_pinned(&cuda_egl, (size_t)w * (size_t)h * 4);
                        if (pin && (src_fmt == AV_PIX_FMT_BGR0 || src_fmt == AV_PIX_FMT_RGB0 || src_fmt == AV_PIX_FMT_X2BGR10LE)) {
                            uint32_t mode = (src_fmt == AV_PIX_FMT_RGB0 ? 1u : 0u) |
                                            (src_fmt == AV_PIX_FMT_X2BGR10LE ? 2u : 0u);
                            if (fw == w && fh == h) {
                                for (int y = 0; y < h; y++) {
                                    memcpy(pin + (size_t)y * (size_t)w * 4, pw_ctx->frame_buf + (size_t)y * (size_t)fstride, (size_t)w * 4);
                                }
                            } else {
                                enum AVPixelFormat dfmt = (src_fmt == AV_PIX_FMT_RGB0) ? AV_PIX_FMT_RGB0 : AV_PIX_FMT_BGR0;
                                if (dfmt == AV_PIX_FMT_BGR0) mode = 0u;
                                int fit_w = w, fit_h = h, off_x = 0, off_y = 0;
                                compute_aspect_fit(fw, fh, w, h, &fit_w, &fit_h, &off_x, &off_y);
                                if (off_x > 0 || off_y > 0 || fit_w < w || fit_h < h) {
                                    memset(pin, 0, (size_t)w * (size_t)h * 4);
                                }
                                if (!cuda_egl.scale_sws || cuda_egl.scale_sws_sw != fw || cuda_egl.scale_sws_sh != fh ||
                                    cuda_egl.scale_sws_dw != fit_w || cuda_egl.scale_sws_dh != fit_h ||
                                    cuda_egl.scale_sws_src_fmt != src_fmt || cuda_egl.scale_sws_dst_fmt != dfmt) {
                                    if (cuda_egl.scale_sws) sws_freeContext(cuda_egl.scale_sws);
                                    cuda_egl.scale_sws = sws_getContext(
                                        fw, fh, src_fmt, fit_w, fit_h, dfmt,
                                        SWS_FAST_BILINEAR, NULL, NULL, NULL
                                    );
                                    cuda_egl.scale_sws_sw = fw; cuda_egl.scale_sws_sh = fh;
                                    cuda_egl.scale_sws_dw = fit_w; cuda_egl.scale_sws_dh = fit_h;
                                    cuda_egl.scale_sws_src_fmt = src_fmt; cuda_egl.scale_sws_dst_fmt = dfmt;
                                }
                                if (cuda_egl.scale_sws) {
                                    const uint8_t* src_sl[1] = { pw_ctx->frame_buf };
                                    int src_st[1] = { fstride };
                                    uint8_t* dst_sl[1] = { pin + (size_t)off_y * (size_t)w * 4 + (size_t)off_x * 4 };
                                    int dst_st[1] = { w * 4 };
                                    sws_scale(cuda_egl.scale_sws, src_sl, src_st, 0, fh, dst_sl, dst_st);
                                }
                            }
                            pw_ctx->frame_updated = false;
                            pthread_mutex_unlock(&pw_ctx->frame_lock);
                            if ((cuda_egl.nv12_kernel_ready || cuda_egl.p010_kernel_ready) && enc_frame->data[1]) {
                                upload_pinned_bgrx_via_kernel(
                                    &cuda_egl, pin, w * 4, w, h, mode, enc_frame
                                );
                                have_real_frame = true;
                            } else if (cuda_sw_fmt == AV_PIX_FMT_BGR0 || cuda_sw_fmt == AV_PIX_FMT_RGB0) {
                                upload_pinned_to_cuda_frame(&cuda_egl, pin, w * 4, NULL, 0, w * 4, h, false, enc_frame);
                                have_real_frame = true;
                            }
                        } else {
                            pw_ctx->frame_updated = false;
                            pthread_mutex_unlock(&pw_ctx->frame_lock);
                        }
                    }
                } else if (enc->pix_fmt == AV_PIX_FMT_VAAPI && pw_ctx->dmabuf_fd >= 0) {
                    int dfd = pw_ctx->dmabuf_fd;
                    pw_ctx->dmabuf_fd = -1;
                    pw_ctx->dmabuf_updated = false;
                    int dw = pw_ctx->dmabuf_w;
                    int dh = pw_ctx->dmabuf_h;
                    int dstride = pw_ctx->dmabuf_stride;
                    int doff = pw_ctx->dmabuf_offset;
                    uint32_t dfourcc = pw_ctx->dmabuf_fourcc;
                    uint64_t dmod = pw_ctx->dmabuf_modifier;
                    uint32_t sfmt = pw_ctx->spa_format;
                    pthread_mutex_unlock(&pw_ctx->frame_lock);

                    if (dfourcc == DRM_FORMAT_NV12 && dw == w && dh == h) {
                        AVDRMFrameDescriptor desc = {0};
                        desc.nb_objects = 1;
                        desc.objects[0].fd = dfd;
                        desc.objects[0].size = (size_t)doff + (size_t)dstride * (size_t)h * 3 / 2;
                        desc.objects[0].format_modifier = dmod;
                        desc.nb_layers = 2;
                        desc.layers[0].format = DRM_FORMAT_R8;
                        desc.layers[0].nb_planes = 1;
                        desc.layers[0].planes[0].object_index = 0;
                        desc.layers[0].planes[0].offset = doff;
                        desc.layers[0].planes[0].pitch = dstride;
                        desc.layers[1].format = DRM_FORMAT_GR88;
                        desc.layers[1].nb_planes = 1;
                        desc.layers[1].planes[0].object_index = 0;
                        desc.layers[1].planes[0].offset = (ptrdiff_t)doff + (ptrdiff_t)dstride * (ptrdiff_t)h;
                        desc.layers[1].planes[0].pitch = dstride;

                        if (va_direct_mapped && va_mapped) {
                            av_frame_unref(va_mapped);
                            va_direct_mapped = false;
                        }
                        AVFrame* drm = av_frame_alloc();
                        if (drm) {
                            drm->format = AV_PIX_FMT_DRM_PRIME;
                            drm->width = w;
                            drm->height = h;
                            drm->data[0] = (uint8_t*)&desc;
                            if (av_hwframe_map(enc_frame, drm, AV_HWFRAME_MAP_READ) == 0) {
                                va_frame_populated = true;
                                have_real_frame = true;
                            }
                            av_frame_free(&drm);
                        }
                    } else if (dw == w && dh == h && vaapi_egl.ready &&
                               vaapi_dmabuf_bgrx_to_surface(&vaapi_egl, dfd, dw, dh, dstride, doff, dfourcc, dmod, enc_frame)) {
                        if (va_direct_mapped && va_mapped) {
                            av_frame_unref(va_mapped);
                            va_direct_mapped = false;
                        }
                        va_frame_populated = true;
                        have_real_frame = true;
                    } else if ((dmod == 0 || dmod == DRM_FORMAT_MOD_INVALID) && dw > 0 && dh > 0 && dstride >= dw * 4) {
                        size_t map_len = (size_t)doff + (size_t)dstride * (size_t)dh;
                        void* mapped = mmap(NULL, map_len, PROT_READ, MAP_SHARED, dfd, 0);
                        if (mapped != MAP_FAILED) {
#ifdef LANTERN_HAS_DMABUF_SYNC
                            struct dma_buf_sync sync_start = { .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ };
                            ioctl(dfd, DMA_BUF_IOCTL_SYNC, &sync_start);
#endif
                            enum AVPixelFormat src_fmt = spa_to_av_pix_fmt(sfmt);
                            if (!sws || sws_w != dw || sws_h != dh || sws_src_fmt != src_fmt) {
                                if (sws) sws_freeContext(sws);
                                sws = sws_getContext(dw, dh, src_fmt, w, h, fill_fmt, SWS_FAST_BILINEAR, NULL, NULL, NULL);
                                sws_w = dw; sws_h = dh; sws_src_fmt = src_fmt;
                            }
                            if (sws) {
                                const uint8_t* src_slice[1] = { (const uint8_t*)mapped + doff };
                                int src_stride[1] = { dstride };
                                sws_scale(sws, src_slice, src_stride, 0, dh, fill_target->data, fill_target->linesize);
                                have_real_frame = true;
                            }
#ifdef LANTERN_HAS_DMABUF_SYNC
                            struct dma_buf_sync sync_end = { .flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ };
                            ioctl(dfd, DMA_BUF_IOCTL_SYNC, &sync_end);
#endif
                            munmap(mapped, map_len);
                        }
                    }
                    close(dfd);
                } else {
                    if (pw_ctx->frame_buf && pw_ctx->frame_w > 0 && pw_ctx->frame_h > 0 &&
                        enc->pix_fmt != AV_PIX_FMT_CUDA) {
                        enum AVPixelFormat src_fmt = spa_to_av_pix_fmt(pw_ctx->spa_format);
                        if (src_fmt == fill_fmt && pw_ctx->frame_w == w && pw_ctx->frame_h == h) {
                            if (src_fmt == AV_PIX_FMT_NV12) {
                                for (int y = 0; y < h; y++) {
                                    memcpy(fill_target->data[0] + y * fill_target->linesize[0],
                                           pw_ctx->frame_buf + (size_t)y * (size_t)pw_ctx->frame_stride,
                                           (size_t)w);
                                }
                                const uint8_t* src_uv = pw_ctx->frame_buf + (size_t)h * (size_t)pw_ctx->frame_stride;
                                for (int y = 0; y < h / 2; y++) {
                                    memcpy(fill_target->data[1] + y * fill_target->linesize[1],
                                           src_uv + (size_t)y * (size_t)pw_ctx->frame_stride,
                                           (size_t)w);
                                }
                            } else {
                                size_t row_bytes = (size_t)w * 4;
                                for (int y = 0; y < h; y++) {
                                    memcpy(fill_target->data[0] + y * fill_target->linesize[0],
                                           pw_ctx->frame_buf + (size_t)y * (size_t)pw_ctx->frame_stride,
                                           row_bytes);
                                }
                            }
                            have_real_frame = true;
                        } else {
                            if (!sws || sws_w != pw_ctx->frame_w || sws_h != pw_ctx->frame_h || sws_src_fmt != src_fmt) {
                                if (sws) sws_freeContext(sws);
                                sws = sws_getContext(
                                    pw_ctx->frame_w, pw_ctx->frame_h, src_fmt,
                                    w, h, fill_fmt,
                                    SWS_FAST_BILINEAR, NULL, NULL, NULL
                                );
                                sws_w = pw_ctx->frame_w;
                                sws_h = pw_ctx->frame_h;
                                sws_src_fmt = src_fmt;
                            }
                            if (sws) {
                                if (src_fmt == AV_PIX_FMT_NV12) {
                                    const uint8_t* src_slice[2] = {
                                        pw_ctx->frame_buf,
                                        pw_ctx->frame_buf + (size_t)pw_ctx->frame_h * (size_t)pw_ctx->frame_stride
                                    };
                                    int src_stride[2] = { pw_ctx->frame_stride, pw_ctx->frame_stride };
                                    sws_scale(sws, src_slice, src_stride, 0, pw_ctx->frame_h, fill_target->data, fill_target->linesize);
                                } else {
                                    const uint8_t* src_slice[1] = { pw_ctx->frame_buf };
                                    int src_stride[1] = { pw_ctx->frame_stride };
                                    sws_scale(sws, src_slice, src_stride, 0, pw_ctx->frame_h, fill_target->data, fill_target->linesize);
                                }
                                have_real_frame = true;
                            }
                        }
                        pw_ctx->frame_updated = false;
                        pthread_mutex_unlock(&pw_ctx->frame_lock);
                    } else {
                        pthread_mutex_unlock(&pw_ctx->frame_lock);
                        // Still waiting for first real desktop frame: emit neutral black instead of synthetic bars
                        if (enc->pix_fmt == AV_PIX_FMT_CUDA && cuda_egl.pinned_host) {
                            if (cuda_sw_fmt == AV_PIX_FMT_NV12) {
                                uint8_t* pin = cuda_egl.pinned_host;
                                memset(pin, 16, (size_t)w * (size_t)h);
                                memset(pin + (size_t)w * (size_t)h, 128, (size_t)w * (size_t)h / 2);
                                upload_pinned_to_cuda_frame(&cuda_egl, pin, w, pin + (size_t)w * (size_t)h, w, w, h, true, enc_frame);
                            } else {
                                memset(cuda_egl.pinned_host, 0, (size_t)w * (size_t)h * 4);
                                if (cuda_sw_fmt == AV_PIX_FMT_BGR0 || cuda_sw_fmt == AV_PIX_FMT_RGB0) {
                                    upload_pinned_to_cuda_frame(&cuda_egl, cuda_egl.pinned_host, w * 4, NULL, 0, w * 4, h, false, enc_frame);
                                } else if (enc_frame->data[1]) {
                                    upload_pinned_bgrx_via_kernel(&cuda_egl, cuda_egl.pinned_host, w * 4, w, h, 0, enc_frame);
                                }
                            }
                        } else if (fill_fmt == AV_PIX_FMT_NV12) {
                            for (int y = 0; y < h; y++) memset(fill_target->data[0] + y * fill_target->linesize[0], 16, (size_t)w);
                            for (int y = 0; y < h / 2; y++) memset(fill_target->data[1] + y * fill_target->linesize[1], 128, (size_t)w);
                        } else {
                            for (int y = 0; y < h; y++) memset(fill_target->data[0] + y * fill_target->linesize[0], 0, (size_t)w * 4);
                        }
                    }
                }
            }
        } else {
            if (enc->pix_fmt == AV_PIX_FMT_CUDA) {
                av_frame_unref(enc_frame);
                if (av_hwframe_get_buffer(cuda_egl.hw_frames_ctx, enc_frame, 0) < 0) {
                    usleep(1000);
                    continue;
                }
            } else if (enc->pix_fmt == AV_PIX_FMT_VAAPI) {
                av_frame_unref(enc_frame);
                if (av_hwframe_get_buffer(va_frames_ctx, enc_frame, 0) < 0) {
                    usleep(1000);
                    continue;
                }
                if (va_mapped) {
                    av_frame_unref(va_mapped);
                    va_mapped->format = AV_PIX_FMT_NV12;
                    if (av_hwframe_map(va_mapped, enc_frame, AV_HWFRAME_MAP_WRITE) == 0) {
                        fill_target = va_mapped;
                        va_direct_mapped = true;
                    }
                }
                if (!va_direct_mapped) {
                    av_frame_make_writable(va_sw_frame);
                    fill_target = va_sw_frame;
                }
            } else {
                av_frame_make_writable(enc_frame);
            }

            if (enc->pix_fmt == AV_PIX_FMT_CUDA && cuda_egl.pinned_host) {
                fill_synthetic_cuda_pinned(&cuda_egl, cuda_sw_fmt, w, h, frame_idx, enc_frame);
            } else {
                fill_synthetic_frame(fill_target, fill_fmt, w, h, frame_idx);
            }
        }

        if (enc->pix_fmt == AV_PIX_FMT_VAAPI) {
            if (va_direct_mapped && va_mapped) {
                av_frame_unref(va_mapped);
                va_frame_populated = true;
            }
            if (!va_frame_populated && av_hwframe_transfer_data(enc_frame, va_sw_frame, 0) < 0) {
                continue;
            }
        }

        enc_frame->pts = (int64_t)frame_idx;
        if (cuda_sw_fmt == AV_PIX_FMT_P010LE) {
            enc_frame->color_primaries = AVCOL_PRI_BT2020;
            enc_frame->color_trc = AVCOL_TRC_SMPTE2084;
            enc_frame->colorspace = AVCOL_SPC_BT2020_NCL;
            enc_frame->color_range = AVCOL_RANGE_MPEG;
        }
        if (idr_now) {
            enc_frame->pict_type = AV_PICTURE_TYPE_I;
            enc_frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            enc_frame->pict_type = AV_PICTURE_TYPE_NONE;
            enc_frame->flags &= ~AV_FRAME_FLAG_KEY;
        }
        force_next_idr = false;

        int want_kbps = atomic_load(&g_host.target_bitrate_kbps);
        if (want_kbps > 0 && want_kbps != applied_bitrate_kbps) {
            if (enc->pix_fmt == AV_PIX_FMT_VAAPI && abs(want_kbps - applied_bitrate_kbps) * 5 >= applied_bitrate_kbps) {
                AVBufferRef* new_dev = NULL;
                AVBufferRef* new_frames = NULL;
                AVCodecContext* new_enc = open_video_encoder_vaapi(
                    w, h, fps, want_kbps, g_host.video_format, &new_dev, &new_frames
                );
                if (new_enc) {
                    avcodec_free_context(&enc);
                    if (va_frames_ctx) av_buffer_unref(&va_frames_ctx);
                    if (va_dev_ctx) av_buffer_unref(&va_dev_ctx);
                    enc = new_enc;
                    va_dev_ctx = new_dev;
                    va_frames_ctx = new_frames;
                    have_real_frame = false;
                    force_next_idr = true;
                }
            }
            enc->bit_rate = (int64_t)want_kbps * 1000LL;
            enc->rc_max_rate = enc->bit_rate;
            int vbv_frames = (atomic_load(&g_host.net_profile) == 1) ? 2 : 4;
            int vbv = (int)(enc->bit_rate / fps) * vbv_frames;
            enc->rc_buffer_size = vbv > 65536 ? vbv : 65536;
            applied_bitrate_kbps = want_kbps;
        }
        if (avcodec_send_frame(enc, enc_frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                uint64_t t_enc = mono_us();
                uint32_t enc_us = (uint32_t)(t_enc - t_start);
                atomic_store(&g_host.last_encode_us, enc_us);
                uint16_t tenth_ms = (uint16_t)((enc_us + 50) / 100);
                uint32_t rtp_ts = (uint32_t)(((t_start - epoch_us) * 90ULL) / 1000ULL);
                bool is_idr = (pkt->flags & AV_PKT_FLAG_KEY) != 0;
                if (is_idr) {
                    atomic_store(&g_host.last_idr_frame_idx, frame_idx);
                }

                uint64_t p0 = mono_us();
                uint32_t actual_codec = 0;
                if (enc->codec->id == AV_CODEC_ID_HEVC) actual_codec = 1;
                else if (enc->codec->id == AV_CODEC_ID_AV1) actual_codec = 2;
                emit_web_frame(1, is_idr ? 1 : 0, actual_codec, t_start, pkt->data, (uint32_t)pkt->size);
                has_encoded_once = true;
                last_emit_us = t_start;
                if (g_host.video_peer_ready) {
                    send_video_frame_fec_fast(&scratch, pkt->data, (size_t)pkt->size, is_idr, frame_idx, &lowseq, tenth_ms, rtp_ts);
                }
                atomic_store(&g_host.last_pack_us, (uint32_t)(mono_us() - p0));
                atomic_fetch_add(&g_host.sent_frames, 1);
                frame_idx++;
                sec_frames++;
                av_packet_unref(pkt);
            }
        }

        uint64_t now = mono_us();
        if (now - sec_start >= 1000000ULL) {
            atomic_store(&g_host.encode_fps, sec_frames);
            sec_frames = 0;
            sec_start = now;
        }

        if (!pw_ctx) {
            uint64_t next_due = t_start + frame_period_us;
            if (next_due > now) {
                usleep((useconds_t)(next_due - now));
            }
        }
    }

    destroy_video_send_scratch(&scratch);
    if (sws) sws_freeContext(sws);
    if (pw_ctx) stop_pipewire_capture(pw_ctx);
    av_packet_free(&pkt);
    av_frame_free(&enc_frame);
    if (va_mapped) av_frame_free(&va_mapped);
    if (va_sw_frame) av_frame_free(&va_sw_frame);
    avcodec_free_context(&enc);
    destroy_host_vaapi_egl(&vaapi_egl);
    if (va_frames_ctx) av_buffer_unref(&va_frames_ctx);
    if (va_dev_ctx) av_buffer_unref(&va_dev_ctx);
    destroy_host_cuda_egl(&cuda_egl);
    return NULL;
}

// ---------- Audio Capture + Opus + OpenFEC + AES-128-CBC Broadcaster ----------

static void* audio_worker_fn(void* arg) {
    (void)arg;
    if (!g_host.web_stream_only) {
        uint64_t wait_end = mono_us() + 10000000ULL;
        while (atomic_load(&g_host.session_active) && !g_host.audio_peer_ready && mono_us() < wait_end) {
            uint8_t buf[128];
            struct sockaddr_storage from;
            socklen_t from_len = sizeof(from);
            ssize_t n = recvfrom(g_host.audio_sock, buf, sizeof(buf), 0, (struct sockaddr*)&from, &from_len);
            if (n >= (ssize_t)sizeof(SS_PING)) {
                const SS_PING* ping = (const SS_PING*)buf;
                if (memcmp(ping->payload, g_host.active_launch.av_ping_payload, 16) == 0) {
                    g_host.audio_peer = from;
                    g_host.audio_peer_len = from_len;
                    g_host.audio_peer_ready = true;
                    break;
                }
            }
            usleep(2000);
        }

        if (!g_host.audio_peer_ready || !atomic_load(&g_host.session_active)) {
            return NULL;
        }
    }

    int req_ch = g_host.audio_channels;
    if (req_ch != 6 && req_ch != 8) req_ch = 2;
    bool hq_audio = g_host.audio_high_quality;

    int err = 0;
    static const unsigned char map_2[2] = {0, 1};
    static const unsigned char map_6[6] = {0, 1, 2, 3, 4, 5};
    static const unsigned char map_8[8] = {0, 1, 2, 3, 4, 5, 6, 7};
    int streams = (req_ch == 8) ? (hq_audio ? 8 : 5) : (req_ch == 6 ? (hq_audio ? 6 : 4) : 1);
    int coupled = (req_ch == 8) ? (hq_audio ? 0 : 3) : (req_ch == 6 ? (hq_audio ? 0 : 2) : 1);
    const unsigned char* ch_map = (req_ch == 8) ? map_8 : (req_ch == 6 ? map_6 : map_2);
    int opus_bps = (req_ch == 8) ? (hq_audio ? 512000 : 320000) : (req_ch == 6 ? (hq_audio ? 384000 : 256000) : (hq_audio ? 256000 : 96000));

    pa_simple* pa = NULL;
    int active_ch = req_ch;
    pa_sample_spec ss = {
        .format = PA_SAMPLE_S16LE,
        .rate = 48000,
        .channels = (uint8_t)active_ch,
    };
    pa_channel_map cmap;
    pa_channel_map_init(&cmap);
    pa_buffer_attr attr = {
        .maxlength = (uint32_t)-1,
        .tlength = (uint32_t)-1,
        .prebuf = (uint32_t)-1,
        .minreq = (uint32_t)-1,
        .fragsize = 240U * (uint32_t)active_ch * sizeof(int16_t),
    };
    if (!g_host.cfg.synthetic) {
        cmap.channels = (uint8_t)active_ch;
        if (active_ch == 2) {
            cmap.map[0] = PA_CHANNEL_POSITION_FRONT_LEFT;
            cmap.map[1] = PA_CHANNEL_POSITION_FRONT_RIGHT;
        } else {
            cmap.map[0] = PA_CHANNEL_POSITION_FRONT_LEFT;
            cmap.map[1] = PA_CHANNEL_POSITION_FRONT_RIGHT;
            cmap.map[2] = PA_CHANNEL_POSITION_FRONT_CENTER;
            cmap.map[3] = PA_CHANNEL_POSITION_LFE;
            cmap.map[4] = PA_CHANNEL_POSITION_REAR_LEFT;
            cmap.map[5] = PA_CHANNEL_POSITION_REAR_RIGHT;
            if (active_ch == 8) {
                cmap.map[6] = PA_CHANNEL_POSITION_SIDE_LEFT;
                cmap.map[7] = PA_CHANNEL_POSITION_SIDE_RIGHT;
            }
        }
        int pa_err = 0;
        pa = pa_simple_new(
            NULL, "LanternHost", PA_STREAM_RECORD, "@DEFAULT_MONITOR@", "System Audio", &ss, &cmap, &attr, &pa_err
        );
        if (!pa && active_ch > 2) {
            active_ch = 2;
            streams = 1;
            coupled = 1;
            ch_map = map_2;
            opus_bps = 96000;
            ss.channels = 2;
            attr.fragsize = 240U * 2U * sizeof(int16_t);
            pa = pa_simple_new(
                NULL, "LanternHost", PA_STREAM_RECORD, "@DEFAULT_MONITOR@", "System Audio", &ss, NULL, &attr, &pa_err
            );
        }
    }

    OpusMSEncoder* opus_ms = opus_multistream_encoder_create(
        48000, active_ch, streams, coupled, ch_map, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &err
    );
    if (!opus_ms || err != OPUS_OK) {
        if (pa) pa_simple_free(pa);
        return NULL;
    }
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_BITRATE(opus_bps));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_DTX(1));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_INBAND_FEC(1));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_PACKET_LOSS_PERC(5));

    reed_solomon* rs = reed_solomon_new(RTPA_DATA_SHARDS, RTPA_FEC_SHARDS);
    static const unsigned char openfec_parity[8] = {0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c};
    if (rs) memcpy(rs->p, openfec_parity, sizeof(openfec_parity));

    uint8_t shards[RTPA_TOTAL_SHARDS][1400];
    uint8_t* shard_ptrs[RTPA_TOTAL_SHARDS];
    for (int i = 0; i < RTPA_TOTAL_SHARDS; i++) shard_ptrs[i] = shards[i];

    int16_t pcm[240 * 8];
    size_t pcm_bytes = 240U * (size_t)active_ch * sizeof(int16_t);
    uint8_t opus_out[1400];
    uint16_t seq = 0;
    uint32_t rtp_ts = 0;
    int max_shard_bytes = 0;
    bool encrypt_audio = (g_host.encryption_enabled & SS_ENC_AUDIO) != 0;
    EVP_CIPHER_CTX* cbc_ctx = NULL;

    audio_fec_packet_t fec_pkt = {0};
    fec_pkt.rtp.header = 0x80;
    fec_pkt.rtp.packetType = 127;
    fec_pkt.fecHeader.payloadType = 97;

    uint64_t last_pa_retry_us = mono_us();
    uint64_t last_audio_emit_us = 0;
    while (atomic_load(&g_host.session_active)) {
        uint64_t t0 = mono_us();
        if (!g_host.cfg.synthetic && !pa && t0 - last_pa_retry_us >= 2000000ULL) {
            last_pa_retry_us = t0;
            int pa_err = 0;
            pa = pa_simple_new(
                NULL,
                "LanternHost",
                PA_STREAM_RECORD,
                "@DEFAULT_MONITOR@",
                "System Audio",
                &ss,
                active_ch == 2 ? NULL : &cmap,
                &attr,
                &pa_err
            );
        }
        if (pa) {
            int pa_err = 0;
            if (pa_simple_read(pa, pcm, pcm_bytes, &pa_err) < 0) {
                pa_simple_free(pa);
                pa = NULL;
                last_pa_retry_us = t0;
                memset(pcm, 0, pcm_bytes);
            }
        } else {
            memset(pcm, 0, pcm_bytes);
        }

        int encoded = opus_multistream_encode(opus_ms, pcm, 240, opus_out, sizeof(opus_out));
        if (encoded > 0) {
            bool suppress_dtx = (!g_host.cfg.synthetic && encoded <= 2 && (t0 - last_audio_emit_us) < 1000000ULL);
            if (!suppress_dtx) {
                emit_web_frame(2, 0, 0, t0, opus_out, (uint32_t)encoded);
                last_audio_emit_us = t0;
            }
            if (!g_host.audio_peer_ready) {
                seq++;
                rtp_ts += 5;
                if (!pa) {
                    uint64_t elapsed = mono_us() - t0;
                    if (elapsed < 5000) usleep((useconds_t)(5000 - elapsed));
                }
                continue;
            }
            int slot = seq % RTPA_DATA_SHARDS;
            int out_len = encoded;
            if (encrypt_audio) {
                uint8_t iv[16] = {0};
                uint32_t iv_seq = htonl(g_host.av_ri_key_id + seq);
                memcpy(iv, &iv_seq, 4);
                out_len = aes_cbc_encrypt_cached(&cbc_ctx, g_host.active_launch.ri_key, iv, opus_out, encoded, shards[slot]);
            } else {
                memcpy(shards[slot], opus_out, (size_t)encoded);
            }
            if (out_len > max_shard_bytes) max_shard_bytes = out_len;

            if (out_len > 0) {
                uint8_t pkt_buf[sizeof(RTP_PACKET) + 1400];
                RTP_PACKET* rtp = (RTP_PACKET*)pkt_buf;
                rtp->header = 0x80;
                rtp->packetType = 97;
                rtp->sequenceNumber = htons(seq);
                rtp->timestamp = htonl(rtp_ts);
                rtp->ssrc = 0;
                memcpy(pkt_buf + sizeof(RTP_PACKET), shards[slot], (size_t)out_len);
                sendto(g_host.audio_sock, pkt_buf, sizeof(RTP_PACKET) + (size_t)out_len, 0,
                       (struct sockaddr*)&g_host.audio_peer, g_host.audio_peer_len);
            }

            if (slot == 0) {
                max_shard_bytes = out_len;
                fec_pkt.fecHeader.baseSequenceNumber = htons(seq);
                fec_pkt.fecHeader.baseTimestamp = htonl(rtp_ts);
            }
            if (slot == RTPA_DATA_SHARDS - 1 && rs && max_shard_bytes > 0) {
                reed_solomon_encode(rs, shard_ptrs, RTPA_TOTAL_SHARDS, max_shard_bytes);
                for (int x = 0; x < RTPA_FEC_SHARDS; x++) {
                    fec_pkt.rtp.sequenceNumber = htons((uint16_t)(seq + x + 1));
                    fec_pkt.fecHeader.fecShardIndex = (uint8_t)x;
                    uint8_t fbuf[sizeof(audio_fec_packet_t) + 1400];
                    memcpy(fbuf, &fec_pkt, sizeof(audio_fec_packet_t));
                    memcpy(fbuf + sizeof(audio_fec_packet_t), shards[RTPA_DATA_SHARDS + x], (size_t)max_shard_bytes);
                    sendto(g_host.audio_sock, fbuf, sizeof(audio_fec_packet_t) + (size_t)max_shard_bytes, 0,
                           (struct sockaddr*)&g_host.audio_peer, g_host.audio_peer_len);
                }
            }
        }

        seq++;
        rtp_ts += 5;
        if (!pa) {
            uint64_t elapsed = mono_us() - t0;
            if (elapsed < 5000) usleep((useconds_t)(5000 - elapsed));
        }
    }

    if (cbc_ctx) EVP_CIPHER_CTX_free(cbc_ctx);
    if (rs) reed_solomon_release(rs);
    if (pa) pa_simple_free(pa);
    opus_multistream_encoder_destroy(opus_ms);
    return NULL;
}

// ---------- ENet Control Server Thread ----------

static void send_rumble_control_packet(
    EVP_CIPHER_CTX** gcm_ctx,
    uint16_t controller_idx,
    uint16_t low_freq,
    uint16_t high_freq
) {
    if (!g_host.control_peer || !g_host.control_host) return;
    uint8_t inner[14] = {0};
    control_header_v2_t* hdr = (control_header_v2_t*)inner;
    hdr->type = IDX_RUMBLE_DATA;
    hdr->payloadLength = 10;
    memcpy(inner + 8, &controller_idx, 2);
    memcpy(inner + 10, &low_freq, 2);
    memcpy(inner + 12, &high_freq, 2);

    ENetPacket* pkt = NULL;
    pthread_mutex_lock(&g_host.ctrl_send_lock);
    if ((g_host.encryption_enabled & SS_ENC_CONTROL_V2) != 0) {
        uint8_t out[sizeof(control_encrypted_t) + 16 + sizeof(inner)];
        control_encrypted_t* enc = (control_encrypted_t*)out;
        enc->encryptedHeaderType = IDX_ENCRYPTED;
        enc->length = (uint16_t)(4 + 16 + sizeof(inner));
        uint32_t seq = g_host.ctrl_gcm_seq++;
        enc->seq = seq;

        uint8_t iv[12] = {0};
        memcpy(iv, &seq, 4);
        iv[10] = 'H';
        iv[11] = 'C';
        int ct_len = aes_gcm_encrypt_cached(
            gcm_ctx,
            g_host.active_launch.ri_key,
            iv,
            inner,
            sizeof(inner),
            out + sizeof(control_encrypted_t) + 16,
            out + sizeof(control_encrypted_t)
        );
        if (ct_len == (int)sizeof(inner)) {
            pkt = enet_packet_create(out, sizeof(out), ENET_PACKET_FLAG_RELIABLE);
        }
    } else {
        pkt = enet_packet_create(inner, sizeof(inner), ENET_PACKET_FLAG_RELIABLE);
    }

    if (pkt) {
        enet_peer_send(g_host.control_peer, 0, pkt);
        enet_host_flush(g_host.control_host);
    }
    pthread_mutex_unlock(&g_host.ctrl_send_lock);
}

static void poll_gamepad_rumble(EVP_CIPHER_CTX** gcm_ctx, uint16_t last_low[4], uint16_t last_high[4]) {
    pthread_mutex_lock(&g_host.uinput_lock);
    for (int i = 0; i < 4; i++) {
        int fd = g_host.gamepad_fds[i];
        if (fd < 0) continue;
        struct input_event ev;
        while (read(fd, &ev, sizeof(ev)) == (ssize_t)sizeof(ev)) {
            if (ev.type == EV_UINPUT) {
                if (ev.code == UI_FF_UPLOAD) {
                    struct uinput_ff_upload up = {0};
                    up.request_id = (uint32_t)ev.value;
                    if (ioctl(fd, UI_BEGIN_FF_UPLOAD, &up) == 0) {
                        if (up.effect.type == FF_RUMBLE) {
                            last_low[i] = up.effect.u.rumble.strong_magnitude;
                            last_high[i] = up.effect.u.rumble.weak_magnitude;
                        }
                        up.retval = 0;
                        ioctl(fd, UI_END_FF_UPLOAD, &up);
                    }
                } else if (ev.code == UI_FF_ERASE) {
                    struct uinput_ff_erase er = {0};
                    er.request_id = (uint32_t)ev.value;
                    if (ioctl(fd, UI_BEGIN_FF_ERASE, &er) == 0) {
                        er.retval = 0;
                        ioctl(fd, UI_END_FF_ERASE, &er);
                    }
                }
            } else if (ev.type == EV_FF) {
                if (ev.value > 0) {
                    send_rumble_control_packet(gcm_ctx, (uint16_t)i, last_low[i], last_high[i]);
                } else {
                    send_rumble_control_packet(gcm_ctx, (uint16_t)i, 0, 0);
                }
            }
        }
    }
    pthread_mutex_unlock(&g_host.uinput_lock);
}

static void record_loss_sample(uint32_t sample_pct) {
    if (sample_pct > 100) sample_pct = 100;
    uint32_t prev = atomic_load(&g_host.net_loss_pct);
    uint32_t next = (sample_pct > prev) ? sample_pct : ((prev * 3u + sample_pct * 5u) / 8u);
    atomic_store(&g_host.net_loss_pct, next);
    g_host.last_loss_event_us = mono_us();
}

static void update_host_network_qos(void) {
    uint64_t now = mono_us();
    if (g_host.last_qos_tick_us != 0 && now - g_host.last_qos_tick_us < 100000ULL) {
        return;
    }
    g_host.last_qos_tick_us = now;

    uint32_t rtt = atomic_load(&g_host.net_rtt_ms);
    uint32_t rtt_var = atomic_load(&g_host.net_rtt_var_ms);
    if (g_host.control_peer && g_host.control_peer->state == ENET_PEER_STATE_CONNECTED) {
        rtt = g_host.control_peer->roundTripTime;
        rtt_var = g_host.control_peer->roundTripTimeVariance;
        atomic_store(&g_host.net_rtt_ms, rtt);
        atomic_store(&g_host.net_rtt_var_ms, rtt_var);
    }

    g_host.rtt_window[g_host.rtt_win_idx % 20] = rtt;
    g_host.rtt_win_idx++;
    if (g_host.rtt_win_count < 20) g_host.rtt_win_count++;

    uint32_t min_rtt = UINT32_MAX;
    for (uint32_t i = 0; i < g_host.rtt_win_count; i++) {
        if (g_host.rtt_window[i] < min_rtt) min_rtt = g_host.rtt_window[i];
    }
    if (min_rtt == UINT32_MAX || min_rtt < 1) min_rtt = 1;

    uint32_t loss = atomic_load(&g_host.net_loss_pct);
    if (loss > 0 && g_host.last_loss_event_us > 0 && now - g_host.last_loss_event_us > 500000ULL) {
        loss = (loss * 3u) / 4u;
        atomic_store(&g_host.net_loss_pct, loss);
    }

    bool need_wan = (!g_host.peer_is_private_lan) || rtt > 4 || rtt_var > 2 || loss > 0;
    uint32_t cur_profile = atomic_load(&g_host.net_profile);
    if (need_wan) {
        g_host.wan_hold_until_us = now + 3000000ULL;
        if (cur_profile != 1u) {
            atomic_store(&g_host.net_profile, 1u);
            if (g_host.video_sock >= 0) {
                int wan_snd = 1024 * 1024;
                setsockopt(g_host.video_sock, SOL_SOCKET, SO_SNDBUF, &wan_snd, sizeof(wan_snd));
            }
        }
    } else if (cur_profile == 1u && now >= g_host.wan_hold_until_us) {
        atomic_store(&g_host.net_profile, 0u);
        if (g_host.video_sock >= 0) {
            int lan_snd = 4 * 1024 * 1024;
            setsockopt(g_host.video_sock, SOL_SOCKET, SO_SNDBUF, &lan_snd, sizeof(lan_snd));
        }
    }

    int cfg_kbps = g_host.bitrate_kbps > 0 ? g_host.bitrate_kbps : 20000;
    int min_kbps = cfg_kbps / 4;
    if (cfg_kbps >= 1500 && min_kbps < 1500) min_kbps = 1500;
    int cur_kbps = atomic_load(&g_host.target_bitrate_kbps);
    if (cur_kbps <= 0) cur_kbps = cfg_kbps;

    bool severe = (loss >= 8 || rtt > min_rtt + 35 || rtt_var > 20);
    bool moderate = (!severe) && (loss >= 2 || rtt > min_rtt + 15 || rtt_var > 10);
    if (severe) {
        if (now - g_host.last_abr_down_us >= 250000ULL) {
            g_host.last_abr_down_us = now;
            cur_kbps = (cur_kbps * 80) / 100;
            if (cur_kbps < min_kbps) cur_kbps = min_kbps;
            atomic_store(&g_host.target_bitrate_kbps, cur_kbps);
            atomic_store(&g_host.telem_bitrate_kbps, cur_kbps);
        }
        atomic_store(&g_host.dynamic_fec_pct, 30);
    } else if (moderate) {
        if (now - g_host.last_abr_down_us >= 250000ULL) {
            g_host.last_abr_down_us = now;
            cur_kbps = (cur_kbps * 90) / 100;
            if (cur_kbps < min_kbps) cur_kbps = min_kbps;
            atomic_store(&g_host.target_bitrate_kbps, cur_kbps);
            atomic_store(&g_host.telem_bitrate_kbps, cur_kbps);
        }
        int df = atomic_load(&g_host.dynamic_fec_pct);
        if (df < 20) atomic_store(&g_host.dynamic_fec_pct, 20);
    } else if (loss == 0 && rtt <= min_rtt + 8 && rtt_var <= 6) {
        if (now - g_host.last_abr_up_us >= 3000000ULL) {
            g_host.last_abr_up_us = now;
            int step = cfg_kbps / 20;
            if (step < 150) step = 150;
            cur_kbps += step;
            if (cur_kbps > cfg_kbps) cur_kbps = cfg_kbps;
            atomic_store(&g_host.target_bitrate_kbps, cur_kbps);
            atomic_store(&g_host.telem_bitrate_kbps, cur_kbps);
        }
        int base_fec = (atomic_load(&g_host.net_profile) == 1u) ? 12 : 5;
        int df = atomic_load(&g_host.dynamic_fec_pct);
        if (df > base_fec) {
            atomic_store(&g_host.dynamic_fec_pct, df > base_fec + 2 ? df - 2 : base_fec);
        }
    }
}

static void dispatch_control_msg(
    EVP_CIPHER_CTX** cbc_ctx, bool from_encrypted, uint16_t type, const uint8_t* payload, int len
) {
    if (type == IDX_REQUEST_IDR_FRAME) {
        uint64_t now = mono_us();
        uint64_t cooldown = (atomic_load(&g_host.net_profile) == 1u) ? 350000ULL : 150000ULL;
        if (g_host.last_idr_req_us == 0 || now - g_host.last_idr_req_us >= cooldown) {
            g_host.last_idr_req_us = now;
            atomic_store(&g_host.idr_requested, true);
        }
    } else if (type == IDX_INVALIDATE_REF_FRAMES) {
        uint32_t last_frame = (payload && len >= 12) ? read_le32(payload + 8) : 0;
        uint32_t last_idr = atomic_load(&g_host.last_idr_frame_idx);
        if (last_frame > 0 && last_frame < last_idr) {
            return; // Stale range already covered by a newer IDR
        }
        record_loss_sample(5);
        uint64_t now = mono_us();
        uint64_t cooldown = (atomic_load(&g_host.net_profile) == 1u) ? 350000ULL : 150000ULL;
        if (g_host.last_idr_req_us == 0 || now - g_host.last_idr_req_us >= cooldown) {
            g_host.last_idr_req_us = now;
            atomic_store(&g_host.idr_requested, true);
        }
    } else if (type == SS_FRAME_FEC_PTYPE && payload && len >= 21) {
        uint16_t missing = (uint16_t)(((uint16_t)payload[6] << 8) | payload[7]);
        uint16_t td = (uint16_t)(((uint16_t)payload[8] << 8) | payload[9]);
        uint16_t tp = (uint16_t)(((uint16_t)payload[10] << 8) | payload[11]);
        uint32_t denom = (uint32_t)td + (uint32_t)tp;
        uint32_t sample = (denom > 0 && missing > 0) ? ((uint32_t)missing * 100U) / denom : 0U;
        if (sample > 0) {
            record_loss_sample(sample);
        }
    } else if (type == IDX_LOSS_STATS && payload && len >= 4) {
        uint32_t lost_cnt = read_le32(payload);
        if (lost_cnt > 0) {
            uint32_t sample = lost_cnt * 2u;
            if (sample > 100u) sample = 100u;
            record_loss_sample(sample);
        }
    } else if (type == IDX_PERIODIC_PING || type == SS_LTR_FRAME_ACK_PTYPE) {
        // Keep-alive / LTR ACK processed cleanly
    } else if (type == IDX_INPUT_DATA && len >= 4) {
        if (from_encrypted) {
            handle_input_packet(payload, len);
        } else {
            int32_t be_len = 0;
            memcpy(&be_len, payload, 4);
            int cipher_len = (int)ntohl((uint32_t)be_len);
            if (cipher_len > 0 && cipher_len + 4 <= len) {
                uint8_t plain[256];
                if (cipher_len <= (int)sizeof(plain)) {
                    int pt_len = aes_cbc_decrypt_cached(
                        cbc_ctx,
                        g_host.active_launch.ri_key,
                        g_host.active_launch.ri_iv,
                        payload + 4,
                        cipher_len,
                        plain
                    );
                    if (pt_len > 0) handle_input_packet(plain, pt_len);
                }
            }
        }
    }
}

static void* control_worker_fn(void* arg) {
    (void)arg;
    ENetEvent ev;
    EVP_CIPHER_CTX* gcm_dec_ctx = NULL;
    EVP_CIPHER_CTX* gcm_enc_ctx = NULL;
    EVP_CIPHER_CTX* cbc_dec_ctx = NULL;
    uint16_t last_low[4] = {0};
    uint16_t last_high[4] = {0};

    while (atomic_load(&g_host.session_active) && g_host.control_host) {
        while (enet_host_service(g_host.control_host, &ev, 5) > 0) {
            if (ev.type == ENET_EVENT_TYPE_CONNECT) {
                if (!g_host.web_stream_only && g_host.active_launch.control_connect_data != 0 &&
                    ev.data != g_host.active_launch.control_connect_data) {
                    enet_peer_reset(ev.peer);
                    continue;
                }
                if (g_host.control_peer && g_host.control_peer != ev.peer) {
                    enet_peer_reset(ev.peer);
                    continue;
                }
                g_host.control_peer = ev.peer;
                struct sockaddr_storage cpeer = {0};
                if (ev.peer->address.addressLength <= sizeof(cpeer)) {
                    memcpy(&cpeer, &ev.peer->address.address, ev.peer->address.addressLength);
                    g_host.peer_is_private_lan = sockaddr_is_private_or_loopback(&cpeer);
                }
            } else if (ev.type == ENET_EVENT_TYPE_DISCONNECT) {
                if (ev.peer == g_host.control_peer) {
                    g_host.control_peer = NULL;
                    atomic_store(&g_host.session_active, false);
                }
            } else if (ev.type == ENET_EVENT_TYPE_RECEIVE) {
                const uint8_t* p = ev.packet->data;
                int len = (int)ev.packet->dataLength;
                if (len >= 4) {
                    const control_header_v2_t* hdr = (const control_header_v2_t*)p;
                    if (hdr->type == IDX_ENCRYPTED && len >= (int)sizeof(control_encrypted_t) + 16 + 4) {
                        const control_encrypted_t* enc = (const control_encrypted_t*)p;
                        int tagged_len = (int)enc->length - 4;
                        if (tagged_len > 16 && (int)sizeof(control_encrypted_t) + tagged_len <= len) {
                            uint8_t iv[12] = {0};
                            memcpy(iv, &enc->seq, 4);
                            iv[10] = 'C';
                            iv[11] = 'C';
                            uint8_t pt[512];
                            int ct_len = tagged_len - 16;
                            if (ct_len <= (int)sizeof(pt)) {
                                int pt_len = aes_gcm_decrypt_cached(
                                    &gcm_dec_ctx,
                                    g_host.active_launch.ri_key,
                                    iv,
                                    p + sizeof(control_encrypted_t),
                                    p + sizeof(control_encrypted_t) + 16,
                                    ct_len,
                                    pt
                                );
                                if (pt_len >= 4) {
                                    const control_header_v2_t* inner = (const control_header_v2_t*)pt;
                                    dispatch_control_msg(&cbc_dec_ctx, true, inner->type, pt + 4, pt_len - 4);
                                }
                            }
                        }
                    } else if ((g_host.encryption_enabled & SS_ENC_CONTROL_V2) == 0) {
                        dispatch_control_msg(&cbc_dec_ctx, false, hdr->type, p + 4, len - 4);
                    }
                }
                enet_packet_destroy(ev.packet);
            }
        }
        poll_gamepad_rumble(&gcm_enc_ctx, last_low, last_high);
        update_host_network_qos();
    }

    if (gcm_dec_ctx) EVP_CIPHER_CTX_free(gcm_dec_ctx);
    if (gcm_enc_ctx) EVP_CIPHER_CTX_free(gcm_enc_ctx);
    if (cbc_dec_ctx) EVP_CIPHER_CTX_free(cbc_dec_ctx);
    return NULL;
}

static int bind_udp_port(const char* ip, uint16_t port) {
    bool is_v6 = (ip && strchr(ip, ':') != NULL);
    int fd = socket(is_v6 ? AF_INET6 : AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return -1;
    int yes = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof(yes));
    int snd = 4 * 1024 * 1024;
    int rcv = 2 * 1024 * 1024;
    int tos = 0xB8; // DSCP EF for Wi-Fi WMM priority
    int prio = 6;
    setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &snd, sizeof(snd));
    setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &rcv, sizeof(rcv));
    if (is_v6) {
        if (strcmp(ip, "::") == 0) {
            int no = 0;
            setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &no, sizeof(no));
        }
        setsockopt(fd, IPPROTO_IPV6, IPV6_TCLASS, &tos, sizeof(tos));
    } else {
        setsockopt(fd, IPPROTO_IP, IP_TOS, &tos, sizeof(tos));
    }
    setsockopt(fd, SOL_SOCKET, SO_PRIORITY, &prio, sizeof(prio));
    int flags = fcntl(fd, F_GETFL, 0);
    fcntl(fd, F_SETFL, flags | O_NONBLOCK);

    if (is_v6) {
        struct sockaddr_in6 addr6 = {0};
        addr6.sin6_family = AF_INET6;
        addr6.sin6_port = htons(port);
        if (inet_pton(AF_INET6, ip, &addr6.sin6_addr) != 1 ||
            bind(fd, (struct sockaddr*)&addr6, sizeof(addr6)) < 0) {
            close(fd);
            return -1;
        }
    } else {
        struct sockaddr_in addr = {0};
        addr.sin_family = AF_INET;
        addr.sin_port = htons(port);
        inet_pton(AF_INET, ip, &addr.sin_addr);
        if (bind(fd, (struct sockaddr*)&addr, sizeof(addr)) < 0) {
            close(fd);
            return -1;
        }
    }
    return fd;
}

static void stop_active_media_locked(void) {
    atomic_store(&g_host.session_active, false);
    if (g_host.video_thread) {
        pthread_join(g_host.video_thread, NULL);
        g_host.video_thread = 0;
    }
    if (g_host.audio_thread) {
        pthread_join(g_host.audio_thread, NULL);
        g_host.audio_thread = 0;
    }
    if (g_host.control_thread) {
        pthread_join(g_host.control_thread, NULL);
        g_host.control_thread = 0;
    }
    if (g_host.video_sock >= 0) { close(g_host.video_sock); g_host.video_sock = -1; }
    if (g_host.audio_sock >= 0) { close(g_host.audio_sock); g_host.audio_sock = -1; }
    if (g_host.control_host) { enet_host_destroy(g_host.control_host); g_host.control_host = NULL; }
    pthread_mutex_lock(&g_host.uinput_lock);
    if (g_host.uinput_fd >= 0) {
        ioctl(g_host.uinput_fd, UI_DEV_DESTROY);
        close(g_host.uinput_fd);
        g_host.uinput_fd = -1;
    }
    if (g_host.uinput_abs_fd >= 0) {
        ioctl(g_host.uinput_abs_fd, UI_DEV_DESTROY);
        close(g_host.uinput_abs_fd);
        g_host.uinput_abs_fd = -1;
    }
    for (int i = 0; i < 4; i++) {
        if (g_host.gamepad_fds[i] >= 0) {
            ioctl(g_host.gamepad_fds[i], UI_DEV_DESTROY);
            close(g_host.gamepad_fds[i]);
            g_host.gamepad_fds[i] = -1;
        }
    }
    g_host.active_gamepad_mask = 0;
    close_portal_remotedesktop();
    pthread_mutex_unlock(&g_host.uinput_lock);
    g_host.web_stream_only = false;
    g_host.video_peer_ready = false;
    g_host.audio_peer_ready = false;
    g_host.control_peer = NULL;
}

static int start_active_media_ex(bool web_only) {
    stop_active_media_locked();
    g_host.web_stream_only = web_only;
    g_host.active_launch = g_host.pending_launch;

    const char* ip = g_host.bind_ip_buf[0] ? g_host.bind_ip_buf : "0.0.0.0";
    g_host.video_sock = bind_udp_port(ip, g_host.cfg.video_port);
    g_host.audio_sock = bind_udp_port(ip, g_host.cfg.audio_port);
    if (g_host.video_sock < 0 || g_host.audio_sock < 0) {
        stop_active_media_locked();
        return -1;
    }

    ENetAddress eaddr = {0};
    bool is_v6 = (strchr(ip, ':') != NULL);
    if (is_v6) {
        struct sockaddr_in6* s6 = (struct sockaddr_in6*)&eaddr.address;
        s6->sin6_family = AF_INET6;
        inet_pton(AF_INET6, ip, &s6->sin6_addr);
        eaddr.addressLength = sizeof(struct sockaddr_in6);
        enet_address_set_port(&eaddr, g_host.cfg.control_port);
        g_host.control_host = enet_host_create(AF_INET6, &eaddr, 2, 48, 0, 0);
    } else {
        struct sockaddr_in* sin = (struct sockaddr_in*)&eaddr.address;
        sin->sin_family = AF_INET;
        inet_pton(AF_INET, ip, &sin->sin_addr);
        eaddr.addressLength = sizeof(struct sockaddr_in);
        enet_address_set_port(&eaddr, g_host.cfg.control_port);
        g_host.control_host = enet_host_create(AF_INET, &eaddr, 2, 48, 0, 0);
    }
    if (!g_host.control_host) {
        stop_active_media_locked();
        return -1;
    }

    pthread_mutex_lock(&g_host.uinput_lock);
    g_host.uinput_fd = g_host.cfg.synthetic ? -1 : uinput_open_virtual_input();
    g_host.uinput_abs_fd = g_host.cfg.synthetic ? -1 : uinput_open_abs_mouse();
    if (!g_host.cfg.synthetic && g_host.uinput_fd < 0) {
        (void)init_portal_remotedesktop();
    }
    pthread_mutex_unlock(&g_host.uinput_lock);
    g_host.ctrl_gcm_seq = 0;
    g_host.video_gcm_iv_counter = 0;
    g_host.last_idr_req_us = 0;
    g_host.peer_is_private_lan = true;
    g_host.gso_disabled = false;
    g_host.rtt_win_idx = 0;
    g_host.rtt_win_count = 0;
    g_host.last_loss_event_us = 0;
    g_host.last_abr_down_us = 0;
    g_host.last_abr_up_us = 0;
    g_host.wan_hold_until_us = 0;
    g_host.last_qos_tick_us = 0;
    atomic_store(&g_host.net_profile, 0u);
    atomic_store(&g_host.net_rtt_ms, 1u);
    atomic_store(&g_host.net_rtt_var_ms, 0u);
    atomic_store(&g_host.net_loss_pct, 0u);
    atomic_store(&g_host.dynamic_fec_pct, g_host.cfg.fec_percentage > 0 ? g_host.cfg.fec_percentage : 10);
    atomic_store(&g_host.target_bitrate_kbps, g_host.bitrate_kbps > 0 ? g_host.bitrate_kbps : 20000);
    atomic_store(&g_host.last_idr_frame_idx, 0u);
    g_host.av_ri_key_id = ntohl(*(const uint32_t*)g_host.active_launch.ri_iv);
    atomic_store(&g_host.telem_width, g_host.width);
    atomic_store(&g_host.telem_height, g_host.height);
    atomic_store(&g_host.telem_bitrate_kbps, g_host.bitrate_kbps);
    atomic_store(&g_host.sent_frames, 0);
    atomic_store(&g_host.encode_fps, 0);
    atomic_store(&g_host.cuda_zerocopy, false);
    atomic_store(&g_host.last_pack_us, 0);
    atomic_store(&g_host.session_active, true);
    atomic_store(&g_host.idr_requested, true);

    pthread_create(&g_host.control_thread, NULL, control_worker_fn, NULL);
    pthread_create(&g_host.video_thread, NULL, video_worker_fn, NULL);
    pthread_create(&g_host.audio_thread, NULL, audio_worker_fn, NULL);
    return 0;
}

static int start_active_media_locked(void) {
    return start_active_media_ex(false);
}

// ---------- RTSP Server (TCP :48010) ----------

static void send_rtsp_response(int fd, int seqn, int status, const char* status_msg, POPTION_ITEM extra_opts, const char* payload) {
    RTSP_MESSAGE resp = {0};
    char seq_buf[16];
    snprintf(seq_buf, sizeof(seq_buf), "%d", seqn);
    OPTION_ITEM cseq = {0, "CSeq", seq_buf, extra_opts};
    createRtspResponse(
        &resp,
        NULL,
        0,
        "RTSP/1.0",
        status,
        (char*)status_msg,
        seqn,
        &cseq,
        (char*)(payload ? payload : ""),
        payload ? (int)strlen(payload) : 0
    );

    // Note: createRtspResponse does not retain payload in serialized header; append payload explicitly
    resp.payload = NULL;
    resp.payloadLength = 0;
    int hdr_len = 0;
    char* hdr = serializeRtspMessage(&resp, &hdr_len);
    if (hdr) {
        (void)send(fd, hdr, (size_t)hdr_len, 0);
        free(hdr);
    }
    if (payload && payload[0]) {
        (void)send(fd, payload, strlen(payload), 0);
    }
    freeMessage(&resp);
}

static long parse_sdp_long(const char* sdp, const char* key) {
    const char* p = strstr(sdp, key);
    if (!p) return 0;
    p += strlen(key);
    return strtol(p, NULL, 10);
}

static void handle_rtsp_client(int fd) {
    int yes = 1;
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &yes, sizeof(yes));
    struct timeval tv = { .tv_sec = 5, .tv_usec = 0 };
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));

    char buf[16384];
    size_t used = 0;
    for (;;) {
        ssize_t n = recv(fd, buf + used, sizeof(buf) - 1 - used, 0);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        used += (size_t)n;
        buf[used] = '\0';

        // Check if we have full headers and optional Content-Length payload
        char* hdr_end = strstr(buf, "\r\n\r\n");
        if (!hdr_end) {
            if (used >= sizeof(buf) - 1) break;
            continue;
        }
        size_t hdr_bytes = (size_t)(hdr_end - buf) + 4;
        size_t content_len = 0;
        const char* cl = strstr(buf, "Content-Length:");
        if (!cl) cl = strstr(buf, "Content-length:");
        if (cl && cl < hdr_end) {
            content_len = (size_t)strtoul(cl + 15, NULL, 10);
        }
        if (used < hdr_bytes + content_len) continue;

        size_t msg_len = hdr_bytes + content_len;
        RTSP_MESSAGE req = {0};
        if (parseRtspMessage(&req, buf, (int)msg_len) != RTSP_ERROR_SUCCESS) {
            break;
        }

        const char* cmd = req.message.request.command;
        if (cmd && strcmp(cmd, "OPTIONS") == 0) {
            send_rtsp_response(fd, req.sequenceNumber, 200, "OK", NULL, NULL);
        } else if (cmd && strcmp(cmd, "DESCRIBE") == 0) {
            int codec_mask = lantern_host_probe_codecs();
            char sdp[1024];
            snprintf(
                sdp, sizeof(sdp),
                "a=x-ss-general.featureFlags:0\r\n"
                "a=x-ss-general.encryptionSupported:%d\r\n"
                "a=x-ss-general.encryptionRequested:%d\r\n"
                "%s"
                "%s"
                "a=fmtp:97 surround-params=21101\r\n"
                "a=fmtp:97 surround-params=642012453\r\n"
                "a=fmtp:97 surround-params=660012345\r\n"
                "a=fmtp:97 surround-params=85301245673\r\n"
                "a=fmtp:97 surround-params=88001234567\r\n",
                SS_ENC_CONTROL_V2 | SS_ENC_VIDEO | SS_ENC_AUDIO,
                SS_ENC_CONTROL_V2,
                (codec_mask & 0x0100) ? "sprop-parameter-sets=AAAAAU\r\n" : "",
                (codec_mask & 0x10000) ? "a=rtpmap:98 AV1/90000\r\n" : ""
            );
            send_rtsp_response(fd, req.sequenceNumber, 200, "OK", NULL, sdp);
        } else if (cmd && strcmp(cmd, "SETUP") == 0) {
            const char* tgt = req.message.request.target ? req.message.request.target : "";
            uint16_t port = g_host.cfg.video_port;
            bool is_ctrl = strstr(tgt, "control") != NULL;
            if (strstr(tgt, "audio")) port = g_host.cfg.audio_port;
            else if (is_ctrl) port = g_host.cfg.control_port;

            pthread_mutex_lock(&g_host.lock);
            char transport[64], ping_str[32], ctrl_str[32];
            snprintf(transport, sizeof(transport), "server_port=%u", (unsigned)port);
            memcpy(ping_str, g_host.pending_launch.av_ping_payload, 16);
            ping_str[16] = '\0';
            snprintf(ctrl_str, sizeof(ctrl_str), "%u", g_host.pending_launch.control_connect_data);
            pthread_mutex_unlock(&g_host.lock);

            OPTION_ITEM opt_extra = {0, is_ctrl ? "X-SS-Connect-Data" : "X-SS-Ping-Payload",
                                     is_ctrl ? ctrl_str : ping_str, NULL};
            OPTION_ITEM opt_tr = {0, "Transport", transport, &opt_extra};
            OPTION_ITEM opt_ses = {0, "Session", "DEADBEEFCAFE;timeout = 90", &opt_tr};
            send_rtsp_response(fd, req.sequenceNumber, 200, "OK", &opt_ses, NULL);
        } else if (cmd && strcmp(cmd, "ANNOUNCE") == 0) {
            char payload_copy[8192] = {0};
            if (req.payload && req.payloadLength > 0) {
                size_t cp = (size_t)req.payloadLength < sizeof(payload_copy) - 1 ? (size_t)req.payloadLength : sizeof(payload_copy) - 1;
                memcpy(payload_copy, req.payload, cp);
            }
            pthread_mutex_lock(&g_host.lock);
            if (!g_host.has_pending_launch) {
                pthread_mutex_unlock(&g_host.lock);
                send_rtsp_response(fd, req.sequenceNumber, 403, "FORBIDDEN", NULL, NULL);
                freeMessage(&req);
                break;
            }
            int w = (int)parse_sdp_long(payload_copy, "x-nv-video[0].clientViewportWd:");
            int h = (int)parse_sdp_long(payload_copy, "x-nv-video[0].clientViewportHt:");
            int fps = (int)parse_sdp_long(payload_copy, "x-nv-video[0].maxFPS:");
            int kbps = (int)parse_sdp_long(payload_copy, "x-ml-video.configuredBitrateKbps:");
            if (kbps <= 0) kbps = (int)parse_sdp_long(payload_copy, "x-nv-vqos[0].bw.maximumBitrateKbps:");
            int pkt_sz = (int)parse_sdp_long(payload_copy, "x-nv-video[0].packetSize:");
            int vfmt = (int)parse_sdp_long(payload_copy, "x-nv-vqos[0].bitStreamFormat:");
            long dyn_range = parse_sdp_long(payload_copy, "x-nv-video[0].dynamicRangeMode:");
            int ach = (int)parse_sdp_long(payload_copy, "x-nv-audio.surround.numChannels:");
            long ahq = parse_sdp_long(payload_copy, "x-nv-audio.surround.AudioQuality:");
            uint32_t enc_en = (uint32_t)parse_sdp_long(payload_copy, "x-ss-general.encryptionEnabled:");
            long nv_ff = parse_sdp_long(payload_copy, "x-nv-general.featureFlags:");
            if (nv_ff & 0x20) {
                enc_en |= SS_ENC_AUDIO;
            }

            w = w > 0 ? w : (int)g_host.pending_launch.width;
            h = h > 0 ? h : (int)g_host.pending_launch.height;
            fps = fps > 0 ? fps : (int)g_host.pending_launch.fps;
            kbps = kbps > 0 ? kbps : 20000;
            pkt_sz = pkt_sz > 0 ? pkt_sz : 1024;
            if (w < 320) w = 320; else if (w > 7680) w = 7680;
            if (h < 240) h = 240; else if (h > 4320) h = 4320;
            if (fps < 15) fps = 15; else if (fps > 240) fps = 240;
            if (kbps < 500) kbps = 500; else if (kbps > 150000) kbps = 150000;
            if (pkt_sz < 512) pkt_sz = 512; else if (pkt_sz > 1408) pkt_sz = 1408;
            if (vfmt < 0 || vfmt > 2) vfmt = 0;

            g_host.width = w;
            g_host.height = h;
            g_host.fps = fps;
            g_host.bitrate_kbps = kbps;
            g_host.packet_size = pkt_sz;
            g_host.video_format = vfmt;
            g_host.hdr_mode = (dyn_range == 1);
            g_host.audio_channels = (ach == 6 || ach == 8) ? ach : 2;
            g_host.audio_high_quality = (ahq != 0);
            g_host.encryption_enabled = enc_en;
            g_host.has_pending_launch = false;
            int rc = start_active_media_locked();
            pthread_mutex_unlock(&g_host.lock);

            send_rtsp_response(fd, req.sequenceNumber, rc == 0 ? 200 : 500, rc == 0 ? "OK" : "ERROR", NULL, NULL);
        } else if (cmd && strcmp(cmd, "PLAY") == 0) {
            send_rtsp_response(fd, req.sequenceNumber, 200, "OK", NULL, NULL);
        } else {
            send_rtsp_response(fd, req.sequenceNumber, 404, "NOT FOUND", NULL, NULL);
        }

        freeMessage(&req);
        break;
    }
    shutdown(fd, SHUT_WR);
    close(fd);
}

static void* rtsp_server_fn(void* arg) {
    (void)arg;
    while (atomic_load(&g_host.server_running)) {
        struct sockaddr_storage cli;
        socklen_t clen = sizeof(cli);
        int fd = accept(g_host.rtsp_listen_fd, (struct sockaddr*)&cli, &clen);
        if (fd < 0) {
            if (errno == EINTR) continue;
            break;
        }
        handle_rtsp_client(fd);
    }
    return NULL;
}

int lantern_host_start(const LanternHostConfig* cfg) {
    if (!cfg) return -1;
    pthread_mutex_lock(&g_host.lock);
    if (atomic_load(&g_host.server_running)) {
        pthread_mutex_unlock(&g_host.lock);
        return 0;
    }
    snprintf(g_host.bind_ip_buf, sizeof(g_host.bind_ip_buf), "%s",
             (cfg->bind_ip && cfg->bind_ip[0]) ? cfg->bind_ip : "0.0.0.0");
    snprintf(g_host.portal_token_path_buf, sizeof(g_host.portal_token_path_buf), "%s",
             (cfg->portal_token_path && cfg->portal_token_path[0]) ? cfg->portal_token_path : "");
    g_host.cfg = *cfg;
    g_host.cfg.bind_ip = g_host.bind_ip_buf;
    g_host.cfg.portal_token_path = g_host.portal_token_path_buf;
    atomic_store(&g_host.capture_source, cfg->capture_source);
    enet_initialize();

    const char* ip = g_host.bind_ip_buf;
    bool is_v6 = (strchr(ip, ':') != NULL);
    int fd = socket(is_v6 ? AF_INET6 : AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        pthread_mutex_unlock(&g_host.lock);
        return -1;
    }
    int yes = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof(yes));

    if (is_v6) {
        if (strcmp(ip, "::") == 0) {
            int no = 0;
            setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &no, sizeof(no));
        }
        struct sockaddr_in6 addr6 = {0};
        addr6.sin6_family = AF_INET6;
        addr6.sin6_port = htons(cfg->rtsp_port);
        if (inet_pton(AF_INET6, ip, &addr6.sin6_addr) != 1 ||
            bind(fd, (struct sockaddr*)&addr6, sizeof(addr6)) < 0 || listen(fd, 8) < 0) {
            close(fd);
            pthread_mutex_unlock(&g_host.lock);
            return -1;
        }
    } else {
        struct sockaddr_in addr = {0};
        addr.sin_family = AF_INET;
        addr.sin_port = htons(cfg->rtsp_port);
        inet_pton(AF_INET, ip, &addr.sin_addr);
        if (bind(fd, (struct sockaddr*)&addr, sizeof(addr)) < 0 || listen(fd, 8) < 0) {
            close(fd);
            pthread_mutex_unlock(&g_host.lock);
            return -1;
        }
    }

    g_host.rtsp_listen_fd = fd;
    atomic_store(&g_host.server_running, true);
    pthread_create(&g_host.rtsp_thread, NULL, rtsp_server_fn, NULL);
    pthread_mutex_unlock(&g_host.lock);
    return 0;
}

void lantern_host_set_pending_launch(const LanternHostSessionLaunch* launch) {
    pthread_mutex_lock(&g_host.lock);
    g_host.pending_launch = *launch;
    g_host.has_pending_launch = true;
    pthread_mutex_unlock(&g_host.lock);
}

void lantern_host_stop_session(void) {
    pthread_mutex_lock(&g_host.lock);
    stop_active_media_locked();
    pthread_mutex_unlock(&g_host.lock);
}

void lantern_host_shutdown(void) {
    pthread_mutex_lock(&g_host.lock);
    atomic_store(&g_host.server_running, false);
    if (g_host.rtsp_listen_fd >= 0) {
        shutdown(g_host.rtsp_listen_fd, SHUT_RDWR);
        close(g_host.rtsp_listen_fd);
        g_host.rtsp_listen_fd = -1;
    }
    stop_active_media_locked();
    pthread_mutex_unlock(&g_host.lock);
    if (g_host.rtsp_thread) {
        pthread_join(g_host.rtsp_thread, NULL);
        g_host.rtsp_thread = 0;
    }
    enet_deinitialize();
}

void lantern_host_set_frame_cb(LanternHostFrameCb cb, void* user) {
    pthread_mutex_lock(&g_host.cb_lock);
    g_host.frame_cb = cb;
    g_host.frame_cb_user = user;
    pthread_mutex_unlock(&g_host.cb_lock);
}

int lantern_host_start_web_stream(int width, int height, int fps, int bitrate_kbps, int video_fmt) {
    pthread_mutex_lock(&g_host.lock);
    int nw = width > 0 ? width : 1280;
    int nh = height > 0 ? height : 720;
    int nfps = fps > 0 ? fps : 60;
    int nb = bitrate_kbps > 0 ? bitrate_kbps : 12000;
    if (nw < 320) nw = 320; else if (nw > 7680) nw = 7680;
    if (nh < 240) nh = 240; else if (nh > 4320) nh = 4320;
    if (nfps < 15) nfps = 15; else if (nfps > 240) nfps = 240;
    if (nb < 500) nb = 500; else if (nb > 150000) nb = 150000;
    int nfmt = (video_fmt == 2) ? 2 : ((video_fmt == 1) ? 1 : 0);
    if (atomic_load(&g_host.session_active) && !g_host.web_stream_only) {
        atomic_store(&g_host.idr_requested, true);
        pthread_mutex_unlock(&g_host.lock);
        return 0;
    }
    if (atomic_load(&g_host.session_active) && g_host.web_stream_only &&
        g_host.width == nw && g_host.height == nh && g_host.fps == nfps &&
        g_host.bitrate_kbps == nb && g_host.video_format == nfmt) {
        atomic_store(&g_host.idr_requested, true);
        pthread_mutex_unlock(&g_host.lock);
        return 0;
    }
    g_host.width = nw;
    g_host.height = nh;
    g_host.fps = nfps;
    g_host.bitrate_kbps = nb;
    g_host.video_format = nfmt;
    g_host.hdr_mode = false;
    g_host.encryption_enabled = 0;
    int rc = start_active_media_ex(true);
    pthread_mutex_unlock(&g_host.lock);
    return rc;
}

void lantern_host_set_web_bitrate(int bitrate_kbps) {
    int nb = bitrate_kbps < 500 ? 500 : (bitrate_kbps > 150000 ? 150000 : bitrate_kbps);
    atomic_store(&g_host.target_bitrate_kbps, nb);
    atomic_store(&g_host.telem_bitrate_kbps, nb);
}

void lantern_host_request_idr(void) {
    atomic_store(&g_host.idr_requested, true);
}

void lantern_host_set_capture_source(int source_mode) {
    atomic_store(&g_host.capture_source, source_mode);
    pthread_mutex_lock(&g_host.lock);
    bool restart_web = atomic_load(&g_host.session_active) && g_host.web_stream_only;
    if (atomic_load(&g_host.session_active)) {
        stop_active_media_locked();
        if (restart_web) {
            start_active_media_ex(true);
        }
    }
    pthread_mutex_unlock(&g_host.lock);
}

void lantern_host_inject_web_input(int kind, int a, int b) {
    if (g_host.cfg.synthetic) return;
    pthread_mutex_lock(&g_host.uinput_lock);
    if (kind == 1) {
        int ax = a < 0 ? 0 : (a > 65535 ? 65535 : a);
        int ay = b < 0 ? 0 : (b > 65535 ? 65535 : b);
        if (g_host.uinput_abs_fd >= 0) {
            uinput_emit(g_host.uinput_abs_fd, EV_ABS, ABS_X, ax);
            uinput_emit(g_host.uinput_abs_fd, EV_ABS, ABS_Y, ay);
            uinput_sync(g_host.uinput_abs_fd);
        } else if (g_host.portal_rd_ready) {
            int mw = g_host.stream_src_w > 0 ? g_host.stream_src_w : (int)g_host.width;
            int mh = g_host.stream_src_h > 0 ? g_host.stream_src_h : (int)g_host.height;
            portal_emit_pointer_abs(((double)ax * mw) / 65535.0, ((double)ay * mh) / 65535.0);
        }
    } else if (kind == 2) {
        int dx = a < -32767 ? -32767 : (a > 32767 ? 32767 : a);
        int dy = b < -32767 ? -32767 : (b > 32767 ? 32767 : b);
        if (g_host.uinput_fd >= 0) {
            uinput_emit(g_host.uinput_fd, EV_REL, REL_X, dx);
            uinput_emit(g_host.uinput_fd, EV_REL, REL_Y, dy);
            uinput_sync(g_host.uinput_fd);
        } else if (g_host.portal_rd_ready) {
            portal_emit_pointer_motion((double)dx, (double)dy);
        }
    } else if (kind == 3) {
        int btn = a == 1 ? BTN_LEFT : (a == 2 ? BTN_MIDDLE : (a == 3 ? BTN_RIGHT : 0));
        if (btn != 0) {
            uint32_t pressed = b ? 1U : 0U;
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_KEY, (uint16_t)btn, (int32_t)pressed);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_pointer_button(btn, pressed);
            }
        }
    } else if (kind == 4) {
        int w = a < -32767 ? -32767 : (a > 32767 ? 32767 : a);
        if (w != 0) {
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_REL, REL_WHEEL, w);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_pointer_axis(w);
            }
        }
    } else if (kind == 5) {
        int lk = vk_to_linux_key((short)(a & 0xFF));
        if (lk != 0) {
            uint32_t pressed = b ? 1U : 0U;
            if (g_host.uinput_fd >= 0) {
                uinput_emit(g_host.uinput_fd, EV_KEY, (uint16_t)lk, (int32_t)pressed);
                uinput_sync(g_host.uinput_fd);
            } else if (g_host.portal_rd_ready) {
                portal_emit_keyboard_keycode(lk, pressed);
            }
        }
    }
    pthread_mutex_unlock(&g_host.uinput_lock);
}

void lantern_host_inject_text(const char* utf8, int len) {
    if (!utf8 || len <= 0 || g_host.cfg.synthetic) return;
    pthread_mutex_lock(&g_host.uinput_lock);
    if (g_host.uinput_fd < 0 && g_host.portal_rd_ready) {
        const uint8_t* p = (const uint8_t*)utf8;
        int i = 0;
        while (i < len) {
            uint32_t cp = 0;
            uint8_t b0 = p[i];
            if ((b0 & 0x80) == 0) {
                cp = b0;
                i += 1;
            } else if ((b0 & 0xE0) == 0xC0 && i + 1 < len && (p[i + 1] & 0xC0) == 0x80) {
                cp = ((uint32_t)(b0 & 0x1F) << 6) | (uint32_t)(p[i + 1] & 0x3F);
                i += 2;
            } else if ((b0 & 0xF0) == 0xE0 && i + 2 < len && (p[i + 1] & 0xC0) == 0x80 && (p[i + 2] & 0xC0) == 0x80) {
                cp = ((uint32_t)(b0 & 0x0F) << 12) | ((uint32_t)(p[i + 1] & 0x3F) << 6) | (uint32_t)(p[i + 2] & 0x3F);
                i += 3;
            } else if ((b0 & 0xF8) == 0xF0 && i + 3 < len && (p[i + 1] & 0xC0) == 0x80 && (p[i + 2] & 0xC0) == 0x80 && (p[i + 3] & 0xC0) == 0x80) {
                cp = ((uint32_t)(b0 & 0x07) << 18) | ((uint32_t)(p[i + 1] & 0x3F) << 12) | ((uint32_t)(p[i + 2] & 0x3F) << 6) | (uint32_t)(p[i + 3] & 0x3F);
                i += 4;
            } else {
                i += 1;
                continue;
            }
            if (cp == '\r') continue;
            int32_t keysym = 0;
            if (cp == '\n') keysym = 0xFF0D;
            else if (cp == '\t') keysym = 0xFF09;
            else if (cp >= 0x20 && cp <= 0xFF) keysym = (int32_t)cp;
            else if (cp >= 0x100) keysym = (int32_t)(0x01000000U | cp);
            if (keysym != 0) {
                portal_emit_keyboard_keysym(keysym, 1U);
                portal_emit_keyboard_keysym(keysym, 0U);
            }
        }
    }
    pthread_mutex_unlock(&g_host.uinput_lock);
}

void lantern_host_inject_web_gamepad(
    int idx, uint16_t btns, uint8_t lt, uint8_t rt, int16_t lx, int16_t ly, int16_t rx, int16_t ry
) {
    if (g_host.cfg.synthetic) return;
    emit_gamepad_state(idx, btns, lt, rt, lx, ly, rx, ry);
}

void lantern_host_get_telemetry(LanternHostTelemetry* out) {
    if (!out) return;
    out->server_running = atomic_load(&g_host.server_running);
    out->session_active = atomic_load(&g_host.session_active);
    out->encode_fps = atomic_load(&g_host.encode_fps);
    out->sent_frames = atomic_load(&g_host.sent_frames);
    out->width = (uint32_t)atomic_load(&g_host.telem_width);
    out->height = (uint32_t)atomic_load(&g_host.telem_height);
    out->bitrate_kbps = (uint32_t)atomic_load(&g_host.telem_bitrate_kbps);
    out->nvenc_active = atomic_load(&g_host.nvenc_active);
    out->pipewire_active = atomic_load(&g_host.pipewire_active);
    out->cuda_zerocopy = atomic_load(&g_host.cuda_zerocopy);
    out->last_encode_us = atomic_load(&g_host.last_encode_us);
    out->last_pack_us = atomic_load(&g_host.last_pack_us);
}

int lantern_host_probe_codecs(void) {
    int mask = 0x0001; // H.264 always supported
    if (avcodec_find_encoder_by_name("hevc_nvenc") || avcodec_find_encoder_by_name("hevc_vaapi")) {
        mask |= 0x0100 | 0x0200; // SCM_HEVC | SCM_HEVC_MAIN10
    }
    if (avcodec_find_encoder_by_name("av1_nvenc") || avcodec_find_encoder_by_name("av1_vaapi")) {
        mask |= 0x10000;
    }
    return mask;
}

#include "lantern_host_selftests.inc"
void lantern_host_set_clipboard(const char* utf8, int len) {
    if (!utf8 || len < 0) return;
    pthread_mutex_lock(&g_host.clip_lock);
    int cp = len < (int)sizeof(g_host.clipboard_buf) - 1 ? len : (int)sizeof(g_host.clipboard_buf) - 1;
    memcpy(g_host.clipboard_buf, utf8, (size_t)cp);
    g_host.clipboard_buf[cp] = '\0';
    g_host.clipboard_len = (uint32_t)cp;
    g_host.clipboard_seq++;
    pthread_mutex_unlock(&g_host.clip_lock);
}

int lantern_host_get_clipboard(char* out_buf, int out_cap, uint32_t* out_seq) {
    pthread_mutex_lock(&g_host.clip_lock);
    int len = (int)g_host.clipboard_len;
    if (out_seq) *out_seq = g_host.clipboard_seq;
    if (out_buf && out_cap > 0) {
        int cp = len < out_cap - 1 ? len : out_cap - 1;
        memcpy(out_buf, g_host.clipboard_buf, (size_t)cp);
        out_buf[cp] = '\0';
    }
    pthread_mutex_unlock(&g_host.clip_lock);
    return len;
}

static int probe_kms_drm_connectors(int* out_w, int* out_h) {
    int total_connected = 0;
    if (out_w) *out_w = 0;
    if (out_h) *out_h = 0;
    for (int card = 0; card < 8; card++) {
        char path[64];
        snprintf(path, sizeof(path), "/dev/dri/card%d", card);
        int fd = open(path, O_RDONLY | O_CLOEXEC);
        if (fd < 0) continue;
        drmModeResPtr res = drmModeGetResources(fd);
        if (res) {
            for (int c = 0; c < res->count_connectors; c++) {
                drmModeConnectorPtr conn = drmModeGetConnectorCurrent(fd, res->connectors[c]);
                if (!conn) continue;
                if (conn->connection == DRM_MODE_CONNECTED) {
                    total_connected++;
                    if (conn->encoder_id != 0 && conn->count_modes > 0 && out_w && *out_w == 0) {
                        *out_w = conn->modes[0].hdisplay;
                        if (out_h) *out_h = conn->modes[0].vdisplay;
                    }
                }
                drmModeFreeConnector(conn);
            }
            drmModeFreeResources(res);
        }
        close(fd);
    }
    return total_connected;
}

static int test_opus_surround_roundtrip(int channels, int streams, int coupled) {
    int err = 0;
    unsigned char mapping[8] = {0, 1, 2, 3, 4, 5, 6, 7};
    OpusMSEncoder* enc = opus_multistream_encoder_create(
        48000, channels, streams, coupled, mapping, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &err
    );
    if (!enc || err != OPUS_OK) return 0;
    OpusMSDecoder* dec = opus_multistream_decoder_create(48000, channels, streams, coupled, mapping, &err);
    if (!dec || err != OPUS_OK) {
        opus_multistream_encoder_destroy(enc);
        return 0;
    }

    int16_t in_pcm[240 * 8];
    int16_t out_pcm[240 * 8];
    for (int i = 0; i < 240; i++) {
        for (int c = 0; c < channels; c++) {
            in_pcm[i * channels + c] = (int16_t)(((i * (c + 2) * 190) % 12000) - 6000);
        }
    }
    uint8_t pkt[1400];
    int ok = 0;
    for (int pass = 0; pass < 3; pass++) {
        int elen = opus_multistream_encode(enc, in_pcm, 240, pkt, sizeof(pkt));
        int dlen = (elen > 0) ? opus_multistream_decode(dec, pkt, elen, out_pcm, 240, 0) : -1;
        if (dlen == 240 && pass == 2) {
            int64_t energy = 0;
            for (int k = 0; k < 240 * channels; k++) energy += abs((int)out_pcm[k]);
            if (energy > 10000) ok = 1;
        }
    }
    opus_multistream_decoder_destroy(dec);
    opus_multistream_encoder_destroy(enc);
    return ok;
}

int lantern_host_test_c1_features(
    int* out_surround51_ok,
    int* out_surround71_ok,
    int* out_multimon_ok,
    int* out_clipboard_ok,
    int* out_portal_rd_avail,
    int* out_kms_connectors
) {
    int s51 = test_opus_surround_roundtrip(6, 4, 2);
    int s71 = test_opus_surround_roundtrip(8, 5, 3);

    int nx = 0, ny = 0;
    remap_abs_to_desktop_norm(960, 540, 1920, 1080, 2560, 0, 1920, 1080, 4480, 1440, &nx, &ny);
    // (2560 + 960) / 4480 * 65535 = 51491, 540 / 1440 * 65535 = 24575
    int mm_ok = (nx >= 51490 && nx <= 51493 && ny >= 24574 && ny <= 24577) ? 1 : 0;

    const char* sample_clip = "Lantern C1 UTF-8 Clipboard: Việt Nam 1080p180";
    lantern_host_set_clipboard(sample_clip, (int)strlen(sample_clip));
    char clip_back[256] = {0};
    uint32_t cseq = 0;
    int clen = lantern_host_get_clipboard(clip_back, sizeof(clip_back), &cseq);
    int clip_ok = (clen == (int)strlen(sample_clip) && cseq >= 1 && strcmp(clip_back, sample_clip) == 0) ? 1 : 0;

    int rd_avail = 0;
    const char* dbus_env = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (dbus_env && dbus_env[0]) {
        DBusError derr;
        dbus_error_init(&derr);
        DBusConnection* dc = dbus_bus_get(DBUS_BUS_SESSION, &derr);
        if (dc && !dbus_error_is_set(&derr)) {
            if (dbus_bus_name_has_owner(dc, "org.freedesktop.portal.Desktop", &derr)) {
                rd_avail = 1;
            }
        }
        dbus_error_free(&derr);
    }

    int kms_w = 0, kms_h = 0;
    int kms_cnt = probe_kms_drm_connectors(&kms_w, &kms_h);

    if (out_surround51_ok) *out_surround51_ok = s51;
    if (out_surround71_ok) *out_surround71_ok = s71;
    if (out_multimon_ok) *out_multimon_ok = mm_ok;
    if (out_clipboard_ok) *out_clipboard_ok = clip_ok;
    if (out_portal_rd_avail) *out_portal_rd_avail = rd_avail;
    if (out_kms_connectors) *out_kms_connectors = kms_cnt;
    return (s51 && s71 && mm_ok && clip_ok) ? 0 : -1;
}

int lantern_host_probe_c2_platform(
    int* out_linux_pw_kms,
    int* out_win_dxgi_ready,
    int* out_macos_sck_ready,
    int* out_av1_enc_avail,
    int* out_hdr10_enc_avail
) {
    int linux_pw_kms = 0;
    int win_dxgi = 0;
    int macos_sck = 0;
#ifdef __linux__
    linux_pw_kms = 1;
#endif
#ifdef _WIN32
    win_dxgi = 1;
#endif
#ifdef __APPLE__
    macos_sck = 1;
#endif

    int av1_enc = (
        avcodec_find_encoder_by_name("av1_nvenc") != NULL ||
        avcodec_find_encoder_by_name("av1_vaapi") != NULL ||
        avcodec_find_encoder_by_name("av1_qsv") != NULL ||
        avcodec_find_encoder_by_name("av1_amf") != NULL ||
        avcodec_find_encoder_by_name("libsvtav1") != NULL
    ) ? 1 : 0;

    int hdr10_enc = (
        avcodec_find_encoder_by_name("hevc_nvenc") != NULL ||
        avcodec_find_encoder_by_name("hevc_vaapi") != NULL ||
        avcodec_find_encoder_by_name("hevc_d3d11va") != NULL ||
        avcodec_find_encoder_by_name("hevc_videotoolbox") != NULL
    ) ? 1 : 0;

    if (out_linux_pw_kms) *out_linux_pw_kms = linux_pw_kms;
    if (out_win_dxgi_ready) *out_win_dxgi_ready = win_dxgi;
    if (out_macos_sck_ready) *out_macos_sck_ready = macos_sck;
    if (out_av1_enc_avail) *out_av1_enc_avail = av1_enc;
    if (out_hdr10_enc_avail) *out_hdr10_enc_avail = hdr10_enc;
    return (linux_pw_kms || win_dxgi || macos_sck) && hdr10_enc ? 0 : -1;
}

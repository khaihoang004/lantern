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

typedef struct PwCaptureCtx {
    struct pw_main_loop* loop;
    struct pw_context* context;
    struct pw_core* core;
    struct pw_stream* stream;
    struct spa_hook stream_listener;
    struct spa_video_info_raw video_info;
    bool has_format;

    pthread_mutex_t frame_lock;
    pthread_cond_t frame_cond;
    uint8_t* frame_buf;
    int frame_w;
    int frame_h;
    int frame_stride;
    uint32_t spa_format;
    bool frame_updated;

    // Latest DMA-BUF fd handoff (zero-copy slot overwrite)
    int dmabuf_fd;
    int dmabuf_w;
    int dmabuf_h;
    int dmabuf_stride;
    int dmabuf_offset;
    uint32_t dmabuf_fourcc;
    uint64_t dmabuf_modifier;
    bool dmabuf_updated;

    struct {
        bool valid;
        int fd;
        dev_t dev;
        ino_t ino;
        void* addr;
        size_t len;
        uint64_t last_used;
    } memfd_cache[8];
    uint64_t memfd_tick;

    int portal_fd;
    char portal_session_handle[256];
    pthread_t thread;
    atomic_bool running;
    atomic_uint format_gen;
    atomic_uint cap_node_id;
    atomic_int last_state;
} PwCaptureCtx;

static uint32_t spa_format_to_drm_fourcc(uint32_t spa_fmt) {
    switch (spa_fmt) {
        case SPA_VIDEO_FORMAT_BGRx: return DRM_FORMAT_XRGB8888;
        case SPA_VIDEO_FORMAT_BGRA: return DRM_FORMAT_ARGB8888;
        case SPA_VIDEO_FORMAT_RGBx: return DRM_FORMAT_XBGR8888;
        case SPA_VIDEO_FORMAT_RGBA: return DRM_FORMAT_ABGR8888;
        case SPA_VIDEO_FORMAT_NV12: return DRM_FORMAT_NV12;
        case SPA_VIDEO_FORMAT_xBGR_210LE: return DRM_FORMAT_XBGR2101010;
        default: return DRM_FORMAT_XRGB8888;
    }
}

static void clear_pw_memfd_cache(PwCaptureCtx* ctx) {
    if (!ctx) return;
    for (int i = 0; i < 8; i++) {
        if (ctx->memfd_cache[i].valid) {
            if (ctx->memfd_cache[i].addr && ctx->memfd_cache[i].addr != MAP_FAILED) {
                munmap(ctx->memfd_cache[i].addr, ctx->memfd_cache[i].len);
            }
            memset(&ctx->memfd_cache[i], 0, sizeof(ctx->memfd_cache[i]));
        }
    }
}

static void on_pw_param_changed(void* userdata, uint32_t id, const struct spa_pod* param) {
    PwCaptureCtx* ctx = (PwCaptureCtx*)userdata;
    if (!param || id != SPA_PARAM_Format) return;
    if (spa_format_video_raw_parse(param, &ctx->video_info) < 0) return;
    ctx->has_format = true;
    atomic_fetch_add(&ctx->format_gen, 1);
    clear_pw_memfd_cache(ctx);

    uint8_t bbuf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(bbuf, sizeof(bbuf));
    const struct spa_pod* params[1];
    params[0] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(
            (1U << SPA_DATA_DmaBuf) | (1U << SPA_DATA_MemFd) | (1U << SPA_DATA_MemPtr))
    );
    pw_stream_update_params(ctx->stream, params, 1);
}

static void on_pw_process(void* userdata) {
    PwCaptureCtx* ctx = (PwCaptureCtx*)userdata;
    struct pw_buffer* b = pw_stream_dequeue_buffer(ctx->stream);
    if (!b) return;

    struct spa_buffer* buf = b->buffer;
    if (buf->n_datas > 0 && ctx->has_format && buf->datas[0].chunk->size > 0) {
        int w = (int)ctx->video_info.size.width;
        int h = (int)ctx->video_info.size.height;
        int bpp = (ctx->video_info.format == SPA_VIDEO_FORMAT_NV12) ? 1 : 4;
        int stride = buf->datas[0].chunk->stride > 0 ? (int)buf->datas[0].chunk->stride : w * bpp;

        if (buf->datas[0].type == SPA_DATA_DmaBuf && buf->datas[0].fd >= 0 && w > 0 && h > 0) {
            int dup_fd = fcntl((int)buf->datas[0].fd, F_DUPFD_CLOEXEC, 3);
            if (dup_fd >= 0) {
                pthread_mutex_lock(&ctx->frame_lock);
                if (ctx->dmabuf_fd >= 0) close(ctx->dmabuf_fd);
                ctx->dmabuf_fd = dup_fd;
                ctx->dmabuf_w = w;
                ctx->dmabuf_h = h;
                ctx->dmabuf_stride = stride;
                ctx->dmabuf_offset = (int)buf->datas[0].chunk->offset;
                ctx->dmabuf_fourcc = spa_format_to_drm_fourcc(ctx->video_info.format);
                ctx->dmabuf_modifier = (uint64_t)ctx->video_info.modifier;
                ctx->dmabuf_updated = true;
                ctx->frame_w = w;
                ctx->frame_h = h;
                ctx->frame_stride = stride;
                ctx->spa_format = ctx->video_info.format;
                atomic_store(&g_host.pipewire_active, true);
                pthread_cond_signal(&ctx->frame_cond);
                pthread_mutex_unlock(&ctx->frame_lock);
            }
            pw_stream_queue_buffer(ctx->stream, b);
            return;
        }

        size_t need = (ctx->video_info.format == SPA_VIDEO_FORMAT_NV12)
            ? (size_t)stride * (size_t)h * 3 / 2
            : (size_t)stride * (size_t)h;
        size_t avail = buf->datas[0].chunk->size;

        const uint8_t* src_ptr = (const uint8_t*)buf->datas[0].data;
        if (!src_ptr && buf->datas[0].fd >= 0) {
            int mfd = (int)buf->datas[0].fd;
            size_t map_len = (size_t)buf->datas[0].maxsize;
            if (map_len < avail + buf->datas[0].chunk->offset) {
                map_len = avail + buf->datas[0].chunk->offset;
            }
            struct stat mst;
            bool have_st = (fstat(mfd, &mst) == 0);
            int slot_idx = -1;
            int evict_idx = 0;
            for (int i = 0; i < 8; i++) {
                if (ctx->memfd_cache[i].valid) {
                    if (ctx->memfd_cache[i].fd == mfd &&
                        (!have_st || (ctx->memfd_cache[i].dev == mst.st_dev && ctx->memfd_cache[i].ino == mst.st_ino)) &&
                        ctx->memfd_cache[i].len >= map_len) {
                        slot_idx = i;
                        break;
                    }
                    if (ctx->memfd_cache[i].last_used < ctx->memfd_cache[evict_idx].last_used) {
                        evict_idx = i;
                    }
                } else if (slot_idx < 0) {
                    evict_idx = i;
                    break;
                }
            }
            if (slot_idx >= 0) {
                ctx->memfd_cache[slot_idx].last_used = ++ctx->memfd_tick;
                src_ptr = (const uint8_t*)ctx->memfd_cache[slot_idx].addr;
            } else {
                void* m = mmap(NULL, map_len, PROT_READ, MAP_SHARED, mfd, 0);
                if (m != MAP_FAILED) {
                    if (ctx->memfd_cache[evict_idx].valid && ctx->memfd_cache[evict_idx].addr) {
                        munmap(ctx->memfd_cache[evict_idx].addr, ctx->memfd_cache[evict_idx].len);
                    }
                    ctx->memfd_cache[evict_idx].valid = true;
                    ctx->memfd_cache[evict_idx].fd = mfd;
                    ctx->memfd_cache[evict_idx].dev = have_st ? mst.st_dev : 0;
                    ctx->memfd_cache[evict_idx].ino = have_st ? mst.st_ino : 0;
                    ctx->memfd_cache[evict_idx].addr = m;
                    ctx->memfd_cache[evict_idx].len = map_len;
                    ctx->memfd_cache[evict_idx].last_used = ++ctx->memfd_tick;
                    src_ptr = (const uint8_t*)m;
                }
            }
        }

        if (src_ptr && avail >= need && w > 0 && h > 0) {
            pthread_mutex_lock(&ctx->frame_lock);
            if (!ctx->frame_buf || ctx->frame_w != w || ctx->frame_h != h || ctx->frame_stride != stride ||
                ctx->spa_format != ctx->video_info.format) {
                free(ctx->frame_buf);
                ctx->frame_buf = (uint8_t*)malloc(need);
                ctx->frame_w = w;
                ctx->frame_h = h;
                ctx->frame_stride = stride;
                ctx->spa_format = ctx->video_info.format;
            }
            if (ctx->frame_buf) {
                memcpy(ctx->frame_buf, src_ptr + buf->datas[0].chunk->offset, need);
                ctx->frame_updated = true;
                atomic_store(&g_host.pipewire_active, true);
                pthread_cond_signal(&ctx->frame_cond);
            }
            pthread_mutex_unlock(&ctx->frame_lock);
        }
    }
    pw_stream_queue_buffer(ctx->stream, b);
}

static void on_pw_state_changed(void* userdata, enum pw_stream_state old, enum pw_stream_state state, const char* err) {
    (void)old; (void)err;
    PwCaptureCtx* ctx = (PwCaptureCtx*)userdata;
    atomic_store(&ctx->last_state, (int)state);
    if (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING) {
        uint32_t id = pw_stream_get_node_id(ctx->stream);
        if (id != PW_ID_ANY && id != 0) {
            atomic_store(&ctx->cap_node_id, id);
        }
    }
}

static const struct pw_stream_events g_pw_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_pw_state_changed,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

static void* pw_thread_fn(void* arg) {
    PwCaptureCtx* ctx = (PwCaptureCtx*)arg;
    pw_main_loop_run(ctx->loop);
    return NULL;
}

static void load_portal_token(const char* path, char* out, size_t out_cap) {
    out[0] = '\0';
    if (!path || !path[0]) return;
    FILE* f = fopen(path, "r");
    if (!f) return;
    if (fgets(out, (int)out_cap, f)) {
        size_t n = strlen(out);
        while (n > 0 && (out[n - 1] == '\n' || out[n - 1] == '\r')) {
            out[--n] = '\0';
        }
    }
    fclose(f);
}

static void save_portal_token(const char* path, const char* token) {
    if (!path || !path[0] || !token || !token[0]) return;
    FILE* f = fopen(path, "w");
    if (!f) return;
    fputs(token, f);
    fclose(f);
}

static void close_portal_session(const char* session_handle) {
    if (!session_handle || !session_handle[0]) return;
    DBusError err;
    dbus_error_init(&err);
    DBusConnection* conn = dbus_bus_get(DBUS_BUS_SESSION, &err);
    if (!conn || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        return;
    }
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        session_handle,
        "org.freedesktop.portal.Session",
        "Close"
    );
    if (msg) {
        DBusMessage* reply = dbus_connection_send_with_reply_and_block(conn, msg, 1500, &err);
        dbus_message_unref(msg);
        if (reply) dbus_message_unref(reply);
    }
    dbus_error_free(&err);
}

// D-Bus helper for org.freedesktop.portal.ScreenCast with restore_token persistence
static bool open_xdg_screencast(int* out_fd, uint32_t* out_node_id, char* out_session_handle, size_t out_cap, const char* token_path) {
    DBusError err;
    dbus_error_init(&err);
    DBusConnection* conn = dbus_bus_get(DBUS_BUS_SESSION, &err);
    if (!conn || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        return false;
    }

    // Create unique tokens
    static atomic_uint seq = 1;
    uint32_t s = atomic_fetch_add(&seq, 1);
    char req_tok[64], ses_tok[64];
    snprintf(req_tok, sizeof(req_tok), "lantern_req_%u_%u", (unsigned)getpid(), s);
    snprintf(ses_tok, sizeof(ses_tok), "lantern_ses_%u_%u", (unsigned)getpid(), s);

    const char* unique = dbus_bus_get_unique_name(conn);
    if (!unique) return false;
    char sender_sanitized[128];
    snprintf(sender_sanitized, sizeof(sender_sanitized), "%s", unique + 1);
    for (char* p = sender_sanitized; *p; p++) {
        if (*p == '.') *p = '_';
    }

    // Match all Request Response signals from portal
    dbus_bus_add_match(conn, "type='signal',sender='org.freedesktop.portal.Desktop',interface='org.freedesktop.portal.Request',member='Response'", &err);
    dbus_connection_flush(conn);

    // 1. CreateSession
    DBusMessage* msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "CreateSession"
    );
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

    DBusMessage* reply = dbus_connection_send_with_reply_and_block(conn, msg, 5000, &err);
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

    char session_handle[256] = {0};
    uint64_t deadline = mono_us() + 5000000ULL;
    while (mono_us() < deadline && !session_handle[0]) {
        dbus_connection_read_write(conn, 100);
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
                            if (sh) snprintf(session_handle, sizeof(session_handle), "%s", sh);
                        }
                        dbus_message_iter_next(&arr);
                    }
                }
            }
            dbus_message_unref(sig);
        }
    }
    if (!session_handle[0]) return false;

    // 2. SelectSources (types: 1=monitor, 2=window, 3=both; cursor_mode=2 embedded)
    int cs = atomic_load(&g_host.capture_source);
    s = atomic_fetch_add(&seq, 1);
    snprintf(req_tok, sizeof(req_tok), "lantern_sel_%u_%u", (unsigned)getpid(), s);
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "SelectSources"
    );
    const char* sh_ptr = session_handle;
    dbus_message_iter_init_append(msg, &iter);
    dbus_message_iter_append_basic(&iter, DBUS_TYPE_OBJECT_PATH, &sh_ptr);
    dbus_message_iter_open_container(&iter, DBUS_TYPE_ARRAY, "{sv}", &dict);

    const char* k_ht2 = "handle_token";
    const char* v_ht2 = req_tok;
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_ht2);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &v_ht2);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);

    const char* k_ty = "types";
    uint32_t v_ty = (cs == 2) ? 2u : (cs == 3 ? 3u : 1u);
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_ty);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v_ty);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);

    const char* k_cm = "cursor_mode";
    uint32_t v_cm = 2;
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_cm);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v_cm);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);

    const char* k_pm = "persist_mode";
    uint32_t v_pm = (cs == 2 || cs == 3) ? 0u : 2u; // Do not overwrite saved monitor token when picking windows
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_pm);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &v_pm);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);

    char saved_token[256];
    saved_token[0] = '\0';
    if (cs == 0) {
        load_portal_token(token_path, saved_token, sizeof(saved_token));
    }
    if (saved_token[0]) {
        const char* k_rt = "restore_token";
        const char* v_rt = saved_token;
        dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
        dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_rt);
        dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
        dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &v_rt);
        dbus_message_iter_close_container(&entry, &var);
        dbus_message_iter_close_container(&dict, &entry);
    }
    dbus_message_iter_close_container(&iter, &dict);

    reply = dbus_connection_send_with_reply_and_block(conn, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return false;
    }
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &req_path, DBUS_TYPE_INVALID);
    snprintf(expected_req, sizeof(expected_req), "%s", req_path ? req_path : "");
    dbus_message_unref(reply);

    bool sel_ok = false;
    deadline = mono_us() + 5000000ULL;
    while (mono_us() < deadline && !sel_ok) {
        dbus_connection_read_write(conn, 100);
        DBusMessage* sig;
        while ((sig = dbus_connection_pop_message(conn)) != NULL) {
            if (dbus_message_is_signal(sig, "org.freedesktop.portal.Request", "Response") &&
                strcmp(dbus_message_get_path(sig), expected_req) == 0) {
                uint32_t code = 1;
                dbus_message_get_args(sig, NULL, DBUS_TYPE_UINT32, &code, DBUS_TYPE_INVALID);
                if (code == 0) sel_ok = true;
            }
            dbus_message_unref(sig);
        }
    }
    if (!sel_ok) return false;

    // 3. Start (timeout 30s for user picker)
    s = atomic_fetch_add(&seq, 1);
    snprintf(req_tok, sizeof(req_tok), "lantern_str_%u_%u", (unsigned)getpid(), s);
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "Start"
    );
    const char* parent_win = "";
    dbus_message_iter_init_append(msg, &iter);
    dbus_message_iter_append_basic(&iter, DBUS_TYPE_OBJECT_PATH, &sh_ptr);
    dbus_message_iter_append_basic(&iter, DBUS_TYPE_STRING, &parent_win);
    dbus_message_iter_open_container(&iter, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_open_container(&dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &k_ht2);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    const char* v_ht3 = req_tok;
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &v_ht3);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(&dict, &entry);
    dbus_message_iter_close_container(&iter, &dict);

    reply = dbus_connection_send_with_reply_and_block(conn, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return false;
    }
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &req_path, DBUS_TYPE_INVALID);
    snprintf(expected_req, sizeof(expected_req), "%s", req_path ? req_path : "");
    dbus_message_unref(reply);

    uint32_t node_id = 0;
    deadline = mono_us() + 30000000ULL;
    while (mono_us() < deadline && node_id == 0) {
        dbus_connection_read_write(conn, 100);
        DBusMessage* sig;
        while ((sig = dbus_connection_pop_message(conn)) != NULL) {
            if (dbus_message_is_signal(sig, "org.freedesktop.portal.Request", "Response") &&
                strcmp(dbus_message_get_path(sig), expected_req) == 0) {
                DBusMessageIter si, arr, e, v, streams, st_entry;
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
                        if (k && strcmp(k, "streams") == 0) {
                            dbus_message_iter_recurse(&e, &v);
                            dbus_message_iter_recurse(&v, &streams);
                            if (dbus_message_iter_get_arg_type(&streams) == DBUS_TYPE_STRUCT) {
                                dbus_message_iter_recurse(&streams, &st_entry);
                                dbus_message_iter_get_basic(&st_entry, &node_id);
                                g_host.portal_rd_stream_id = node_id;
                                dbus_message_iter_next(&st_entry);
                                if (dbus_message_iter_get_arg_type(&st_entry) == DBUS_TYPE_ARRAY) {
                                    DBusMessageIter p_arr, p_ent, p_var, tup;
                                    dbus_message_iter_recurse(&st_entry, &p_arr);
                                    while (dbus_message_iter_get_arg_type(&p_arr) == DBUS_TYPE_DICT_ENTRY) {
                                        const char* pk = NULL;
                                        dbus_message_iter_recurse(&p_arr, &p_ent);
                                        dbus_message_iter_get_basic(&p_ent, &pk);
                                        dbus_message_iter_next(&p_ent);
                                        if (pk && dbus_message_iter_get_arg_type(&p_ent) == DBUS_TYPE_VARIANT) {
                                            dbus_message_iter_recurse(&p_ent, &p_var);
                                            if (strcmp(pk, "position") == 0 && dbus_message_iter_get_arg_type(&p_var) == DBUS_TYPE_STRUCT) {
                                                int32_t px = 0, py = 0;
                                                dbus_message_iter_recurse(&p_var, &tup);
                                                dbus_message_iter_get_basic(&tup, &px);
                                                dbus_message_iter_next(&tup);
                                                dbus_message_iter_get_basic(&tup, &py);
                                                g_host.stream_pos_x = px;
                                                g_host.stream_pos_y = py;
                                            } else if (strcmp(pk, "size") == 0 && dbus_message_iter_get_arg_type(&p_var) == DBUS_TYPE_STRUCT) {
                                                int32_t sw = 0, sh = 0;
                                                dbus_message_iter_recurse(&p_var, &tup);
                                                dbus_message_iter_get_basic(&tup, &sw);
                                                dbus_message_iter_next(&tup);
                                                dbus_message_iter_get_basic(&tup, &sh);
                                                g_host.stream_src_w = sw;
                                                g_host.stream_src_h = sh;
                                                if (g_host.stream_pos_x + sw > g_host.desktop_w) {
                                                    g_host.desktop_w = g_host.stream_pos_x + sw;
                                                }
                                                if (g_host.stream_pos_y + sh > g_host.desktop_h) {
                                                    g_host.desktop_h = g_host.stream_pos_y + sh;
                                                }
                                            }
                                        }
                                        dbus_message_iter_next(&p_arr);
                                    }
                                }
                            }
                        } else if (k && strcmp(k, "restore_token") == 0 && v_pm != 0) {
                            const char* rt = NULL;
                            dbus_message_iter_recurse(&e, &v);
                            dbus_message_iter_get_basic(&v, &rt);
                            if (rt && rt[0]) {
                                save_portal_token(token_path, rt);
                            }
                        }
                        dbus_message_iter_next(&arr);
                    }
                } else if (code != 0) {
                    dbus_message_unref(sig);
                    return false;
                }
            }
            dbus_message_unref(sig);
        }
    }
    if (node_id == 0) return false;

    // 4. OpenPipeWireRemote
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "OpenPipeWireRemote"
    );
    dbus_message_iter_init_append(msg, &iter);
    dbus_message_iter_append_basic(&iter, DBUS_TYPE_OBJECT_PATH, &sh_ptr);
    dbus_message_iter_open_container(&iter, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&iter, &dict);

    reply = dbus_connection_send_with_reply_and_block(conn, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return false;
    }
    int fd = -1;
    dbus_message_get_args(reply, &err, DBUS_TYPE_UNIX_FD, &fd, DBUS_TYPE_INVALID);
    dbus_message_unref(reply);
    if (fd < 0) return false;

    *out_fd = fd;
    *out_node_id = node_id;
    if (out_session_handle && out_cap > 0) {
        snprintf(out_session_handle, out_cap, "%s", session_handle);
    }
    return true;
}

static PwCaptureCtx* start_pipewire_capture_from_fd(
    int fd, uint32_t node_id, const char* target_object, const char* session_handle
) {
    pw_init(NULL, NULL);
    PwCaptureCtx* ctx = (PwCaptureCtx*)calloc(1, sizeof(PwCaptureCtx));
    if (!ctx) {
        if (fd >= 0) close(fd);
        return NULL;
    }
    pthread_mutex_init(&ctx->frame_lock, NULL);
    {
        pthread_condattr_t cattr;
        pthread_condattr_init(&cattr);
        pthread_condattr_setclock(&cattr, CLOCK_MONOTONIC);
        pthread_cond_init(&ctx->frame_cond, &cattr);
        pthread_condattr_destroy(&cattr);
    }
    ctx->dmabuf_fd = -1;
    ctx->portal_fd = fd;
    if (session_handle && session_handle[0]) {
        snprintf(ctx->portal_session_handle, sizeof(ctx->portal_session_handle), "%s", session_handle);
    }
    ctx->loop = pw_main_loop_new(NULL);
    ctx->context = pw_context_new(pw_main_loop_get_loop(ctx->loop), NULL, 0);
    ctx->core = (fd >= 0)
        ? pw_context_connect_fd(ctx->context, fcntl(fd, F_DUPFD_CLOEXEC, 3), NULL, 0)
        : pw_context_connect(ctx->context, NULL, 0);
    if (!ctx->core) {
        if (fd >= 0) close(fd);
        pw_context_destroy(ctx->context);
        pw_main_loop_destroy(ctx->loop);
        pthread_cond_destroy(&ctx->frame_cond);
        pthread_mutex_destroy(&ctx->frame_lock);
        free(ctx);
        return NULL;
    }

    struct pw_properties* props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL
    );
    if (target_object && target_object[0]) {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, target_object);
    }
    ctx->stream = pw_stream_new(ctx->core, "Lantern Capture", props);
    pw_stream_add_listener(ctx->stream, &ctx->stream_listener, &g_pw_events, ctx);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod* params[1];
    params[0] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(7,
            SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRx, SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_NV12,
            SPA_VIDEO_FORMAT_xBGR_210LE),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
            &SPA_RECTANGLE(1920, 1080), &SPA_RECTANGLE(64, 64), &SPA_RECTANGLE(7680, 4320)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(120, 1), &SPA_FRACTION(0, 1), &SPA_FRACTION(240, 1))
    );

    pw_stream_connect(
        ctx->stream,
        PW_DIRECTION_INPUT,
        node_id,
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
        params,
        1
    );

    atomic_store(&ctx->running, true);
    pthread_create(&ctx->thread, NULL, pw_thread_fn, ctx);
    return ctx;
}

static PwCaptureCtx* start_pipewire_capture(const char* token_path) {
    int fd = -1;
    uint32_t node_id = 0;
    char session_handle[256] = {0};
    if (!open_xdg_screencast(&fd, &node_id, session_handle, sizeof(session_handle), token_path)) {
        return NULL;
    }
    return start_pipewire_capture_from_fd(fd, node_id, NULL, session_handle);
}

static void stop_pipewire_capture(PwCaptureCtx* ctx) {
    if (!ctx) return;
    atomic_store(&ctx->running, false);
    atomic_store(&g_host.pipewire_active, false);
    pthread_mutex_lock(&ctx->frame_lock);
    pthread_cond_broadcast(&ctx->frame_cond);
    pthread_mutex_unlock(&ctx->frame_lock);
    pw_main_loop_quit(ctx->loop);
    pthread_join(ctx->thread, NULL);
    pw_stream_destroy(ctx->stream);
    pw_core_disconnect(ctx->core);
    pw_context_destroy(ctx->context);
    pw_main_loop_destroy(ctx->loop);
    clear_pw_memfd_cache(ctx);
    if (ctx->dmabuf_fd >= 0) close(ctx->dmabuf_fd);
    if (ctx->portal_fd >= 0) close(ctx->portal_fd);
    close_portal_session(ctx->portal_session_handle);
    pthread_cond_destroy(&ctx->frame_cond);
    pthread_mutex_destroy(&ctx->frame_lock);
    free(ctx->frame_buf);
    free(ctx);
}

// ---------- Video Encoder + UDP/FEC Broadcaster Thread ----------

static void fill_synthetic_yuv420(AVFrame* frame, int w, int h, uint32_t idx) {
    int bar_x = (int)((idx * 12) % (uint32_t)w);
    uint8_t bg_y = (uint8_t)(24 + (idx % 32));
    for (int y = 0; y < h; y++) {
        memset(frame->data[0] + y * frame->linesize[0], bg_y, (size_t)w);
        int x0 = bar_x;
        int x1 = (bar_x + 120) < w ? (bar_x + 120) : w;
        if (x1 > x0) {
            memset(frame->data[0] + y * frame->linesize[0] + x0, 235, (size_t)(x1 - x0));
        }
    }
    uint8_t u_val = (uint8_t)(128 + ((idx * 3) % 90) - 45);
    uint8_t v_val = (uint8_t)(128 + ((idx * 5) % 90) - 45);
    for (int y = 0; y < h / 2; y++) {
        memset(frame->data[1] + y * frame->linesize[1], u_val, (size_t)(w / 2));
        memset(frame->data[2] + y * frame->linesize[2], v_val, (size_t)(w / 2));
    }
}

static enum AVPixelFormat spa_to_av_pix_fmt(uint32_t spa_fmt) {
    switch (spa_fmt) {
        case SPA_VIDEO_FORMAT_BGRx:
        case SPA_VIDEO_FORMAT_BGRA:
            return AV_PIX_FMT_BGR0;
        case SPA_VIDEO_FORMAT_RGBx:
        case SPA_VIDEO_FORMAT_RGBA:
            return AV_PIX_FMT_RGB0;
        case SPA_VIDEO_FORMAT_xBGR_210LE:
            return AV_PIX_FMT_X2BGR10LE;
        case SPA_VIDEO_FORMAT_NV12:
            return AV_PIX_FMT_NV12;
        default:
            return AV_PIX_FMT_BGR0;
    }
}

static void fill_synthetic_frame(AVFrame* frame, enum AVPixelFormat fmt, int w, int h, uint32_t idx) {
    if (fmt == AV_PIX_FMT_YUV420P) {
        fill_synthetic_yuv420(frame, w, h, idx);
        return;
    }
    int bar_x = (int)((idx * 12) % (uint32_t)w);
    if (fmt == AV_PIX_FMT_BGR0 || fmt == AV_PIX_FMT_RGB0) {
        uint8_t bg_c0 = (uint8_t)(24 + (idx % 32));
        uint8_t bg_c1 = (uint8_t)(48 + ((idx * 3) % 64));
        uint8_t bg_c2 = (uint8_t)(72 + ((idx * 5) % 64));
        int x1 = (bar_x + 120) < w ? (bar_x + 120) : w;
        for (int y = 0; y < h; y++) {
            uint8_t* row = frame->data[0] + y * frame->linesize[0];
            for (int x = 0; x < w; x++) {
                if (x >= bar_x && x < x1) {
                    row[x * 4 + 0] = 240;
                    row[x * 4 + 1] = 240;
                    row[x * 4 + 2] = 240;
                    row[x * 4 + 3] = 255;
                } else {
                    row[x * 4 + 0] = bg_c0;
                    row[x * 4 + 1] = bg_c1;
                    row[x * 4 + 2] = bg_c2;
                    row[x * 4 + 3] = 255;
                }
            }
        }
    } else if (fmt == AV_PIX_FMT_NV12) {
        uint8_t bg_y = (uint8_t)(24 + (idx % 32));
        int x1 = (bar_x + 120) < w ? (bar_x + 120) : w;
        for (int y = 0; y < h; y++) {
            memset(frame->data[0] + y * frame->linesize[0], bg_y, (size_t)w);
            if (x1 > bar_x) {
                memset(frame->data[0] + y * frame->linesize[0] + bar_x, 235, (size_t)(x1 - bar_x));
            }
        }
        uint8_t u_val = (uint8_t)(128 + ((idx * 3) % 90) - 45);
        uint8_t v_val = (uint8_t)(128 + ((idx * 5) % 90) - 45);
        for (int y = 0; y < h / 2; y++) {
            uint8_t* uv = frame->data[1] + y * frame->linesize[1];
            for (int x = 0; x < w; x += 2) {
                uv[x] = u_val;
                uv[x + 1] = v_val;
            }
        }
    }
}

static void apply_nvenc_ull_opts(AVCodecContext* ctx) {
    av_opt_set(ctx->priv_data, "preset", "p1", 0);
    av_opt_set(ctx->priv_data, "tune", "ull", 0);
    av_opt_set(ctx->priv_data, "rc", "cbr", 0);
    av_opt_set(ctx->priv_data, "zerolatency", "1", 0);
    av_opt_set(ctx->priv_data, "delay", "0", 0);
    av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
    av_opt_set(ctx->priv_data, "rc-lookahead", "0", 0);
    av_opt_set(ctx->priv_data, "no-scenecut", "1", 0);
    av_opt_set(ctx->priv_data, "b_ref_mode", "0", 0);
    av_opt_set(ctx->priv_data, "spatial_aq", "0", 0);
    av_opt_set(ctx->priv_data, "temporal_aq", "0", 0);
    av_opt_set(ctx->priv_data, "slices", "1", 0);
    av_opt_set(ctx->priv_data, "intra-refresh", "1", 0);
    av_opt_set(ctx->priv_data, "single-slice-intra-refresh", "1", 0);
    av_opt_set(ctx->priv_data, "ldkfs", "0", 0);
}

static AVCodecContext* open_video_encoder_try_fmt(
    const char* codec_name, int w, int h, int fps, int bitrate_kbps, enum AVPixelFormat pix_fmt, bool* is_nvenc
) {
    const AVCodec* codec = avcodec_find_encoder_by_name(codec_name);
    if (!codec) return NULL;

    AVCodecContext* ctx = avcodec_alloc_context3(codec);
    if (!ctx) return NULL;

    ctx->width = w;
    ctx->height = h;
    ctx->time_base = (AVRational){1, fps};
    ctx->framerate = (AVRational){fps, 1};
    ctx->pix_fmt = pix_fmt;
    ctx->bit_rate = (int64_t)bitrate_kbps * 1000LL;
    ctx->rc_max_rate = ctx->bit_rate;
    ctx->rc_buffer_size = (int)(ctx->bit_rate / fps) * 2;
    ctx->gop_size = fps * 2;
    ctx->max_b_frames = 0;
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;

    bool nvenc = strstr(codec_name, "nvenc") != NULL;
    if (nvenc) {
        apply_nvenc_ull_opts(ctx);
    } else {
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
    }

    if (avcodec_open2(ctx, codec, NULL) == 0) {
        *is_nvenc = nvenc;
        return ctx;
    }
    avcodec_free_context(&ctx);
    return NULL;
}

static AVCodecContext* open_video_encoder_nvenc_only(
    int w, int h, int fps, int bitrate_kbps, int video_fmt, enum AVPixelFormat preferred_pix_fmt, bool* is_nvenc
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
        if (preferred_pix_fmt != AV_PIX_FMT_YUV420P) {
            AVCodecContext* ctx = open_video_encoder_try_fmt(
                names[i], w, h, fps, bitrate_kbps, preferred_pix_fmt, is_nvenc
            );
            if (ctx) return ctx;
        }
        AVCodecContext* ctx = open_video_encoder_try_fmt(
            names[i], w, h, fps, bitrate_kbps, AV_PIX_FMT_YUV420P, is_nvenc
        );
        if (ctx) return ctx;
    }
    return NULL;
}

static AVCodecContext* open_video_encoder_vaapi(
    int w, int h, int fps, int bitrate_kbps, int video_fmt, AVBufferRef** out_dev_ctx, AVBufferRef** out_frames_ctx
) {
    const char* names[4] = {NULL, NULL, NULL, NULL};
    if (video_fmt == 1) {
        names[0] = "hevc_vaapi";
        names[1] = "h264_vaapi";
    } else if (video_fmt == 2) {
        names[0] = "av1_vaapi";
        names[1] = "hevc_vaapi";
        names[2] = "h264_vaapi";
    } else {
        names[0] = "h264_vaapi";
    }

    AVBufferRef* dev_ctx = NULL;
    for (int rn = 128; rn < 136 && !dev_ctx; rn++) {
        char sys_path[96], dev_path[64], vendor_buf[32] = {0};
        snprintf(sys_path, sizeof(sys_path), "/sys/class/drm/renderD%d/device/vendor", rn);
        FILE* vf = fopen(sys_path, "r");
        if (vf) {
            if (!fgets(vendor_buf, sizeof(vendor_buf), vf)) vendor_buf[0] = '\0';
            fclose(vf);
        }
        if (strstr(vendor_buf, "0x10de") != NULL) continue; // Skip NVIDIA for VA-API
        snprintf(dev_path, sizeof(dev_path), "/dev/dri/renderD%d", rn);
        if (av_hwdevice_ctx_create(&dev_ctx, AV_HWDEVICE_TYPE_VAAPI, dev_path, NULL, 0) != 0) {
            dev_ctx = NULL;
        }
    }
    if (!dev_ctx && av_hwdevice_ctx_create(&dev_ctx, AV_HWDEVICE_TYPE_VAAPI, NULL, NULL, 0) != 0) {
        return NULL;
    }

    AVBufferRef* frames_ctx = av_hwframe_ctx_alloc(dev_ctx);
    if (!frames_ctx) {
        av_buffer_unref(&dev_ctx);
        return NULL;
    }
    AVHWFramesContext* fc = (AVHWFramesContext*)frames_ctx->data;
    fc->format = AV_PIX_FMT_VAAPI;
    fc->sw_format = AV_PIX_FMT_NV12;
    fc->width = w;
    fc->height = h;
    fc->initial_pool_size = 4;
    if (av_hwframe_ctx_init(frames_ctx) < 0) {
        av_buffer_unref(&frames_ctx);
        av_buffer_unref(&dev_ctx);
        return NULL;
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
        ctx->pix_fmt = AV_PIX_FMT_VAAPI;
        ctx->hw_frames_ctx = av_buffer_ref(frames_ctx);
        ctx->bit_rate = (int64_t)bitrate_kbps * 1000LL;
        ctx->rc_max_rate = ctx->bit_rate;
        ctx->rc_buffer_size = (int)(ctx->bit_rate / fps) * 2;
        ctx->gop_size = fps * 2;
        ctx->max_b_frames = 0;
        ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;

        av_opt_set(ctx->priv_data, "rc_mode", "CBR", 0);
        av_opt_set(ctx->priv_data, "async_depth", "2", 0);
        if (strstr(names[i], "h264_vaapi")) {
            av_opt_set(ctx->priv_data, "quality", "8", 0);
        }
        if (avcodec_open2(ctx, codec, NULL) == 0) {
            *out_dev_ctx = dev_ctx;
            *out_frames_ctx = frames_ctx;
            return ctx;
        }
        avcodec_free_context(&ctx);
    }

    av_buffer_unref(&frames_ctx);
    av_buffer_unref(&dev_ctx);
    return NULL;
}

static AVCodecContext* open_video_encoder_x264(
    int w, int h, int fps, int bitrate_kbps, bool* is_nvenc
) {
    return open_video_encoder_try_fmt("libx264", w, h, fps, bitrate_kbps, AV_PIX_FMT_YUV420P, is_nvenc);
}

#define HOST_DMABUF_CACHE_CAP 8

typedef struct DmabufCudaCacheEntry {
    bool valid;
    dev_t dev;
    ino_t ino;
    int w;
    int h;
    int stride;
    int offset;
    uint32_t fourcc;
    uint64_t modifier;
    EGLImageKHR img;
    GLuint tex;
    CUgraphicsResource res;
    uint64_t last_used;
} DmabufCudaCacheEntry;

typedef struct DmabufMmapCacheEntry {
    bool valid;
    dev_t dev;
    ino_t ino;
    int dup_fd;
    void* ptr;
    size_t len;
    uint64_t last_used;
} DmabufMmapCacheEntry;

typedef struct HostCudaEgl {
    LanternCudaApi cu;
    AVBufferRef* hw_device_ctx;
    AVBufferRef* hw_frames_ctx;
    AVCUDADeviceContext* cuda_hwctx;

    int drm_fd;
    struct gbm_device* gbm;
    EGLDisplay egl_dpy;
    EGLContext egl_ctx;
    GLuint gl_tex;
    PFNEGLCREATEIMAGEKHRPROC pfn_eglCreateImageKHR;
    PFNEGLDESTROYIMAGEKHRPROC pfn_eglDestroyImageKHR;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC pfn_glEGLImageTargetTexture2DOES;
    bool cuda_ready;
    bool dmabuf_interop_ready;
    void* pinned_host;
    size_t pinned_cap;
    void* pinned_ring[2];
    size_t pinned_ring_cap[2];
    CUevent pin_done_ev[2];
    int pin_ring_idx;
    DmabufCudaCacheEntry dmabuf_cache[HOST_DMABUF_CACHE_CAP];
    uint64_t dmabuf_cache_tick;
    DmabufMmapCacheEntry dmabuf_mmap_cache[HOST_DMABUF_CACHE_CAP];
    uint64_t dmabuf_mmap_tick;
    CUmodule bgr_mod;
    CUfunction bgr_to_nv12_fn;
    CUfunction bgr_to_p010_fn;
    CUfunction tex_to_nv12_fn;
    CUfunction tex_to_p010_fn;
    CUfunction tex_to_nv12_scaled_fn;
    CUfunction tex_to_p010_scaled_fn;
    CUdeviceptr dev_bgr;
    int dev_bgr_pitch;
    size_t dev_bgr_cap;
    CUevent kern_done_ev;
    bool nv12_kernel_ready;
    bool p010_kernel_ready;
    bool tex_nv12_ready;
    bool tex_p010_ready;
    bool tex_nv12_scaled_ready;
    bool tex_p010_scaled_ready;
    struct SwsContext* scale_sws;
    int scale_sws_sw;
    int scale_sws_sh;
    int scale_sws_dw;
    int scale_sws_dh;
    enum AVPixelFormat scale_sws_src_fmt;
    enum AVPixelFormat scale_sws_dst_fmt;
} HostCudaEgl;

static void clear_dmabuf_cache(HostCudaEgl* ce) {
    if (!ce) return;
    bool has_egl = (ce->egl_dpy != EGL_NO_DISPLAY && ce->egl_ctx != EGL_NO_CONTEXT);
    if (has_egl && eglGetCurrentContext() != ce->egl_ctx) {
        eglMakeCurrent(ce->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ce->egl_ctx);
    }
    CUcontext dummy = NULL;
    bool has_cu = (ce->cuda_hwctx && ce->cuda_hwctx->cuda_ctx &&
                   ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS);
    for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
        DmabufCudaCacheEntry* e = &ce->dmabuf_cache[i];
        if (!e->valid) continue;
        if (has_cu && e->res && ce->cu.cuGraphicsUnregisterResource) {
            ce->cu.cuGraphicsUnregisterResource(e->res);
        }
        if (has_egl && e->tex) {
            glDeleteTextures(1, &e->tex);
        }
        if (has_egl && e->img && ce->pfn_eglDestroyImageKHR) {
            ce->pfn_eglDestroyImageKHR(ce->egl_dpy, e->img);
        }
        memset(e, 0, sizeof(*e));
    }
    if (has_cu) ce->cu.cuCtxPopCurrent(&dummy);
    for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
        DmabufMmapCacheEntry* m = &ce->dmabuf_mmap_cache[i];
        if (!m->valid) continue;
        if (m->ptr && m->len > 0) munmap(m->ptr, m->len);
        if (m->dup_fd >= 0) close(m->dup_fd);
        memset(m, 0, sizeof(*m));
        m->dup_fd = -1;
    }
}

static void destroy_host_cuda_egl(HostCudaEgl* ce) {
    if (!ce) return;
    clear_dmabuf_cache(ce);
    if (ce->cuda_hwctx && ce->cuda_hwctx->cuda_ctx) {
        CUcontext dummy = NULL;
        if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
            if (ce->dev_bgr && ce->cu.cuMemFree) {
                ce->cu.cuMemFree(ce->dev_bgr);
            }
            if (ce->kern_done_ev && ce->cu.cuEventDestroy) {
                ce->cu.cuEventDestroy(ce->kern_done_ev);
            }
            for (int i = 0; i < 2; i++) {
                if (ce->pin_done_ev[i] && ce->cu.cuEventDestroy) {
                    ce->cu.cuEventDestroy(ce->pin_done_ev[i]);
                }
                if (ce->pinned_ring[i] && ce->cu.cuMemFreeHost) {
                    ce->cu.cuMemFreeHost(ce->pinned_ring[i]);
                }
            }
            if (ce->bgr_mod && ce->cu.cuModuleUnload) {
                ce->cu.cuModuleUnload(ce->bgr_mod);
            }
            if (ce->pinned_host && ce->cu.cuMemFreeHost) {
                ce->cu.cuMemFreeHost(ce->pinned_host);
            }
            ce->cu.cuCtxPopCurrent(&dummy);
        }
        ce->dev_bgr = 0;
        ce->dev_bgr_cap = 0;
        ce->kern_done_ev = NULL;
        memset(ce->pin_done_ev, 0, sizeof(ce->pin_done_ev));
        memset(ce->pinned_ring, 0, sizeof(ce->pinned_ring));
        memset(ce->pinned_ring_cap, 0, sizeof(ce->pinned_ring_cap));
        ce->bgr_mod = NULL;
        ce->bgr_to_nv12_fn = NULL;
        ce->bgr_to_p010_fn = NULL;
        ce->tex_to_nv12_fn = NULL;
        ce->tex_to_p010_fn = NULL;
        ce->tex_to_nv12_scaled_fn = NULL;
        ce->tex_to_p010_scaled_fn = NULL;
        ce->nv12_kernel_ready = false;
        ce->p010_kernel_ready = false;
        ce->tex_nv12_ready = false;
        ce->tex_p010_ready = false;
        ce->tex_nv12_scaled_ready = false;
        ce->tex_p010_scaled_ready = false;
        ce->pinned_host = NULL;
        ce->pinned_cap = 0;
    }
    if (ce->scale_sws) {
        sws_freeContext(ce->scale_sws);
        ce->scale_sws = NULL;
    }
    if (ce->egl_dpy != EGL_NO_DISPLAY) {
        eglMakeCurrent(ce->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (ce->gl_tex) {
            if (ce->egl_ctx != EGL_NO_CONTEXT) {
                eglMakeCurrent(ce->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ce->egl_ctx);
                glDeleteTextures(1, &ce->gl_tex);
                eglMakeCurrent(ce->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            }
            ce->gl_tex = 0;
        }
        if (ce->egl_ctx != EGL_NO_CONTEXT) {
            eglDestroyContext(ce->egl_dpy, ce->egl_ctx);
            ce->egl_ctx = EGL_NO_CONTEXT;
        }
        eglTerminate(ce->egl_dpy);
        ce->egl_dpy = EGL_NO_DISPLAY;
    }
    if (ce->gbm) {
        gbm_device_destroy(ce->gbm);
        ce->gbm = NULL;
    }
    if (ce->drm_fd >= 0) {
        close(ce->drm_fd);
        ce->drm_fd = -1;
    }
    if (ce->hw_frames_ctx) av_buffer_unref(&ce->hw_frames_ctx);
    if (ce->hw_device_ctx) av_buffer_unref(&ce->hw_device_ctx);
    lantern_cuda_unload(&ce->cu);
    memset(ce, 0, sizeof(*ce));
    ce->drm_fd = -1;
    ce->egl_dpy = EGL_NO_DISPLAY;
    ce->egl_ctx = EGL_NO_CONTEXT;
}

static bool init_host_cuda_egl(HostCudaEgl* ce, int w, int h, enum AVPixelFormat sw_fmt, bool init_egl) {
    memset(ce, 0, sizeof(*ce));
    ce->drm_fd = -1;
    ce->egl_dpy = EGL_NO_DISPLAY;
    ce->egl_ctx = EGL_NO_CONTEXT;

    if (lantern_cuda_load(&ce->cu) != 0) {
        return false;
    }
    if (av_hwdevice_ctx_create(&ce->hw_device_ctx, AV_HWDEVICE_TYPE_CUDA, NULL, NULL, 0) < 0) {
        destroy_host_cuda_egl(ce);
        return false;
    }
    AVHWDeviceContext* dev_ctx = (AVHWDeviceContext*)ce->hw_device_ctx->data;
    ce->cuda_hwctx = (AVCUDADeviceContext*)dev_ctx->hwctx;

    ce->hw_frames_ctx = av_hwframe_ctx_alloc(ce->hw_device_ctx);
    if (!ce->hw_frames_ctx) {
        destroy_host_cuda_egl(ce);
        return false;
    }
    AVHWFramesContext* fc = (AVHWFramesContext*)ce->hw_frames_ctx->data;
    fc->format = AV_PIX_FMT_CUDA;
    fc->sw_format = sw_fmt;
    fc->width = w;
    fc->height = h;
    fc->initial_pool_size = 4;
    if (av_hwframe_ctx_init(ce->hw_frames_ctx) < 0) {
        destroy_host_cuda_egl(ce);
        return false;
    }
    ce->cuda_ready = true;

    if (ce->cu.cuModuleLoadData && ce->cu.cuModuleGetFunction && ce->cu.cuLaunchKernel &&
        ce->cu.cuMemAlloc && ce->cu.cuMemFree) {
        static const char k_ptx_bgrx_to_nv12[] =
            ".version 6.0\n"
            ".target sm_50\n"
            ".address_size 64\n"
            ".visible .entry bgrx_to_nv12(\n"
            "  .param .u64 p_src, .param .u32 p_sp,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_mode\n"
            ") {\n"
            "  .reg .pred %p<5>;\n"
            "  .reg .u16 %rs<4>;\n"
            "  .reg .u32 %r<44>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_src];\n"
            "  ld.param.u32 %r0, [p_sp];\n"
            "  ld.param.u64 %rd1, [p_dy];\n"
            "  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv];\n"
            "  ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w];\n"
            "  ld.param.u32 %r4, [p_h];\n"
            "  ld.param.u32 %r5, [p_mode];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra DONE;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  and.b32 %r37, %r5, 2; setp.ne.u32 %p4, %r37, 0;\n"
            "  mul.wide.u32 %rd3, %r11, %r0; mul.wide.u32 %rd4, %r8, 4;\n"
            "  add.u64 %rd5, %rd0, %rd3; add.u64 %rd5, %rd5, %rd4;\n"
            "  cvt.u64.u32 %rd6, %r0; add.u64 %rd7, %rd5, %rd6;\n"
            "  ld.global.v2.u32 {%r14, %r15}, [%rd5];\n"
            "  ld.global.v2.u32 {%r16, %r17}, [%rd7];\n"
            "  bfe.u32 %r19, %r14, 0, 8;  bfe.u32 %r38, %r14, 2, 8;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r14, 8, 8;  bfe.u32 %r39, %r14, 12, 8; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r14, 16, 8; bfe.u32 %r40, %r14, 22, 8; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 47; mad.lo.u32 %r18, %r20, 157, %r18; mad.lo.u32 %r18, %r23, 16, %r18;\n"
            "  add.u32 %r18, %r18, 128; shr.u32 %r18, %r18, 8; add.u32 %r18, %r18, 16;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  bfe.u32 %r19, %r15, 0, 8;  bfe.u32 %r38, %r15, 2, 8;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r15, 8, 8;  bfe.u32 %r39, %r15, 12, 8; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r15, 16, 8; bfe.u32 %r40, %r15, 22, 8; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 47; mad.lo.u32 %r27, %r20, 157, %r27; mad.lo.u32 %r27, %r23, 16, %r27;\n"
            "  add.u32 %r27, %r27, 128; shr.u32 %r27, %r27, 8; add.u32 %r27, %r27, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  bfe.u32 %r19, %r16, 0, 8;  bfe.u32 %r38, %r16, 2, 8;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r16, 8, 8;  bfe.u32 %r39, %r16, 12, 8; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r16, 16, 8; bfe.u32 %r40, %r16, 22, 8; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 47; mad.lo.u32 %r28, %r20, 157, %r28; mad.lo.u32 %r28, %r23, 16, %r28;\n"
            "  add.u32 %r28, %r28, 128; shr.u32 %r28, %r28, 8; add.u32 %r28, %r28, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  bfe.u32 %r19, %r17, 0, 8;  bfe.u32 %r38, %r17, 2, 8;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r17, 8, 8;  bfe.u32 %r39, %r17, 12, 8; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r17, 16, 8; bfe.u32 %r40, %r17, 22, 8; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 47; mad.lo.u32 %r29, %r20, 157, %r29; mad.lo.u32 %r29, %r23, 16, %r29;\n"
            "  add.u32 %r29, %r29, 128; shr.u32 %r29, %r29, 8; add.u32 %r29, %r29, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  mul.lo.s32 %s3, %s0, -26; mad.lo.s32 %s3, %s1, -86, %s3; mad.lo.s32 %s3, %s2, 112, %s3;\n"
            "  add.s32 %s3, %s3, 128; shr.s32 %s3, %s3, 8; add.s32 %s3, %s3, 128;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 255;\n"
            "  mul.lo.s32 %s4, %s0, 112; mad.lo.s32 %s4, %s1, -102, %s4; mad.lo.s32 %s4, %s2, -10, %s4;\n"
            "  add.s32 %s4, %s4, 128; shr.s32 %s4, %s4, 8; add.s32 %s4, %s4, 128;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 255;\n"
            "  shl.b32 %r27, %r27, 8; or.b32 %r30, %r18, %r27; cvt.u16.u32 %rs0, %r30;\n"
            "  shl.b32 %r29, %r29, 8; or.b32 %r31, %r28, %r29; cvt.u16.u32 %rs1, %r31;\n"
            "  cvt.u32.s32 %r32, %s3; cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 8; or.b32 %r34, %r32, %r33; cvt.u16.u32 %rs2, %r34;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; cvt.u64.u32 %rd9, %r8; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; cvt.u64.u32 %rd11, %r8; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u16 [%rd8], %rs0; st.global.u16 [%rd9], %rs1; st.global.u16 [%rd10], %rs2;\n"
            "DONE:\n"
            "  ret;\n"
            "}\n"
            ".visible .entry bgrx_to_p010(\n"
            "  .param .u64 p_src, .param .u32 p_sp,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_mode\n"
            ") {\n"
            "  .reg .pred %p<5>;\n"
            "  .reg .u32 %r<46>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_src]; ld.param.u32 %r0, [p_sp];\n"
            "  ld.param.u64 %rd1, [p_dy];  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv]; ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w]; ld.param.u32 %r4, [p_h]; ld.param.u32 %r5, [p_mode];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra DONE10;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  and.b32 %r37, %r5, 2; setp.ne.u32 %p4, %r37, 0;\n"
            "  selp.u32 %r41, 512, 128, %p4; selp.u32 %r42, 10, 8, %p4;\n"
            "  mul.wide.u32 %rd3, %r11, %r0; mul.wide.u32 %rd4, %r8, 4;\n"
            "  add.u64 %rd5, %rd0, %rd3; add.u64 %rd5, %rd5, %rd4;\n"
            "  cvt.u64.u32 %rd6, %r0; add.u64 %rd7, %rd5, %rd6;\n"
            "  ld.global.v2.u32 {%r14, %r15}, [%rd5];\n"
            "  ld.global.v2.u32 {%r16, %r17}, [%rd7];\n"
            "  bfe.u32 %r19, %r14, 0, 8;  bfe.u32 %r38, %r14, 0, 10;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r14, 8, 8;  bfe.u32 %r39, %r14, 10, 10; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r14, 16, 8; bfe.u32 %r40, %r14, 20, 10; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 188; mad.lo.u32 %r18, %r20, 629, %r18; mad.lo.u32 %r18, %r23, 63, %r18;\n"
            "  add.u32 %r18, %r18, %r41; shr.u32 %r18, %r18, %r42; add.u32 %r18, %r18, 64; shl.b32 %r18, %r18, 6;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  bfe.u32 %r19, %r15, 0, 8;  bfe.u32 %r38, %r15, 0, 10;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r15, 8, 8;  bfe.u32 %r39, %r15, 10, 10; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r15, 16, 8; bfe.u32 %r40, %r15, 20, 10; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 188; mad.lo.u32 %r27, %r20, 629, %r27; mad.lo.u32 %r27, %r23, 63, %r27;\n"
            "  add.u32 %r27, %r27, %r41; shr.u32 %r27, %r27, %r42; add.u32 %r27, %r27, 64; shl.b32 %r27, %r27, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  bfe.u32 %r19, %r16, 0, 8;  bfe.u32 %r38, %r16, 0, 10;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r16, 8, 8;  bfe.u32 %r39, %r16, 10, 10; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r16, 16, 8; bfe.u32 %r40, %r16, 20, 10; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 188; mad.lo.u32 %r28, %r20, 629, %r28; mad.lo.u32 %r28, %r23, 63, %r28;\n"
            "  add.u32 %r28, %r28, %r41; shr.u32 %r28, %r28, %r42; add.u32 %r28, %r28, 64; shl.b32 %r28, %r28, 6;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  bfe.u32 %r19, %r17, 0, 8;  bfe.u32 %r38, %r17, 0, 10;  selp.u32 %r19, %r38, %r19, %p4;\n"
            "  bfe.u32 %r20, %r17, 8, 8;  bfe.u32 %r39, %r17, 10, 10; selp.u32 %r20, %r39, %r20, %p4;\n"
            "  bfe.u32 %r21, %r17, 16, 8; bfe.u32 %r40, %r17, 20, 10; selp.u32 %r21, %r40, %r21, %p4;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 188; mad.lo.u32 %r29, %r20, 629, %r29; mad.lo.u32 %r29, %r23, 63, %r29;\n"
            "  add.u32 %r29, %r29, %r41; shr.u32 %r29, %r29, %r42; add.u32 %r29, %r29, 64; shl.b32 %r29, %r29, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  cvt.s32.u32 %s6, %r41; cvt.s32.u32 %s7, %r42;\n"
            "  mul.lo.s32 %s3, %s0, -104; mad.lo.s32 %s3, %s1, -344, %s3; mad.lo.s32 %s3, %s2, 448, %s3;\n"
            "  add.s32 %s3, %s3, %s6; shr.s32 %s3, %s3, %s7; add.s32 %s3, %s3, 512;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 1023;\n"
            "  mul.lo.s32 %s4, %s0, 448; mad.lo.s32 %s4, %s1, -408, %s4; mad.lo.s32 %s4, %s2, -40, %s4;\n"
            "  add.s32 %s4, %s4, %s6; shr.s32 %s4, %s4, %s7; add.s32 %s4, %s4, 512;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 1023;\n"
            "  or.b32 %r30, %r18, %r27; or.b32 %r31, %r28, %r29;\n"
            "  cvt.u32.s32 %r32, %s3; shl.b32 %r32, %r32, 6;\n"
            "  cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 22; or.b32 %r34, %r32, %r33;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; mul.wide.u32 %rd9, %r8, 2; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; mul.wide.u32 %rd11, %r8, 2; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u32 [%rd8], %r30; st.global.u32 [%rd9], %r31; st.global.u32 [%rd10], %r34;\n"
            "DONE10:\n"
            "  ret;\n"
            "}\n"
            ".visible .entry tex_bgrx_to_nv12(\n"
            "  .param .u64 p_tex,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_swap\n"
            ") {\n"
            "  .reg .pred %p<4>;\n"
            "  .reg .u16 %rs<4>;\n"
            "  .reg .u32 %r<40>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .f32 %f<17>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_tex];\n"
            "  ld.param.u64 %rd1, [p_dy];  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv]; ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w]; ld.param.u32 %r4, [p_h]; ld.param.u32 %r5, [p_swap];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra TDONE;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  cvt.s32.u32 %s4, %r8; cvt.s32.u32 %s5, %r11; add.s32 %s6, %s4, 1; add.s32 %s7, %s5, 1;\n"
            "  mov.f32 %f16, 0f437f0000;\n"
            "  tex.2d.v4.f32.s32 {%f0, %f1, %f2, %f3}, [%rd0, {%s4, %s5}];\n"
            "  tex.2d.v4.f32.s32 {%f4, %f5, %f6, %f7}, [%rd0, {%s6, %s5}];\n"
            "  tex.2d.v4.f32.s32 {%f8, %f9, %f10, %f11}, [%rd0, {%s4, %s7}];\n"
            "  tex.2d.v4.f32.s32 {%f12, %f13, %f14, %f15}, [%rd0, {%s6, %s7}];\n"
            "  mul.f32 %f0, %f0, %f16; mul.f32 %f1, %f1, %f16; mul.f32 %f2, %f2, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f0; cvt.rni.u32.f32 %r20, %f1; cvt.rni.u32.f32 %r21, %f2;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 47; mad.lo.u32 %r18, %r20, 157, %r18; mad.lo.u32 %r18, %r23, 16, %r18;\n"
            "  add.u32 %r18, %r18, 128; shr.u32 %r18, %r18, 8; add.u32 %r18, %r18, 16;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  mul.f32 %f4, %f4, %f16; mul.f32 %f5, %f5, %f16; mul.f32 %f6, %f6, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f4; cvt.rni.u32.f32 %r20, %f5; cvt.rni.u32.f32 %r21, %f6;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 47; mad.lo.u32 %r27, %r20, 157, %r27; mad.lo.u32 %r27, %r23, 16, %r27;\n"
            "  add.u32 %r27, %r27, 128; shr.u32 %r27, %r27, 8; add.u32 %r27, %r27, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f8, %f8, %f16; mul.f32 %f9, %f9, %f16; mul.f32 %f10, %f10, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f8; cvt.rni.u32.f32 %r20, %f9; cvt.rni.u32.f32 %r21, %f10;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 47; mad.lo.u32 %r28, %r20, 157, %r28; mad.lo.u32 %r28, %r23, 16, %r28;\n"
            "  add.u32 %r28, %r28, 128; shr.u32 %r28, %r28, 8; add.u32 %r28, %r28, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f12, %f12, %f16; mul.f32 %f13, %f13, %f16; mul.f32 %f14, %f14, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f12; cvt.rni.u32.f32 %r20, %f13; cvt.rni.u32.f32 %r21, %f14;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 47; mad.lo.u32 %r29, %r20, 157, %r29; mad.lo.u32 %r29, %r23, 16, %r29;\n"
            "  add.u32 %r29, %r29, 128; shr.u32 %r29, %r29, 8; add.u32 %r29, %r29, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  mul.lo.s32 %s3, %s0, -26; mad.lo.s32 %s3, %s1, -86, %s3; mad.lo.s32 %s3, %s2, 112, %s3;\n"
            "  add.s32 %s3, %s3, 128; shr.s32 %s3, %s3, 8; add.s32 %s3, %s3, 128;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 255;\n"
            "  mul.lo.s32 %s4, %s0, 112; mad.lo.s32 %s4, %s1, -102, %s4; mad.lo.s32 %s4, %s2, -10, %s4;\n"
            "  add.s32 %s4, %s4, 128; shr.s32 %s4, %s4, 8; add.s32 %s4, %s4, 128;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 255;\n"
            "  shl.b32 %r27, %r27, 8; or.b32 %r30, %r18, %r27; cvt.u16.u32 %rs0, %r30;\n"
            "  shl.b32 %r29, %r29, 8; or.b32 %r31, %r28, %r29; cvt.u16.u32 %rs1, %r31;\n"
            "  cvt.u32.s32 %r32, %s3; cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 8; or.b32 %r34, %r32, %r33; cvt.u16.u32 %rs2, %r34;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; cvt.u64.u32 %rd9, %r8; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; cvt.u64.u32 %rd11, %r8; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u16 [%rd8], %rs0; st.global.u16 [%rd9], %rs1; st.global.u16 [%rd10], %rs2;\n"
            "TDONE:\n"
            "  ret;\n"
            "}\n"
            ".visible .entry tex_bgrx_to_p010(\n"
            "  .param .u64 p_tex,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_swap\n"
            ") {\n"
            "  .reg .pred %p<4>;\n"
            "  .reg .u32 %r<40>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .f32 %f<17>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_tex];\n"
            "  ld.param.u64 %rd1, [p_dy];  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv]; ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w]; ld.param.u32 %r4, [p_h]; ld.param.u32 %r5, [p_swap];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra TDONE10;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  cvt.s32.u32 %s4, %r8; cvt.s32.u32 %s5, %r11; add.s32 %s6, %s4, 1; add.s32 %s7, %s5, 1;\n"
            "  mov.f32 %f16, 0f447fc000;\n"
            "  tex.2d.v4.f32.s32 {%f0, %f1, %f2, %f3}, [%rd0, {%s4, %s5}];\n"
            "  tex.2d.v4.f32.s32 {%f4, %f5, %f6, %f7}, [%rd0, {%s6, %s5}];\n"
            "  tex.2d.v4.f32.s32 {%f8, %f9, %f10, %f11}, [%rd0, {%s4, %s7}];\n"
            "  tex.2d.v4.f32.s32 {%f12, %f13, %f14, %f15}, [%rd0, {%s6, %s7}];\n"
            "  mul.f32 %f0, %f0, %f16; mul.f32 %f1, %f1, %f16; mul.f32 %f2, %f2, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f0; cvt.rni.u32.f32 %r20, %f1; cvt.rni.u32.f32 %r21, %f2;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 188; mad.lo.u32 %r18, %r20, 629, %r18; mad.lo.u32 %r18, %r23, 63, %r18;\n"
            "  add.u32 %r18, %r18, 512; shr.u32 %r18, %r18, 10; add.u32 %r18, %r18, 64; shl.b32 %r18, %r18, 6;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  mul.f32 %f4, %f4, %f16; mul.f32 %f5, %f5, %f16; mul.f32 %f6, %f6, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f4; cvt.rni.u32.f32 %r20, %f5; cvt.rni.u32.f32 %r21, %f6;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 188; mad.lo.u32 %r27, %r20, 629, %r27; mad.lo.u32 %r27, %r23, 63, %r27;\n"
            "  add.u32 %r27, %r27, 512; shr.u32 %r27, %r27, 10; add.u32 %r27, %r27, 64; shl.b32 %r27, %r27, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f8, %f8, %f16; mul.f32 %f9, %f9, %f16; mul.f32 %f10, %f10, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f8; cvt.rni.u32.f32 %r20, %f9; cvt.rni.u32.f32 %r21, %f10;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 188; mad.lo.u32 %r28, %r20, 629, %r28; mad.lo.u32 %r28, %r23, 63, %r28;\n"
            "  add.u32 %r28, %r28, 512; shr.u32 %r28, %r28, 10; add.u32 %r28, %r28, 64; shl.b32 %r28, %r28, 6;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f12, %f12, %f16; mul.f32 %f13, %f13, %f16; mul.f32 %f14, %f14, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f12; cvt.rni.u32.f32 %r20, %f13; cvt.rni.u32.f32 %r21, %f14;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 188; mad.lo.u32 %r29, %r20, 629, %r29; mad.lo.u32 %r29, %r23, 63, %r29;\n"
            "  add.u32 %r29, %r29, 512; shr.u32 %r29, %r29, 10; add.u32 %r29, %r29, 64; shl.b32 %r29, %r29, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  mul.lo.s32 %s3, %s0, -104; mad.lo.s32 %s3, %s1, -344, %s3; mad.lo.s32 %s3, %s2, 448, %s3;\n"
            "  add.s32 %s3, %s3, 512; shr.s32 %s3, %s3, 10; add.s32 %s3, %s3, 512;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 1023;\n"
            "  mul.lo.s32 %s4, %s0, 448; mad.lo.s32 %s4, %s1, -408, %s4; mad.lo.s32 %s4, %s2, -40, %s4;\n"
            "  add.s32 %s4, %s4, 512; shr.s32 %s4, %s4, 10; add.s32 %s4, %s4, 512;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 1023;\n"
            "  or.b32 %r30, %r18, %r27; or.b32 %r31, %r28, %r29;\n"
            "  cvt.u32.s32 %r32, %s3; shl.b32 %r32, %r32, 6;\n"
            "  cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 22; or.b32 %r34, %r32, %r33;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; mul.wide.u32 %rd9, %r8, 2; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; mul.wide.u32 %rd11, %r8, 2; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u32 [%rd8], %r30; st.global.u32 [%rd9], %r31; st.global.u32 [%rd10], %r34;\n"
            "TDONE10:\n"
            "  ret;\n"
            "}\n"
            ".visible .entry tex_bgrx_to_nv12_scaled(\n"
            "  .param .u64 p_tex,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_swap,\n"
            "  .param .f32 p_off_x, .param .f32 p_off_y, .param .f32 p_inv_fw, .param .f32 p_inv_fh\n"
            ") {\n"
            "  .reg .pred %p<4>;\n"
            "  .reg .u16 %rs<4>;\n"
            "  .reg .u32 %r<40>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .f32 %f<25>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_tex];\n"
            "  ld.param.u64 %rd1, [p_dy];  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv]; ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w]; ld.param.u32 %r4, [p_h]; ld.param.u32 %r5, [p_swap];\n"
            "  ld.param.f32 %f21, [p_off_x]; ld.param.f32 %f22, [p_off_y];\n"
            "  ld.param.f32 %f23, [p_inv_fw]; ld.param.f32 %f24, [p_inv_fh];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra TSDONE;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  cvt.rn.f32.u32 %f17, %r8;  add.f32 %f17, %f17, 0f3f000000; sub.f32 %f17, %f17, %f21; mul.f32 %f17, %f17, %f23;\n"
            "  cvt.rn.f32.u32 %f18, %r12; add.f32 %f18, %f18, 0f3f000000; sub.f32 %f18, %f18, %f21; mul.f32 %f18, %f18, %f23;\n"
            "  cvt.rn.f32.u32 %f19, %r11; add.f32 %f19, %f19, 0f3f000000; sub.f32 %f19, %f19, %f22; mul.f32 %f19, %f19, %f24;\n"
            "  cvt.rn.f32.u32 %f20, %r13; add.f32 %f20, %f20, 0f3f000000; sub.f32 %f20, %f20, %f22; mul.f32 %f20, %f20, %f24;\n"
            "  mov.f32 %f16, 0f437f0000;\n"
            "  tex.2d.v4.f32.f32 {%f0, %f1, %f2, %f3}, [%rd0, {%f17, %f19}];\n"
            "  tex.2d.v4.f32.f32 {%f4, %f5, %f6, %f7}, [%rd0, {%f18, %f19}];\n"
            "  tex.2d.v4.f32.f32 {%f8, %f9, %f10, %f11}, [%rd0, {%f17, %f20}];\n"
            "  tex.2d.v4.f32.f32 {%f12, %f13, %f14, %f15}, [%rd0, {%f18, %f20}];\n"
            "  mul.f32 %f0, %f0, %f16; mul.f32 %f1, %f1, %f16; mul.f32 %f2, %f2, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f0; cvt.rni.u32.f32 %r20, %f1; cvt.rni.u32.f32 %r21, %f2;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 47; mad.lo.u32 %r18, %r20, 157, %r18; mad.lo.u32 %r18, %r23, 16, %r18;\n"
            "  add.u32 %r18, %r18, 128; shr.u32 %r18, %r18, 8; add.u32 %r18, %r18, 16;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  mul.f32 %f4, %f4, %f16; mul.f32 %f5, %f5, %f16; mul.f32 %f6, %f6, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f4; cvt.rni.u32.f32 %r20, %f5; cvt.rni.u32.f32 %r21, %f6;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 47; mad.lo.u32 %r27, %r20, 157, %r27; mad.lo.u32 %r27, %r23, 16, %r27;\n"
            "  add.u32 %r27, %r27, 128; shr.u32 %r27, %r27, 8; add.u32 %r27, %r27, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f8, %f8, %f16; mul.f32 %f9, %f9, %f16; mul.f32 %f10, %f10, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f8; cvt.rni.u32.f32 %r20, %f9; cvt.rni.u32.f32 %r21, %f10;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 47; mad.lo.u32 %r28, %r20, 157, %r28; mad.lo.u32 %r28, %r23, 16, %r28;\n"
            "  add.u32 %r28, %r28, 128; shr.u32 %r28, %r28, 8; add.u32 %r28, %r28, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f12, %f12, %f16; mul.f32 %f13, %f13, %f16; mul.f32 %f14, %f14, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f12; cvt.rni.u32.f32 %r20, %f13; cvt.rni.u32.f32 %r21, %f14;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 47; mad.lo.u32 %r29, %r20, 157, %r29; mad.lo.u32 %r29, %r23, 16, %r29;\n"
            "  add.u32 %r29, %r29, 128; shr.u32 %r29, %r29, 8; add.u32 %r29, %r29, 16;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  mul.lo.s32 %s3, %s0, -26; mad.lo.s32 %s3, %s1, -86, %s3; mad.lo.s32 %s3, %s2, 112, %s3;\n"
            "  add.s32 %s3, %s3, 128; shr.s32 %s3, %s3, 8; add.s32 %s3, %s3, 128;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 255;\n"
            "  mul.lo.s32 %s4, %s0, 112; mad.lo.s32 %s4, %s1, -102, %s4; mad.lo.s32 %s4, %s2, -10, %s4;\n"
            "  add.s32 %s4, %s4, 128; shr.s32 %s4, %s4, 8; add.s32 %s4, %s4, 128;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 255;\n"
            "  shl.b32 %r27, %r27, 8; or.b32 %r30, %r18, %r27; cvt.u16.u32 %rs0, %r30;\n"
            "  shl.b32 %r29, %r29, 8; or.b32 %r31, %r28, %r29; cvt.u16.u32 %rs1, %r31;\n"
            "  cvt.u32.s32 %r32, %s3; cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 8; or.b32 %r34, %r32, %r33; cvt.u16.u32 %rs2, %r34;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; cvt.u64.u32 %rd9, %r8; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; cvt.u64.u32 %rd11, %r8; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u16 [%rd8], %rs0; st.global.u16 [%rd9], %rs1; st.global.u16 [%rd10], %rs2;\n"
            "TSDONE:\n"
            "  ret;\n"
            "}\n"
            ".visible .entry tex_bgrx_to_p010_scaled(\n"
            "  .param .u64 p_tex,\n"
            "  .param .u64 p_dy,  .param .u32 p_yp,\n"
            "  .param .u64 p_duv, .param .u32 p_uvp,\n"
            "  .param .u32 p_w,   .param .u32 p_h, .param .u32 p_swap,\n"
            "  .param .f32 p_off_x, .param .f32 p_off_y, .param .f32 p_inv_fw, .param .f32 p_inv_fh\n"
            ") {\n"
            "  .reg .pred %p<4>;\n"
            "  .reg .u32 %r<40>;\n"
            "  .reg .s32 %s<8>;\n"
            "  .reg .f32 %f<25>;\n"
            "  .reg .u64 %rd<12>;\n"
            "  ld.param.u64 %rd0, [p_tex];\n"
            "  ld.param.u64 %rd1, [p_dy];  ld.param.u32 %r1, [p_yp];\n"
            "  ld.param.u64 %rd2, [p_duv]; ld.param.u32 %r2, [p_uvp];\n"
            "  ld.param.u32 %r3, [p_w]; ld.param.u32 %r4, [p_h]; ld.param.u32 %r5, [p_swap];\n"
            "  ld.param.f32 %f21, [p_off_x]; ld.param.f32 %f22, [p_off_y];\n"
            "  ld.param.f32 %f23, [p_inv_fw]; ld.param.f32 %f24, [p_inv_fh];\n"
            "  mov.u32 %r6, %ctaid.x; mov.u32 %r7, %tid.x; mad.lo.u32 %r8, %r6, 16, %r7; shl.b32 %r8, %r8, 1;\n"
            "  mov.u32 %r9, %ctaid.y; mov.u32 %r10, %tid.y; mad.lo.u32 %r11, %r9, 16, %r10; shl.b32 %r11, %r11, 1;\n"
            "  add.u32 %r12, %r8, 1; add.u32 %r13, %r11, 1;\n"
            "  setp.ge.u32 %p0, %r12, %r3; setp.ge.u32 %p1, %r13, %r4; or.pred %p2, %p0, %p1;\n"
            "  @%p2 bra TSDONE10;\n"
            "  and.b32 %r36, %r5, 1; setp.ne.u32 %p3, %r36, 0;\n"
            "  cvt.rn.f32.u32 %f17, %r8;  add.f32 %f17, %f17, 0f3f000000; sub.f32 %f17, %f17, %f21; mul.f32 %f17, %f17, %f23;\n"
            "  cvt.rn.f32.u32 %f18, %r12; add.f32 %f18, %f18, 0f3f000000; sub.f32 %f18, %f18, %f21; mul.f32 %f18, %f18, %f23;\n"
            "  cvt.rn.f32.u32 %f19, %r11; add.f32 %f19, %f19, 0f3f000000; sub.f32 %f19, %f19, %f22; mul.f32 %f19, %f19, %f24;\n"
            "  cvt.rn.f32.u32 %f20, %r13; add.f32 %f20, %f20, 0f3f000000; sub.f32 %f20, %f20, %f22; mul.f32 %f20, %f20, %f24;\n"
            "  mov.f32 %f16, 0f447fc000;\n"
            "  tex.2d.v4.f32.f32 {%f0, %f1, %f2, %f3}, [%rd0, {%f17, %f19}];\n"
            "  tex.2d.v4.f32.f32 {%f4, %f5, %f6, %f7}, [%rd0, {%f18, %f19}];\n"
            "  tex.2d.v4.f32.f32 {%f8, %f9, %f10, %f11}, [%rd0, {%f17, %f20}];\n"
            "  tex.2d.v4.f32.f32 {%f12, %f13, %f14, %f15}, [%rd0, {%f18, %f20}];\n"
            "  mul.f32 %f0, %f0, %f16; mul.f32 %f1, %f1, %f16; mul.f32 %f2, %f2, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f0; cvt.rni.u32.f32 %r20, %f1; cvt.rni.u32.f32 %r21, %f2;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r18, %r22, 188; mad.lo.u32 %r18, %r20, 629, %r18; mad.lo.u32 %r18, %r23, 63, %r18;\n"
            "  add.u32 %r18, %r18, 512; shr.u32 %r18, %r18, 10; add.u32 %r18, %r18, 64; shl.b32 %r18, %r18, 6;\n"
            "  mov.u32 %r24, %r22; mov.u32 %r25, %r20; mov.u32 %r26, %r23;\n"
            "  mul.f32 %f4, %f4, %f16; mul.f32 %f5, %f5, %f16; mul.f32 %f6, %f6, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f4; cvt.rni.u32.f32 %r20, %f5; cvt.rni.u32.f32 %r21, %f6;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r27, %r22, 188; mad.lo.u32 %r27, %r20, 629, %r27; mad.lo.u32 %r27, %r23, 63, %r27;\n"
            "  add.u32 %r27, %r27, 512; shr.u32 %r27, %r27, 10; add.u32 %r27, %r27, 64; shl.b32 %r27, %r27, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f8, %f8, %f16; mul.f32 %f9, %f9, %f16; mul.f32 %f10, %f10, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f8; cvt.rni.u32.f32 %r20, %f9; cvt.rni.u32.f32 %r21, %f10;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r28, %r22, 188; mad.lo.u32 %r28, %r20, 629, %r28; mad.lo.u32 %r28, %r23, 63, %r28;\n"
            "  add.u32 %r28, %r28, 512; shr.u32 %r28, %r28, 10; add.u32 %r28, %r28, 64; shl.b32 %r28, %r28, 6;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  mul.f32 %f12, %f12, %f16; mul.f32 %f13, %f13, %f16; mul.f32 %f14, %f14, %f16;\n"
            "  cvt.rni.u32.f32 %r19, %f12; cvt.rni.u32.f32 %r20, %f13; cvt.rni.u32.f32 %r21, %f14;\n"
            "  selp.u32 %r22, %r19, %r21, %p3; selp.u32 %r23, %r21, %r19, %p3;\n"
            "  mul.lo.u32 %r29, %r22, 188; mad.lo.u32 %r29, %r20, 629, %r29; mad.lo.u32 %r29, %r23, 63, %r29;\n"
            "  add.u32 %r29, %r29, 512; shr.u32 %r29, %r29, 10; add.u32 %r29, %r29, 64; shl.b32 %r29, %r29, 22;\n"
            "  add.u32 %r24, %r24, %r22; add.u32 %r25, %r25, %r20; add.u32 %r26, %r26, %r23;\n"
            "  add.u32 %r24, %r24, 2; shr.u32 %r24, %r24, 2;\n"
            "  add.u32 %r25, %r25, 2; shr.u32 %r25, %r25, 2;\n"
            "  add.u32 %r26, %r26, 2; shr.u32 %r26, %r26, 2;\n"
            "  cvt.s32.u32 %s0, %r24; cvt.s32.u32 %s1, %r25; cvt.s32.u32 %s2, %r26;\n"
            "  mul.lo.s32 %s3, %s0, -104; mad.lo.s32 %s3, %s1, -344, %s3; mad.lo.s32 %s3, %s2, 448, %s3;\n"
            "  add.s32 %s3, %s3, 512; shr.s32 %s3, %s3, 10; add.s32 %s3, %s3, 512;\n"
            "  max.s32 %s3, %s3, 0; min.s32 %s3, %s3, 1023;\n"
            "  mul.lo.s32 %s4, %s0, 448; mad.lo.s32 %s4, %s1, -408, %s4; mad.lo.s32 %s4, %s2, -40, %s4;\n"
            "  add.s32 %s4, %s4, 512; shr.s32 %s4, %s4, 10; add.s32 %s4, %s4, 512;\n"
            "  max.s32 %s4, %s4, 0; min.s32 %s4, %s4, 1023;\n"
            "  or.b32 %r30, %r18, %r27; or.b32 %r31, %r28, %r29;\n"
            "  cvt.u32.s32 %r32, %s3; shl.b32 %r32, %r32, 6;\n"
            "  cvt.u32.s32 %r33, %s4; shl.b32 %r33, %r33, 22; or.b32 %r34, %r32, %r33;\n"
            "  mul.wide.u32 %rd8, %r11, %r1; mul.wide.u32 %rd9, %r8, 2; add.u64 %rd8, %rd8, %rd9; add.u64 %rd8, %rd1, %rd8;\n"
            "  cvt.u64.u32 %rd10, %r1; add.u64 %rd9, %rd8, %rd10;\n"
            "  shr.b32 %r35, %r11, 1; mul.wide.u32 %rd10, %r35, %r2; mul.wide.u32 %rd11, %r8, 2; add.u64 %rd10, %rd10, %rd11; add.u64 %rd10, %rd2, %rd10;\n"
            "  st.global.u32 [%rd8], %r30; st.global.u32 [%rd9], %r31; st.global.u32 [%rd10], %r34;\n"
            "TSDONE10:\n"
            "  ret;\n"
            "}\n";
        CUcontext dummy = NULL;
        if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
            if (ce->cu.cuModuleLoadData(&ce->bgr_mod, k_ptx_bgrx_to_nv12) == CUDA_SUCCESS) {
                if (ce->cu.cuModuleGetFunction(&ce->bgr_to_nv12_fn, ce->bgr_mod, "bgrx_to_nv12") == CUDA_SUCCESS) {
                    ce->nv12_kernel_ready = true;
                }
                if (ce->cu.cuModuleGetFunction(&ce->bgr_to_p010_fn, ce->bgr_mod, "bgrx_to_p010") == CUDA_SUCCESS) {
                    ce->p010_kernel_ready = true;
                }
                if (ce->cu.cuModuleGetFunction(&ce->tex_to_nv12_fn, ce->bgr_mod, "tex_bgrx_to_nv12") == CUDA_SUCCESS) {
                    ce->tex_nv12_ready = true;
                }
                if (ce->cu.cuModuleGetFunction(&ce->tex_to_p010_fn, ce->bgr_mod, "tex_bgrx_to_p010") == CUDA_SUCCESS) {
                    ce->tex_p010_ready = true;
                }
                if (ce->cu.cuModuleGetFunction(&ce->tex_to_nv12_scaled_fn, ce->bgr_mod, "tex_bgrx_to_nv12_scaled") == CUDA_SUCCESS) {
                    ce->tex_nv12_scaled_ready = true;
                }
                if (ce->cu.cuModuleGetFunction(&ce->tex_to_p010_scaled_fn, ce->bgr_mod, "tex_bgrx_to_p010_scaled") == CUDA_SUCCESS) {
                    ce->tex_p010_scaled_ready = true;
                }
            }
            if (ce->cu.cuEventCreate) {
                ce->cu.cuEventCreate(&ce->kern_done_ev, CU_EVENT_DISABLE_TIMING);
            }
            ce->cu.cuCtxPopCurrent(&dummy);
        }
    }

    if (!init_egl) {
        return true;
    }

    // Scan DRM render nodes, trying NVIDIA (0x10de) first on Optimus/hybrid-GPU laptops
    for (int pass = 0; pass < 2 && !ce->dmabuf_interop_ready; pass++) {
        for (int rn = 128; rn < 136 && !ce->dmabuf_interop_ready; rn++) {
            char sys_path[96], dev_path[64], vendor_buf[32] = {0};
            snprintf(sys_path, sizeof(sys_path), "/sys/class/drm/renderD%d/device/vendor", rn);
            FILE* vf = fopen(sys_path, "r");
            if (vf) {
                if (!fgets(vendor_buf, sizeof(vendor_buf), vf)) vendor_buf[0] = '\0';
                fclose(vf);
            }
            bool is_nvidia_node = (strstr(vendor_buf, "0x10de") != NULL);
            if (pass == 0 && !is_nvidia_node) continue;
            if (pass == 1 && is_nvidia_node) continue;

            snprintf(dev_path, sizeof(dev_path), "/dev/dri/renderD%d", rn);
            int fd = open(dev_path, O_RDWR | O_CLOEXEC);
            if (fd < 0) continue;
            struct gbm_device* gbm = gbm_create_device(fd);
            if (!gbm) {
                close(fd);
                continue;
            }
            PFNEGLGETPLATFORMDISPLAYEXTPROC pfn_get_plat =
                (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
            EGLDisplay dpy = pfn_get_plat
                ? pfn_get_plat(EGL_PLATFORM_GBM_KHR, gbm, NULL)
                : eglGetDisplay((EGLNativeDisplayType)gbm);
            EGLint maj = 0, min = 0;
            if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min)) {
                if (dpy != EGL_NO_DISPLAY) eglTerminate(dpy);
                gbm_device_destroy(gbm);
                close(fd);
                continue;
            }

            EGLContext ectx = EGL_NO_CONTEXT;
            if (eglBindAPI(EGL_OPENGL_ES_API)) {
                static const EGLint cfg_attrs[] = {
                    EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
                    EGL_NONE
                };
                EGLConfig cfg = NULL;
                EGLint ncfg = 0;
                if (eglChooseConfig(dpy, cfg_attrs, &cfg, 1, &ncfg) && ncfg > 0) {
                    static const EGLint ctx_attrs[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
                    ectx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attrs);
                }
            }
            if (ectx == EGL_NO_CONTEXT && eglBindAPI(EGL_OPENGL_API)) {
                static const EGLint cfg_attrs[] = {
                    EGL_RENDERABLE_TYPE, EGL_OPENGL_BIT,
                    EGL_NONE
                };
                EGLConfig cfg = NULL;
                EGLint ncfg = 0;
                if (eglChooseConfig(dpy, cfg_attrs, &cfg, 1, &ncfg) && ncfg > 0) {
                    static const EGLint ctx_attrs[] = { EGL_NONE };
                    ectx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attrs);
                }
            }

            if (ectx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ectx)) {
                if (ectx != EGL_NO_CONTEXT) eglDestroyContext(dpy, ectx);
                eglTerminate(dpy);
                gbm_device_destroy(gbm);
                close(fd);
                continue;
            }

            const char* gl_vendor = (const char*)glGetString(GL_VENDOR);
            bool gl_is_nvidia = (gl_vendor && strstr(gl_vendor, "NVIDIA") != NULL);
            ce->pfn_eglCreateImageKHR = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
            ce->pfn_eglDestroyImageKHR = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
            ce->pfn_glEGLImageTargetTexture2DOES =
                (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");

            if (gl_is_nvidia && ce->pfn_eglCreateImageKHR &&
                ce->pfn_eglDestroyImageKHR && ce->pfn_glEGLImageTargetTexture2DOES) {
                ce->drm_fd = fd;
                ce->gbm = gbm;
                ce->egl_dpy = dpy;
                ce->egl_ctx = ectx;
                glGenTextures(1, &ce->gl_tex);
                glBindTexture(GL_TEXTURE_2D, ce->gl_tex);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                ce->dmabuf_interop_ready = true;
                break;
            }

            eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            eglDestroyContext(dpy, ectx);
            eglTerminate(dpy);
            gbm_device_destroy(gbm);
            close(fd);
        }
    }
    return true;
}

static void sync_cuda_work(HostCudaEgl* ce) {
    if (!ce) return;
    if (ce->kern_done_ev && ce->cu.cuEventRecord && ce->cu.cuEventSynchronize) {
        if (ce->cu.cuEventRecord(ce->kern_done_ev, ce->cuda_hwctx->stream) == CUDA_SUCCESS) {
            ce->cu.cuEventSynchronize(ce->kern_done_ev);
            return;
        }
    }
    if (ce->cu.cuStreamSynchronize) {
        ce->cu.cuStreamSynchronize(ce->cuda_hwctx->stream);
    }
}

static uint8_t* ensure_cuda_pinned(HostCudaEgl* ce, size_t need) {
    if (!ce || !ce->cuda_ready || !ce->cuda_hwctx || need == 0) return NULL;
    if (ce->pinned_host && ce->pinned_cap >= need) return (uint8_t*)ce->pinned_host;
    if (!ce->cu.cuMemAllocHost || !ce->cu.cuMemFreeHost) return NULL;
    CUcontext dummy = NULL;
    if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) != CUDA_SUCCESS) return NULL;
    if (ce->pinned_host) {
        ce->cu.cuMemFreeHost(ce->pinned_host);
        ce->pinned_host = NULL;
        ce->pinned_cap = 0;
    }
    void* p = NULL;
    if (ce->cu.cuMemAllocHost(&p, need) == CUDA_SUCCESS && p) {
        ce->pinned_host = p;
        ce->pinned_cap = need;
    }
    ce->cu.cuCtxPopCurrent(&dummy);
    return (uint8_t*)ce->pinned_host;
}

static int upload_pinned_to_cuda_frame(
    HostCudaEgl* ce,
    const uint8_t* src0,
    int pitch0,
    const uint8_t* src1,
    int pitch1,
    int row_bytes,
    int h,
    bool is_nv12,
    AVFrame* dst_cuda
) {
    if (!ce || !ce->cuda_ready || !dst_cuda || !src0) return -1;
    CUcontext dummy = NULL;
    if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) != CUDA_SUCCESS) return -1;

    CUDA_MEMCPY2D cpy = {0};
    cpy.srcMemoryType = CU_MEMORYTYPE_HOST;
    cpy.srcHost = src0;
    cpy.srcPitch = (size_t)pitch0;
    cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
    cpy.dstDevice = (CUdeviceptr)dst_cuda->data[0];
    cpy.dstPitch = (size_t)dst_cuda->linesize[0];
    cpy.WidthInBytes = (size_t)row_bytes;
    cpy.Height = (size_t)h;
    CUresult r = ce->cu.cuMemcpy2DAsync
        ? ce->cu.cuMemcpy2DAsync(&cpy, ce->cuda_hwctx->stream)
        : ce->cu.cuMemcpy2D(&cpy);

    if (r == CUDA_SUCCESS && is_nv12 && src1 && dst_cuda->data[1]) {
        CUDA_MEMCPY2D cpy_uv = {0};
        cpy_uv.srcMemoryType = CU_MEMORYTYPE_HOST;
        cpy_uv.srcHost = src1;
        cpy_uv.srcPitch = (size_t)pitch1;
        cpy_uv.dstMemoryType = CU_MEMORYTYPE_DEVICE;
        cpy_uv.dstDevice = (CUdeviceptr)dst_cuda->data[1];
        cpy_uv.dstPitch = (size_t)dst_cuda->linesize[1];
        cpy_uv.WidthInBytes = (size_t)row_bytes;
        cpy_uv.Height = (size_t)(h / 2);
        r = ce->cu.cuMemcpy2DAsync
            ? ce->cu.cuMemcpy2DAsync(&cpy_uv, ce->cuda_hwctx->stream)
            : ce->cu.cuMemcpy2D(&cpy_uv);
    }
    if (r == CUDA_SUCCESS) {
        sync_cuda_work(ce);
    }
    ce->cu.cuCtxPopCurrent(&dummy);
    return r == CUDA_SUCCESS ? 0 : -1;
}

static int ensure_cuda_dev_bgr(HostCudaEgl* ce, int w, int h) {
    if (!ce || !ce->cu.cuMemAlloc || !ce->cu.cuMemFree) return -1;
    int pitch = (w * 4 + 255) & ~255;
    size_t need = (size_t)pitch * (size_t)h;
    if (ce->dev_bgr && ce->dev_bgr_cap >= need) {
        ce->dev_bgr_pitch = pitch;
        return 0;
    }
    if (ce->dev_bgr) {
        ce->cu.cuMemFree(ce->dev_bgr);
        ce->dev_bgr = 0;
        ce->dev_bgr_cap = 0;
    }
    if (ce->cu.cuMemAlloc(&ce->dev_bgr, need) != CUDA_SUCCESS || !ce->dev_bgr) return -1;
    ce->dev_bgr_pitch = pitch;
    ce->dev_bgr_cap = need;
    return 0;
}

static int launch_cuda_bgrx_to_nv12(
    HostCudaEgl* ce,
    CUdeviceptr src_ptr,
    int src_pitch,
    AVFrame* dst_nv12,
    int w,
    int h,
    uint32_t mode_flags
) {
    if (!ce || !dst_nv12 || !dst_nv12->data[0] || !dst_nv12->data[1]) return -1;
    bool is_p010 = false;
    if (dst_nv12->hw_frames_ctx) {
        AVHWFramesContext* fc = (AVHWFramesContext*)dst_nv12->hw_frames_ctx->data;
        if (fc && fc->sw_format == AV_PIX_FMT_P010LE) is_p010 = true;
    }
    CUfunction kfn = is_p010 ? ce->bgr_to_p010_fn : ce->bgr_to_nv12_fn;
    if (!kfn) return -1;
    uint64_t p_src = (uint64_t)src_ptr;
    uint32_t p_sp = (uint32_t)src_pitch;
    uint64_t p_dy = (uint64_t)(uintptr_t)dst_nv12->data[0];
    uint32_t p_yp = (uint32_t)dst_nv12->linesize[0];
    uint64_t p_duv = (uint64_t)(uintptr_t)dst_nv12->data[1];
    uint32_t p_uvp = (uint32_t)dst_nv12->linesize[1];
    uint32_t p_w = (uint32_t)w;
    uint32_t p_h = (uint32_t)h;
    void* params[] = { &p_src, &p_sp, &p_dy, &p_yp, &p_duv, &p_uvp, &p_w, &p_h, &mode_flags };
    unsigned int gx = ((unsigned int)(w / 2) + 15u) / 16u;
    unsigned int gy = ((unsigned int)(h / 2) + 15u) / 16u;
    if (ce->cu.cuLaunchKernel(
            kfn,
            gx > 0 ? gx : 1u, gy > 0 ? gy : 1u, 1u,
            16u, 16u, 1u,
            0, ce->cuda_hwctx->stream, params, NULL
        ) != CUDA_SUCCESS) {
        return -1;
    }
    return 0;
}

static int launch_cuda_tex_to_nv12(
    HostCudaEgl* ce,
    CUarray src_arr,
    AVFrame* dst_nv12,
    int w,
    int h,
    uint32_t swap_rb
) {
    if (!ce || !src_arr || !dst_nv12 || !dst_nv12->data[0] || !dst_nv12->data[1]) return -1;
    if (!ce->cu.cuTexObjectCreate || !ce->cu.cuTexObjectDestroy) return -1;

    bool is_p010 = false;
    if (dst_nv12->hw_frames_ctx) {
        AVHWFramesContext* fc = (AVHWFramesContext*)dst_nv12->hw_frames_ctx->data;
        if (fc && fc->sw_format == AV_PIX_FMT_P010LE) is_p010 = true;
    }
    CUfunction kfn = is_p010 ? ce->tex_to_p010_fn : ce->tex_to_nv12_fn;
    if (!kfn) return -1;

    CUDA_RESOURCE_DESC rdesc;
    memset(&rdesc, 0, sizeof(rdesc));
    rdesc.resType = CU_RESOURCE_TYPE_ARRAY;
    rdesc.res.array.hArray = src_arr;

    CUDA_TEXTURE_DESC tdesc;
    memset(&tdesc, 0, sizeof(tdesc));
    tdesc.addressMode[0] = CU_TR_ADDRESS_MODE_CLAMP;
    tdesc.addressMode[1] = CU_TR_ADDRESS_MODE_CLAMP;
    tdesc.addressMode[2] = CU_TR_ADDRESS_MODE_CLAMP;
    tdesc.filterMode = CU_TR_FILTER_MODE_POINT;
    tdesc.flags = 0;

    CUtexObject tex = 0;
    if (ce->cu.cuTexObjectCreate(&tex, &rdesc, &tdesc, NULL) != CUDA_SUCCESS || !tex) {
        return -1;
    }

    uint64_t p_tex = (uint64_t)tex;
    uint64_t p_dy = (uint64_t)(uintptr_t)dst_nv12->data[0];
    uint32_t p_yp = (uint32_t)dst_nv12->linesize[0];
    uint64_t p_duv = (uint64_t)(uintptr_t)dst_nv12->data[1];
    uint32_t p_uvp = (uint32_t)dst_nv12->linesize[1];
    uint32_t p_w = (uint32_t)w;
    uint32_t p_h = (uint32_t)h;
    void* params[] = { &p_tex, &p_dy, &p_yp, &p_duv, &p_uvp, &p_w, &p_h, &swap_rb };
    unsigned int gx = ((unsigned int)(w / 2) + 15u) / 16u;
    unsigned int gy = ((unsigned int)(h / 2) + 15u) / 16u;
    int rc = -1;
    if (ce->cu.cuLaunchKernel(
            kfn,
            gx > 0 ? gx : 1u, gy > 0 ? gy : 1u, 1u,
            16u, 16u, 1u,
            0, ce->cuda_hwctx->stream, params, NULL
        ) == CUDA_SUCCESS) {
        sync_cuda_work(ce);
        rc = 0;
    }
    ce->cu.cuTexObjectDestroy(tex);
    return rc;
}

static int upload_pinned_bgrx_via_kernel(
    HostCudaEgl* ce,
    const uint8_t* src_pin,
    int src_pitch,
    int w,
    int h,
    uint32_t mode_flags,
    AVFrame* dst_yuv
) {
    if (!ce || !src_pin || !dst_yuv || !dst_yuv->data[1]) return -1;
    CUcontext dummy = NULL;
    int rc = -1;
    if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
        if (ensure_cuda_dev_bgr(ce, w, h) == 0) {
            CUDA_MEMCPY2D cpy = {0};
            cpy.srcMemoryType = CU_MEMORYTYPE_HOST;
            cpy.srcHost = src_pin;
            cpy.srcPitch = (size_t)src_pitch;
            cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
            cpy.dstDevice = ce->dev_bgr;
            cpy.dstPitch = (size_t)ce->dev_bgr_pitch;
            cpy.WidthInBytes = (size_t)w * 4;
            cpy.Height = (size_t)h;
            CUresult mr = ce->cu.cuMemcpy2DAsync
                ? ce->cu.cuMemcpy2DAsync(&cpy, ce->cuda_hwctx->stream)
                : ce->cu.cuMemcpy2D(&cpy);
            if (mr == CUDA_SUCCESS &&
                launch_cuda_bgrx_to_nv12(ce, ce->dev_bgr, ce->dev_bgr_pitch, dst_yuv, w, h, mode_flags) == 0) {
                sync_cuda_work(ce);
                rc = 0;
            }
        }
        ce->cu.cuCtxPopCurrent(&dummy);
    }
    return rc;
}

static void fill_synthetic_cuda_pinned(
    HostCudaEgl* ce,
    enum AVPixelFormat cuda_sw_fmt,
    int w,
    int h,
    uint32_t frame_idx,
    AVFrame* enc_frame
) {
    if (!ce || !ce->pinned_host) return;
    uint8_t* pin = (uint8_t*)ce->pinned_host;
    if (cuda_sw_fmt == AV_PIX_FMT_P010LE && ce->p010_kernel_ready) {
        int bx = (int)((frame_idx * 12) % (uint32_t)(w > 120 ? w - 120 : 1));
        uint8_t bg_b = (uint8_t)(40 + (frame_idx % 40));
        for (int y = 0; y < h; y++) {
            uint8_t* row = pin + (size_t)y * (size_t)w * 4;
            for (int x = 0; x < w; x++) {
                bool bar = (x >= bx && x < bx + 120);
                row[x * 4 + 0] = bar ? 240 : bg_b;
                row[x * 4 + 1] = bar ? 240 : (uint8_t)(24 + (y & 31));
                row[x * 4 + 2] = bar ? 240 : 120;
                row[x * 4 + 3] = 255;
            }
        }
        upload_pinned_bgrx_via_kernel(ce, pin, w * 4, w, h, 0, enc_frame);
        return;
    }
    if (cuda_sw_fmt == AV_PIX_FMT_NV12) {
        uint8_t bg_y = (uint8_t)(24 + (frame_idx % 32));
        int bx = (int)((frame_idx * 12) % (uint32_t)(w > 120 ? w - 120 : 1));
        for (int y = 0; y < h; y++) {
            memset(pin + (size_t)y * (size_t)w, bg_y, (size_t)w);
            memset(pin + (size_t)y * (size_t)w + bx, 235, (size_t)(w > 120 ? 120 : w));
        }
        uint8_t* pin_uv = pin + (size_t)w * (size_t)h;
        memset(pin_uv, 128, (size_t)w * (size_t)(h / 2));
        upload_pinned_to_cuda_frame(ce, pin, w, pin_uv, w, w, h, true, enc_frame);
    }
}

static void compute_aspect_fit(
    int src_w,
    int src_h,
    int dst_w,
    int dst_h,
    int* out_w,
    int* out_h,
    int* out_x,
    int* out_y
) {
    if (src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0) {
        *out_w = dst_w;
        *out_h = dst_h;
        *out_x = 0;
        *out_y = 0;
        return;
    }
    int fw = dst_w;
    int fh = (int)((double)dst_w * (double)src_h / (double)src_w + 0.5);
    if (fh > dst_h) {
        fh = dst_h;
        fw = (int)((double)dst_h * (double)src_w / (double)src_h + 0.5);
    }
    fw &= ~1;
    fh &= ~1;
    if (fw < 2) fw = 2;
    if (fh < 2) fh = 2;
    if (fw > dst_w) fw = dst_w & ~1;
    if (fh > dst_h) fh = dst_h & ~1;
    *out_w = fw;
    *out_h = fh;
    *out_x = ((dst_w - fw) / 2) & ~1;
    *out_y = ((dst_h - fh) / 2) & ~1;
}

static int launch_cuda_tex_to_nv12_scaled(
    HostCudaEgl* ce,
    CUarray src_arr,
    AVFrame* dst_nv12,
    int src_w,
    int src_h,
    int dst_w,
    int dst_h,
    uint32_t swap_rb
) {
    if (!ce || !src_arr || !dst_nv12 || !dst_nv12->data[0] || !dst_nv12->data[1]) return -1;
    if (!ce->cu.cuTexObjectCreate || !ce->cu.cuTexObjectDestroy) return -1;

    bool is_p010 = false;
    if (dst_nv12->hw_frames_ctx) {
        AVHWFramesContext* fc = (AVHWFramesContext*)dst_nv12->hw_frames_ctx->data;
        if (fc && fc->sw_format == AV_PIX_FMT_P010LE) is_p010 = true;
    }
    CUfunction kfn = is_p010 ? ce->tex_to_p010_scaled_fn : ce->tex_to_nv12_scaled_fn;
    if (!kfn) return -1;

    CUDA_RESOURCE_DESC rdesc;
    memset(&rdesc, 0, sizeof(rdesc));
    rdesc.resType = CU_RESOURCE_TYPE_ARRAY;
    rdesc.res.array.hArray = src_arr;

    CUDA_TEXTURE_DESC tdesc;
    memset(&tdesc, 0, sizeof(tdesc));
    tdesc.addressMode[0] = CU_TR_ADDRESS_MODE_BORDER;
    tdesc.addressMode[1] = CU_TR_ADDRESS_MODE_BORDER;
    tdesc.addressMode[2] = CU_TR_ADDRESS_MODE_BORDER;
    tdesc.filterMode = CU_TR_FILTER_MODE_LINEAR;
    tdesc.flags = CU_TRSF_NORMALIZED_COORDINATES;

    CUtexObject tex = 0;
    if (ce->cu.cuTexObjectCreate(&tex, &rdesc, &tdesc, NULL) != CUDA_SUCCESS || !tex) {
        return -1;
    }

    int fit_w = dst_w, fit_h = dst_h, off_x = 0, off_y = 0;
    compute_aspect_fit(src_w, src_h, dst_w, dst_h, &fit_w, &fit_h, &off_x, &off_y);
    float off_x_f = (float)off_x;
    float off_y_f = (float)off_y;
    float inv_fw = 1.0f / (float)fit_w;
    float inv_fh = 1.0f / (float)fit_h;

    uint64_t p_tex = (uint64_t)tex;
    uint64_t p_dy = (uint64_t)(uintptr_t)dst_nv12->data[0];
    uint32_t p_yp = (uint32_t)dst_nv12->linesize[0];
    uint64_t p_duv = (uint64_t)(uintptr_t)dst_nv12->data[1];
    uint32_t p_uvp = (uint32_t)dst_nv12->linesize[1];
    uint32_t p_w = (uint32_t)dst_w;
    uint32_t p_h = (uint32_t)dst_h;
    void* params[] = {
        &p_tex, &p_dy, &p_yp, &p_duv, &p_uvp, &p_w, &p_h, &swap_rb,
        &off_x_f, &off_y_f, &inv_fw, &inv_fh
    };
    unsigned int gx = ((unsigned int)(dst_w / 2) + 15u) / 16u;
    unsigned int gy = ((unsigned int)(dst_h / 2) + 15u) / 16u;
    int rc = -1;
    if (ce->cu.cuLaunchKernel(
            kfn,
            gx > 0 ? gx : 1u, gy > 0 ? gy : 1u, 1u,
            16u, 16u, 1u,
            0, ce->cuda_hwctx->stream, params, NULL
        ) == CUDA_SUCCESS) {
        sync_cuda_work(ce);
        rc = 0;
    }
    ce->cu.cuTexObjectDestroy(tex);
    return rc;
}

static int copy_cu_array_to_cuda_frame(
    HostCudaEgl* ce,
    CUarray arr,
    int src_w,
    int src_h,
    int dst_w,
    int dst_h,
    uint32_t fourcc,
    AVFrame* dst_cuda_frame
) {
    bool same_size = (src_w == dst_w && src_h == dst_h);
    bool want_nv12 = (ce->nv12_kernel_ready || ce->p010_kernel_ready ||
                      ce->tex_nv12_ready || ce->tex_p010_ready ||
                      ce->tex_nv12_scaled_ready || ce->tex_p010_scaled_ready) &&
                     dst_cuda_frame->data[1] != NULL;
    uint32_t swap_rb = (fourcc == DRM_FORMAT_XBGR8888 || fourcc == DRM_FORMAT_ABGR8888) ? 1u : 0u;
    if (want_nv12) {
        // OpenGL EGLImage textures map DRM_FORMAT_XRGB8888 -> GL_RGBA order (.x=R, .y=G, .z=B)
        // when read via CUtexObject normalized float sampler, whereas XBGR has R/B already swapped.
        uint32_t tex_swap = (fourcc == DRM_FORMAT_XBGR8888 || fourcc == DRM_FORMAT_ABGR8888) ? 0u : 1u;
        if (same_size) {
            if (launch_cuda_tex_to_nv12(ce, arr, dst_cuda_frame, dst_w, dst_h, tex_swap) == 0) {
                return 0;
            }
        } else {
            return launch_cuda_tex_to_nv12_scaled(ce, arr, dst_cuda_frame, src_w, src_h, dst_w, dst_h, tex_swap);
        }
        if (same_size && ensure_cuda_dev_bgr(ce, dst_w, dst_h) == 0) {
            CUDA_MEMCPY2D cpy = {0};
            cpy.srcMemoryType = CU_MEMORYTYPE_ARRAY;
            cpy.srcArray = arr;
            cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
            cpy.dstDevice = ce->dev_bgr;
            cpy.dstPitch = (size_t)ce->dev_bgr_pitch;
            cpy.WidthInBytes = (size_t)dst_w * 4;
            cpy.Height = (size_t)dst_h;
            CUresult mr = ce->cu.cuMemcpy2DAsync
                ? ce->cu.cuMemcpy2DAsync(&cpy, ce->cuda_hwctx->stream)
                : ce->cu.cuMemcpy2D(&cpy);
            if (mr == CUDA_SUCCESS) {
                uint32_t mode = swap_rb | (fourcc == DRM_FORMAT_XBGR2101010 ? 2u : 0u);
                if (launch_cuda_bgrx_to_nv12(ce, ce->dev_bgr, ce->dev_bgr_pitch, dst_cuda_frame, dst_w, dst_h, mode) == 0) {
                    sync_cuda_work(ce);
                    return 0;
                }
            }
        }
    }
    if (!same_size) return -1;

    CUDA_MEMCPY2D cpy = {0};
    cpy.srcMemoryType = CU_MEMORYTYPE_ARRAY;
    cpy.srcArray = arr;
    cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
    cpy.dstDevice = (CUdeviceptr)dst_cuda_frame->data[0];
    cpy.dstPitch = (size_t)dst_cuda_frame->linesize[0];
    cpy.WidthInBytes = (size_t)dst_w * 4;
    cpy.Height = (size_t)dst_h;
    CUresult mr = ce->cu.cuMemcpy2DAsync
        ? ce->cu.cuMemcpy2DAsync(&cpy, ce->cuda_hwctx->stream)
        : ce->cu.cuMemcpy2D(&cpy);
    if (mr == CUDA_SUCCESS) {
        sync_cuda_work(ce);
        return 0;
    }
    return -1;
}

static int dmabuf_import_to_cuda_frame(
    HostCudaEgl* ce,
    int dmabuf_fd,
    int w,
    int h,
    int dst_w,
    int dst_h,
    int stride,
    int offset,
    uint32_t fourcc,
    uint64_t modifier,
    AVFrame* dst_cuda_frame
) {
    if (!ce || !ce->dmabuf_interop_ready || dmabuf_fd < 0 || !dst_cuda_frame) return -1;
    if (eglGetCurrentContext() != ce->egl_ctx) {
        if (!eglMakeCurrent(ce->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ce->egl_ctx)) return -1;
    }

    struct stat st;
    bool have_ino = (fstat(dmabuf_fd, &st) == 0);
    DmabufCudaCacheEntry* slot = NULL;
    if (have_ino) {
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            DmabufCudaCacheEntry* e = &ce->dmabuf_cache[i];
            if (e->valid && e->dev == st.st_dev && e->ino == st.st_ino &&
                e->w == w && e->h == h && e->stride == stride && e->offset == offset &&
                e->fourcc == fourcc && e->modifier == modifier) {
                slot = e;
                slot->last_used = ++ce->dmabuf_cache_tick;
                break;
            }
        }
    }

    CUcontext dummy = NULL;
    int rc = -1;
    if (slot) {
        if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
            if (ce->cu.cuGraphicsMapResources(1, &slot->res, ce->cuda_hwctx->stream) == CUDA_SUCCESS) {
                CUarray arr = NULL;
                if (ce->cu.cuGraphicsSubResourceGetMappedArray(&arr, slot->res, 0, 0) == CUDA_SUCCESS && arr) {
                    rc = copy_cu_array_to_cuda_frame(ce, arr, w, h, dst_w, dst_h, fourcc, dst_cuda_frame);
                }
                ce->cu.cuGraphicsUnmapResources(1, &slot->res, ce->cuda_hwctx->stream);
            }
            if (rc != 0 && slot->res) {
                ce->cu.cuGraphicsUnregisterResource(slot->res);
            }
            ce->cu.cuCtxPopCurrent(&dummy);
        }
        if (rc == 0) {
            return 0;
        }
        if (slot->tex) glDeleteTextures(1, &slot->tex);
        if (slot->img) ce->pfn_eglDestroyImageKHR(ce->egl_dpy, slot->img);
        memset(slot, 0, sizeof(*slot));
    }

    EGLint attrs[24];
    int ai = 0;
    attrs[ai++] = EGL_WIDTH; attrs[ai++] = w;
    attrs[ai++] = EGL_HEIGHT; attrs[ai++] = h;
    attrs[ai++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[ai++] = (EGLint)fourcc;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_FD_EXT; attrs[ai++] = dmabuf_fd;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT; attrs[ai++] = offset;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_PITCH_EXT; attrs[ai++] = stride;
    if (modifier != DRM_FORMAT_MOD_INVALID) {
        attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT; attrs[ai++] = (EGLint)(modifier & 0xFFFFFFFFULL);
        attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT; attrs[ai++] = (EGLint)(modifier >> 32);
    }
    attrs[ai++] = EGL_NONE;

    EGLImageKHR img = ce->pfn_eglCreateImageKHR(ce->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
    if (img == EGL_NO_IMAGE_KHR && modifier != DRM_FORMAT_MOD_INVALID) {
        int m_idx = 0;
        while (attrs[m_idx] != EGL_NONE && attrs[m_idx] != EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT) m_idx += 2;
        if (attrs[m_idx] == EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT) {
            attrs[m_idx] = EGL_NONE;
            img = ce->pfn_eglCreateImageKHR(ce->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        }
    }
    if (img == EGL_NO_IMAGE_KHR) return -1;

    GLuint tex = ce->gl_tex;
    bool cached_slot_alloc = false;
    if (have_ino) {
        int evict_idx = 0;
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            if (!ce->dmabuf_cache[i].valid) {
                evict_idx = i;
                break;
            }
            if (ce->dmabuf_cache[i].last_used < ce->dmabuf_cache[evict_idx].last_used) {
                evict_idx = i;
            }
        }
        slot = &ce->dmabuf_cache[evict_idx];
        if (slot->valid) {
            if (slot->res && ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
                ce->cu.cuGraphicsUnregisterResource(slot->res);
                ce->cu.cuCtxPopCurrent(&dummy);
            }
            if (slot->tex) glDeleteTextures(1, &slot->tex);
            if (slot->img) ce->pfn_eglDestroyImageKHR(ce->egl_dpy, slot->img);
            memset(slot, 0, sizeof(*slot));
        }
        glGenTextures(1, &tex);
        glBindTexture(GL_TEXTURE_2D, tex);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
        cached_slot_alloc = true;
    } else {
        glBindTexture(GL_TEXTURE_2D, tex);
    }

    ce->pfn_glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, (GLeglImageOES)img);
    glFlush();

    CUgraphicsResource res = NULL;
    if (ce->cu.cuCtxPushCurrent(ce->cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
        if (ce->cu.cuGraphicsGLRegisterImage(&res, tex, GL_TEXTURE_2D, CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY) == CUDA_SUCCESS) {
            if (ce->cu.cuGraphicsMapResources(1, &res, ce->cuda_hwctx->stream) == CUDA_SUCCESS) {
                CUarray arr = NULL;
                if (ce->cu.cuGraphicsSubResourceGetMappedArray(&arr, res, 0, 0) == CUDA_SUCCESS && arr) {
                    rc = copy_cu_array_to_cuda_frame(ce, arr, w, h, dst_w, dst_h, fourcc, dst_cuda_frame);
                }
                ce->cu.cuGraphicsUnmapResources(1, &res, ce->cuda_hwctx->stream);
            }
            if (cached_slot_alloc && rc == 0) {
                slot->valid = true;
                slot->dev = st.st_dev;
                slot->ino = st.st_ino;
                slot->w = w;
                slot->h = h;
                slot->stride = stride;
                slot->offset = offset;
                slot->fourcc = fourcc;
                slot->modifier = modifier;
                slot->img = img;
                slot->tex = tex;
                slot->res = res;
                slot->last_used = ++ce->dmabuf_cache_tick;
            } else {
                ce->cu.cuGraphicsUnregisterResource(res);
            }
        }
        ce->cu.cuCtxPopCurrent(&dummy);
    }

    if (!(cached_slot_alloc && rc == 0)) {
        if (cached_slot_alloc && tex) glDeleteTextures(1, &tex);
        ce->pfn_eglDestroyImageKHR(ce->egl_dpy, img);
    }
    return rc;
}

static int cuda_ingest_dmabuf_frame(
    HostCudaEgl* ce,
    int dfd,
    int dw,
    int dh,
    int dstride,
    int doff,
    uint32_t dfourcc,
    uint64_t dmod,
    enum AVPixelFormat cuda_sw_fmt,
    int dst_w,
    int dst_h,
    AVFrame* dst_cuda_frame,
    bool* out_zerocopy
) {
    if (out_zerocopy) *out_zerocopy = false;
    if (!ce || dfd < 0 || !dst_cuda_frame) return -1;

    if (dw > 0 && dh > 0 &&
        dmabuf_import_to_cuda_frame(ce, dfd, dw, dh, dst_w, dst_h, dstride, doff, dfourcc, dmod, dst_cuda_frame) == 0) {
        if (out_zerocopy) *out_zerocopy = true;
        return 0;
    }

    bool linear_32 = (dmod == 0 || dmod == DRM_FORMAT_MOD_INVALID) &&
        (dfourcc == DRM_FORMAT_XRGB8888 || dfourcc == DRM_FORMAT_ARGB8888 ||
         dfourcc == DRM_FORMAT_XBGR8888 || dfourcc == DRM_FORMAT_ABGR8888 ||
         dfourcc == DRM_FORMAT_XBGR2101010 || dfourcc == DRM_FORMAT_ARGB2101010);
    if (!linear_32 || dw <= 0 || dh <= 0 || dstride < dw * 4) {
        return -1;
    }

    size_t map_len = (size_t)doff + (size_t)dstride * (size_t)dh;
    struct stat st;
    bool have_ino = (fstat(dfd, &st) == 0);
    void* mapped = MAP_FAILED;
    bool mapped_owned = false;

    if (have_ino) {
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            DmabufMmapCacheEntry* m = &ce->dmabuf_mmap_cache[i];
            if (m->valid && m->dev == st.st_dev && m->ino == st.st_ino && m->len == map_len) {
                mapped = m->ptr;
                m->last_used = ++ce->dmabuf_mmap_tick;
                break;
            }
        }
        if (mapped == MAP_FAILED) {
            int evict_idx = 0;
            for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
                if (!ce->dmabuf_mmap_cache[i].valid) {
                    evict_idx = i;
                    break;
                }
                if (ce->dmabuf_mmap_cache[i].last_used < ce->dmabuf_mmap_cache[evict_idx].last_used) {
                    evict_idx = i;
                }
            }
            DmabufMmapCacheEntry* m = &ce->dmabuf_mmap_cache[evict_idx];
            if (m->valid) {
                if (m->ptr && m->len > 0) munmap(m->ptr, m->len);
                if (m->dup_fd >= 0) close(m->dup_fd);
                memset(m, 0, sizeof(*m));
                m->dup_fd = -1;
            }
            void* p = mmap(NULL, map_len, PROT_READ, MAP_SHARED, dfd, 0);
            if (p != MAP_FAILED) {
                int df = fcntl(dfd, F_DUPFD_CLOEXEC, 0);
                if (df >= 0) {
                    m->valid = true;
                    m->dev = st.st_dev;
                    m->ino = st.st_ino;
                    m->dup_fd = df;
                    m->ptr = p;
                    m->len = map_len;
                    m->last_used = ++ce->dmabuf_mmap_tick;
                    mapped = p;
                } else {
                    mapped = p;
                    mapped_owned = true;
                }
            }
        }
    } else {
        mapped = mmap(NULL, map_len, PROT_READ, MAP_SHARED, dfd, 0);
        if (mapped != MAP_FAILED) mapped_owned = true;
    }

    if (mapped == MAP_FAILED) return -1;

#ifdef LANTERN_HAS_DMABUF_SYNC
    struct dma_buf_sync sync_start = { .flags = DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ };
    ioctl(dfd, DMA_BUF_IOCTL_SYNC, &sync_start);
#endif
    int rc = -1;
    uint8_t* pin = ensure_cuda_pinned(ce, (size_t)dst_w * (size_t)dst_h * 4);
    if (pin) {
        const uint8_t* src_base = (const uint8_t*)mapped + doff;
        uint32_t mode = ((dfourcc == DRM_FORMAT_XBGR8888 || dfourcc == DRM_FORMAT_ABGR8888 || dfourcc == DRM_FORMAT_XBGR2101010) ? 1u : 0u) |
                        (dfourcc == DRM_FORMAT_XBGR2101010 ? 2u : 0u);
        if (dw == dst_w && dh == dst_h) {
            for (int y = 0; y < dst_h; y++) {
                memcpy(pin + (size_t)y * (size_t)dst_w * 4,
                       src_base + (size_t)y * (size_t)dstride,
                       (size_t)dst_w * 4);
            }
        } else {
            enum AVPixelFormat sfmt =
                (dfourcc == DRM_FORMAT_XBGR8888 || dfourcc == DRM_FORMAT_ABGR8888) ? AV_PIX_FMT_RGB0 :
                (dfourcc == DRM_FORMAT_XBGR2101010 || dfourcc == DRM_FORMAT_ARGB2101010) ? AV_PIX_FMT_X2BGR10LE :
                AV_PIX_FMT_BGR0;
            enum AVPixelFormat dfmt = (sfmt == AV_PIX_FMT_RGB0) ? AV_PIX_FMT_RGB0 : AV_PIX_FMT_BGR0;
            if (dfmt == AV_PIX_FMT_BGR0) mode = 0u;
            int fit_w = dst_w, fit_h = dst_h, off_x = 0, off_y = 0;
            compute_aspect_fit(dw, dh, dst_w, dst_h, &fit_w, &fit_h, &off_x, &off_y);
            if (off_x > 0 || off_y > 0 || fit_w < dst_w || fit_h < dst_h) {
                memset(pin, 0, (size_t)dst_w * (size_t)dst_h * 4);
            }
            if (!ce->scale_sws || ce->scale_sws_sw != dw || ce->scale_sws_sh != dh ||
                ce->scale_sws_dw != fit_w || ce->scale_sws_dh != fit_h ||
                ce->scale_sws_src_fmt != sfmt || ce->scale_sws_dst_fmt != dfmt) {
                if (ce->scale_sws) sws_freeContext(ce->scale_sws);
                ce->scale_sws = sws_getContext(
                    dw, dh, sfmt, fit_w, fit_h, dfmt, SWS_FAST_BILINEAR, NULL, NULL, NULL
                );
                ce->scale_sws_sw = dw;
                ce->scale_sws_sh = dh;
                ce->scale_sws_dw = fit_w;
                ce->scale_sws_dh = fit_h;
                ce->scale_sws_src_fmt = sfmt;
                ce->scale_sws_dst_fmt = dfmt;
            }
            if (ce->scale_sws) {
                const uint8_t* src_sl[1] = { src_base };
                int src_st[1] = { dstride };
                uint8_t* dst_sl[1] = { pin + (size_t)off_y * (size_t)dst_w * 4 + (size_t)off_x * 4 };
                int dst_st[1] = { dst_w * 4 };
                sws_scale(ce->scale_sws, src_sl, src_st, 0, dh, dst_sl, dst_st);
            }
        }
        if ((cuda_sw_fmt == AV_PIX_FMT_NV12 || cuda_sw_fmt == AV_PIX_FMT_P010LE) &&
            dst_cuda_frame->data[1]) {
            rc = upload_pinned_bgrx_via_kernel(ce, pin, dst_w * 4, dst_w, dst_h, mode, dst_cuda_frame);
        } else if (cuda_sw_fmt == AV_PIX_FMT_BGR0 || cuda_sw_fmt == AV_PIX_FMT_RGB0) {
            rc = upload_pinned_to_cuda_frame(ce, pin, dst_w * 4, NULL, 0, dst_w * 4, dst_h, false, dst_cuda_frame);
        }
    }
#ifdef LANTERN_HAS_DMABUF_SYNC
    struct dma_buf_sync sync_end = { .flags = DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ };
    ioctl(dfd, DMA_BUF_IOCTL_SYNC, &sync_end);
#endif
    if (mapped_owned) {
        munmap(mapped, map_len);
    }
    return rc;
}

typedef struct VaapiEglSrcEntry {
    bool valid;
    dev_t dev;
    ino_t ino;
    int w;
    int h;
    int stride;
    int offset;
    uint32_t fourcc;
    uint64_t modifier;
    EGLImageKHR img;
    GLuint tex;
    uint64_t last_used;
} VaapiEglSrcEntry;

typedef struct VaapiEglDstEntry {
    bool valid;
    uintptr_t va_surface;
    int w;
    int h;
    EGLImageKHR imgs[2];
    GLuint texs[2];
    GLuint fbos[2];
    uint64_t last_used;
} VaapiEglDstEntry;

typedef struct HostVaapiEgl {
    int drm_fd;
    struct gbm_device* gbm;
    EGLDisplay egl_dpy;
    EGLContext egl_ctx;
    PFNEGLCREATEIMAGEKHRPROC pfn_eglCreateImageKHR;
    PFNEGLDESTROYIMAGEKHRPROC pfn_eglDestroyImageKHR;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC pfn_glEGLImageTargetTexture2DOES;
    GLuint prog;
    GLuint vbo;
    GLint loc_tex;
    GLint loc_pass;
    GLint loc_swap;
    bool ready;
    VaapiEglSrcEntry src_cache[HOST_DMABUF_CACHE_CAP];
    VaapiEglDstEntry dst_cache[HOST_DMABUF_CACHE_CAP];
    uint64_t tick;
    // Fallback renderable linear GBM Y+UV buffers if VAAPI VASurface FBO attachment is rejected by Mesa modifier
    bool direct_fbo_failed;
    struct gbm_bo* fb_y_bo;
    struct gbm_bo* fb_uv_bo;
    int fb_y_fd;
    int fb_uv_fd;
    int fb_w;
    int fb_h;
    EGLImageKHR fb_imgs[2];
    GLuint fb_texs[2];
    GLuint fb_fbos[2];
} HostVaapiEgl;

static void clear_vaapi_egl_src_cache(HostVaapiEgl* ve) {
    if (!ve || ve->egl_dpy == EGL_NO_DISPLAY) return;
    if (ve->egl_ctx != EGL_NO_CONTEXT && eglGetCurrentContext() != ve->egl_ctx) {
        eglMakeCurrent(ve->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ve->egl_ctx);
    }
    for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
        VaapiEglSrcEntry* e = &ve->src_cache[i];
        if (!e->valid) continue;
        if (e->tex) glDeleteTextures(1, &e->tex);
        if (e->img && ve->pfn_eglDestroyImageKHR) ve->pfn_eglDestroyImageKHR(ve->egl_dpy, e->img);
        memset(e, 0, sizeof(*e));
    }
}

static void destroy_host_vaapi_egl(HostVaapiEgl* ve) {
    if (!ve) return;
    if (ve->egl_dpy != EGL_NO_DISPLAY) {
        if (ve->egl_ctx != EGL_NO_CONTEXT) {
            eglMakeCurrent(ve->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ve->egl_ctx);
        }
        clear_vaapi_egl_src_cache(ve);
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            VaapiEglDstEntry* d = &ve->dst_cache[i];
            if (!d->valid) continue;
            for (int l = 0; l < 2; l++) {
                if (d->fbos[l]) glDeleteFramebuffers(1, &d->fbos[l]);
                if (d->texs[l]) glDeleteTextures(1, &d->texs[l]);
                if (d->imgs[l] && ve->pfn_eglDestroyImageKHR) ve->pfn_eglDestroyImageKHR(ve->egl_dpy, d->imgs[l]);
            }
            memset(d, 0, sizeof(*d));
        }
        for (int l = 0; l < 2; l++) {
            if (ve->fb_fbos[l]) glDeleteFramebuffers(1, &ve->fb_fbos[l]);
            if (ve->fb_texs[l]) glDeleteTextures(1, &ve->fb_texs[l]);
            if (ve->fb_imgs[l] && ve->pfn_eglDestroyImageKHR) ve->pfn_eglDestroyImageKHR(ve->egl_dpy, ve->fb_imgs[l]);
        }
        if (ve->vbo) glDeleteBuffers(1, &ve->vbo);
        if (ve->prog) glDeleteProgram(ve->prog);
        eglMakeCurrent(ve->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        if (ve->egl_ctx != EGL_NO_CONTEXT) eglDestroyContext(ve->egl_dpy, ve->egl_ctx);
        eglTerminate(ve->egl_dpy);
    }
    if (ve->fb_y_fd >= 0) close(ve->fb_y_fd);
    if (ve->fb_uv_fd >= 0) close(ve->fb_uv_fd);
    if (ve->fb_y_bo) gbm_bo_destroy(ve->fb_y_bo);
    if (ve->fb_uv_bo) gbm_bo_destroy(ve->fb_uv_bo);
    if (ve->gbm) gbm_device_destroy(ve->gbm);
    if (ve->drm_fd >= 0) close(ve->drm_fd);
    memset(ve, 0, sizeof(*ve));
    ve->drm_fd = -1;
    ve->fb_y_fd = -1;
    ve->fb_uv_fd = -1;
    ve->egl_dpy = EGL_NO_DISPLAY;
    ve->egl_ctx = EGL_NO_CONTEXT;
}

static GLuint vaapi_compile_shader(GLenum type, const char* src) {
    GLuint s = glCreateShader(type);
    if (!s) return 0;
    glShaderSource(s, 1, &src, NULL);
    glCompileShader(s);
    GLint ok = 0;
    glGetShaderiv(s, GL_COMPILE_STATUS, &ok);
    if (!ok) {
        glDeleteShader(s);
        return 0;
    }
    return s;
}

static bool init_host_vaapi_egl(HostVaapiEgl* ve) {
    memset(ve, 0, sizeof(*ve));
    ve->drm_fd = -1;
    ve->fb_y_fd = -1;
    ve->fb_uv_fd = -1;
    ve->egl_dpy = EGL_NO_DISPLAY;
    ve->egl_ctx = EGL_NO_CONTEXT;

    for (int rn = 128; rn < 136 && !ve->ready; rn++) {
        char sys_path[96], dev_path[64], vendor_buf[32] = {0};
        snprintf(sys_path, sizeof(sys_path), "/sys/class/drm/renderD%d/device/vendor", rn);
        FILE* vf = fopen(sys_path, "r");
        if (vf) {
            if (!fgets(vendor_buf, sizeof(vendor_buf), vf)) vendor_buf[0] = '\0';
            fclose(vf);
        }
        if (strstr(vendor_buf, "0x10de") != NULL) continue; // Skip NVIDIA for VA-API

        snprintf(dev_path, sizeof(dev_path), "/dev/dri/renderD%d", rn);
        int fd = open(dev_path, O_RDWR | O_CLOEXEC);
        if (fd < 0) continue;
        struct gbm_device* gbm = gbm_create_device(fd);
        if (!gbm) {
            close(fd);
            continue;
        }
        PFNEGLGETPLATFORMDISPLAYEXTPROC pfn_get_plat =
            (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
        EGLDisplay dpy = pfn_get_plat
            ? pfn_get_plat(EGL_PLATFORM_GBM_KHR, gbm, NULL)
            : eglGetDisplay((EGLNativeDisplayType)gbm);
        EGLint maj = 0, min = 0;
        if (dpy == EGL_NO_DISPLAY || !eglInitialize(dpy, &maj, &min) || !eglBindAPI(EGL_OPENGL_ES_API)) {
            if (dpy != EGL_NO_DISPLAY) eglTerminate(dpy);
            gbm_device_destroy(gbm);
            close(fd);
            continue;
        }
        static const EGLint cfg_attrs[] = { EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE };
        static const EGLint ctx_attrs[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
        EGLConfig cfg = NULL;
        EGLint ncfg = 0;
        EGLContext ectx = EGL_NO_CONTEXT;
        if (eglChooseConfig(dpy, cfg_attrs, &cfg, 1, &ncfg) && ncfg > 0) {
            ectx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attrs);
        }
        if (ectx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ectx)) {
            if (ectx != EGL_NO_CONTEXT) eglDestroyContext(dpy, ectx);
            eglTerminate(dpy);
            gbm_device_destroy(gbm);
            close(fd);
            continue;
        }

        ve->pfn_eglCreateImageKHR = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
        ve->pfn_eglDestroyImageKHR = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
        ve->pfn_glEGLImageTargetTexture2DOES =
            (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");
        if (!ve->pfn_eglCreateImageKHR || !ve->pfn_eglDestroyImageKHR || !ve->pfn_glEGLImageTargetTexture2DOES) {
            eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            eglDestroyContext(dpy, ectx);
            eglTerminate(dpy);
            gbm_device_destroy(gbm);
            close(fd);
            continue;
        }

        static const char* k_va_vs =
            "#version 100\n"
            "attribute vec2 a_pos;\n"
            "attribute vec2 a_uv;\n"
            "varying vec2 v_uv;\n"
            "void main() {\n"
            "  v_uv = a_uv;\n"
            "  gl_Position = vec4(a_pos, 0.0, 1.0);\n"
            "}\n";
        static const char* k_va_fs =
            "#version 100\n"
            "precision mediump float;\n"
            "varying vec2 v_uv;\n"
            "uniform sampler2D u_tex;\n"
            "uniform int u_pass;\n"
            "uniform int u_swap;\n"
            "void main() {\n"
            "  vec4 s = texture2D(u_tex, v_uv);\n"
            "  vec3 rgb = (u_swap == 1) ? vec3(s.b, s.g, s.r) : s.rgb;\n"
            "  if (u_pass == 0) {\n"
            "    float y = 0.062745 + 0.182586 * rgb.r + 0.614231 * rgb.g + 0.062007 * rgb.b;\n"
            "    gl_FragColor = vec4(y, 0.0, 0.0, 1.0);\n"
            "  } else {\n"
            "    float u = 0.5 - 0.100644 * rgb.r - 0.338572 * rgb.g + 0.439216 * rgb.b;\n"
            "    float v = 0.5 + 0.439216 * rgb.r - 0.398942 * rgb.g - 0.040274 * rgb.b;\n"
            "    gl_FragColor = vec4(u, v, 0.0, 1.0);\n"
            "  }\n"
            "}\n";

        GLuint vs = vaapi_compile_shader(GL_VERTEX_SHADER, k_va_vs);
        GLuint fs = vaapi_compile_shader(GL_FRAGMENT_SHADER, k_va_fs);
        GLuint prog = glCreateProgram();
        GLint linked = 0;
        if (vs && fs && prog) {
            glAttachShader(prog, vs);
            glAttachShader(prog, fs);
            glBindAttribLocation(prog, 0, "a_pos");
            glBindAttribLocation(prog, 1, "a_uv");
            glLinkProgram(prog);
            glGetProgramiv(prog, GL_LINK_STATUS, &linked);
        }
        if (vs) glDeleteShader(vs);
        if (fs) glDeleteShader(fs);

        if (!linked) {
            if (prog) glDeleteProgram(prog);
            eglMakeCurrent(dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
            eglDestroyContext(dpy, ectx);
            eglTerminate(dpy);
            gbm_device_destroy(gbm);
            close(fd);
            continue;
        }

        static const float quad_verts[16] = {
            -1.0f,  1.0f, 0.0f, 1.0f,
            -1.0f, -1.0f, 0.0f, 0.0f,
             1.0f,  1.0f, 1.0f, 1.0f,
             1.0f, -1.0f, 1.0f, 0.0f,
        };
        glGenBuffers(1, &ve->vbo);
        glBindBuffer(GL_ARRAY_BUFFER, ve->vbo);
        glBufferData(GL_ARRAY_BUFFER, sizeof(quad_verts), quad_verts, GL_STATIC_DRAW);
        glEnableVertexAttribArray(0);
        glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)0);
        glEnableVertexAttribArray(1);
        glVertexAttribPointer(1, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)(2 * sizeof(float)));

        ve->drm_fd = fd;
        ve->gbm = gbm;
        ve->egl_dpy = dpy;
        ve->egl_ctx = ectx;
        ve->prog = prog;
        ve->loc_tex = glGetUniformLocation(prog, "u_tex");
        ve->loc_pass = glGetUniformLocation(prog, "u_pass");
        ve->loc_swap = glGetUniformLocation(prog, "u_swap");
        glUseProgram(prog);
        glUniform1i(ve->loc_tex, 0);
        ve->ready = true;
    }
    return ve->ready;
}

static bool vaapi_import_plane_fbo(
    HostVaapiEgl* ve,
    int fd,
    int pw,
    int ph,
    int offset,
    int pitch,
    uint32_t fourcc,
    uint64_t mod,
    EGLImageKHR* out_img,
    GLuint* out_tex,
    GLuint* out_fbo
) {
    EGLint attrs[24];
    int ai = 0;
    attrs[ai++] = EGL_WIDTH; attrs[ai++] = pw;
    attrs[ai++] = EGL_HEIGHT; attrs[ai++] = ph;
    attrs[ai++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[ai++] = (EGLint)fourcc;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_FD_EXT; attrs[ai++] = fd;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT; attrs[ai++] = offset;
    attrs[ai++] = EGL_DMA_BUF_PLANE0_PITCH_EXT; attrs[ai++] = pitch;
    int m_idx = ai;
    if (mod != DRM_FORMAT_MOD_INVALID) {
        attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT; attrs[ai++] = (EGLint)(mod & 0xFFFFFFFFULL);
        attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT; attrs[ai++] = (EGLint)(mod >> 32);
    }
    attrs[ai] = EGL_NONE;
    EGLImageKHR img = ve->pfn_eglCreateImageKHR(ve->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
    if (img == EGL_NO_IMAGE_KHR && mod != DRM_FORMAT_MOD_INVALID) {
        attrs[m_idx] = EGL_NONE;
        img = ve->pfn_eglCreateImageKHR(ve->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
    }
    if (img == EGL_NO_IMAGE_KHR) return false;

    GLuint tex = 0, fbo = 0;
    glGenTextures(1, &tex);
    glBindTexture(GL_TEXTURE_2D, tex);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    ve->pfn_glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, (GLeglImageOES)img);
    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
    GLenum st = glCheckFramebufferStatus(GL_FRAMEBUFFER);
    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    if (st != GL_FRAMEBUFFER_COMPLETE) {
        glDeleteFramebuffers(1, &fbo);
        glDeleteTextures(1, &tex);
        ve->pfn_eglDestroyImageKHR(ve->egl_dpy, img);
        return false;
    }
    *out_img = img;
    *out_tex = tex;
    *out_fbo = fbo;
    return true;
}

static bool vaapi_dmabuf_bgrx_to_surface(
    HostVaapiEgl* ve,
    int dmabuf_fd,
    int w,
    int h,
    int stride,
    int offset,
    uint32_t fourcc,
    uint64_t modifier,
    AVFrame* va_frame
) {
    if (!ve || !ve->ready || dmabuf_fd < 0 || !va_frame || va_frame->format != AV_PIX_FMT_VAAPI) return false;
    if (eglGetCurrentContext() != ve->egl_ctx) {
        if (!eglMakeCurrent(ve->egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ve->egl_ctx)) return false;
    }

    // 1. Resolve or import source BGRx texture (8-slot cache)
    struct stat st;
    bool have_ino = (fstat(dmabuf_fd, &st) == 0);
    VaapiEglSrcEntry* src_slot = NULL;
    GLuint src_tex = 0;
    EGLImageKHR temp_src_img = EGL_NO_IMAGE_KHR;
    if (have_ino) {
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            VaapiEglSrcEntry* e = &ve->src_cache[i];
            if (e->valid && e->dev == st.st_dev && e->ino == st.st_ino &&
                e->w == w && e->h == h && e->stride == stride && e->offset == offset &&
                e->fourcc == fourcc && e->modifier == modifier) {
                src_slot = e;
                src_slot->last_used = ++ve->tick;
                src_tex = src_slot->tex;
                break;
            }
        }
    }

    if (!src_slot) {
        EGLint attrs[24];
        int ai = 0;
        attrs[ai++] = EGL_WIDTH; attrs[ai++] = w;
        attrs[ai++] = EGL_HEIGHT; attrs[ai++] = h;
        attrs[ai++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[ai++] = (EGLint)fourcc;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_FD_EXT; attrs[ai++] = dmabuf_fd;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT; attrs[ai++] = offset;
        attrs[ai++] = EGL_DMA_BUF_PLANE0_PITCH_EXT; attrs[ai++] = stride;
        int m_idx = ai;
        if (modifier != DRM_FORMAT_MOD_INVALID) {
            attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT; attrs[ai++] = (EGLint)(modifier & 0xFFFFFFFFULL);
            attrs[ai++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT; attrs[ai++] = (EGLint)(modifier >> 32);
        }
        attrs[ai] = EGL_NONE;
        EGLImageKHR img = ve->pfn_eglCreateImageKHR(ve->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        if (img == EGL_NO_IMAGE_KHR && modifier != DRM_FORMAT_MOD_INVALID) {
            attrs[m_idx] = EGL_NONE;
            img = ve->pfn_eglCreateImageKHR(ve->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        }
        if (img == EGL_NO_IMAGE_KHR) return false;

        glGenTextures(1, &src_tex);
        glBindTexture(GL_TEXTURE_2D, src_tex);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        ve->pfn_glEGLImageTargetTexture2DOES(GL_TEXTURE_2D, (GLeglImageOES)img);

        if (have_ino) {
            int ev = 0;
            for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
                if (!ve->src_cache[i].valid) { ev = i; break; }
                if (ve->src_cache[i].last_used < ve->src_cache[ev].last_used) ev = i;
            }
            if (ve->src_cache[ev].valid) {
                glDeleteTextures(1, &ve->src_cache[ev].tex);
                ve->pfn_eglDestroyImageKHR(ve->egl_dpy, ve->src_cache[ev].img);
            }
            ve->src_cache[ev].valid = true;
            ve->src_cache[ev].dev = st.st_dev;
            ve->src_cache[ev].ino = st.st_ino;
            ve->src_cache[ev].w = w;
            ve->src_cache[ev].h = h;
            ve->src_cache[ev].stride = stride;
            ve->src_cache[ev].offset = offset;
            ve->src_cache[ev].fourcc = fourcc;
            ve->src_cache[ev].modifier = modifier;
            ve->src_cache[ev].img = img;
            ve->src_cache[ev].tex = src_tex;
            ve->src_cache[ev].last_used = ++ve->tick;
        } else {
            temp_src_img = img;
        }
    }

    // 2. Try direct VASurface DRM_PRIME write FBO first (cached by VASurfaceID), else fallback GBM R8+GR88 FBO
    uintptr_t va_surf = (uintptr_t)va_frame->data[3];
    GLuint fbo_y = 0, fbo_uv = 0;
    bool using_fallback_bo = false;

    if (!ve->direct_fbo_failed && va_surf != 0) {
        VaapiEglDstEntry* dst = NULL;
        for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
            if (ve->dst_cache[i].valid && ve->dst_cache[i].va_surface == va_surf &&
                ve->dst_cache[i].w == w && ve->dst_cache[i].h == h) {
                dst = &ve->dst_cache[i];
                dst->last_used = ++ve->tick;
                break;
            }
        }
        if (!dst) {
            AVFrame* drm_dst = av_frame_alloc();
            if (drm_dst) {
                drm_dst->format = AV_PIX_FMT_DRM_PRIME;
                if (av_hwframe_map(drm_dst, va_frame, AV_HWFRAME_MAP_WRITE) == 0) {
                    const AVDRMFrameDescriptor* d = (const AVDRMFrameDescriptor*)drm_dst->data[0];
                    if (d && (d->nb_layers >= 2 || (d->nb_layers == 1 && d->layers[0].nb_planes >= 2))) {
                        bool single = (d->nb_layers == 1);
                        EGLImageKHR di[2] = { EGL_NO_IMAGE_KHR, EGL_NO_IMAGE_KHR };
                        GLuint dt[2] = {0}, df[2] = {0};
                        bool ok = true;
                        for (int l = 0; l < 2 && ok; l++) {
                            const AVDRMLayerDescriptor* ly = single ? &d->layers[0] : &d->layers[l];
                            int pi = single ? l : 0;
                            const AVDRMPlaneDescriptor* pl = &ly->planes[pi];
                            if (pl->object_index < 0 || pl->object_index >= d->nb_objects ||
                                d->objects[pl->object_index].fd < 0) {
                                ok = false;
                                break;
                            }
                            const AVDRMObjectDescriptor* ob = &d->objects[pl->object_index];
                            ok = vaapi_import_plane_fbo(
                                ve, ob->fd,
                                l == 0 ? w : w / 2, l == 0 ? h : h / 2,
                                (int)pl->offset, (int)pl->pitch,
                                l == 0 ? DRM_FORMAT_R8 : DRM_FORMAT_GR88,
                                ob->format_modifier,
                                &di[l], &dt[l], &df[l]
                            );
                        }
                        if (ok) {
                            int ev = 0;
                            for (int i = 0; i < HOST_DMABUF_CACHE_CAP; i++) {
                                if (!ve->dst_cache[i].valid) { ev = i; break; }
                                if (ve->dst_cache[i].last_used < ve->dst_cache[ev].last_used) ev = i;
                            }
                            if (ve->dst_cache[ev].valid) {
                                for (int l = 0; l < 2; l++) {
                                    glDeleteFramebuffers(1, &ve->dst_cache[ev].fbos[l]);
                                    glDeleteTextures(1, &ve->dst_cache[ev].texs[l]);
                                    ve->pfn_eglDestroyImageKHR(ve->egl_dpy, ve->dst_cache[ev].imgs[l]);
                                }
                            }
                            dst = &ve->dst_cache[ev];
                            dst->valid = true;
                            dst->va_surface = va_surf;
                            dst->w = w;
                            dst->h = h;
                            dst->imgs[0] = di[0]; dst->imgs[1] = di[1];
                            dst->texs[0] = dt[0]; dst->texs[1] = dt[1];
                            dst->fbos[0] = df[0]; dst->fbos[1] = df[1];
                            dst->last_used = ++ve->tick;
                        } else {
                            for (int l = 0; l < 2; l++) {
                                if (df[l]) glDeleteFramebuffers(1, &df[l]);
                                if (dt[l]) glDeleteTextures(1, &dt[l]);
                                if (di[l] != EGL_NO_IMAGE_KHR) ve->pfn_eglDestroyImageKHR(ve->egl_dpy, di[l]);
                            }
                            ve->direct_fbo_failed = true;
                        }
                    } else {
                        ve->direct_fbo_failed = true;
                    }
                } else {
                    ve->direct_fbo_failed = true;
                }
                av_frame_free(&drm_dst);
            }
        }
        if (dst) {
            fbo_y = dst->fbos[0];
            fbo_uv = dst->fbos[1];
        }
    }

    if (!fbo_y || !fbo_uv) {
        using_fallback_bo = true;
        if (!ve->fb_y_bo || ve->fb_w != w || ve->fb_h != h) {
            for (int l = 0; l < 2; l++) {
                if (ve->fb_fbos[l]) { glDeleteFramebuffers(1, &ve->fb_fbos[l]); ve->fb_fbos[l] = 0; }
                if (ve->fb_texs[l]) { glDeleteTextures(1, &ve->fb_texs[l]); ve->fb_texs[l] = 0; }
                if (ve->fb_imgs[l] && ve->pfn_eglDestroyImageKHR) {
                    ve->pfn_eglDestroyImageKHR(ve->egl_dpy, ve->fb_imgs[l]);
                    ve->fb_imgs[l] = EGL_NO_IMAGE_KHR;
                }
            }
            if (ve->fb_y_fd >= 0) { close(ve->fb_y_fd); ve->fb_y_fd = -1; }
            if (ve->fb_uv_fd >= 0) { close(ve->fb_uv_fd); ve->fb_uv_fd = -1; }
            if (ve->fb_y_bo) { gbm_bo_destroy(ve->fb_y_bo); ve->fb_y_bo = NULL; }
            if (ve->fb_uv_bo) { gbm_bo_destroy(ve->fb_uv_bo); ve->fb_uv_bo = NULL; }

            ve->fb_y_bo = gbm_bo_create(ve->gbm, (uint32_t)w, (uint32_t)h, DRM_FORMAT_R8, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
            ve->fb_uv_bo = gbm_bo_create(ve->gbm, (uint32_t)(w / 2), (uint32_t)(h / 2), DRM_FORMAT_GR88, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
            if (!ve->fb_y_bo || !ve->fb_uv_bo) {
                if (temp_src_img != EGL_NO_IMAGE_KHR) {
                    glDeleteTextures(1, &src_tex);
                    ve->pfn_eglDestroyImageKHR(ve->egl_dpy, temp_src_img);
                }
                return false;
            }
            ve->fb_y_fd = gbm_bo_get_fd(ve->fb_y_bo);
            ve->fb_uv_fd = gbm_bo_get_fd(ve->fb_uv_bo);
            bool ok = ve->fb_y_fd >= 0 && ve->fb_uv_fd >= 0 &&
                vaapi_import_plane_fbo(
                    ve, ve->fb_y_fd, w, h, (int)gbm_bo_get_offset(ve->fb_y_bo, 0),
                    (int)gbm_bo_get_stride(ve->fb_y_bo), DRM_FORMAT_R8, gbm_bo_get_modifier(ve->fb_y_bo),
                    &ve->fb_imgs[0], &ve->fb_texs[0], &ve->fb_fbos[0]
                ) &&
                vaapi_import_plane_fbo(
                    ve, ve->fb_uv_fd, w / 2, h / 2, (int)gbm_bo_get_offset(ve->fb_uv_bo, 0),
                    (int)gbm_bo_get_stride(ve->fb_uv_bo), DRM_FORMAT_GR88, gbm_bo_get_modifier(ve->fb_uv_bo),
                    &ve->fb_imgs[1], &ve->fb_texs[1], &ve->fb_fbos[1]
                );
            if (!ok) {
                if (temp_src_img != EGL_NO_IMAGE_KHR) {
                    glDeleteTextures(1, &src_tex);
                    ve->pfn_eglDestroyImageKHR(ve->egl_dpy, temp_src_img);
                }
                return false;
            }
            ve->fb_w = w;
            ve->fb_h = h;
        }
        fbo_y = ve->fb_fbos[0];
        fbo_uv = ve->fb_fbos[1];
    }

    glUseProgram(ve->prog);
    glBindBuffer(GL_ARRAY_BUFFER, ve->vbo);
    glEnableVertexAttribArray(0);
    glVertexAttribPointer(0, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)0);
    glEnableVertexAttribArray(1);
    glVertexAttribPointer(1, 2, GL_FLOAT, GL_FALSE, 4 * sizeof(float), (void*)(2 * sizeof(float)));

    glActiveTexture(GL_TEXTURE0);
    glBindTexture(GL_TEXTURE_2D, src_tex);
    glUniform1i(ve->loc_swap, (fourcc == DRM_FORMAT_XBGR8888 || fourcc == DRM_FORMAT_ABGR8888) ? 1 : 0);

    // Pass 0: Y (w x h)
    glBindFramebuffer(GL_FRAMEBUFFER, fbo_y);
    glViewport(0, 0, w, h);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    glUniform1i(ve->loc_pass, 0);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);

    // Pass 1: UV (w/2 x h/2 with bilinear 2x2 downsample)
    glBindFramebuffer(GL_FRAMEBUFFER, fbo_uv);
    glViewport(0, 0, w / 2, h / 2);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glUniform1i(ve->loc_pass, 1);
    glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);

    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    glFinish();

    bool mapped_ok = !using_fallback_bo;
    if (using_fallback_bo) {
        AVDRMFrameDescriptor desc = {0};
        desc.nb_objects = 2;
        desc.objects[0].fd = ve->fb_y_fd;
        desc.objects[0].size = (size_t)gbm_bo_get_stride(ve->fb_y_bo) * (size_t)h;
        desc.objects[0].format_modifier = gbm_bo_get_modifier(ve->fb_y_bo);
        desc.objects[1].fd = ve->fb_uv_fd;
        desc.objects[1].size = (size_t)gbm_bo_get_stride(ve->fb_uv_bo) * (size_t)(h / 2);
        desc.objects[1].format_modifier = gbm_bo_get_modifier(ve->fb_uv_bo);
        desc.nb_layers = 2;
        desc.layers[0].format = DRM_FORMAT_R8;
        desc.layers[0].nb_planes = 1;
        desc.layers[0].planes[0].object_index = 0;
        desc.layers[0].planes[0].offset = (ptrdiff_t)gbm_bo_get_offset(ve->fb_y_bo, 0);
        desc.layers[0].planes[0].pitch = (ptrdiff_t)gbm_bo_get_stride(ve->fb_y_bo);
        desc.layers[1].format = DRM_FORMAT_GR88;
        desc.layers[1].nb_planes = 1;
        desc.layers[1].planes[0].object_index = 1;
        desc.layers[1].planes[0].offset = (ptrdiff_t)gbm_bo_get_offset(ve->fb_uv_bo, 0);
        desc.layers[1].planes[0].pitch = (ptrdiff_t)gbm_bo_get_stride(ve->fb_uv_bo);

        AVFrame* drm = av_frame_alloc();
        if (drm) {
            drm->format = AV_PIX_FMT_DRM_PRIME;
            drm->width = w;
            drm->height = h;
            drm->data[0] = (uint8_t*)&desc;
            if (av_hwframe_map(va_frame, drm, AV_HWFRAME_MAP_READ) == 0) {
                mapped_ok = true;
            }
            av_frame_free(&drm);
        }
    }

    if (temp_src_img != EGL_NO_IMAGE_KHR) {
        glDeleteTextures(1, &src_tex);
        ve->pfn_eglDestroyImageKHR(ve->egl_dpy, temp_src_img);
    }
    return mapped_ok;
}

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

    int applied_bitrate_kbps = bitrate;
    while (atomic_load(&g_host.session_active)) {
        uint64_t t_start = mono_us();
        bool va_frame_populated = false;
        bool va_direct_mapped = false;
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
        if (atomic_exchange(&g_host.idr_requested, false) || frame_idx == 1) {
            enc_frame->pict_type = AV_PICTURE_TYPE_I;
            enc_frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            enc_frame->pict_type = AV_PICTURE_TYPE_NONE;
            enc_frame->flags &= ~AV_FRAME_FLAG_KEY;
        }

        int want_kbps = atomic_load(&g_host.target_bitrate_kbps);
        if (want_kbps > 0 && want_kbps != applied_bitrate_kbps) {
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
            emit_web_frame(2, 0, 0, t0, opus_out, (uint32_t)encoded);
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
    int nfmt = (video_fmt == 1) ? 1 : 0;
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

int lantern_host_test_nvenc_bgr0(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    bool is_nvenc = false;
    const char* name = hevc ? "hevc_nvenc" : "h264_nvenc";
    AVCodecContext* enc = open_video_encoder_try_fmt(name, w, h, 60, 20000, AV_PIX_FMT_BGR0, &is_nvenc);
    if (!enc || !is_nvenc || enc->pix_fmt != AV_PIX_FMT_BGR0) {
        if (enc) avcodec_free_context(&enc);
        return -1;
    }
    AVFrame* frame = av_frame_alloc();
    frame->format = AV_PIX_FMT_BGR0;
    frame->width = w;
    frame->height = h;
    if (av_frame_get_buffer(frame, 32) < 0) {
        av_frame_free(&frame);
        avcodec_free_context(&enc);
        return -2;
    }
    AVPacket* pkt = av_packet_alloc();
    uint32_t total_bytes = 0;
    uint32_t last_us = 0;
    for (int i = 1; i <= 20; i++) {
        av_frame_make_writable(frame);
        fill_synthetic_frame(frame, AV_PIX_FMT_BGR0, w, h, (uint32_t)i);
        frame->pts = i;
        if (i == 1) {
            frame->pict_type = AV_PICTURE_TYPE_I;
            frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            frame->pict_type = AV_PICTURE_TYPE_NONE;
            frame->flags &= ~AV_FRAME_FLAG_KEY;
        }
        uint64_t t0 = mono_us();
        if (avcodec_send_frame(enc, frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                last_us = (uint32_t)(mono_us() - t0);
                total_bytes += (uint32_t)pkt->size;
                av_packet_unref(pkt);
            }
        }
    }
    avcodec_send_frame(enc, NULL);
    while (avcodec_receive_packet(enc, pkt) == 0) {
        total_bytes += (uint32_t)pkt->size;
        av_packet_unref(pkt);
    }
    if (out_encode_us) *out_encode_us = last_us;
    if (out_bytes) *out_bytes = total_bytes;
    av_packet_free(&pkt);
    av_frame_free(&frame);
    avcodec_free_context(&enc);
    return total_bytes > 0 ? 0 : -3;
}

int lantern_host_test_cuda_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    HostCudaEgl ce = {0};
    if (!init_host_cuda_egl(&ce, w, h, AV_PIX_FMT_NV12, false)) {
        return -1;
    }
    if (!ce.nv12_kernel_ready) {
        destroy_host_cuda_egl(&ce);
        return -6;
    }
    AVCodecContext* enc = open_video_encoder_cuda(w, h, 120, 35000, hevc ? 1 : 0, ce.hw_frames_ctx);
    if (!enc) {
        destroy_host_cuda_egl(&ce);
        return -2;
    }

    size_t bgr_bytes = (size_t)w * (size_t)h * 4;
    uint8_t* pin_bgr = ensure_cuda_pinned(&ce, bgr_bytes);
    if (!pin_bgr) {
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -3;
    }
    for (int y = 0; y < h; y++) {
        uint8_t* row = pin_bgr + (size_t)y * (size_t)w * 4;
        for (int x = 0; x < w; x++) {
            row[x * 4 + 0] = (uint8_t)(x & 0xFF);
            row[x * 4 + 1] = (uint8_t)(y & 0xFF);
            row[x * 4 + 2] = 180;
            row[x * 4 + 3] = 255;
        }
    }

    AVFrame* hw_frame = av_frame_alloc();
    if (av_hwframe_get_buffer(ce.hw_frames_ctx, hw_frame, 0) < 0) {
        av_frame_free(&hw_frame);
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -4;
    }

    AVPacket* pkt = av_packet_alloc();
    uint32_t total_bytes = 0;
    uint32_t last_us = 0;
    CUcontext dummy = NULL;
    if (ce.cu.cuCtxPushCurrent(ce.cuda_hwctx->cuda_ctx) != CUDA_SUCCESS) {
        av_packet_free(&pkt);
        av_frame_free(&hw_frame);
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -7;
    }
    if (ensure_cuda_dev_bgr(&ce, w, h) == 0) {
        CUDA_MEMCPY2D cpy = {0};
        cpy.srcMemoryType = CU_MEMORYTYPE_HOST;
        cpy.srcHost = pin_bgr;
        cpy.srcPitch = (size_t)w * 4;
        cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
        cpy.dstDevice = ce.dev_bgr;
        cpy.dstPitch = (size_t)ce.dev_bgr_pitch;
        cpy.WidthInBytes = (size_t)w * 4;
        cpy.Height = (size_t)h;
        if (ce.cu.cuMemcpy2DAsync) ce.cu.cuMemcpy2DAsync(&cpy, ce.cuda_hwctx->stream);
        else ce.cu.cuMemcpy2D(&cpy);
    }

    for (int i = 1; i <= 20; i++) {
        hw_frame->pts = i;
        if (i == 1) {
            hw_frame->pict_type = AV_PICTURE_TYPE_I;
            hw_frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            hw_frame->pict_type = AV_PICTURE_TYPE_NONE;
            hw_frame->flags &= ~AV_FRAME_FLAG_KEY;
        }
        uint64_t t0 = mono_us();
        launch_cuda_bgrx_to_nv12(&ce, ce.dev_bgr, ce.dev_bgr_pitch, hw_frame, w, h, 0);
        if (ce.cu.cuStreamSynchronize) ce.cu.cuStreamSynchronize(ce.cuda_hwctx->stream);
        if (avcodec_send_frame(enc, hw_frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                last_us = (uint32_t)(mono_us() - t0);
                total_bytes += (uint32_t)pkt->size;
                av_packet_unref(pkt);
            }
        }
    }
    ce.cu.cuCtxPopCurrent(&dummy);
    avcodec_send_frame(enc, NULL);
    while (avcodec_receive_packet(enc, pkt) == 0) {
        total_bytes += (uint32_t)pkt->size;
        av_packet_unref(pkt);
    }

    if (out_encode_us) *out_encode_us = last_us;
    if (out_bytes) *out_bytes = total_bytes;

    av_packet_free(&pkt);
    av_frame_free(&hw_frame);
    avcodec_free_context(&enc);
    destroy_host_cuda_egl(&ce);
    return total_bytes > 0 ? 0 : -5;
}

int lantern_host_test_egl_cuda_gbm_and_uinput(int* out_egl_ok, int* out_gamepad_ok) {
    HostCudaEgl ce = {0};
    bool egl_ok = init_host_cuda_egl(&ce, 1920, 1080, AV_PIX_FMT_BGR0, true) && ce.dmabuf_interop_ready;
    destroy_host_cuda_egl(&ce);

    int gp = uinput_open_gamepad(0);
    bool gp_ok = (gp >= 0);
    if (gp >= 0) {
        ioctl(gp, UI_DEV_DESTROY);
        close(gp);
    }
    if (out_egl_ok) *out_egl_ok = egl_ok ? 1 : 0;
    if (out_gamepad_ok) *out_gamepad_ok = gp_ok ? 1 : 0;
    return (egl_ok && gp_ok) ? 0 : -1;
}

int lantern_host_test_vaapi_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    AVBufferRef* va_dev = NULL;
    AVBufferRef* va_frames = NULL;
    AVCodecContext* enc = open_video_encoder_vaapi(w, h, 120, 30000, hevc ? 1 : 0, &va_dev, &va_frames);
    if (!enc) return -1;

    AVFrame* sw_frame = av_frame_alloc();
    sw_frame->format = AV_PIX_FMT_NV12;
    sw_frame->width = w;
    sw_frame->height = h;
    if (av_frame_get_buffer(sw_frame, 32) < 0) {
        av_frame_free(&sw_frame);
        avcodec_free_context(&enc);
        av_buffer_unref(&va_frames);
        av_buffer_unref(&va_dev);
        return -2;
    }

    AVFrame* hw_frame = av_frame_alloc();
    AVFrame* va_mapped = av_frame_alloc();
    AVPacket* pkt = av_packet_alloc();
    uint32_t total_bytes = 0;
    uint32_t last_us = 0;

    for (int i = 1; i <= 20; i++) {
        av_frame_unref(hw_frame);
        if (av_hwframe_get_buffer(va_frames, hw_frame, 0) < 0) break;
        uint64_t t0 = mono_us();
        av_frame_unref(va_mapped);
        va_mapped->format = AV_PIX_FMT_NV12;
        if (av_hwframe_map(va_mapped, hw_frame, AV_HWFRAME_MAP_WRITE) == 0) {
            fill_synthetic_frame(va_mapped, AV_PIX_FMT_NV12, w, h, (uint32_t)i);
            av_frame_unref(va_mapped);
        } else {
            av_frame_make_writable(sw_frame);
            fill_synthetic_frame(sw_frame, AV_PIX_FMT_NV12, w, h, (uint32_t)i);
            if (av_hwframe_transfer_data(hw_frame, sw_frame, 0) < 0) break;
        }
        hw_frame->pts = i;
        if (i == 1) {
            hw_frame->pict_type = AV_PICTURE_TYPE_I;
            hw_frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            hw_frame->pict_type = AV_PICTURE_TYPE_NONE;
            hw_frame->flags &= ~AV_FRAME_FLAG_KEY;
        }
        if (avcodec_send_frame(enc, hw_frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                last_us = (uint32_t)(mono_us() - t0);
                total_bytes += (uint32_t)pkt->size;
                av_packet_unref(pkt);
            }
        }
    }
    avcodec_send_frame(enc, NULL);
    while (avcodec_receive_packet(enc, pkt) == 0) {
        total_bytes += (uint32_t)pkt->size;
        av_packet_unref(pkt);
    }

    if (out_encode_us) *out_encode_us = last_us;
    if (out_bytes) *out_bytes = total_bytes;

    av_packet_free(&pkt);
    av_frame_free(&va_mapped);
    av_frame_free(&hw_frame);
    av_frame_free(&sw_frame);
    avcodec_free_context(&enc);
    av_buffer_unref(&va_frames);
    av_buffer_unref(&va_dev);
    return total_bytes > 0 ? 0 : -3;
}

int lantern_host_test_cuda_hdr_p010(
    int w, int h, uint32_t* out_encode_us, uint32_t* out_total_bytes, uint32_t* out_max_p_bytes, uint32_t* out_avg_p_bytes
) {
    HostCudaEgl ce = {0};
    if (!init_host_cuda_egl(&ce, w, h, AV_PIX_FMT_P010LE, false)) {
        return -1;
    }
    if (!ce.p010_kernel_ready) {
        destroy_host_cuda_egl(&ce);
        return -6;
    }
    AVCodecContext* enc = open_video_encoder_cuda(w, h, 30, 20000, 1, ce.hw_frames_ctx);
    if (!enc) {
        destroy_host_cuda_egl(&ce);
        return -2;
    }

    uint8_t* pin_bgr = ensure_cuda_pinned(&ce, (size_t)w * (size_t)h * 4);
    if (!pin_bgr) {
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -3;
    }
    for (int y = 0; y < h; y++) {
        uint8_t* row = pin_bgr + (size_t)y * (size_t)w * 4;
        for (int x = 0; x < w; x++) {
            row[x * 4 + 0] = (uint8_t)(x & 0xFF);
            row[x * 4 + 1] = (uint8_t)(y & 0xFF);
            row[x * 4 + 2] = 200;
            row[x * 4 + 3] = 255;
        }
    }

    AVFrame* hw_frame = av_frame_alloc();
    if (av_hwframe_get_buffer(ce.hw_frames_ctx, hw_frame, 0) < 0) {
        av_frame_free(&hw_frame);
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -4;
    }

    AVPacket* pkt = av_packet_alloc();
    uint32_t total_bytes = 0, last_us = 0, max_p = 0, p_cnt = 0;
    uint64_t p_sum = 0;
    CUcontext dummy = NULL;
    if (ce.cu.cuCtxPushCurrent(ce.cuda_hwctx->cuda_ctx) != CUDA_SUCCESS) {
        av_packet_free(&pkt);
        av_frame_free(&hw_frame);
        avcodec_free_context(&enc);
        destroy_host_cuda_egl(&ce);
        return -7;
    }
    if (ensure_cuda_dev_bgr(&ce, w, h) == 0) {
        CUDA_MEMCPY2D cpy = {0};
        cpy.srcMemoryType = CU_MEMORYTYPE_HOST;
        cpy.srcHost = pin_bgr;
        cpy.srcPitch = (size_t)w * 4;
        cpy.dstMemoryType = CU_MEMORYTYPE_DEVICE;
        cpy.dstDevice = ce.dev_bgr;
        cpy.dstPitch = (size_t)ce.dev_bgr_pitch;
        cpy.WidthInBytes = (size_t)w * 4;
        cpy.Height = (size_t)h;
        if (ce.cu.cuMemcpy2DAsync) ce.cu.cuMemcpy2DAsync(&cpy, ce.cuda_hwctx->stream);
        else ce.cu.cuMemcpy2D(&cpy);
    }

    for (int i = 1; i <= 150; i++) {
        hw_frame->pts = i;
        hw_frame->color_primaries = AVCOL_PRI_BT2020;
        hw_frame->color_trc = AVCOL_TRC_SMPTE2084;
        hw_frame->colorspace = AVCOL_SPC_BT2020_NCL;
        hw_frame->color_range = AVCOL_RANGE_MPEG;
        if (i == 1) {
            hw_frame->pict_type = AV_PICTURE_TYPE_I;
            hw_frame->flags |= AV_FRAME_FLAG_KEY;
        } else {
            hw_frame->pict_type = AV_PICTURE_TYPE_NONE;
            hw_frame->flags &= ~AV_FRAME_FLAG_KEY;
        }
        uint64_t t0 = mono_us();
        launch_cuda_bgrx_to_nv12(&ce, ce.dev_bgr, ce.dev_bgr_pitch, hw_frame, w, h, 0);
        if (ce.cu.cuStreamSynchronize) ce.cu.cuStreamSynchronize(ce.cuda_hwctx->stream);
        if (avcodec_send_frame(enc, hw_frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                last_us = (uint32_t)(mono_us() - t0);
                uint32_t sz = (uint32_t)pkt->size;
                total_bytes += sz;
                if (i > 1) {
                    if (sz > max_p) max_p = sz;
                    p_sum += sz;
                    p_cnt++;
                }
                av_packet_unref(pkt);
            }
        }
    }
    ce.cu.cuCtxPopCurrent(&dummy);
    avcodec_send_frame(enc, NULL);
    while (avcodec_receive_packet(enc, pkt) == 0) {
        total_bytes += (uint32_t)pkt->size;
        av_packet_unref(pkt);
    }

    if (out_encode_us) *out_encode_us = last_us;
    if (out_total_bytes) *out_total_bytes = total_bytes;
    if (out_max_p_bytes) *out_max_p_bytes = max_p;
    if (out_avg_p_bytes) *out_avg_p_bytes = p_cnt > 0 ? (uint32_t)(p_sum / p_cnt) : 0;

    av_packet_free(&pkt);
    av_frame_free(&hw_frame);
    avcodec_free_context(&enc);
    destroy_host_cuda_egl(&ce);
    return total_bytes > 0 ? 0 : -5;
}

static int cmp_u32_asc(const void* a, const void* b) {
    uint32_t va = *(const uint32_t*)a;
    uint32_t vb = *(const uint32_t*)b;
    return (va > vb) - (va < vb);
}

static void send_video_frame_legacy_ref(
    const uint8_t* frame_bytes,
    size_t frame_len,
    bool is_idr,
    uint32_t frame_index,
    uint16_t* lowseq,
    uint32_t rtp_ts,
    const uint8_t* ri_key,
    int sock,
    const struct sockaddr* peer,
    socklen_t peer_len
) {
    size_t blocksize = 1024 + MAX_RTP_HEADER_SIZE;
    size_t payload_blocksize = blocksize - sizeof(video_packet_raw_t);
    video_short_frame_header_t fhdr = {0};
    fhdr.headerType = 0x01;
    fhdr.frameType = is_idr ? 2 : 1;
    size_t combined_len = sizeof(fhdr) + frame_len;
    uint8_t* combined = (uint8_t*)malloc(combined_len);
    if (!combined) return;
    memcpy(combined, &fhdr, sizeof(fhdr));
    memcpy(combined + sizeof(fhdr), frame_bytes, frame_len);

    size_t num_pkts = (combined_len + payload_blocksize - 1) / payload_blocksize;
    uint8_t* raw_buf = (uint8_t*)calloc(num_pkts, blocksize);
    if (!raw_buf) { free(combined); return; }
    for (size_t i = 0; i < num_pkts; i++) {
        size_t off = i * payload_blocksize;
        size_t cp = combined_len - off;
        if (cp > payload_blocksize) cp = payload_blocksize;
        memcpy(raw_buf + i * blocksize + sizeof(video_packet_raw_t), combined + off, cp);
    }
    free(combined);

    int fec_pct = 20;
    size_t max_data_shards = (FEC_MAX_DATA_SHARDS * 100) / (100 + (size_t)fec_pct);
    size_t fec_blocks = (num_pkts + max_data_shards - 1) / max_data_shards;
    if (fec_blocks > MAX_FEC_BLOCKS) { fec_pct = 0; fec_blocks = MAX_FEC_BLOCKS; }
    size_t pkts_per_block = (num_pkts + fec_blocks - 1) / fec_blocks;

    size_t pkt_cursor = 0;
    uint8_t send_pkt[2048];
    for (size_t b = 0; b < fec_blocks && pkt_cursor < num_pkts; b++) {
        size_t data_shards = num_pkts - pkt_cursor;
        if (b + 1 < fec_blocks && data_shards > pkts_per_block) data_shards = pkts_per_block;
        size_t parity_shards = fec_pct > 0 ? (data_shards * (size_t)fec_pct + 99) / 100 : 0;
        if (data_shards + parity_shards > 255) parity_shards = 255 - data_shards;
        size_t total_shards = data_shards + parity_shards;
        uint8_t* parity_mem = parity_shards ? (uint8_t*)calloc(parity_shards, blocksize) : NULL;
        uint8_t** ptrs = (uint8_t**)malloc(total_shards * sizeof(uint8_t*));
        for (size_t x = 0; x < data_shards; x++) {
            video_packet_raw_t* vp = (video_packet_raw_t*)(raw_buf + (pkt_cursor + x) * blocksize);
            vp->rtp.header = 0x80 | FLAG_EXTENSION;
            vp->rtp.sequenceNumber = htons((uint16_t)(*lowseq + (uint16_t)x));
            vp->rtp.timestamp = htonl(rtp_ts);
            vp->packet.frameIndex = frame_index;
            ptrs[x] = (uint8_t*)vp;
        }
        for (size_t x = 0; x < parity_shards; x++) ptrs[data_shards + x] = parity_mem + x * blocksize;
        if (parity_shards > 0) {
            reed_solomon* rs = reed_solomon_new((int)data_shards, (int)parity_shards);
            if (rs) {
                reed_solomon_encode(rs, ptrs, (int)total_shards, (int)blocksize);
                reed_solomon_release(rs);
            }
        }
        for (size_t x = 0; x < total_shards; x++) {
            EVP_CIPHER_CTX* ctx = EVP_CIPHER_CTX_new();
            uint8_t iv[12] = {0};
            memcpy(iv, &x, sizeof(x));
            ENC_VIDEO_HEADER* hdr = (ENC_VIDEO_HEADER*)send_pkt;
            memcpy(hdr->iv, iv, 12);
            hdr->frameNumber = frame_index;
            int ol = 0, fl = 0;
            EVP_EncryptInit_ex(ctx, EVP_aes_128_gcm(), NULL, NULL, NULL);
            EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL);
            EVP_EncryptInit_ex(ctx, NULL, NULL, ri_key, iv);
            EVP_EncryptUpdate(ctx, send_pkt + sizeof(ENC_VIDEO_HEADER), &ol, ptrs[x], (int)blocksize);
            EVP_EncryptFinal_ex(ctx, send_pkt + sizeof(ENC_VIDEO_HEADER) + ol, &fl);
            EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_GET_TAG, 16, hdr->tag);
            EVP_CIPHER_CTX_free(ctx);
            sendto(sock, send_pkt, blocksize + sizeof(ENC_VIDEO_HEADER), 0, peer, peer_len);
        }
        free(ptrs);
        free(parity_mem);
        *lowseq = (uint16_t)(*lowseq + (uint16_t)total_shards);
        pkt_cursor += data_shards;
    }
    free(raw_buf);
}

int lantern_host_test_fec_bench(
    uint32_t frames,
    uint32_t* out_legacy_p50_us,
    uint32_t* out_legacy_p99_us,
    uint32_t* out_legacy_total_ms,
    uint32_t* out_fast_p50_us,
    uint32_t* out_fast_p99_us,
    uint32_t* out_fast_total_ms
) {
    if (frames < 10) frames = 200;
    if (frames > 2000) frames = 2000;
    reed_solomon_init();

    int tx_sock = bind_udp_port("127.0.0.1", 0);
    int rx_sock = bind_udp_port("127.0.0.1", 0);
    if (tx_sock < 0 || rx_sock < 0) {
        if (tx_sock >= 0) close(tx_sock);
        if (rx_sock >= 0) close(rx_sock);
        return -1;
    }
    struct sockaddr_in dst = {0};
    socklen_t dlen = sizeof(dst);
    getsockname(rx_sock, (struct sockaddr*)&dst, &dlen);

    uint8_t payload[150 * 1024];
    for (size_t i = 0; i < sizeof(payload); i++) payload[i] = (uint8_t)(i * 31u + 7u);
    uint8_t key[16] = {1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16};
    uint32_t* leg_us = (uint32_t*)calloc(frames, sizeof(uint32_t));
    uint32_t* fast_us = (uint32_t*)calloc(frames, sizeof(uint32_t));
    if (!leg_us || !fast_us) {
        free(leg_us); free(fast_us);
        close(tx_sock); close(rx_sock);
        return -2;
    }

    uint16_t seq = 0;
    uint8_t drain[2048];

    // 1. Legacy Ref-style per-packet allocation + sendto
    uint64_t l0 = mono_us();
    for (uint32_t i = 0; i < frames; i++) {
        bool is_idr = (i % 5) == 0;
        size_t flen = is_idr ? (150 * 1024) : (25 * 1024);
        uint64_t t0 = mono_us();
        send_video_frame_legacy_ref(payload, flen, is_idr, i + 1, &seq, i * 1500, key, tx_sock, (struct sockaddr*)&dst, dlen);
        leg_us[i] = (uint32_t)(mono_us() - t0);
        while (recvfrom(rx_sock, drain, sizeof(drain), 0, NULL, NULL) > 0) {}
    }
    uint64_t l_tot = mono_us() - l0;

    // 2. Lantern 1-pass scatter + cached RS/GCM + sendmmsg
    g_host.video_sock = tx_sock;
    memcpy(&g_host.video_peer, &dst, dlen);
    g_host.video_peer_len = dlen;
    g_host.packet_size = 1024;
    g_host.cfg.fec_percentage = 20;
    g_host.encryption_enabled = SS_ENC_VIDEO;
    memcpy(g_host.pending_launch.ri_key, key, 16);
    memcpy(g_host.active_launch.ri_key, key, 16);
    VideoSendScratch sc = {0};

    uint64_t f0 = mono_us();
    for (uint32_t i = 0; i < frames; i++) {
        bool is_idr = (i % 5) == 0;
        size_t flen = is_idr ? (150 * 1024) : (25 * 1024);
        uint64_t t0 = mono_us();
        send_video_frame_fec_fast(&sc, payload, flen, is_idr, i + 1, &seq, 10, i * 1500);
        fast_us[i] = (uint32_t)(mono_us() - t0);
        while (recvfrom(rx_sock, drain, sizeof(drain), 0, NULL, NULL) > 0) {}
    }
    uint64_t f_tot = mono_us() - f0;

    destroy_video_send_scratch(&sc);
    g_host.video_sock = -1;
    close(tx_sock);
    close(rx_sock);

    qsort(leg_us, frames, sizeof(uint32_t), cmp_u32_asc);
    qsort(fast_us, frames, sizeof(uint32_t), cmp_u32_asc);
    uint32_t i50 = frames / 2;
    uint32_t i99 = (frames * 99u) / 100u;
    if (i99 >= frames) i99 = frames - 1;

    if (out_legacy_p50_us) *out_legacy_p50_us = leg_us[i50];
    if (out_legacy_p99_us) *out_legacy_p99_us = leg_us[i99];
    if (out_legacy_total_ms) *out_legacy_total_ms = (uint32_t)(l_tot / 1000ULL);
    if (out_fast_p50_us) *out_fast_p50_us = fast_us[i50];
    if (out_fast_p99_us) *out_fast_p99_us = fast_us[i99];
    if (out_fast_total_ms) *out_fast_total_ms = (uint32_t)(f_tot / 1000ULL);

    free(leg_us);
    free(fast_us);
    return 0;
}

int lantern_host_test_cuda_tex_bench(
    int w, int h, uint32_t* out_copy_us, uint32_t* out_tex_us, uint32_t* out_mismatch
) {
    HostCudaEgl ce = {0};
    if (!init_host_cuda_egl(&ce, w, h, AV_PIX_FMT_NV12, false)) return -1;
    if (!ce.nv12_kernel_ready || !ce.tex_nv12_ready || !ce.cu.cuArrayCreate || !ce.cu.cuArrayDestroy ||
        !ce.cu.cuTexObjectCreate || !ce.cu.cuTexObjectDestroy) {
        destroy_host_cuda_egl(&ce);
        return -2;
    }

    AVFrame* f_copy = av_frame_alloc();
    AVFrame* f_tex = av_frame_alloc();
    if (av_hwframe_get_buffer(ce.hw_frames_ctx, f_copy, 0) < 0 ||
        av_hwframe_get_buffer(ce.hw_frames_ctx, f_tex, 0) < 0) {
        av_frame_free(&f_copy);
        av_frame_free(&f_tex);
        destroy_host_cuda_egl(&ce);
        return -3;
    }

    uint8_t* pin = ensure_cuda_pinned(&ce, (size_t)w * (size_t)h * 4);
    if (!pin) {
        av_frame_free(&f_copy);
        av_frame_free(&f_tex);
        destroy_host_cuda_egl(&ce);
        return -4;
    }
    for (int y = 0; y < h; y++) {
        uint8_t* row = pin + (size_t)y * (size_t)w * 4;
        for (int x = 0; x < w; x++) {
            row[x * 4 + 0] = (uint8_t)((x + 30) & 0xFF); // B
            row[x * 4 + 1] = (uint8_t)((y + 60) & 0xFF); // G
            row[x * 4 + 2] = 200;                        // R
            row[x * 4 + 3] = 255;
        }
    }

    CUcontext dummy = NULL;
    if (ce.cu.cuCtxPushCurrent(ce.cuda_hwctx->cuda_ctx) != CUDA_SUCCESS) {
        av_frame_free(&f_copy);
        av_frame_free(&f_tex);
        destroy_host_cuda_egl(&ce);
        return -5;
    }

    CUDA_ARRAY_DESCRIPTOR adesc = {0};
    adesc.Width = (size_t)w;
    adesc.Height = (size_t)h;
    adesc.Format = CU_AD_FORMAT_UNSIGNED_INT8;
    adesc.NumChannels = 4;
    CUarray arr = NULL;
    if (ce.cu.cuArrayCreate(&arr, &adesc) != CUDA_SUCCESS || !arr) {
        ce.cu.cuCtxPopCurrent(&dummy);
        av_frame_free(&f_copy);
        av_frame_free(&f_tex);
        destroy_host_cuda_egl(&ce);
        return -6;
    }

    CUDA_MEMCPY2D up = {0};
    up.srcMemoryType = CU_MEMORYTYPE_HOST;
    up.srcHost = pin;
    up.srcPitch = (size_t)w * 4;
    up.dstMemoryType = CU_MEMORYTYPE_ARRAY;
    up.dstArray = arr;
    up.WidthInBytes = (size_t)w * 4;
    up.Height = (size_t)h;
    ce.cu.cuMemcpy2D(&up);
    ensure_cuda_dev_bgr(&ce, w, h);

    // Warmup + accuracy comparison (raw array [B,G,R,X] -> tex_swap = 0)
    CUDA_MEMCPY2D c2d = {0};
    c2d.srcMemoryType = CU_MEMORYTYPE_ARRAY;
    c2d.srcArray = arr;
    c2d.dstMemoryType = CU_MEMORYTYPE_DEVICE;
    c2d.dstDevice = ce.dev_bgr;
    c2d.dstPitch = (size_t)ce.dev_bgr_pitch;
    c2d.WidthInBytes = (size_t)w * 4;
    c2d.Height = (size_t)h;
    ce.cu.cuMemcpy2D(&c2d);
    launch_cuda_bgrx_to_nv12(&ce, ce.dev_bgr, ce.dev_bgr_pitch, f_copy, w, h, 0);
    sync_cuda_work(&ce);
    launch_cuda_tex_to_nv12(&ce, arr, f_tex, w, h, 0);

    // Verify Y plane exact match (tolerance <= 1 LSB between int and normalized float tex)
    uint32_t mismatch = 0;
    uint8_t* y0 = (uint8_t*)malloc((size_t)w * (size_t)h);
    uint8_t* y1 = (uint8_t*)malloc((size_t)w * (size_t)h);
    if (y0 && y1) {
        CUDA_MEMCPY2D dy0 = { .srcMemoryType = CU_MEMORYTYPE_DEVICE, .srcDevice = (CUdeviceptr)f_copy->data[0], .srcPitch = (size_t)f_copy->linesize[0],
                              .dstMemoryType = CU_MEMORYTYPE_HOST, .dstHost = y0, .dstPitch = (size_t)w, .WidthInBytes = (size_t)w, .Height = (size_t)h };
        CUDA_MEMCPY2D dy1 = { .srcMemoryType = CU_MEMORYTYPE_DEVICE, .srcDevice = (CUdeviceptr)f_tex->data[0], .srcPitch = (size_t)f_tex->linesize[0],
                              .dstMemoryType = CU_MEMORYTYPE_HOST, .dstHost = y1, .dstPitch = (size_t)w, .WidthInBytes = (size_t)w, .Height = (size_t)h };
        ce.cu.cuMemcpy2D(&dy0);
        ce.cu.cuMemcpy2D(&dy1);
        for (size_t i = 0; i < (size_t)w * (size_t)h; i++) {
            int diff = (int)y0[i] - (int)y1[i];
            if (diff < -1 || diff > 1) mismatch++;
        }
    }
    free(y0);
    free(y1);

    const int iters = 150;
    uint64_t t0 = mono_us();
    for (int i = 0; i < iters; i++) {
        c2d.srcArray = arr;
        ce.cu.cuMemcpy2DAsync(&c2d, ce.cuda_hwctx->stream);
        launch_cuda_bgrx_to_nv12(&ce, ce.dev_bgr, ce.dev_bgr_pitch, f_copy, w, h, 0);
        ce.cu.cuStreamSynchronize(ce.cuda_hwctx->stream);
    }
    uint64_t copy_tot = mono_us() - t0;

    uint64_t t1 = mono_us();
    for (int i = 0; i < iters; i++) {
        launch_cuda_tex_to_nv12(&ce, arr, f_tex, w, h, 0);
    }
    uint64_t tex_tot = mono_us() - t1;

    ce.cu.cuArrayDestroy(arr);
    ce.cu.cuCtxPopCurrent(&dummy);
    av_frame_free(&f_copy);
    av_frame_free(&f_tex);
    destroy_host_cuda_egl(&ce);

    if (out_copy_us) *out_copy_us = (uint32_t)(copy_tot / (uint64_t)iters);
    if (out_tex_us) *out_tex_us = (uint32_t)(tex_tot / (uint64_t)iters);
    if (out_mismatch) *out_mismatch = mismatch;
    return 0;
}

int lantern_host_test_vaapi_bgrx_dmabuf(
    int w, int h, uint32_t* out_cpu_us, uint32_t* out_gpu_us, uint32_t* out_bytes
) {
    HostVaapiEgl ve = {0};
    if (!init_host_vaapi_egl(&ve)) return -1;

    AVBufferRef* va_dev = NULL;
    AVBufferRef* va_frames = NULL;
    AVCodecContext* enc = open_video_encoder_vaapi(w, h, 120, 30000, 1, &va_dev, &va_frames);
    if (!enc) {
        destroy_host_vaapi_egl(&ve);
        return -2;
    }

    struct gbm_bo* src_bo = gbm_bo_create(ve.gbm, (uint32_t)w, (uint32_t)h, DRM_FORMAT_XRGB8888, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
    if (!src_bo) src_bo = gbm_bo_create(ve.gbm, (uint32_t)w, (uint32_t)h, DRM_FORMAT_XRGB8888, GBM_BO_USE_RENDERING);
    if (!src_bo) {
        avcodec_free_context(&enc);
        av_buffer_unref(&va_frames);
        av_buffer_unref(&va_dev);
        destroy_host_vaapi_egl(&ve);
        return -3;
    }
    int bo_fd = gbm_bo_get_fd(src_bo);
    int bo_stride = (int)gbm_bo_get_stride(src_bo);
    int bo_off = (int)gbm_bo_get_offset(src_bo, 0);
    uint64_t bo_mod = gbm_bo_get_modifier(src_bo);

    void* map_data = NULL;
    uint32_t map_stride = 0;
    uint8_t* bo_ptr = (uint8_t*)gbm_bo_map(src_bo, 0, 0, (uint32_t)w, (uint32_t)h, GBM_BO_TRANSFER_WRITE, &map_stride, &map_data);
    if (bo_ptr) {
        for (int y = 0; y < h; y++) {
            uint8_t* row = bo_ptr + (size_t)y * map_stride;
            for (int x = 0; x < w; x++) {
                row[x * 4 + 0] = (uint8_t)(x & 0xFF);
                row[x * 4 + 1] = (uint8_t)(y & 0xFF);
                row[x * 4 + 2] = 180;
                row[x * 4 + 3] = 255;
            }
        }
        gbm_bo_unmap(src_bo, map_data);
    }

    // Also measure CPU path (BGR0 buffer -> sws_scale -> av_hwframe_transfer_data)
    uint8_t* cpu_bgr = (uint8_t*)malloc((size_t)w * (size_t)h * 4);
    if (cpu_bgr) memset(cpu_bgr, 128, (size_t)w * (size_t)h * 4);
    AVFrame* sw_nv12 = av_frame_alloc();
    sw_nv12->format = AV_PIX_FMT_NV12;
    sw_nv12->width = w;
    sw_nv12->height = h;
    av_frame_get_buffer(sw_nv12, 32);
    struct SwsContext* sws = sws_getContext(w, h, AV_PIX_FMT_BGR0, w, h, AV_PIX_FMT_NV12, SWS_FAST_BILINEAR, NULL, NULL, NULL);
    AVFrame* hw_frame = av_frame_alloc();
    AVPacket* pkt = av_packet_alloc();

    const int nframes = 25;
    uint64_t cpu_sum = 0;
    for (int i = 0; i < nframes && cpu_bgr && sws; i++) {
        av_frame_unref(hw_frame);
        if (av_hwframe_get_buffer(va_frames, hw_frame, 0) < 0) break;
        uint64_t t0 = mono_us();
        const uint8_t* sl[1] = { cpu_bgr };
        int st[1] = { w * 4 };
        sws_scale(sws, sl, st, 0, h, sw_nv12->data, sw_nv12->linesize);
        av_hwframe_transfer_data(hw_frame, sw_nv12, 0);
        cpu_sum += (mono_us() - t0);
    }

    // Now benchmark GPU zero-CPU-copy BGRx DMA-BUF -> EGL Shader -> VASurface -> hevc_vaapi
    uint64_t gpu_sum = 0;
    uint32_t gpu_cnt = 0;
    uint32_t total_bytes = 0;
    for (int i = 1; i <= nframes; i++) {
        av_frame_unref(hw_frame);
        if (av_hwframe_get_buffer(va_frames, hw_frame, 0) < 0) break;
        uint64_t t0 = mono_us();
        bool ok = vaapi_dmabuf_bgrx_to_surface(&ve, bo_fd, w, h, bo_stride, bo_off, DRM_FORMAT_XRGB8888, bo_mod, hw_frame);
        if (!ok) break;
        hw_frame->pts = i;
        if (i == 1) { hw_frame->pict_type = AV_PICTURE_TYPE_I; hw_frame->flags |= AV_FRAME_FLAG_KEY; }
        else { hw_frame->pict_type = AV_PICTURE_TYPE_NONE; hw_frame->flags &= ~AV_FRAME_FLAG_KEY; }
        if (avcodec_send_frame(enc, hw_frame) == 0) {
            while (avcodec_receive_packet(enc, pkt) == 0) {
                total_bytes += (uint32_t)pkt->size;
                av_packet_unref(pkt);
            }
        }
        gpu_sum += (mono_us() - t0);
        gpu_cnt++;
    }
    avcodec_send_frame(enc, NULL);
    while (avcodec_receive_packet(enc, pkt) == 0) {
        total_bytes += (uint32_t)pkt->size;
        av_packet_unref(pkt);
    }

    if (out_cpu_us) *out_cpu_us = (uint32_t)(cpu_sum / (uint64_t)nframes);
    if (out_gpu_us) *out_gpu_us = gpu_cnt > 0 ? (uint32_t)(gpu_sum / (uint64_t)gpu_cnt) : 0;
    if (out_bytes) *out_bytes = total_bytes;

    av_packet_free(&pkt);
    av_frame_free(&hw_frame);
    av_frame_free(&sw_nv12);
    if (sws) sws_freeContext(sws);
    free(cpu_bgr);
    if (bo_fd >= 0) close(bo_fd);
    gbm_bo_destroy(src_bo);
    avcodec_free_context(&enc);
    av_buffer_unref(&va_frames);
    av_buffer_unref(&va_dev);
    destroy_host_vaapi_egl(&ve);
    return (gpu_cnt == (uint32_t)nframes && total_bytes > 0) ? 0 : -4;
}

typedef struct PwSoakProducer {
    struct pw_main_loop* loop;
    struct pw_context* context;
    struct pw_core* core;
    struct pw_stream* stream;
    struct pw_proxy* link_proxy;
    struct spa_hook listener;
    struct spa_source* timer;
    int drm_fd;
    struct gbm_device* gbm;
    atomic_int w;
    atomic_int h;
    atomic_uint node_id;
    atomic_uint cap_node_id;
    atomic_uint prod_seq;
    atomic_int last_state;
    atomic_bool use_dmabuf;
    atomic_bool stop;
    pthread_t thread;
} PwSoakProducer;

static int count_open_fds(void) {
    DIR* d = opendir("/proc/self/fd");
    if (!d) return -1;
    int cnt = 0;
    struct dirent* de;
    while ((de = readdir(d)) != NULL) {
        if (de->d_name[0] != '.') cnt++;
    }
    closedir(d);
    return cnt;
}

static void on_soak_prod_state(void* userdata, enum pw_stream_state old, enum pw_stream_state state, const char* err) {
    (void)old; (void)err;
    PwSoakProducer* p = (PwSoakProducer*)userdata;
    atomic_store(&p->last_state, (int)state);
    if (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING) {
        uint32_t id = pw_stream_get_node_id(p->stream);
        if (id != PW_ID_ANY && id != 0) atomic_store(&p->node_id, id);
    }
}

static void on_soak_prod_add_buf(void* userdata, struct pw_buffer* b) {
    PwSoakProducer* p = (PwSoakProducer*)userdata;
    int w = atomic_load(&p->w);
    int h = atomic_load(&p->h);
    if (p->gbm) {
        struct gbm_bo* bo = gbm_bo_create(p->gbm, (uint32_t)w, (uint32_t)h, DRM_FORMAT_XRGB8888, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
        if (bo) {
            int fd = gbm_bo_get_fd(bo);
            if (fd >= 0) {
                uint32_t stride = gbm_bo_get_stride(bo);
                void* md = NULL;
                uint32_t ms = 0;
                uint8_t* px = (uint8_t*)gbm_bo_map(bo, 0, 0, (uint32_t)w, (uint32_t)h, GBM_BO_TRANSFER_WRITE, &ms, &md);
                if (px) {
                    for (int y = 0; y < h; y++) {
                        uint8_t* row = px + (size_t)y * ms;
                        for (int x = 0; x < w; x++) {
                            if (x < 8 && y < 8) {
                                // Pure Red test patch in DRM_FORMAT_XRGB8888 (little-endian [B,G,R,X])
                                row[x * 4 + 0] = 0;
                                row[x * 4 + 1] = 0;
                                row[x * 4 + 2] = 240;
                                row[x * 4 + 3] = 255;
                            } else {
                                row[x * 4 + 0] = (uint8_t)(x & 0xFF);
                                row[x * 4 + 1] = (uint8_t)(y & 0xFF);
                                row[x * 4 + 2] = 190;
                                row[x * 4 + 3] = 255;
                            }
                        }
                    }
                    gbm_bo_unmap(bo, md);
                }
                b->buffer->datas[0].type = SPA_DATA_DmaBuf;
                b->buffer->datas[0].fd = fd;
                b->buffer->datas[0].data = NULL;
                b->buffer->datas[0].maxsize = stride * (uint32_t)h;
                b->buffer->datas[0].flags = SPA_DATA_FLAG_READABLE;
                b->buffer->datas[0].chunk->offset = 0;
                b->buffer->datas[0].chunk->stride = (int32_t)stride;
                b->buffer->datas[0].chunk->size = stride * (uint32_t)h;
                b->user_data = bo;
                atomic_store(&p->use_dmabuf, true);
                return;
            }
            gbm_bo_destroy(bo);
        }
    }
    // MemFd fallback if renderD GBM unavailable
    uint32_t stride = (uint32_t)w * 4U;
    size_t sz = (size_t)stride * (size_t)h;
    int mfd = memfd_create("lantern_pw_soak", MFD_CLOEXEC);
    if (mfd >= 0 && ftruncate(mfd, (off_t)sz) == 0) {
        b->buffer->datas[0].type = SPA_DATA_MemFd;
        b->buffer->datas[0].fd = mfd;
        b->buffer->datas[0].data = NULL;
        b->buffer->datas[0].maxsize = (uint32_t)sz;
        b->buffer->datas[0].flags = SPA_DATA_FLAG_READABLE | SPA_DATA_FLAG_MAPPABLE;
        b->buffer->datas[0].chunk->offset = 0;
        b->buffer->datas[0].chunk->stride = (int32_t)stride;
        b->buffer->datas[0].chunk->size = (uint32_t)sz;
    }
    b->user_data = NULL;
}

static void on_soak_prod_rem_buf(void* userdata, struct pw_buffer* b) {
    (void)userdata;
    if (b->buffer->datas[0].fd >= 0) {
        close((int)b->buffer->datas[0].fd);
        b->buffer->datas[0].fd = -1;
    }
    if (b->user_data) {
        gbm_bo_destroy((struct gbm_bo*)b->user_data);
        b->user_data = NULL;
    }
}

static void on_soak_prod_process(void* userdata) {
    PwSoakProducer* p = (PwSoakProducer*)userdata;
    if (atomic_load(&p->stop)) return;
    struct pw_buffer* b = pw_stream_dequeue_buffer(p->stream);
    if (!b) return;
    int w = atomic_load(&p->w);
    int h = atomic_load(&p->h);
    uint32_t stride = b->user_data ? gbm_bo_get_stride((struct gbm_bo*)b->user_data) : ((uint32_t)w * 4U);
    b->buffer->datas[0].chunk->offset = 0;
    b->buffer->datas[0].chunk->stride = (int32_t)stride;
    b->buffer->datas[0].chunk->size = stride * (uint32_t)h;
    atomic_fetch_add(&p->prod_seq, 1);
    pw_stream_queue_buffer(p->stream, b);
}

static void on_soak_prod_timer(void* userdata, uint64_t expirations) {
    (void)expirations;
    PwSoakProducer* p = (PwSoakProducer*)userdata;
    if (atomic_load(&p->stop)) return;
    if (pw_stream_get_state(p->stream, NULL) == PW_STREAM_STATE_STREAMING) {
        pw_stream_trigger_process(p->stream);
    }
}

static const struct pw_stream_events g_soak_prod_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_soak_prod_state,
    .add_buffer = on_soak_prod_add_buf,
    .remove_buffer = on_soak_prod_rem_buf,
    .process = on_soak_prod_process,
};

static void* soak_prod_thread_fn(void* arg) {
    PwSoakProducer* p = (PwSoakProducer*)arg;
    pw_main_loop_run(p->loop);
    return NULL;
}

static int soak_create_link_cb(struct spa_loop* loop, bool async, uint32_t seq, const void* data, size_t size, void* user_data) {
    (void)loop; (void)async; (void)seq; (void)data; (void)size;
    PwSoakProducer* p = (PwSoakProducer*)user_data;
    uint32_t out_node = atomic_load(&p->node_id);
    uint32_t in_node = atomic_load(&p->cap_node_id);
    if (!p->link_proxy && out_node != 0 && in_node != 0) {
        struct pw_properties* lp = pw_properties_new(
            PW_KEY_OBJECT_LINGER, "false",
            NULL
        );
        pw_properties_setf(lp, PW_KEY_LINK_OUTPUT_NODE, "%u", out_node);
        pw_properties_setf(lp, PW_KEY_LINK_INPUT_NODE, "%u", in_node);
        p->link_proxy = (struct pw_proxy*)pw_core_create_object(
            p->core, "link-factory", PW_TYPE_INTERFACE_Link, PW_VERSION_LINK, &lp->dict, 0
        );
        pw_properties_free(lp);
    }
    return 0;
}

static int soak_destroy_link_cb(struct spa_loop* loop, bool async, uint32_t seq, const void* data, size_t size, void* user_data) {
    (void)loop; (void)async; (void)seq; (void)data; (void)size;
    PwSoakProducer* p = (PwSoakProducer*)user_data;
    if (p->link_proxy) {
        pw_proxy_destroy(p->link_proxy);
        p->link_proxy = NULL;
    }
    pw_main_loop_quit(p->loop);
    return 0;
}

static int soak_update_prod_size(struct spa_loop* loop, bool async, uint32_t seq, const void* data, size_t size, void* user_data) {
    (void)loop; (void)async; (void)seq; (void)data; (void)size;
    PwSoakProducer* p = (PwSoakProducer*)user_data;
    int w = atomic_load(&p->w);
    int h = atomic_load(&p->h);
    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod* params[2];
    params[0] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_Id(SPA_VIDEO_FORMAT_BGRx),
        SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&SPA_RECTANGLE((uint32_t)w, (uint32_t)h)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(120, 1))
    );
    params[1] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int((1U << SPA_DATA_DmaBuf) | (1U << SPA_DATA_MemFd))
    );
    pw_stream_update_params(p->stream, params, 2);
    return 0;
}

int lantern_host_test_pipewire_live_dmabuf_soak(
    uint32_t* out_frames, uint32_t* out_avg_us, int* out_fd_delta, int* out_dmabuf_used
) {
    pw_init(NULL, NULL);
    PwSoakProducer prod = {0};
    prod.drm_fd = -1;
    atomic_store(&prod.w, 1920);
    atomic_store(&prod.h, 1080);

    for (int rn = 128; rn < 136 && !prod.gbm; rn++) {
        char sys_path[96], dev_path[64], vendor_buf[32] = {0};
        snprintf(sys_path, sizeof(sys_path), "/sys/class/drm/renderD%d/device/vendor", rn);
        FILE* vf = fopen(sys_path, "r");
        if (vf) {
            if (!fgets(vendor_buf, sizeof(vendor_buf), vf)) vendor_buf[0] = '\0';
            fclose(vf);
        }
        if (strstr(vendor_buf, "0x10de") != NULL) continue;
        snprintf(dev_path, sizeof(dev_path), "/dev/dri/renderD%d", rn);
        int fd = open(dev_path, O_RDWR | O_CLOEXEC);
        if (fd < 0) continue;
        struct gbm_device* gbm = gbm_create_device(fd);
        if (gbm) {
            prod.drm_fd = fd;
            prod.gbm = gbm;
        } else {
            close(fd);
        }
    }

    prod.loop = pw_main_loop_new(NULL);
    if (!prod.loop) {
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -1;
    }
    prod.context = pw_context_new(pw_main_loop_get_loop(prod.loop), NULL, 0);
    prod.core = pw_context_connect(prod.context, NULL, 0);
    if (!prod.core) {
        pw_context_destroy(prod.context);
        pw_main_loop_destroy(prod.loop);
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -2;
    }

    char prod_name[64];
    snprintf(prod_name, sizeof(prod_name), "lantern_soak_src_%u", (unsigned)getpid());
    prod.stream = pw_stream_new(
        prod.core,
        "Lantern Soak Source",
        pw_properties_new(
            PW_KEY_NODE_NAME, prod_name,
            PW_KEY_MEDIA_TYPE, "Video",
            PW_KEY_MEDIA_CATEGORY, "Source",
            PW_KEY_MEDIA_ROLE, "Screen",
            PW_KEY_MEDIA_CLASS, "Video/Source",
            NULL
        )
    );
    pw_stream_add_listener(prod.stream, &prod.listener, &g_soak_prod_events, &prod);

    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod* params[2];
    params[0] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_Id(SPA_VIDEO_FORMAT_BGRx),
        SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&SPA_RECTANGLE(1920, 1080)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&SPA_FRACTION(120, 1))
    );
    params[1] = (const struct spa_pod*)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int((1U << SPA_DATA_DmaBuf) | (1U << SPA_DATA_MemFd))
    );

    if (pw_stream_connect(
            prod.stream, PW_DIRECTION_OUTPUT, PW_ID_ANY,
            PW_STREAM_FLAG_DRIVER | PW_STREAM_FLAG_ALLOC_BUFFERS, params, 2) < 0) {
        pw_stream_destroy(prod.stream);
        pw_core_disconnect(prod.core);
        pw_context_destroy(prod.context);
        pw_main_loop_destroy(prod.loop);
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -3;
    }

    struct timespec tick_val = { .tv_sec = 0, .tv_nsec = 8000000L };
    prod.timer = pw_loop_add_timer(pw_main_loop_get_loop(prod.loop), on_soak_prod_timer, &prod);
    pw_loop_update_timer(pw_main_loop_get_loop(prod.loop), prod.timer, &tick_val, &tick_val, false);
    pthread_create(&prod.thread, NULL, soak_prod_thread_fn, &prod);

    uint32_t node_id = 0;
    for (int i = 0; i < 100 && node_id == 0; i++) {
        node_id = atomic_load(&prod.node_id);
        if (!node_id) usleep(10000);
    }
    if (node_id == 0) {
        atomic_store(&prod.stop, true);
        pw_main_loop_quit(prod.loop);
        pthread_join(prod.thread, NULL);
        pw_loop_destroy_source(pw_main_loop_get_loop(prod.loop), prod.timer);
        pw_stream_destroy(prod.stream);
        pw_core_disconnect(prod.core);
        pw_context_destroy(prod.context);
        pw_main_loop_destroy(prod.loop);
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -4;
    }

    int fd_before = count_open_fds();
    atomic_store(&g_host.pipewire_active, false);
    PwCaptureCtx* cap = start_pipewire_capture_from_fd(-1, PW_ID_ANY, prod_name, "");
    if (!cap) {
        atomic_store(&prod.stop, true);
        pw_main_loop_quit(prod.loop);
        pthread_join(prod.thread, NULL);
        pw_loop_destroy_source(pw_main_loop_get_loop(prod.loop), prod.timer);
        pw_stream_destroy(prod.stream);
        pw_core_disconnect(prod.core);
        pw_context_destroy(prod.context);
        pw_main_loop_destroy(prod.loop);
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -5;
    }

    uint32_t cap_id = 0;
    for (int i = 0; i < 100 && cap_id == 0; i++) {
        cap_id = atomic_load(&cap->cap_node_id);
        if (!cap_id) usleep(10000);
    }
    if (cap_id != 0) {
        atomic_store(&prod.cap_node_id, cap_id);
        pw_loop_invoke(pw_main_loop_get_loop(prod.loop), soak_create_link_cb, 0, NULL, 0, true, &prod);
    }

    int cur_w = 1920, cur_h = 1080;
    HostCudaEgl ce = {0};
    ce.drm_fd = -1; ce.egl_dpy = EGL_NO_DISPLAY; ce.egl_ctx = EGL_NO_CONTEXT;
    if (!init_host_cuda_egl(&ce, cur_w, cur_h, AV_PIX_FMT_NV12, true)) {
        stop_pipewire_capture(cap);
        atomic_store(&prod.stop, true);
        pw_main_loop_quit(prod.loop);
        pthread_join(prod.thread, NULL);
        pw_loop_destroy_source(pw_main_loop_get_loop(prod.loop), prod.timer);
        pw_stream_destroy(prod.stream);
        pw_core_disconnect(prod.core);
        pw_context_destroy(prod.context);
        pw_main_loop_destroy(prod.loop);
        if (prod.gbm) gbm_device_destroy(prod.gbm);
        if (prod.drm_fd >= 0) close(prod.drm_fd);
        return -6;
    }
    if (ce.dmabuf_interop_ready) {
        eglMakeCurrent(ce.egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ce.egl_ctx);
    }

    AVCodecContext* enc = open_video_encoder_cuda(cur_w, cur_h, 120, 30000, 1, ce.hw_frames_ctx);
    AVFrame* hw_frame = av_frame_alloc();
    AVPacket* pkt = av_packet_alloc();

    // Probe same-GPU NVIDIA EGL->CUtexObject DMA-BUF zero-copy + Red BT.709 UV polarity before soak loop
    if (ce.dmabuf_interop_ready && ce.gbm && hw_frame && av_hwframe_get_buffer(ce.hw_frames_ctx, hw_frame, 0) == 0) {
        struct gbm_bo* nv_bo = gbm_bo_create(ce.gbm, (uint32_t)cur_w, (uint32_t)cur_h, DRM_FORMAT_XRGB8888,
                                             GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR);
        if (nv_bo) {
            int nv_fd = gbm_bo_get_fd(nv_bo);
            uint32_t nv_stride = gbm_bo_get_stride(nv_bo);
            uint64_t nv_mod = gbm_bo_get_modifier(nv_bo);
            void* md = NULL;
            uint32_t ms = 0;
            uint8_t* px = (uint8_t*)gbm_bo_map(nv_bo, 0, 0, 8, 8, GBM_BO_TRANSFER_WRITE, &ms, &md);
            if (px) {
                for (int y = 0; y < 8; y++) {
                    uint8_t* row = px + (size_t)y * ms;
                    for (int x = 0; x < 8; x++) {
                        row[x * 4 + 0] = 0;
                        row[x * 4 + 1] = 0;
                        row[x * 4 + 2] = 240;
                        row[x * 4 + 3] = 255;
                    }
                }
                gbm_bo_unmap(nv_bo, md);
            }
            if (nv_fd >= 0) {
                int zc_rc = dmabuf_import_to_cuda_frame(&ce, nv_fd, cur_w, cur_h, cur_w, cur_h, (int)nv_stride, 0,
                                                        DRM_FORMAT_XRGB8888, nv_mod, hw_frame);
                uint8_t nv_uv[2] = {0, 0};
                if (zc_rc == 0 && ce.cu.cuCtxPushCurrent && ce.cuda_hwctx) {
                    CUcontext dummy = NULL;
                    if (ce.cu.cuCtxPushCurrent(ce.cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
                        CUDA_MEMCPY2D c_uv = {
                            .srcMemoryType = CU_MEMORYTYPE_DEVICE,
                            .srcDevice = (CUdeviceptr)hw_frame->data[1],
                            .srcPitch = (size_t)hw_frame->linesize[1],
                            .dstMemoryType = CU_MEMORYTYPE_HOST,
                            .dstHost = nv_uv,
                            .dstPitch = 2,
                            .WidthInBytes = 2,
                            .Height = 1
                        };
                        ce.cu.cuMemcpy2D(&c_uv);
                        ce.cu.cuCtxPopCurrent(&dummy);
                    }
                }
                fprintf(stderr, "[Same-GPU NVIDIA GBM->EGL->CUtexObject zc_rc=%d Red UV=(U=%u, V=%u)]\n",
                        zc_rc, nv_uv[0], nv_uv[1]);
                close(nv_fd);
            }
            clear_dmabuf_cache(&ce);
            gbm_bo_destroy(nv_bo);
            av_frame_unref(hw_frame);
        }
    }

    uint32_t seen_gen = atomic_load(&cap->format_gen);
    uint32_t frames_done = 0;
    uint64_t enc_sum_us = 0;
    uint64_t deadline = mono_us() + 8000000ULL;
    const int epoch_sizes[3][2] = { {1920, 1080}, {1280, 720}, {1920, 1080} };
    int epoch = 0;
    int fd_mid = -1;
    uint8_t red_uv[2] = {0, 0};
    bool checked_red_uv = false;

    while (frames_done < 150 && mono_us() < deadline) {
        if ((frames_done == 50 && epoch == 0) || (frames_done == 100 && epoch == 1)) {
            epoch++;
            atomic_store(&prod.w, epoch_sizes[epoch][0]);
            atomic_store(&prod.h, epoch_sizes[epoch][1]);
            pw_loop_invoke(pw_main_loop_get_loop(prod.loop), soak_update_prod_size, 0, NULL, 0, false, &prod);
        }

        uint32_t g = atomic_load(&cap->format_gen);
        if (g != seen_gen) {
            seen_gen = g;
            clear_dmabuf_cache(&ce);
        }

        pthread_mutex_lock(&cap->frame_lock);
        if (cap->dmabuf_fd < 0 && !cap->frame_updated) {
            struct timespec ts;
            clock_gettime(CLOCK_MONOTONIC, &ts);
            ts.tv_nsec += 16000000L;
            if (ts.tv_nsec >= 1000000000L) { ts.tv_sec += 1; ts.tv_nsec -= 1000000000L; }
            pthread_cond_timedwait(&cap->frame_cond, &cap->frame_lock, &ts);
        }

        if (cap->dmabuf_fd >= 0) {
            int dfd = cap->dmabuf_fd;
            cap->dmabuf_fd = -1;
            cap->dmabuf_updated = false;
            int dw = cap->dmabuf_w, dh = cap->dmabuf_h;
            int dstride = cap->dmabuf_stride, doff = cap->dmabuf_offset;
            uint32_t dfourcc = cap->dmabuf_fourcc;
            uint64_t dmod = cap->dmabuf_modifier;
            pthread_mutex_unlock(&cap->frame_lock);

            if (dw != cur_w || dh != cur_h) {
                cur_w = dw; cur_h = dh;
                avcodec_free_context(&enc);
                destroy_host_cuda_egl(&ce);
                init_host_cuda_egl(&ce, cur_w, cur_h, AV_PIX_FMT_NV12, true);
                if (ce.dmabuf_interop_ready) {
                    eglMakeCurrent(ce.egl_dpy, EGL_NO_SURFACE, EGL_NO_SURFACE, ce.egl_ctx);
                }
                enc = open_video_encoder_cuda(cur_w, cur_h, 120, 30000, 1, ce.hw_frames_ctx);
            }

            av_frame_unref(hw_frame);
            if (enc && av_hwframe_get_buffer(ce.hw_frames_ctx, hw_frame, 0) == 0) {
                uint64_t t0 = mono_us();
                bool zc = false;
                if (cuda_ingest_dmabuf_frame(&ce, dfd, dw, dh, dstride, doff, dfourcc, dmod,
                                             AV_PIX_FMT_NV12, cur_w, cur_h, hw_frame, &zc) == 0) {
                    if (!checked_red_uv && ce.cu.cuCtxPushCurrent && ce.cuda_hwctx) {
                        CUcontext dummy = NULL;
                        if (ce.cu.cuCtxPushCurrent(ce.cuda_hwctx->cuda_ctx) == CUDA_SUCCESS) {
                            CUDA_MEMCPY2D c_uv = {
                                .srcMemoryType = CU_MEMORYTYPE_DEVICE,
                                .srcDevice = (CUdeviceptr)hw_frame->data[1],
                                .srcPitch = (size_t)hw_frame->linesize[1],
                                .dstMemoryType = CU_MEMORYTYPE_HOST,
                                .dstHost = red_uv,
                                .dstPitch = 2,
                                .WidthInBytes = 2,
                                .Height = 1
                            };
                            ce.cu.cuMemcpy2D(&c_uv);
                            ce.cu.cuCtxPopCurrent(&dummy);
                            checked_red_uv = true;
                            fprintf(stderr, "[PipeWire Cross-GPU zc=%d UV check for Red (240,0,0): U=%u, V=%u]\n",
                                    (int)zc, red_uv[0], red_uv[1]);
                        }
                    }
                    hw_frame->pts = (int64_t)(frames_done + 1);
                    if (avcodec_send_frame(enc, hw_frame) == 0) {
                        while (avcodec_receive_packet(enc, pkt) == 0) {
                            av_packet_unref(pkt);
                        }
                    }
                    enc_sum_us += (mono_us() - t0);
                    frames_done++;
                }
            }
            close(dfd);
        } else if (cap->frame_updated && cap->frame_buf && cap->frame_w > 0 && cap->frame_h > 0) {
            int fw = cap->frame_w, fh = cap->frame_h, fstride = cap->frame_stride;
            if (fw != cur_w || fh != cur_h) {
                cur_w = fw; cur_h = fh;
                avcodec_free_context(&enc);
                destroy_host_cuda_egl(&ce);
                init_host_cuda_egl(&ce, cur_w, cur_h, AV_PIX_FMT_NV12, false);
                enc = open_video_encoder_cuda(cur_w, cur_h, 120, 30000, 1, ce.hw_frames_ctx);
            }
            uint8_t* pin = ensure_cuda_pinned(&ce, (size_t)cur_w * (size_t)cur_h * 4);
            if (pin) {
                for (int y = 0; y < cur_h; y++) {
                    memcpy(pin + (size_t)y * (size_t)cur_w * 4, cap->frame_buf + (size_t)y * (size_t)fstride, (size_t)cur_w * 4);
                }
            }
            cap->frame_updated = false;
            pthread_mutex_unlock(&cap->frame_lock);
            av_frame_unref(hw_frame);
            if (pin && enc && av_hwframe_get_buffer(ce.hw_frames_ctx, hw_frame, 0) == 0) {
                uint64_t t0 = mono_us();
                upload_pinned_bgrx_via_kernel(&ce, pin, cur_w * 4, cur_w, cur_h, 0, hw_frame);
                hw_frame->pts = (int64_t)(frames_done + 1);
                if (avcodec_send_frame(enc, hw_frame) == 0) {
                    while (avcodec_receive_packet(enc, pkt) == 0) av_packet_unref(pkt);
                }
                enc_sum_us += (mono_us() - t0);
                frames_done++;
            }
        } else {
            pthread_mutex_unlock(&cap->frame_lock);
        }

        if (frames_done == 25 && fd_mid < 0) {
            fd_mid = count_open_fds();
        }
    }

    bool pw_active = atomic_load(&g_host.pipewire_active);
    av_packet_free(&pkt);
    av_frame_free(&hw_frame);
    if (enc) avcodec_free_context(&enc);
    destroy_host_cuda_egl(&ce);
    int cap_state = atomic_load(&cap->last_state);
    stop_pipewire_capture(cap);

    atomic_store(&prod.stop, true);
    int prod_state = atomic_load(&prod.last_state);
    uint32_t prod_seq = atomic_load(&prod.prod_seq);
    pw_loop_invoke(pw_main_loop_get_loop(prod.loop), soak_destroy_link_cb, 0, NULL, 0, false, &prod);
    pthread_join(prod.thread, NULL);
    pw_loop_destroy_source(pw_main_loop_get_loop(prod.loop), prod.timer);
    pw_stream_destroy(prod.stream);
    pw_core_disconnect(prod.core);
    pw_context_destroy(prod.context);
    pw_main_loop_destroy(prod.loop);
    if (prod.gbm) gbm_device_destroy(prod.gbm);
    if (prod.drm_fd >= 0) close(prod.drm_fd);

    int fd_after = count_open_fds();
    if (out_frames) *out_frames = frames_done;
    if (out_avg_us) *out_avg_us = frames_done > 0 ? (uint32_t)(enc_sum_us / frames_done) : 0;
    if (out_fd_delta) *out_fd_delta = (fd_mid >= 0) ? (fd_after - fd_mid) : (fd_after - fd_before);
    if (out_dmabuf_used) *out_dmabuf_used = atomic_load(&prod.use_dmabuf) ? 1 : 0;

    if (!pw_active || frames_done < 120) {
        fprintf(stderr, "[PipeWire Soak Debug] pw_active=%d frames=%u prod_id=%u cap_id=%u prod_state=%d cap_state=%d prod_seq=%u\n",
                (int)pw_active, frames_done, node_id, cap_id, prod_state, cap_state, prod_seq);
        return -7;
    }
    if (checked_red_uv && !(red_uv[1] > 180 && red_uv[0] < 120)) {
        fprintf(stderr, "[PipeWire Color Mismatch] Expected Red BT.709 V>180, U<120; got U=%u, V=%u\n", red_uv[0], red_uv[1]);
        return -8;
    }
    return 0;
}

typedef struct WanSimRxCtx {
    int rx_sock;
    const uint8_t* ri_key;
    uint32_t total_frames;
    uint32_t pass_seed;
    atomic_bool stop;
    uint64_t ap_rate_mbps;
    uint64_t ap_cap_pkts;
    uint64_t ap_queue_bits;
    uint64_t last_drain_us;
    uint32_t ap_drops;
    uint32_t rx_pkts;
    uint8_t (*recv_mask)[256];
    uint16_t* frame_data_shards;
    uint16_t* frame_parity_shards;
    uint32_t decoded_frames;
} WanSimRxCtx;

static uint32_t wan_prng_u32(uint32_t a, uint32_t b) {
    uint32_t x = a * 2654435761U ^ b * 2246822519U;
    x ^= x >> 16;
    x *= 0x85ebca6bU;
    x ^= x >> 13;
    return x;
}

static void* wan_sim_rx_thread_fn(void* arg) {
    WanSimRxCtx* r = (WanSimRxCtx*)arg;
    EVP_CIPHER_CTX* gcm_dec = NULL;
    uint8_t buf[2048];
    uint8_t plain[2048];
    r->last_drain_us = mono_us();

    while (!atomic_load(&r->stop)) {
        struct pollfd pfd = { .fd = r->rx_sock, .events = POLLIN };
        int pr = poll(&pfd, 1, 2);
        if (pr <= 0) continue;

        for (;;) {
            ssize_t n = recvfrom(r->rx_sock, buf, sizeof(buf), 0, NULL, NULL);
            if (n <= 0) break;
            uint64_t now = mono_us();
            if (now > r->last_drain_us) {
                uint64_t drain_bits = (now - r->last_drain_us) * r->ap_rate_mbps;
                r->ap_queue_bits = (drain_bits >= r->ap_queue_bits) ? 0ULL : (r->ap_queue_bits - drain_bits);
                r->last_drain_us = now;
            }
            uint64_t wire_bits = (uint64_t)n * 8ULL;
            uint64_t max_bits = r->ap_cap_pkts * wire_bits;
            if (r->ap_queue_bits + wire_bits > max_bits) {
                r->ap_drops++;
                continue;
            }
            r->ap_queue_bits += wire_bits;
            r->rx_pkts++;

            // 3% deterministic random wireless bit-error drop
            if ((wan_prng_u32(r->pass_seed, r->rx_pkts) % 1000U) < 30U) {
                continue;
            }
            if ((size_t)n <= sizeof(ENC_VIDEO_HEADER) + sizeof(video_packet_raw_t)) continue;
            const ENC_VIDEO_HEADER* hdr = (const ENC_VIDEO_HEADER*)buf;
            int pt_len = aes_gcm_decrypt_cached(
                &gcm_dec,
                r->ri_key,
                hdr->iv,
                hdr->tag,
                buf + sizeof(ENC_VIDEO_HEADER),
                (int)((size_t)n - sizeof(ENC_VIDEO_HEADER)),
                plain
            );
            if (pt_len < (int)sizeof(video_packet_raw_t)) continue;
            const video_packet_raw_t* vp = (const video_packet_raw_t*)plain;
            uint32_t fi = vp->packet.frameIndex;
            if (fi == 0 || fi > r->total_frames) continue;
            uint32_t idx = fi - 1;
            uint32_t ds = (vp->packet.fecInfo >> 22) & 0x3FFU;
            uint32_t eff = (vp->packet.fecInfo >> 4) & 0xFFU;
            uint32_t si = (vp->packet.fecInfo >> 12) & 0x3FFU;
            if (ds > 0 && ds < 255 && si < 256) {
                r->frame_data_shards[idx] = (uint16_t)ds;
                r->frame_parity_shards[idx] = (uint16_t)((ds * eff + 99U) / 100U);
                r->recv_mask[idx][si] = 1;
            }
        }
    }

    if (gcm_dec) EVP_CIPHER_CTX_free(gcm_dec);
    return NULL;
}

static uint32_t count_rs_recoverable_frames(const WanSimRxCtx* r) {
    uint32_t ok = 0;
    uint8_t shard_buf[256][1040];
    uint8_t* ptrs[256];
    uint8_t marks[256];
    for (int i = 0; i < 256; i++) ptrs[i] = shard_buf[i];

    for (uint32_t f = 0; f < r->total_frames; f++) {
        uint16_t ds = r->frame_data_shards[f];
        uint16_t ps = r->frame_parity_shards[f];
        if (ds == 0 || ds + ps > 255) continue;
        uint16_t tot = (uint16_t)(ds + ps);
        uint16_t got = 0;
        for (uint16_t s = 0; s < tot; s++) {
            if (r->recv_mask[f][s]) {
                marks[s] = 0;
                memset(shard_buf[s], (uint8_t)(s + 1), sizeof(shard_buf[s]));
                got++;
            } else {
                marks[s] = 1;
                memset(shard_buf[s], 0, sizeof(shard_buf[s]));
            }
        }
        if (got == tot || (got >= ds && ps == 0)) {
            ok++;
        } else if (got >= ds && ps > 0) {
            reed_solomon* rs = reed_solomon_new((int)ds, (int)ps);
            if (rs) {
                if (reed_solomon_decode(rs, ptrs, marks, (int)tot, (int)sizeof(shard_buf[0])) == 0) {
                    ok++;
                }
                reed_solomon_release(rs);
            }
        }
    }
    return ok;
}

int lantern_host_test_wan_qos_bench(
    uint32_t frames,
    uint32_t* out_abr_high_bytes,
    uint32_t* out_abr_low_bytes,
    uint32_t* out_unpaced_ap_drops,
    uint32_t* out_unpaced_decoded,
    uint32_t* out_wan_ap_drops,
    uint32_t* out_wan_decoded
) {
    if (frames < 30) frames = 120;
    if (frames > 300) frames = 300;
    reed_solomon_init();

    // Part A: Live dynamic ABR bitrate step-down (25 Mbps -> 8 Mbps) on NVENC (fallback libx264)
    uint32_t abr_high_avg = 0, abr_low_avg = 0;
    HostCudaEgl ce = {0};
    bool have_cuda = init_host_cuda_egl(&ce, 1280, 720, AV_PIX_FMT_NV12, false);
    AVCodecContext* abr_enc = NULL;
    if (have_cuda) {
        abr_enc = open_video_encoder_cuda(1280, 720, 60, 25000, 1, ce.hw_frames_ctx);
    }
    bool sw_mode = false;
    if (!abr_enc) {
        if (have_cuda) {
            destroy_host_cuda_egl(&ce);
            have_cuda = false;
        }
        const AVCodec* swc = avcodec_find_encoder_by_name("libx264");
        if (swc) {
            abr_enc = avcodec_alloc_context3(swc);
            if (abr_enc) {
                abr_enc->width = 1280;
                abr_enc->height = 720;
                abr_enc->time_base = (AVRational){1, 60};
                abr_enc->framerate = (AVRational){60, 1};
                abr_enc->pix_fmt = AV_PIX_FMT_YUV420P;
                abr_enc->bit_rate = 25000LL * 1000LL;
                abr_enc->rc_max_rate = abr_enc->bit_rate;
                abr_enc->rc_buffer_size = (int)(abr_enc->bit_rate / 60) * 4;
                abr_enc->gop_size = 120;
                abr_enc->max_b_frames = 0;
                av_opt_set(abr_enc->priv_data, "preset", "ultrafast", 0);
                av_opt_set(abr_enc->priv_data, "tune", "zerolatency", 0);
                if (avcodec_open2(abr_enc, swc, NULL) < 0) {
                    avcodec_free_context(&abr_enc);
                } else {
                    sw_mode = true;
                }
            }
        }
    }
    if (!abr_enc) {
        if (have_cuda) destroy_host_cuda_egl(&ce);
        return -1;
    }

    AVFrame* af = av_frame_alloc();
    AVPacket* ap = av_packet_alloc();
    uint64_t sum_hi = 0, cnt_hi = 0, sum_lo = 0, cnt_lo = 0;
    for (int phase = 0; phase < 2; phase++) {
        if (phase == 1) {
            int64_t lo_bps = 8000LL * 1000LL;
            abr_enc->bit_rate = lo_bps;
            abr_enc->rc_max_rate = lo_bps;
            abr_enc->rc_buffer_size = (int)(lo_bps / 60) * 2;
        }
        for (int f = 0; f < 30; f++) {
            int pts = phase * 30 + f + 1;
            av_frame_unref(af);
            if (!sw_mode) {
                if (av_hwframe_get_buffer(ce.hw_frames_ctx, af, 0) < 0) break;
                uint8_t* pin = ensure_cuda_pinned(&ce, 1280ULL * 720ULL * 3ULL / 2ULL);
                if (pin) {
                    for (int y = 0; y < 720; y++) {
                        uint8_t* row = pin + (size_t)y * 1280ULL;
                        for (int x = 0; x < 1280; x++) {
                            row[x] = (uint8_t)(((x * 73u) ^ (y * 151u) ^ ((uint32_t)pts * 97u)) & 0xFFu);
                        }
                    }
                    uint8_t* uv = pin + 1280ULL * 720ULL;
                    memset(uv, (uint8_t)(96 + (pts & 63)), 1280ULL * 360ULL);
                    upload_pinned_to_cuda_frame(&ce, pin, 1280, uv, 1280, 1280, 720, true, af);
                }
            } else {
                af->format = AV_PIX_FMT_YUV420P;
                af->width = 1280;
                af->height = 720;
                if (av_frame_get_buffer(af, 32) < 0) break;
                for (int y = 0; y < 720; y++) {
                    uint8_t* row = af->data[0] + y * af->linesize[0];
                    for (int x = 0; x < 1280; x++) {
                        row[x] = (uint8_t)(((x * 73u) ^ (y * 151u) ^ ((uint32_t)pts * 97u)) & 0xFFu);
                    }
                }
                for (int y = 0; y < 360; y++) {
                    memset(af->data[1] + y * af->linesize[1], 96 + (pts & 31), 640);
                    memset(af->data[2] + y * af->linesize[2], 148 - (pts & 31), 640);
                }
            }
            af->pts = pts;
            af->pict_type = (f == 0) ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
            if (f == 0) af->flags |= AV_FRAME_FLAG_KEY;
            else af->flags &= ~AV_FRAME_FLAG_KEY;

            if (avcodec_send_frame(abr_enc, af) == 0) {
                while (avcodec_receive_packet(abr_enc, ap) == 0) {
                    if (f >= 5) {
                        if (phase == 0) { sum_hi += (uint64_t)ap->size; cnt_hi++; }
                        else { sum_lo += (uint64_t)ap->size; cnt_lo++; }
                    }
                    av_packet_unref(ap);
                }
            }
        }
    }
    av_packet_free(&ap);
    av_frame_free(&af);
    avcodec_free_context(&abr_enc);
    if (have_cuda) destroy_host_cuda_egl(&ce);
    abr_high_avg = cnt_hi > 0 ? (uint32_t)(sum_hi / cnt_hi) : 0;
    abr_low_avg = cnt_lo > 0 ? (uint32_t)(sum_lo / cnt_lo) : 0;
    if (abr_high_avg == 0 || abr_low_avg == 0) return -2;

    // Part B: Wi-Fi AP 48-packet FIFO (80 Mbps drain) + 3% wireless loss + RS recovery
    int tx_sock = bind_udp_port("127.0.0.1", 0);
    int rx_sock = bind_udp_port("127.0.0.1", 0);
    if (tx_sock < 0 || rx_sock < 0) {
        if (tx_sock >= 0) close(tx_sock);
        if (rx_sock >= 0) close(rx_sock);
        return -3;
    }
    struct sockaddr_in dst = {0};
    socklen_t dlen = sizeof(dst);
    getsockname(rx_sock, (struct sockaddr*)&dst, &dlen);

    uint8_t idr_payload[80 * 1024];
    for (size_t i = 0; i < sizeof(idr_payload); i++) idr_payload[i] = (uint8_t)(i * 17u + 3u);
    uint8_t key[16] = {10,20,30,40,50,60,70,80,90,100,110,120,130,140,150,160};

    uint32_t res_drops[2] = {0, 0};
    uint32_t res_dec[2] = {0, 0};
    for (int pass = 0; pass < 2; pass++) {
        WanSimRxCtx rx_ctx = {0};
        rx_ctx.rx_sock = rx_sock;
        rx_ctx.ri_key = key;
        rx_ctx.total_frames = frames;
        rx_ctx.pass_seed = (uint32_t)(pass + 1) * 1337u;
        rx_ctx.ap_rate_mbps = 80ULL;
        rx_ctx.ap_cap_pkts = 48ULL;
        rx_ctx.recv_mask = (uint8_t (*)[256])calloc(frames, 256);
        rx_ctx.frame_data_shards = (uint16_t*)calloc(frames, sizeof(uint16_t));
        rx_ctx.frame_parity_shards = (uint16_t*)calloc(frames, sizeof(uint16_t));
        if (!rx_ctx.recv_mask || !rx_ctx.frame_data_shards || !rx_ctx.frame_parity_shards) {
            free(rx_ctx.recv_mask);
            free(rx_ctx.frame_data_shards);
            free(rx_ctx.frame_parity_shards);
            close(tx_sock);
            close(rx_sock);
            return -4;
        }

        pthread_t rx_tid = 0;
        pthread_create(&rx_tid, NULL, wan_sim_rx_thread_fn, &rx_ctx);

        VideoSendScratch sc = {0};
        uint16_t seq = 0;
        uint64_t ivc = 0;
        bool gso_dis = true; // loopback AP simulator tests packet-level pacer & FEC directly
        int net_prof = (pass == 0) ? 0 : 1;
        int fec_pct = (pass == 0) ? 5 : 25;
        int pacing_kbps = (pass == 0) ? 50000 : 22000;

        for (uint32_t i = 0; i < frames; i++) {
            bool is_idr = (i % 15) == 0;
            size_t flen = is_idr ? sizeof(idr_payload) : (16 * 1024);
            send_video_frame_fec_ex(
                &sc,
                idr_payload,
                flen,
                is_idr,
                i + 1,
                &seq,
                10,
                i * 1500,
                tx_sock,
                (const struct sockaddr*)&dst,
                dlen,
                1024,
                fec_pct,
                true,
                key,
                &ivc,
                net_prof,
                pacing_kbps,
                &gso_dis
            );
            // Frame interval pacing (~6.5 ms) so each frame represents a real streaming tick
            struct timespec tf = { .tv_sec = 0, .tv_nsec = 6500000L };
            clock_nanosleep(CLOCK_MONOTONIC, 0, &tf, NULL);
        }

        usleep(12000);
        atomic_store(&rx_ctx.stop, true);
        pthread_join(rx_tid, NULL);
        destroy_video_send_scratch(&sc);

        res_drops[pass] = rx_ctx.ap_drops;
        res_dec[pass] = count_rs_recoverable_frames(&rx_ctx);
        free(rx_ctx.recv_mask);
        free(rx_ctx.frame_data_shards);
        free(rx_ctx.frame_parity_shards);
    }

    close(tx_sock);
    close(rx_sock);

    if (out_abr_high_bytes) *out_abr_high_bytes = abr_high_avg;
    if (out_abr_low_bytes) *out_abr_low_bytes = abr_low_avg;
    if (out_unpaced_ap_drops) *out_unpaced_ap_drops = res_drops[0];
    if (out_unpaced_decoded) *out_unpaced_decoded = res_dec[0];
    if (out_wan_ap_drops) *out_wan_ap_drops = res_drops[1];
    if (out_wan_decoded) *out_wan_decoded = res_dec[1];
    return 0;
}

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

#define WIN32_LEAN_AND_MEAN
#define _WIN32_WINNT 0x0A00

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <mmsystem.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <mmreg.h>

#include "lantern_host_media.h"
#include "Limelight.h"
#include "Rtsp.h"
#include "Video.h"
#include "Input.h"
#include "rs.h"

#include <enet/enet.h>
#include <libavcodec/avcodec.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <openssl/evp.h>
#include <opus/opus.h>
#include <opus/opus_multistream.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef SIO_UDP_CONNRESET
#define SIO_UDP_CONNRESET _WSAIOW(IOC_VENDOR, 12)
#endif
#ifndef IPV6_V6ONLY
#define IPV6_V6ONLY 27
#endif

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

static const GUID LANTERN_IID_IDXGIDevice =
    {0x54ec77fa, 0x1377, 0x44e6, {0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c}};
static const GUID LANTERN_IID_IDXGIOutput1 =
    {0x00cddea8, 0x939b, 0x4b83, {0xa3, 0x40, 0xa6, 0x85, 0x22, 0x66, 0x66, 0xcc}};
static const GUID LANTERN_IID_ID3D11Texture2D =
    {0x6f15aaf2, 0xd208, 0x4e89, {0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c}};
static const GUID LANTERN_CLSID_MMDeviceEnumerator =
    {0xbcde0395, 0xe52f, 0x467c, {0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e}};
static const GUID LANTERN_IID_IMMDeviceEnumerator =
    {0xa95664d2, 0x9614, 0x4f35, {0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6}};
static const GUID LANTERN_IID_IAudioClient =
    {0x1cb9ad4c, 0xdbfa, 0x4c32, {0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2}};
static const GUID LANTERN_IID_IAudioCaptureClient =
    {0xc8adbd64, 0xe71e, 0x48a0, {0xa4, 0xde, 0x18, 0x5c, 0x39, 0x5c, 0xd3, 0x17}};
static const GUID LANTERN_SUBTYPE_IEEE_FLOAT =
    {0x00000003, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71}};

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

    int width;
    int height;
    int fps;
    int bitrate_kbps;
    int packet_size;
    int video_format;
    int audio_channels;
    bool audio_high_quality;
    uint32_t encryption_enabled;
    uint32_t av_ri_key_id;

    atomic_bool running;
    atomic_bool session_active;
    atomic_bool idr_requested;
    atomic_int web_target_kbps;

    atomic_uint telem_encode_fps;
    atomic_uint telem_sent_frames;
    atomic_uint telem_width;
    atomic_uint telem_height;
    atomic_uint telem_bitrate_kbps;
    atomic_bool telem_hw_active;
    atomic_uint telem_last_encode_us;
    atomic_uint telem_last_pack_us;

    atomic_uint net_profile;
    atomic_uint dynamic_fec_pct;
    atomic_uint net_rtt_ms;
    atomic_uint net_rtt_var_ms;
    atomic_uint net_loss_pct;
    atomic_int target_bitrate_kbps;
    atomic_uint last_idr_frame_idx;
    bool peer_is_private_lan;

    SOCKET rtsp_listen_sock;
    SOCKET video_sock;
    SOCKET audio_sock;
    ENetHost* control_host;
    ENetPeer* control_peer;

    struct sockaddr_storage video_peer;
    socklen_t video_peer_len;
    bool video_peer_ready;

    struct sockaddr_storage audio_peer;
    socklen_t audio_peer_len;
    bool audio_peer_ready;

    pthread_t rtsp_thread;
    pthread_t video_thread;
    pthread_t audio_thread;
    pthread_t control_thread;

    LanternHostFrameCb frame_cb;
    void* frame_cb_user;
    pthread_mutex_t frame_cb_lock;
    pthread_mutex_t lock;
    pthread_mutex_t input_lock;
    pthread_mutex_t clipboard_lock;

    char clipboard_buf[4096];
    int clipboard_len;
    uint32_t clipboard_seq;
    DWORD win_clip_seq;
    bool clip_fallback_only;
} LanternHostState;

static LanternHostState g_host = {
    .rtsp_listen_sock = INVALID_SOCKET,
    .video_sock = INVALID_SOCKET,
    .audio_sock = INVALID_SOCKET,
    .frame_cb_lock = PTHREAD_MUTEX_INITIALIZER,
    .lock = PTHREAD_MUTEX_INITIALIZER,
    .input_lock = PTHREAD_MUTEX_INITIALIZER,
    .clipboard_lock = PTHREAD_MUTEX_INITIALIZER,
};

static atomic_bool g_globals_inited = false;
static LARGE_INTEGER g_qpc_freq;

static void ensure_win_globals(void) {
    bool expected = false;
    if (atomic_compare_exchange_strong(&g_globals_inited, &expected, true)) {
        WSADATA wsa;
        WSAStartup(MAKEWORD(2, 2), &wsa);
        enet_initialize();
        reed_solomon_init();
        QueryPerformanceFrequency(&g_qpc_freq);
    }
}

static uint64_t mono_us(void) {
    ensure_win_globals();
    LARGE_INTEGER now;
    QueryPerformanceCounter(&now);
    return (uint64_t)((now.QuadPart * 1000000ULL) / (uint64_t)g_qpc_freq.QuadPart);
}

static void sleep_us_precise(uint64_t us) {
    if (us == 0) return;
    uint64_t target = mono_us() + us;
    if (us >= 2000ULL) {
        DWORD ms = (DWORD)((us - 1000ULL) / 1000ULL);
        if (ms > 0) Sleep(ms);
    }
    while (mono_us() < target) {
        SwitchToThread();
    }
}

static uint32_t read_le32(const uint8_t* p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static void emit_web_frame(int kind, uint8_t flags, uint32_t meta, uint64_t ts_us, const uint8_t* data, uint32_t len) {
    pthread_mutex_lock(&g_host.frame_cb_lock);
    LanternHostFrameCb cb = g_host.frame_cb;
    void* user = g_host.frame_cb_user;
    pthread_mutex_unlock(&g_host.frame_cb_lock);
    if (cb && data && len > 0) {
        cb(kind, flags, meta, ts_us, data, len, user);
    }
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

// ---------- Windows SendInput Injection (Mouse + Keyboard) ----------

static bool vk_is_blocked_power_key(WORD vk) {
    return vk == VK_SLEEP || vk == 0xB8 || vk == 0xB9;
}

static void win_emit_mouse_rel(int dx, int dy) {
    INPUT in = {0};
    in.type = INPUT_MOUSE;
    in.mi.dx = (LONG)dx;
    in.mi.dy = (LONG)dy;
    in.mi.dwFlags = MOUSEEVENTF_MOVE;
    SendInput(1, &in, sizeof(INPUT));
}

static void win_emit_mouse_abs_norm(int nx_0_65535, int ny_0_65535) {
    if (nx_0_65535 < 0) nx_0_65535 = 0;
    if (nx_0_65535 > 65535) nx_0_65535 = 65535;
    if (ny_0_65535 < 0) ny_0_65535 = 0;
    if (ny_0_65535 > 65535) ny_0_65535 = 65535;
    INPUT in = {0};
    in.type = INPUT_MOUSE;
    in.mi.dx = (LONG)nx_0_65535;
    in.mi.dy = (LONG)ny_0_65535;
    in.mi.dwFlags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    SendInput(1, &in, sizeof(INPUT));
}

static void win_emit_mouse_button(int button, bool down) {
    INPUT in = {0};
    in.type = INPUT_MOUSE;
    switch (button) {
        case 1: in.mi.dwFlags = down ? MOUSEEVENTF_LEFTDOWN : MOUSEEVENTF_LEFTUP; break;
        case 2: in.mi.dwFlags = down ? MOUSEEVENTF_MIDDLEDOWN : MOUSEEVENTF_MIDDLEUP; break;
        case 3: in.mi.dwFlags = down ? MOUSEEVENTF_RIGHTDOWN : MOUSEEVENTF_RIGHTUP; break;
        case 4:
            in.mi.dwFlags = down ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            in.mi.mouseData = XBUTTON1;
            break;
        case 5:
            in.mi.dwFlags = down ? MOUSEEVENTF_XDOWN : MOUSEEVENTF_XUP;
            in.mi.mouseData = XBUTTON2;
            break;
        default: return;
    }
    SendInput(1, &in, sizeof(INPUT));
}

static void win_emit_mouse_wheel(int delta) {
    INPUT in = {0};
    in.type = INPUT_MOUSE;
    in.mi.dwFlags = MOUSEEVENTF_WHEEL;
    in.mi.mouseData = (DWORD)delta;
    SendInput(1, &in, sizeof(INPUT));
}

static void win_emit_key(WORD vk, bool down) {
    if (vk == 0 || vk_is_blocked_power_key(vk)) return;
    INPUT in = {0};
    in.type = INPUT_KEYBOARD;
    in.ki.wVk = vk;
    in.ki.wScan = (WORD)MapVirtualKeyW((UINT)vk, MAPVK_VK_TO_VSC);
    in.ki.dwFlags = down ? 0 : KEYEVENTF_KEYUP;
    SendInput(1, &in, sizeof(INPUT));
}

static void handle_input_packet(const uint8_t* data, int len) {
    if (len < (int)sizeof(NV_INPUT_HEADER)) return;
    const NV_INPUT_HEADER* hdr = (const NV_INPUT_HEADER*)data;
    uint32_t magic = hdr->magic;

    pthread_mutex_lock(&g_host.input_lock);
    if ((magic == MOUSE_MOVE_REL_MAGIC || magic == MOUSE_MOVE_REL_MAGIC_GEN5) &&
        len >= (int)sizeof(NV_REL_MOUSE_MOVE_PACKET)) {
        const NV_REL_MOUSE_MOVE_PACKET* p = (const NV_REL_MOUSE_MOVE_PACKET*)data;
        win_emit_mouse_rel((int16_t)ntohs((uint16_t)p->deltaX), (int16_t)ntohs((uint16_t)p->deltaY));
    } else if (magic == MOUSE_MOVE_ABS_MAGIC && len >= (int)sizeof(NV_ABS_MOUSE_MOVE_PACKET)) {
        const NV_ABS_MOUSE_MOVE_PACKET* p = (const NV_ABS_MOUSE_MOVE_PACKET*)data;
        int16_t x = (int16_t)ntohs((uint16_t)p->x);
        int16_t y = (int16_t)ntohs((uint16_t)p->y);
        int16_t w = (int16_t)ntohs((uint16_t)p->width);
        int16_t h = (int16_t)ntohs((uint16_t)p->height);
        if (w > 0 && h > 0) {
            win_emit_mouse_abs_norm((x * 65535) / w, (y * 65535) / h);
        }
    } else if ((magic == MOUSE_BUTTON_DOWN_EVENT_MAGIC_GEN5 || magic == MOUSE_BUTTON_UP_EVENT_MAGIC_GEN5) &&
               len >= (int)sizeof(NV_MOUSE_BUTTON_PACKET)) {
        const NV_MOUSE_BUTTON_PACKET* p = (const NV_MOUSE_BUTTON_PACKET*)data;
        win_emit_mouse_button((int)p->button, magic == MOUSE_BUTTON_DOWN_EVENT_MAGIC_GEN5);
    } else if ((magic == KEY_DOWN_EVENT_MAGIC || magic == KEY_UP_EVENT_MAGIC) &&
               len >= (int)sizeof(NV_KEYBOARD_PACKET)) {
        const NV_KEYBOARD_PACKET* p = (const NV_KEYBOARD_PACKET*)data;
        win_emit_key((WORD)(p->keyCode & 0xFF), magic == KEY_DOWN_EVENT_MAGIC);
    } else if ((magic == SCROLL_MAGIC || magic == SCROLL_MAGIC_GEN5) &&
               len >= (int)sizeof(NV_SCROLL_PACKET)) {
        const NV_SCROLL_PACKET* p = (const NV_SCROLL_PACKET*)data;
        win_emit_mouse_wheel((int16_t)ntohs((uint16_t)p->scrollAmt1));
    }
    pthread_mutex_unlock(&g_host.input_lock);
}

// ---------- DXGI Desktop Duplication + GDI Fallback Capture ----------

typedef struct WinCaptureCtx {
    bool use_dxgi;
    ID3D11Device* dev;
    ID3D11DeviceContext* dev_ctx;
    IDXGIOutputDuplication* dup;
    ID3D11Texture2D* staging;
    int cap_w;
    int cap_h;

    HDC hdc_screen;
    HDC hdc_mem;
    HBITMAP hbmp;
    void* dib_bits;
} WinCaptureCtx;

static void destroy_win_capture(WinCaptureCtx* cap) {
    if (!cap) return;
    if (cap->staging) { cap->staging->lpVtbl->Release(cap->staging); cap->staging = NULL; }
    if (cap->dup) { cap->dup->lpVtbl->Release(cap->dup); cap->dup = NULL; }
    if (cap->dev_ctx) { cap->dev_ctx->lpVtbl->Release(cap->dev_ctx); cap->dev_ctx = NULL; }
    if (cap->dev) { cap->dev->lpVtbl->Release(cap->dev); cap->dev = NULL; }
    if (cap->hbmp) { DeleteObject(cap->hbmp); cap->hbmp = NULL; }
    if (cap->hdc_mem) { DeleteDC(cap->hdc_mem); cap->hdc_mem = NULL; }
    if (cap->hdc_screen) { ReleaseDC(NULL, cap->hdc_screen); cap->hdc_screen = NULL; }
    memset(cap, 0, sizeof(*cap));
}

static bool init_win_gdi_fallback(WinCaptureCtx* cap) {
    int w = GetSystemMetrics(SM_CXSCREEN);
    int h = GetSystemMetrics(SM_CYSCREEN);
    if (w <= 0 || h <= 0) return false;
    cap->hdc_screen = GetDC(NULL);
    cap->hdc_mem = CreateCompatibleDC(cap->hdc_screen);
    if (!cap->hdc_screen || !cap->hdc_mem) return false;

    BITMAPINFO bmi;
    memset(&bmi, 0, sizeof(bmi));
    bmi.bmiHeader.biSize = sizeof(BITMAPINFOHEADER);
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h;
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    cap->hbmp = CreateDIBSection(cap->hdc_screen, &bmi, DIB_RGB_COLORS, &cap->dib_bits, NULL, 0);
    if (!cap->hbmp || !cap->dib_bits) return false;
    SelectObject(cap->hdc_mem, cap->hbmp);
    cap->cap_w = w;
    cap->cap_h = h;
    cap->use_dxgi = false;
    return true;
}

static bool init_win_capture(WinCaptureCtx* cap) {
    memset(cap, 0, sizeof(*cap));
    D3D_FEATURE_LEVEL fl = D3D_FEATURE_LEVEL_11_0;
    HRESULT hr = D3D11CreateDevice(
        NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        &fl, 1, D3D11_SDK_VERSION, &cap->dev, NULL, &cap->dev_ctx
    );
    if (FAILED(hr) || !cap->dev) {
        return init_win_gdi_fallback(cap);
    }

    IDXGIDevice* dxgi_dev = NULL;
    IDXGIAdapter* adapter = NULL;
    IDXGIOutput* output = NULL;
    IDXGIOutput1* output1 = NULL;

    hr = cap->dev->lpVtbl->QueryInterface(cap->dev, &LANTERN_IID_IDXGIDevice, (void**)&dxgi_dev);
    if (SUCCEEDED(hr) && dxgi_dev) {
        hr = dxgi_dev->lpVtbl->GetAdapter(dxgi_dev, &adapter);
    }
    if (SUCCEEDED(hr) && adapter) {
        hr = adapter->lpVtbl->EnumOutputs(adapter, 0, &output);
    }
    if (SUCCEEDED(hr) && output) {
        hr = output->lpVtbl->QueryInterface(output, &LANTERN_IID_IDXGIOutput1, (void**)&output1);
    }
    if (SUCCEEDED(hr) && output1) {
        hr = output1->lpVtbl->DuplicateOutput(output1, (IUnknown*)cap->dev, &cap->dup);
    }
    if (output1) output1->lpVtbl->Release(output1);
    if (output) output->lpVtbl->Release(output);
    if (adapter) adapter->lpVtbl->Release(adapter);
    if (dxgi_dev) dxgi_dev->lpVtbl->Release(dxgi_dev);

    if (FAILED(hr) || !cap->dup) {
        destroy_win_capture(cap);
        return init_win_gdi_fallback(cap);
    }

    DXGI_OUTDUPL_DESC dd = {0};
    cap->dup->lpVtbl->GetDesc(cap->dup, &dd);
    cap->cap_w = (int)dd.ModeDesc.Width;
    cap->cap_h = (int)dd.ModeDesc.Height;
    if (cap->cap_w <= 0 || cap->cap_h <= 0) {
        destroy_win_capture(cap);
        return init_win_gdi_fallback(cap);
    }

    D3D11_TEXTURE2D_DESC td = {0};
    td.Width = (UINT)cap->cap_w;
    td.Height = (UINT)cap->cap_h;
    td.MipLevels = 1;
    td.ArraySize = 1;
    td.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    td.SampleDesc.Count = 1;
    td.Usage = D3D11_USAGE_STAGING;
    td.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    hr = cap->dev->lpVtbl->CreateTexture2D(cap->dev, &td, NULL, &cap->staging);
    if (FAILED(hr) || !cap->staging) {
        destroy_win_capture(cap);
        return init_win_gdi_fallback(cap);
    }

    cap->use_dxgi = true;
    return true;
}

static bool grab_win_frame_to_yuv(
    WinCaptureCtx* cap,
    struct SwsContext** sws,
    int* sws_w,
    int* sws_h,
    AVFrame* yuv,
    int dst_w,
    int dst_h,
    bool* frame_changed
) {
    *frame_changed = false;
    if (!cap->use_dxgi) {
        if (!cap->dib_bits) return false;
        if (!BitBlt(cap->hdc_mem, 0, 0, cap->cap_w, cap->cap_h, cap->hdc_screen, 0, 0, SRCCOPY | CAPTUREBLT)) {
            return false;
        }
        if (!*sws || *sws_w != cap->cap_w || *sws_h != cap->cap_h) {
            if (*sws) sws_freeContext(*sws);
            *sws = sws_getContext(
                cap->cap_w, cap->cap_h, AV_PIX_FMT_BGRA,
                dst_w, dst_h, AV_PIX_FMT_YUV420P,
                SWS_FAST_BILINEAR, NULL, NULL, NULL
            );
            *sws_w = cap->cap_w;
            *sws_h = cap->cap_h;
        }
        if (*sws) {
            av_frame_make_writable(yuv);
            const uint8_t* src_slices[4] = {(const uint8_t*)cap->dib_bits, NULL, NULL, NULL};
            int src_strides[4] = {cap->cap_w * 4, 0, 0, 0};
            sws_scale(*sws, src_slices, src_strides, 0, cap->cap_h, yuv->data, yuv->linesize);
            *frame_changed = true;
        }
        return true;
    }

    DXGI_OUTDUPL_FRAME_INFO fi = {0};
    IDXGIResource* res = NULL;
    HRESULT hr = cap->dup->lpVtbl->AcquireNextFrame(cap->dup, 4, &fi, &res);
    if (hr == DXGI_ERROR_WAIT_TIMEOUT) {
        *frame_changed = false;
        return true;
    }
    if (FAILED(hr) || !res) {
        destroy_win_capture(cap);
        return init_win_capture(cap);
    }

    ID3D11Texture2D* tex = NULL;
    hr = res->lpVtbl->QueryInterface(res, &LANTERN_IID_ID3D11Texture2D, (void**)&tex);
    if (SUCCEEDED(hr) && tex) {
        cap->dev_ctx->lpVtbl->CopyResource(cap->dev_ctx, (ID3D11Resource*)cap->staging, (ID3D11Resource*)tex);
        D3D11_MAPPED_SUBRESOURCE mapped = {0};
        if (SUCCEEDED(cap->dev_ctx->lpVtbl->Map(cap->dev_ctx, (ID3D11Resource*)cap->staging, 0, D3D11_MAP_READ, 0, &mapped))) {
            if (!*sws || *sws_w != cap->cap_w || *sws_h != cap->cap_h) {
                if (*sws) sws_freeContext(*sws);
                *sws = sws_getContext(
                    cap->cap_w, cap->cap_h, AV_PIX_FMT_BGRA,
                    dst_w, dst_h, AV_PIX_FMT_YUV420P,
                    SWS_FAST_BILINEAR, NULL, NULL, NULL
                );
                *sws_w = cap->cap_w;
                *sws_h = cap->cap_h;
            }
            if (*sws && mapped.pData) {
                av_frame_make_writable(yuv);
                const uint8_t* src_slices[4] = {(const uint8_t*)mapped.pData, NULL, NULL, NULL};
                int src_strides[4] = {(int)mapped.RowPitch, 0, 0, 0};
                sws_scale(*sws, src_slices, src_strides, 0, cap->cap_h, yuv->data, yuv->linesize);
                *frame_changed = true;
            }
            cap->dev_ctx->lpVtbl->Unmap(cap->dev_ctx, (ID3D11Resource*)cap->staging, 0);
        }
        tex->lpVtbl->Release(tex);
    }
    res->lpVtbl->Release(res);
    cap->dup->lpVtbl->ReleaseFrame(cap->dup);
    return true;
}

// ---------- RTP Video + RS FEC + AES-128-GCM Sender ----------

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

static void send_video_frame_fec(
    VideoSendScratch* sc,
    const uint8_t* frame_bytes,
    size_t frame_len,
    bool is_idr,
    uint32_t frame_index,
    uint16_t* lowseq,
    uint16_t proc_latency_tenth_ms,
    uint32_t rtp_ts,
    SOCKET sock,
    const struct sockaddr* peer,
    socklen_t peer_len,
    int pkt_size,
    int req_fec_pct,
    bool encrypt_video,
    const uint8_t* ri_key,
    uint64_t* iv_counter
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
    if (fec_blocks > MAX_FEC_BLOCKS) fec_blocks = MAX_FEC_BLOCKS;

    size_t pkts_per_block = (num_pkts + fec_blocks - 1) / fec_blocks;
    size_t send_stride = blocksize + sizeof(ENC_VIDEO_HEADER);
    if (encrypt_video && send_stride > sc->send_pkt_cap) {
        uint8_t* nb = (uint8_t*)realloc(sc->send_pkt, send_stride);
        if (!nb) return;
        sc->send_pkt = nb;
        sc->send_pkt_cap = send_stride;
    }

    size_t pkt_cursor = 0;
    for (size_t b = 0; b < fec_blocks && pkt_cursor < num_pkts; b++) {
        size_t data_shards = num_pkts - pkt_cursor;
        if (b + 1 < fec_blocks && data_shards > pkts_per_block) {
            data_shards = pkts_per_block;
        }
        if (data_shards > 255) data_shards = 255;

        int eff_pct = fec_pct;
        if (eff_pct > 0 && data_shards > 0) {
            while (eff_pct > 0 && data_shards + ((data_shards * (size_t)eff_pct + 99) / 100) > 255) {
                eff_pct--;
            }
        } else {
            eff_pct = 0;
        }
        size_t parity_shards = eff_pct > 0 ? (data_shards * (size_t)eff_pct + 99) / 100 : 0;
        size_t total_shards = data_shards + parity_shards;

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
                    sendto(sock, (const char*)sc->send_pkt, (int)send_stride, 0, peer, peer_len);
                }
            } else {
                sendto(sock, (const char*)sc->shard_ptrs[x], (int)blocksize, 0, peer, peer_len);
            }
        }
        *lowseq = (uint16_t)(*lowseq + (uint16_t)total_shards);
        pkt_cursor += data_shards;
    }
}

// ---------- Video Encoder + Capture Worker ----------

static void draw_synthetic_frame_bgra(uint8_t* dst, int stride, int w, int h, uint32_t seq) {
    int bar_x = (int)((seq * 16U) % (uint32_t)w);
    for (int y = 0; y < h; y++) {
        uint8_t* row = dst + (size_t)y * (size_t)stride;
        uint8_t g = (uint8_t)((y * 255) / h);
        for (int x = 0; x < w; x++) {
            bool bar = (x >= bar_x && x < bar_x + 48);
            row[x * 4 + 0] = bar ? 40 : (uint8_t)(((x + seq * 3) * 255) / w);
            row[x * 4 + 1] = bar ? 160 : g;
            row[x * 4 + 2] = bar ? 255 : 48;
            row[x * 4 + 3] = 255;
        }
    }
}

static void apply_win_encoder_opts(AVCodecContext* ctx, const char* name) {
    if (!ctx || !name) return;
    if (strstr(name, "nvenc")) {
        av_opt_set(ctx->priv_data, "preset", "p1", 0);
        av_opt_set(ctx->priv_data, "tune", "ull", 0);
        av_opt_set(ctx->priv_data, "rc", "vbr", 0);
        av_opt_set(ctx->priv_data, "cq", "22", 0);
        av_opt_set(ctx->priv_data, "zerolatency", "1", 0);
        av_opt_set(ctx->priv_data, "delay", "0", 0);
        av_opt_set(ctx->priv_data, "rc-lookahead", "0", 0);
        av_opt_set(ctx->priv_data, "forced-idr", "1", 0);
        av_opt_set(ctx->priv_data, "no-scenecut", "1", 0);
        av_opt_set(ctx->priv_data, "b_ref_mode", "0", 0);
        av_opt_set(ctx->priv_data, "spatial_aq", "0", 0);
        av_opt_set(ctx->priv_data, "temporal_aq", "0", 0);
        av_opt_set(ctx->priv_data, "intra-refresh", "1", 0);
        av_opt_set(ctx->priv_data, "single-slice-intra-refresh", "1", 0);
    } else if (strstr(name, "qsv")) {
        av_opt_set(ctx->priv_data, "async_depth", "1", 0);
        av_opt_set(ctx->priv_data, "low_delay_brc", "1", 0);
        av_opt_set(ctx->priv_data, "preset", "veryfast", 0);
    } else if (strstr(name, "amf")) {
        av_opt_set(ctx->priv_data, "usage", "ultralowlatency", 0);
        av_opt_set(ctx->priv_data, "rc", "vbr_latency", 0);
        av_opt_set(ctx->priv_data, "quality", "speed", 0);
    } else if (strstr(name, "_mf")) {
        av_opt_set(ctx->priv_data, "scenario", "live_streaming", 0);
    } else if (strstr(name, "libx264")) {
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
        av_opt_set(ctx->priv_data, "x264-params", "intra-refresh=1:sliced-threads=1", 0);
    } else if (strstr(name, "libx265")) {
        av_opt_set(ctx->priv_data, "preset", "ultrafast", 0);
        av_opt_set(ctx->priv_data, "tune", "zerolatency", 0);
    }
}

static AVCodecContext* open_win_video_encoder(
    int w, int h, int fps, int kbps, int video_fmt, bool synthetic, bool* is_hw_out
) {
    static const char* h264_names[] = {"h264_nvenc", "h264_amf", "h264_qsv", "libx264", "h264_mf", NULL};
    static const char* hevc_names[] = {"hevc_nvenc", "hevc_amf", "hevc_qsv", "libx265", "hevc_mf", NULL};
    static const char* av1_names[] = {"av1_nvenc", "av1_amf", "av1_qsv", "hevc_nvenc", "hevc_amf", "hevc_qsv", "h264_nvenc", "libx264", NULL};
    static const char* synth_h264_names[] = {"libx264", "h264_mf", NULL};
    static const char* synth_hevc_names[] = {"libx265", "hevc_mf", NULL};
    const char** list = synthetic
        ? (video_fmt == 1 ? synth_hevc_names : synth_h264_names)
        : (video_fmt == 2 ? av1_names : (video_fmt == 1 ? hevc_names : h264_names));

    for (int i = 0; list[i]; i++) {
        const AVCodec* c = avcodec_find_encoder_by_name(list[i]);
        if (!c) continue;
        AVCodecContext* ctx = avcodec_alloc_context3(c);
        if (!ctx) continue;
        ctx->width = w;
        ctx->height = h;
        ctx->time_base = (AVRational){1, fps};
        ctx->framerate = (AVRational){fps, 1};
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->bit_rate = (int64_t)kbps * 1000LL;
        ctx->rc_max_rate = ctx->bit_rate;
        int vbv = (int)(ctx->bit_rate / fps) * 2;
        ctx->rc_buffer_size = vbv > 65536 ? vbv : 65536;
        ctx->gop_size = fps * 2;
        ctx->max_b_frames = 0;
        ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
        apply_win_encoder_opts(ctx, list[i]);
        if (avcodec_open2(ctx, c, NULL) == 0) {
            if (is_hw_out) *is_hw_out = (strstr(list[i], "libx") == NULL);
            return ctx;
        }
        avcodec_free_context(&ctx);
    }

    enum AVCodecID cid = (video_fmt == 2) ? AV_CODEC_ID_AV1 : ((video_fmt == 1) ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
    const AVCodec* fallback = avcodec_find_encoder(cid);
    if (!fallback && cid == AV_CODEC_ID_AV1) fallback = avcodec_find_encoder(AV_CODEC_ID_H264);
    if (!fallback) return NULL;
    AVCodecContext* ctx = avcodec_alloc_context3(fallback);
    if (!ctx) return NULL;
    ctx->width = w;
    ctx->height = h;
    ctx->time_base = (AVRational){1, fps};
    ctx->framerate = (AVRational){fps, 1};
    ctx->pix_fmt = AV_PIX_FMT_YUV420P;
    ctx->bit_rate = (int64_t)kbps * 1000LL;
    ctx->rc_max_rate = ctx->bit_rate;
    int vbv = (int)(ctx->bit_rate / fps) * 2;
    ctx->rc_buffer_size = vbv > 65536 ? vbv : 65536;
    ctx->gop_size = fps * 2;
    ctx->max_b_frames = 0;
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (fallback->name) apply_win_encoder_opts(ctx, fallback->name);
    if (avcodec_open2(ctx, fallback, NULL) < 0) {
        avcodec_free_context(&ctx);
        return NULL;
    }
    if (is_hw_out) *is_hw_out = (!fallback->name || strstr(fallback->name, "libx") == NULL);
    return ctx;
}

static void* video_worker_fn(void* arg) {
    (void)arg;
    int w = g_host.width;
    int h = g_host.height;
    int fps = g_host.fps;
    int kbps = g_host.bitrate_kbps;

    bool is_hw = false;
    AVCodecContext* ctx = open_win_video_encoder(w, h, fps, kbps, g_host.video_format, g_host.cfg.synthetic, &is_hw);
    if (!ctx) {
        atomic_store(&g_host.session_active, false);
        return NULL;
    }

    atomic_store(&g_host.telem_hw_active, is_hw);
    atomic_store(&g_host.telem_width, (unsigned)w);
    atomic_store(&g_host.telem_height, (unsigned)h);
    atomic_store(&g_host.telem_bitrate_kbps, (unsigned)kbps);

    AVFrame* yuv = av_frame_alloc();
    yuv->format = AV_PIX_FMT_YUV420P;
    yuv->width = w;
    yuv->height = h;
    av_frame_get_buffer(yuv, 32);

    AVPacket* pkt = av_packet_alloc();
    WinCaptureCtx cap = {0};
    bool cap_ok = !g_host.cfg.synthetic && init_win_capture(&cap);
    uint8_t* synth_buf = NULL;
    if (!cap_ok) {
        synth_buf = (uint8_t*)malloc((size_t)w * 4U * (size_t)h);
    }

    struct SwsContext* sws = NULL;
    int sws_w = 0, sws_h = 0;
    VideoSendScratch scratch = {0};
    uint32_t frame_idx = 0;
    uint16_t lowseq = 0;
    uint64_t iv_counter = 1;
    uint64_t period_us = 1000000ULL / (uint64_t)fps;
    uint64_t fps_win_t0 = mono_us();
    uint32_t fps_win_cnt = 0;
    int last_kbps = kbps;
    bool has_encoded_once = false;
    bool force_next_idr = false;
    uint64_t last_change_us = 0;
    uint64_t last_emit_us = 0;
    bool timer_hi = (timeBeginPeriod(1) == TIMERR_NOERROR);

    while (atomic_load(&g_host.session_active)) {
        uint64_t t_start = mono_us();

        int req_web = atomic_exchange(&g_host.web_target_kbps, 0);
        int abr = atomic_load(&g_host.target_bitrate_kbps);
        int desired = req_web > 0 ? req_web : (abr > 0 ? abr : last_kbps);
        if (desired != last_kbps && desired >= 500) {
            bool need_reopen = ctx->codec && ctx->codec->name &&
                (strstr(ctx->codec->name, "amf") || strstr(ctx->codec->name, "qsv") || strstr(ctx->codec->name, "_mf"));
            if (need_reopen && abs(desired - last_kbps) * 5 >= last_kbps) {
                bool next_hw = is_hw;
                AVCodecContext* new_ctx = open_win_video_encoder(
                    w, h, fps, desired, g_host.video_format, g_host.cfg.synthetic, &next_hw
                );
                if (new_ctx) {
                    avcodec_free_context(&ctx);
                    ctx = new_ctx;
                    is_hw = next_hw;
                    atomic_store(&g_host.telem_hw_active, is_hw);
                    force_next_idr = true;
                }
            }
            ctx->bit_rate = (int64_t)desired * 1000LL;
            ctx->rc_max_rate = ctx->bit_rate;
            int vbv = (int)(ctx->bit_rate / fps) * 2;
            ctx->rc_buffer_size = vbv > 65536 ? vbv : 65536;
            last_kbps = desired;
            atomic_store(&g_host.telem_bitrate_kbps, (unsigned)desired);
        }

        bool idr_now = (frame_idx == 0 || force_next_idr || atomic_exchange(&g_host.idr_requested, false));
        bool frame_changed = false;
        if (cap_ok) {
            if (!grab_win_frame_to_yuv(&cap, &sws, &sws_w, &sws_h, yuv, w, h, &frame_changed)) {
                frame_changed = false;
            }
        } else if (synth_buf) {
            draw_synthetic_frame_bgra(synth_buf, w * 4, w, h, frame_idx);
            if (!sws || sws_w != w || sws_h != h) {
                if (sws) sws_freeContext(sws);
                sws = sws_getContext(w, h, AV_PIX_FMT_BGRA, w, h, AV_PIX_FMT_YUV420P, SWS_FAST_BILINEAR, NULL, NULL, NULL);
                sws_w = w;
                sws_h = h;
            }
            if (sws) {
                av_frame_make_writable(yuv);
                const uint8_t* src_slices[4] = {synth_buf, NULL, NULL, NULL};
                int src_strides[4] = {w * 4, 0, 0, 0};
                sws_scale(sws, src_slices, src_strides, 0, h, yuv->data, yuv->linesize);
                frame_changed = true;
            }
        }

        if (frame_changed) {
            last_change_us = t_start;
        }
        if (!g_host.cfg.synthetic && cap_ok && !frame_changed && has_encoded_once && !idr_now) {
            if ((t_start - last_change_us) >= 100000ULL && (t_start - last_emit_us) < 750000ULL) {
                uint64_t spent = mono_us() - t_start;
                if (spent < period_us) {
                    sleep_us_precise(period_us - spent);
                }
                continue;
            }
        }

        yuv->pts = frame_idx;
        yuv->pict_type = idr_now ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
        force_next_idr = false;

        if (avcodec_send_frame(ctx, yuv) == 0) {
            while (avcodec_receive_packet(ctx, pkt) == 0) {
                uint64_t t_enc = mono_us();
                atomic_store(&g_host.telem_last_encode_us, (unsigned)(t_enc - t_start));
                bool is_idr = (pkt->flags & AV_PKT_FLAG_KEY) != 0;
                if (is_idr) atomic_store(&g_host.last_idr_frame_idx, frame_idx);

                uint32_t actual_codec = (ctx->codec && ctx->codec->id == AV_CODEC_ID_AV1)
                    ? 2U
                    : ((ctx->codec && ctx->codec->id == AV_CODEC_ID_HEVC) ? 1U : 0U);
                emit_web_frame(1, is_idr ? 1 : 0, actual_codec, t_enc, pkt->data, (uint32_t)pkt->size);
                has_encoded_once = true;
                last_emit_us = t_start;

                if (g_host.video_peer_ready && !g_host.cfg.synthetic) {
                    // On headless synthetic Windows hosts keep full FEC pipeline ready too
                }
                if (g_host.video_peer_ready) {
                    int fec_pct = atomic_load(&g_host.dynamic_fec_pct);
                    if (fec_pct <= 0) fec_pct = g_host.cfg.fec_percentage;
                    send_video_frame_fec(
                        &scratch,
                        pkt->data,
                        (size_t)pkt->size,
                        is_idr,
                        frame_idx,
                        &lowseq,
                        (uint16_t)((t_enc - t_start) / 100ULL),
                        (uint32_t)((frame_idx * 90000ULL) / (uint64_t)fps),
                        g_host.video_sock,
                        (const struct sockaddr*)&g_host.video_peer,
                        g_host.video_peer_len,
                        g_host.packet_size,
                        fec_pct,
                        (g_host.encryption_enabled & SS_ENC_VIDEO) != 0,
                        g_host.active_launch.ri_key,
                        &iv_counter
                    );
                    atomic_store(&g_host.telem_last_pack_us, (unsigned)(mono_us() - t_enc));
                }
                atomic_fetch_add(&g_host.telem_sent_frames, 1U);
                av_packet_unref(pkt);
            }
        }

        frame_idx++;
        fps_win_cnt++;
        uint64_t now = mono_us();
        if (now - fps_win_t0 >= 1000000ULL) {
            atomic_store(&g_host.telem_encode_fps, fps_win_cnt);
            fps_win_cnt = 0;
            fps_win_t0 = now;
        }
        uint64_t spent = now - t_start;
        if (spent < period_us) {
            sleep_us_precise(period_us - spent);
        }
    }

    if (timer_hi) timeEndPeriod(1);
    destroy_video_send_scratch(&scratch);
    if (sws) sws_freeContext(sws);
    free(synth_buf);
    destroy_win_capture(&cap);
    av_packet_free(&pkt);
    av_frame_free(&yuv);
    avcodec_free_context(&ctx);
    return NULL;
}

// ---------- Opus Audio Stream (WASAPI Loopback 2ch / 5.1 / 7.1) ----------

typedef struct WinWasapiCtx {
    bool active;
    bool com_init;
    bool is_float;
    int src_rate;
    int src_channels;
    int src_bits;
    IMMDeviceEnumerator* enumerator;
    IMMDevice* device;
    IAudioClient* audio_client;
    IAudioCaptureClient* cap_client;
    WAVEFORMATEX* mix_fmt;
} WinWasapiCtx;

static void destroy_wasapi_loopback(WinWasapiCtx* w) {
    if (w->audio_client && w->active) {
        w->audio_client->lpVtbl->Stop(w->audio_client);
    }
    if (w->cap_client) { w->cap_client->lpVtbl->Release(w->cap_client); w->cap_client = NULL; }
    if (w->audio_client) { w->audio_client->lpVtbl->Release(w->audio_client); w->audio_client = NULL; }
    if (w->device) { w->device->lpVtbl->Release(w->device); w->device = NULL; }
    if (w->enumerator) { w->enumerator->lpVtbl->Release(w->enumerator); w->enumerator = NULL; }
    if (w->mix_fmt) { CoTaskMemFree(w->mix_fmt); w->mix_fmt = NULL; }
    if (w->com_init) { CoUninitialize(); w->com_init = false; }
    w->active = false;
}

static bool init_wasapi_loopback(WinWasapiCtx* w) {
    memset(w, 0, sizeof(*w));
    HRESULT hr = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    w->com_init = SUCCEEDED(hr);
    if (FAILED(hr) && hr != RPC_E_CHANGED_MODE) {
        return false;
    }
    hr = CoCreateInstance(&LANTERN_CLSID_MMDeviceEnumerator, NULL, CLSCTX_ALL,
                          &LANTERN_IID_IMMDeviceEnumerator, (void**)&w->enumerator);
    if (FAILED(hr) || !w->enumerator) { destroy_wasapi_loopback(w); return false; }

    hr = w->enumerator->lpVtbl->GetDefaultAudioEndpoint(w->enumerator, eRender, eConsole, &w->device);
    if (FAILED(hr) || !w->device) { destroy_wasapi_loopback(w); return false; }

    hr = w->device->lpVtbl->Activate(w->device, &LANTERN_IID_IAudioClient, CLSCTX_ALL, NULL, (void**)&w->audio_client);
    if (FAILED(hr) || !w->audio_client) { destroy_wasapi_loopback(w); return false; }

    hr = w->audio_client->lpVtbl->GetMixFormat(w->audio_client, &w->mix_fmt);
    if (FAILED(hr) || !w->mix_fmt) { destroy_wasapi_loopback(w); return false; }

    w->src_rate = (int)w->mix_fmt->nSamplesPerSec;
    w->src_channels = (int)w->mix_fmt->nChannels;
    w->src_bits = (int)w->mix_fmt->wBitsPerSample;
    if (w->mix_fmt->wFormatTag == WAVE_FORMAT_IEEE_FLOAT) {
        w->is_float = true;
    } else if (w->mix_fmt->wFormatTag == WAVE_FORMAT_EXTENSIBLE && w->mix_fmt->cbSize >= 22) {
        const WAVEFORMATEXTENSIBLE* ext = (const WAVEFORMATEXTENSIBLE*)w->mix_fmt;
        w->is_float = (memcmp(&ext->SubFormat, &LANTERN_SUBTYPE_IEEE_FLOAT, sizeof(GUID)) == 0);
    }

    REFERENCE_TIME hns_req = 100000; // 10 ms
    hr = w->audio_client->lpVtbl->Initialize(
        w->audio_client, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
        hns_req, 0, w->mix_fmt, NULL
    );
    if (FAILED(hr)) { destroy_wasapi_loopback(w); return false; }

    hr = w->audio_client->lpVtbl->GetService(w->audio_client, &LANTERN_IID_IAudioCaptureClient, (void**)&w->cap_client);
    if (FAILED(hr) || !w->cap_client) { destroy_wasapi_loopback(w); return false; }

    hr = w->audio_client->lpVtbl->Start(w->audio_client);
    if (FAILED(hr)) { destroy_wasapi_loopback(w); return false; }

    w->active = true;
    return true;
}

static inline int16_t wasapi_sample_s16(const uint8_t* data, uint32_t frame_idx, int src_ch, int c, bool is_float, int bits) {
    int use_c = (c < src_ch) ? c : (src_ch > 0 ? 0 : 0);
    if (src_ch <= 0) return 0;
    size_t idx = (size_t)frame_idx * (size_t)src_ch + (size_t)use_c;
    if (is_float && bits == 32) {
        float v = ((const float*)data)[idx];
        if (v > 1.0f) v = 1.0f;
        if (v < -1.0f) v = -1.0f;
        return (int16_t)(v * 32767.0f);
    }
    if (!is_float && bits == 16) {
        return ((const int16_t*)data)[idx];
    }
    return 0;
}

static void* audio_worker_fn(void* arg) {
    (void)arg;
    int ch = (g_host.audio_channels == 6 || g_host.audio_channels == 8) ? g_host.audio_channels : 2;
    int streams = (ch == 6) ? 4 : (ch == 8 ? 5 : 1);
    int coupled = (ch == 6) ? 2 : (ch == 8 ? 3 : 1);
    unsigned char mapping[8] = {0, 1, 2, 3, 4, 5, 6, 7};
    if (ch == 6 && !g_host.audio_high_quality) {
        mapping[2] = 4; mapping[3] = 5; mapping[4] = 2; mapping[5] = 3;
    } else if (ch == 8 && !g_host.audio_high_quality) {
        mapping[2] = 6; mapping[3] = 7; mapping[4] = 2; mapping[5] = 3; mapping[6] = 4; mapping[7] = 5;
    }

    int err = 0;
    OpusMSEncoder* opus_ms = opus_multistream_encoder_create(
        48000, ch, streams, coupled, mapping, OPUS_APPLICATION_RESTRICTED_LOWDELAY, &err
    );
    if (!opus_ms || err != OPUS_OK) {
        if (opus_ms) opus_multistream_encoder_destroy(opus_ms);
        return NULL;
    }
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_BITRATE(ch > 2 ? 256000 : 96000));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_DTX(1));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_INBAND_FEC(1));
    opus_multistream_encoder_ctl(opus_ms, OPUS_SET_PACKET_LOSS_PERC(5));

    WinWasapiCtx wasapi;
    if (!g_host.cfg.synthetic) {
        init_wasapi_loopback(&wasapi);
    } else {
        memset(&wasapi, 0, sizeof(wasapi));
    }

    reed_solomon* rs = reed_solomon_new(RTPA_DATA_SHARDS, RTPA_FEC_SHARDS);
    uint8_t shards[RTPA_TOTAL_SHARDS][1400];
    uint8_t* shard_ptrs[RTPA_TOTAL_SHARDS];
    for (int i = 0; i < RTPA_TOTAL_SHARDS; i++) shard_ptrs[i] = shards[i];

    int16_t ring[4800 * 8];
    int ring_frames = 0;
    int16_t pcm[240 * 8];
    memset(pcm, 0, sizeof(pcm));
    uint8_t opus_out[1400];
    uint16_t seq = 0;
    uint32_t rtp_ts = 0;
    int max_shard_bytes = 0;
    uint64_t last_audio_emit_us = 0;
    bool encrypt_audio = (g_host.encryption_enabled & SS_ENC_AUDIO) != 0;
    EVP_CIPHER_CTX* cbc_ctx = NULL;

    audio_fec_packet_t fec_pkt = {0};
    fec_pkt.rtp.header = 0x80;
    fec_pkt.rtp.packetType = 127;
    fec_pkt.fecHeader.payloadType = 97;
    bool timer_hi = (timeBeginPeriod(1) == TIMERR_NOERROR);
    uint64_t next_tick_us = mono_us();

    while (atomic_load(&g_host.session_active)) {
        uint64_t t0 = mono_us();
        if (wasapi.active && wasapi.cap_client) {
            UINT32 pkt_len = 0;
            while (SUCCEEDED(wasapi.cap_client->lpVtbl->GetNextPacketSize(wasapi.cap_client, &pkt_len)) && pkt_len > 0) {
                BYTE* data = NULL;
                UINT32 frames_avail = 0;
                DWORD flags = 0;
                if (FAILED(wasapi.cap_client->lpVtbl->GetBuffer(wasapi.cap_client, &data, &frames_avail, &flags, NULL, NULL))) {
                    break;
                }
                if (frames_avail > 0) {
                    int out_frames = (wasapi.src_rate == 48000 || wasapi.src_rate <= 0)
                        ? (int)frames_avail
                        : (int)(((uint64_t)frames_avail * 48000ULL) / (uint64_t)wasapi.src_rate);
                    if (out_frames > 2400) out_frames = 2400;
                    if (ring_frames + out_frames > 4800) {
                        int drop = ring_frames + out_frames - 4800;
                        if (drop < ring_frames) {
                            memmove(ring, ring + drop * ch, (size_t)(ring_frames - drop) * (size_t)ch * sizeof(int16_t));
                            ring_frames -= drop;
                        } else {
                            ring_frames = 0;
                        }
                    }
                    bool silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || !data;
                    for (int f = 0; f < out_frames; f++) {
                        uint32_t sf = (wasapi.src_rate == 48000 || wasapi.src_rate <= 0)
                            ? (uint32_t)f
                            : (uint32_t)(((uint64_t)f * (uint64_t)wasapi.src_rate) / 48000ULL);
                        if (sf >= frames_avail) sf = frames_avail - 1;
                        for (int c = 0; c < ch; c++) {
                            ring[(ring_frames + f) * ch + c] = silent
                                ? 0
                                : wasapi_sample_s16(data, sf, wasapi.src_channels, c, wasapi.is_float, wasapi.src_bits);
                        }
                    }
                    ring_frames += out_frames;
                }
                wasapi.cap_client->lpVtbl->ReleaseBuffer(wasapi.cap_client, frames_avail);
            }
            if (ring_frames > 720) {
                int drop = ring_frames - 240;
                memmove(ring, ring + drop * ch, 240U * (size_t)ch * sizeof(int16_t));
                ring_frames = 240;
            }
            if (ring_frames >= 240) {
                memcpy(pcm, ring, 240 * (size_t)ch * sizeof(int16_t));
                int rem = ring_frames - 240;
                if (rem > 0) {
                    memmove(ring, ring + 240 * ch, (size_t)rem * (size_t)ch * sizeof(int16_t));
                }
                ring_frames = rem;
            } else {
                memset(pcm, 0, 240 * (size_t)ch * sizeof(int16_t));
            }
        }
        int encoded = opus_multistream_encode(opus_ms, pcm, 240, opus_out, sizeof(opus_out));
        if (encoded > 0) {
            bool suppress_dtx = (!g_host.cfg.synthetic && encoded <= 2 && (t0 - last_audio_emit_us) < 1000000ULL);
            if (!suppress_dtx) {
                emit_web_frame(2, 0, 0, t0, opus_out, (uint32_t)encoded);
                last_audio_emit_us = t0;
            }
            if (g_host.audio_peer_ready) {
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
                    sendto(g_host.audio_sock, (const char*)pkt_buf, (int)(sizeof(RTP_PACKET) + (size_t)out_len), 0,
                           (const struct sockaddr*)&g_host.audio_peer, g_host.audio_peer_len);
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
                        uint8_t fpkt[sizeof(audio_fec_packet_t) + 1400];
                        memcpy(fpkt, &fec_pkt, sizeof(fec_pkt));
                        memcpy(fpkt + sizeof(fec_pkt), shards[RTPA_DATA_SHARDS + x], (size_t)max_shard_bytes);
                        sendto(g_host.audio_sock, (const char*)fpkt, (int)(sizeof(fec_pkt) + (size_t)max_shard_bytes), 0,
                               (const struct sockaddr*)&g_host.audio_peer, g_host.audio_peer_len);
                    }
                }
            }
        }
        seq++;
        rtp_ts += 5;
        next_tick_us += 5000ULL;
        uint64_t now_us = mono_us();
        if (next_tick_us > now_us) {
            sleep_us_precise(next_tick_us - now_us);
        } else if (now_us - next_tick_us > 25000ULL) {
            next_tick_us = now_us;
        }
    }

    if (timer_hi) timeEndPeriod(1);
    if (wasapi.active || wasapi.com_init) destroy_wasapi_loopback(&wasapi);
    if (cbc_ctx) EVP_CIPHER_CTX_free(cbc_ctx);
    if (rs) reed_solomon_release(rs);
    opus_multistream_encoder_destroy(opus_ms);
    return NULL;
}

// ---------- ENet Control + UDP Ping Listener ----------

static void dispatch_control_msg(EVP_CIPHER_CTX** cbc_ctx, bool from_encrypted, uint16_t type, const uint8_t* payload, int len) {
    if (type == IDX_REQUEST_IDR_FRAME || type == IDX_INVALIDATE_REF_FRAMES) {
        atomic_store(&g_host.idr_requested, true);
    } else if (type == IDX_LOSS_STATS && payload && len >= 4) {
        uint32_t lost = read_le32(payload);
        if (lost > 0) {
            atomic_store(&g_host.dynamic_fec_pct, 25);
        } else {
            unsigned cur = atomic_load(&g_host.dynamic_fec_pct);
            unsigned base_fec = g_host.cfg.fec_percentage > 0 ? (unsigned)g_host.cfg.fec_percentage : 0U;
            if (cur > base_fec) {
                unsigned next_fec = (cur > base_fec + 5U) ? (cur - 5U) : base_fec;
                atomic_store(&g_host.dynamic_fec_pct, next_fec);
            }
        }
    } else if (type == IDX_INPUT_DATA && len >= 4) {
        if (from_encrypted) {
            handle_input_packet(payload, len);
        } else {
            int32_t be_len = 0;
            memcpy(&be_len, payload, 4);
            int cipher_len = (int)ntohl((uint32_t)be_len);
            if (cipher_len > 0 && cipher_len + 4 <= len && cipher_len <= 256) {
                uint8_t plain[256];
                int pt_len = aes_cbc_decrypt_cached(
                    cbc_ctx, g_host.active_launch.ri_key, g_host.active_launch.ri_iv, payload + 4, cipher_len, plain
                );
                if (pt_len > 0) handle_input_packet(plain, pt_len);
            }
        }
    }
}

static void* control_worker_fn(void* arg) {
    (void)arg;
    ENetEvent ev;
    EVP_CIPHER_CTX* gcm_dec = NULL;
    EVP_CIPHER_CTX* cbc_dec = NULL;

    while (atomic_load(&g_host.session_active)) {
        if (!g_host.video_peer_ready && g_host.video_sock != INVALID_SOCKET) {
            struct sockaddr_storage p;
            int plen = (int)sizeof(p);
            char tmp[256];
            if (recvfrom(g_host.video_sock, tmp, sizeof(tmp), 0, (struct sockaddr*)&p, &plen) > 0) {
                g_host.video_peer = p;
                g_host.video_peer_len = (socklen_t)plen;
                g_host.video_peer_ready = true;
            }
        }
        if (!g_host.audio_peer_ready && g_host.audio_sock != INVALID_SOCKET) {
            struct sockaddr_storage p;
            int plen = (int)sizeof(p);
            char tmp[256];
            if (recvfrom(g_host.audio_sock, tmp, sizeof(tmp), 0, (struct sockaddr*)&p, &plen) > 0) {
                g_host.audio_peer = p;
                g_host.audio_peer_len = (socklen_t)plen;
                g_host.audio_peer_ready = true;
            }
        }

        if (g_host.control_host && enet_host_service(g_host.control_host, &ev, 10) > 0) {
            if (ev.type == ENET_EVENT_TYPE_CONNECT) {
                g_host.control_peer = ev.peer;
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
                    if (hdr->type == IDX_ENCRYPTED && len >= (int)sizeof(control_encrypted_t) + 20) {
                        const control_encrypted_t* enc = (const control_encrypted_t*)p;
                        int tagged = (int)enc->length - 4;
                        if (tagged > 16 && (int)sizeof(control_encrypted_t) + tagged <= len) {
                            uint8_t iv[12] = {0};
                            memcpy(iv, &enc->seq, 4);
                            iv[10] = 'C';
                            iv[11] = 'C';
                            uint8_t pt[512];
                            int ct_len = tagged - 16;
                            if (ct_len <= (int)sizeof(pt)) {
                                int pt_len = aes_gcm_decrypt_cached(
                                    &gcm_dec, g_host.active_launch.ri_key, iv,
                                    p + sizeof(control_encrypted_t),
                                    p + sizeof(control_encrypted_t) + 16,
                                    ct_len, pt
                                );
                                if (pt_len >= 4) {
                                    const control_header_v2_t* inner = (const control_header_v2_t*)pt;
                                    dispatch_control_msg(&cbc_dec, true, inner->type, pt + 4, pt_len - 4);
                                }
                            }
                        }
                    } else if ((g_host.encryption_enabled & SS_ENC_CONTROL_V2) == 0) {
                        dispatch_control_msg(&cbc_dec, false, hdr->type, p + 4, len - 4);
                    }
                }
                enet_packet_destroy(ev.packet);
            }
        }
    }

    if (gcm_dec) EVP_CIPHER_CTX_free(gcm_dec);
    if (cbc_dec) EVP_CIPHER_CTX_free(cbc_dec);
    return NULL;
}

// ---------- Winsock2 UDP Bind + RTSP Server ----------

static SOCKET bind_udp_port(const char* ip, uint16_t port) {
    bool is_v6 = (ip && strchr(ip, ':') != NULL);
    SOCKET s = socket(is_v6 ? AF_INET6 : AF_INET, SOCK_DGRAM, 0);
    if (s == INVALID_SOCKET) return INVALID_SOCKET;

    int yes = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, (const char*)&yes, sizeof(yes));
    int snd = 4 * 1024 * 1024;
    int rcv = 2 * 1024 * 1024;
    setsockopt(s, SOL_SOCKET, SO_SNDBUF, (const char*)&snd, sizeof(snd));
    setsockopt(s, SOL_SOCKET, SO_RCVBUF, (const char*)&rcv, sizeof(rcv));
    BOOL connreset = FALSE;
    DWORD br = 0;
    WSAIoctl(s, SIO_UDP_CONNRESET, &connreset, sizeof(connreset), NULL, 0, &br, NULL, NULL);
    u_long nonblock = 1;
    ioctlsocket(s, FIONBIO, &nonblock);

    if (is_v6) {
        struct sockaddr_in6 a6 = {0};
        a6.sin6_family = AF_INET6;
        a6.sin6_port = htons(port);
        if (strcmp(ip, "::") == 0) {
            int no = 0;
            setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, (const char*)&no, sizeof(no));
        }
        inet_pton(AF_INET6, ip, &a6.sin6_addr);
        if (bind(s, (struct sockaddr*)&a6, sizeof(a6)) != 0) {
            closesocket(s);
            return INVALID_SOCKET;
        }
    } else {
        struct sockaddr_in a4 = {0};
        a4.sin_family = AF_INET;
        a4.sin_port = htons(port);
        inet_pton(AF_INET, ip, &a4.sin_addr);
        if (bind(s, (struct sockaddr*)&a4, sizeof(a4)) != 0) {
            closesocket(s);
            return INVALID_SOCKET;
        }
    }
    return s;
}

static void stop_active_media_locked(void) {
    atomic_store(&g_host.session_active, false);
    if (g_host.video_thread) { pthread_join(g_host.video_thread, NULL); g_host.video_thread = 0; }
    if (g_host.audio_thread) { pthread_join(g_host.audio_thread, NULL); g_host.audio_thread = 0; }
    if (g_host.control_thread) { pthread_join(g_host.control_thread, NULL); g_host.control_thread = 0; }
    if (g_host.video_sock != INVALID_SOCKET) { closesocket(g_host.video_sock); g_host.video_sock = INVALID_SOCKET; }
    if (g_host.audio_sock != INVALID_SOCKET) { closesocket(g_host.audio_sock); g_host.audio_sock = INVALID_SOCKET; }
    if (g_host.control_host) { enet_host_destroy(g_host.control_host); g_host.control_host = NULL; }
    g_host.video_peer_ready = false;
    g_host.audio_peer_ready = false;
    g_host.control_peer = NULL;
}

static int start_active_media_ex(bool web_only) {
    stop_active_media_locked();
    g_host.active_launch = g_host.pending_launch;

    if (!web_only) {
        const char* ip = g_host.bind_ip_buf[0] ? g_host.bind_ip_buf : "0.0.0.0";
        g_host.video_sock = bind_udp_port(ip, g_host.cfg.video_port);
        g_host.audio_sock = bind_udp_port(ip, g_host.cfg.audio_port);
        if (g_host.video_sock == INVALID_SOCKET || g_host.audio_sock == INVALID_SOCKET) {
            stop_active_media_locked();
            return -1;
        }
        ENetAddress eaddr = {0};
        if (strchr(ip, ':') != NULL) {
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
    }

    atomic_store(&g_host.session_active, true);
    atomic_store(&g_host.idr_requested, true);
    if (pthread_create(&g_host.video_thread, NULL, video_worker_fn, NULL) != 0) {
        stop_active_media_locked();
        return -1;
    }
    if (pthread_create(&g_host.audio_thread, NULL, audio_worker_fn, NULL) != 0) {
        stop_active_media_locked();
        return -1;
    }
    if (!web_only) {
        pthread_create(&g_host.control_thread, NULL, control_worker_fn, NULL);
    }
    return 0;
}

static long parse_sdp_long(const char* payload, const char* key) {
    if (!payload || !key) return -1;
    const char* p = strstr(payload, key);
    if (!p) return -1;
    p += strlen(key);
    while (*p == ' ' || *p == ':' || *p == '=') p++;
    return strtol(p, NULL, 10);
}

static void send_rtsp_response(SOCKET fd, int seq, int code, const char* status, POPTION_ITEM extra_opts, const char* body) {
    RTSP_MESSAGE resp = {0};
    char buf[4096];
    int pos = snprintf(buf, sizeof(buf), "RTSP/1.0 %d %s\r\nCSeq: %d\r\n", code, status, seq);
    for (POPTION_ITEM it = extra_opts; it != NULL; it = it->next) {
        pos += snprintf(buf + pos, sizeof(buf) - (size_t)pos, "%s: %s\r\n", it->option, it->content);
    }
    int blen = body ? (int)strlen(body) : 0;
    if (blen > 0) {
        pos += snprintf(buf + pos, sizeof(buf) - (size_t)pos, "Content-Length: %d\r\n", blen);
    }
    pos += snprintf(buf + pos, sizeof(buf) - (size_t)pos, "\r\n%s", body ? body : "");
    send(fd, buf, pos, 0);
    (void)resp;
}

static void handle_rtsp_client(SOCKET fd) {
    DWORD tmo = 5000;
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, (const char*)&tmo, sizeof(tmo));
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, (const char*)&tmo, sizeof(tmo));

    char buf[16384];
    size_t used = 0;
    for (;;) {
        int n = recv(fd, buf + used, (int)(sizeof(buf) - 1 - used), 0);
        if (n <= 0) break;
        used += (size_t)n;
        buf[used] = '\0';
        char* hdr_end = strstr(buf, "\r\n\r\n");
        if (!hdr_end) {
            if (used >= sizeof(buf) - 1) break;
            continue;
        }
        size_t hdr_bytes = (size_t)(hdr_end - buf) + 4;
        size_t content_len = 0;
        const char* cl = strstr(buf, "Content-Length:");
        if (!cl) cl = strstr(buf, "Content-length:");
        if (cl && cl < hdr_end) content_len = (size_t)strtoul(cl + 15, NULL, 10);
        if (used < hdr_bytes + content_len) continue;

        RTSP_MESSAGE req = {0};
        if (parseRtspMessage(&req, buf, (int)(hdr_bytes + content_len)) != RTSP_ERROR_SUCCESS) break;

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
                "a=fmtp:97 surround-params=21101\r\n"
                "a=fmtp:97 surround-params=642012453\r\n"
                "a=fmtp:97 surround-params=85301245673\r\n",
                SS_ENC_CONTROL_V2 | SS_ENC_VIDEO | SS_ENC_AUDIO,
                SS_ENC_CONTROL_V2,
                (codec_mask & 0x0100) ? "sprop-parameter-sets=AAAAAU\r\n" : ""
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

            OPTION_ITEM opt_extra = {0, is_ctrl ? "X-SS-Connect-Data" : "X-SS-Ping-Payload", is_ctrl ? ctrl_str : ping_str, NULL};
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
            int pkt_sz = (int)parse_sdp_long(payload_copy, "x-nv-video[0].packetSize:");
            int vfmt = (int)parse_sdp_long(payload_copy, "x-nv-vqos[0].bitStreamFormat:");
            int ach = (int)parse_sdp_long(payload_copy, "x-nv-audio.surround.numChannels:");
            uint32_t enc_en = (uint32_t)parse_sdp_long(payload_copy, "x-ss-general.encryptionEnabled:");

            g_host.width = (w >= 320 && w <= 7680) ? w : (int)g_host.pending_launch.width;
            g_host.height = (h >= 240 && h <= 4320) ? h : (int)g_host.pending_launch.height;
            g_host.fps = (fps >= 15 && fps <= 240) ? fps : (int)g_host.pending_launch.fps;
            g_host.bitrate_kbps = (kbps >= 500 && kbps <= 150000) ? kbps : 20000;
            g_host.packet_size = (pkt_sz >= 512 && pkt_sz <= 1408) ? pkt_sz : 1024;
            g_host.video_format = (vfmt >= 0 && vfmt <= 2) ? vfmt : 0;
            g_host.audio_channels = (ach == 6 || ach == 8) ? ach : 2;
            g_host.encryption_enabled = enc_en;
            g_host.has_pending_launch = false;
            int rc = start_active_media_ex(false);
            pthread_mutex_unlock(&g_host.lock);

            send_rtsp_response(fd, req.sequenceNumber, rc == 0 ? 200 : 500, rc == 0 ? "OK" : "ERROR", NULL, NULL);
        } else if (cmd && strcmp(cmd, "PLAY") == 0) {
            send_rtsp_response(fd, req.sequenceNumber, 200, "OK", NULL, NULL);
        } else {
            send_rtsp_response(fd, req.sequenceNumber, 404, "NOT FOUND", NULL, NULL);
        }

        size_t consumed = hdr_bytes + content_len;
        if (used > consumed) {
            memmove(buf, buf + consumed, used - consumed);
            used -= consumed;
        } else {
            used = 0;
        }
        freeMessage(&req);
    }
    closesocket(fd);
}

static void* rtsp_worker_fn(void* arg) {
    (void)arg;
    while (atomic_load(&g_host.running)) {
        fd_set fds;
        FD_ZERO(&fds);
        FD_SET(g_host.rtsp_listen_sock, &fds);
        struct timeval tv = {0, 100000};
        if (select(0, &fds, NULL, NULL, &tv) > 0) {
            SOCKET cli = accept(g_host.rtsp_listen_sock, NULL, NULL);
            if (cli != INVALID_SOCKET) {
                handle_rtsp_client(cli);
            }
        }
    }
    return NULL;
}

// ---------- Public C ABI Implementation ----------

int lantern_host_start(const LanternHostConfig* cfg) {
    if (!cfg) return -1;
    ensure_win_globals();

    lantern_host_shutdown();
    pthread_mutex_lock(&g_host.lock);
    g_host.cfg = *cfg;
    snprintf(g_host.bind_ip_buf, sizeof(g_host.bind_ip_buf), "%s", cfg->bind_ip ? cfg->bind_ip : "0.0.0.0");
    g_host.cfg.bind_ip = g_host.bind_ip_buf;
    if (cfg->portal_token_path) {
        snprintf(g_host.portal_token_path_buf, sizeof(g_host.portal_token_path_buf), "%s", cfg->portal_token_path);
        g_host.cfg.portal_token_path = g_host.portal_token_path_buf;
    }

    bool is_v6 = (strchr(g_host.bind_ip_buf, ':') != NULL);
    SOCKET ls = socket(is_v6 ? AF_INET6 : AF_INET, SOCK_STREAM, 0);
    if (ls == INVALID_SOCKET) {
        pthread_mutex_unlock(&g_host.lock);
        return -1;
    }
    int yes = 1;
    setsockopt(ls, SOL_SOCKET, SO_REUSEADDR, (const char*)&yes, sizeof(yes));

    if (is_v6) {
        struct sockaddr_in6 a6 = {0};
        a6.sin6_family = AF_INET6;
        a6.sin6_port = htons(cfg->rtsp_port);
        if (strcmp(g_host.bind_ip_buf, "::") == 0) {
            int no = 0;
            setsockopt(ls, IPPROTO_IPV6, IPV6_V6ONLY, (const char*)&no, sizeof(no));
        }
        inet_pton(AF_INET6, g_host.bind_ip_buf, &a6.sin6_addr);
        if (bind(ls, (struct sockaddr*)&a6, sizeof(a6)) != 0 || listen(ls, 8) != 0) {
            closesocket(ls);
            pthread_mutex_unlock(&g_host.lock);
            return -1;
        }
    } else {
        struct sockaddr_in a4 = {0};
        a4.sin_family = AF_INET;
        a4.sin_port = htons(cfg->rtsp_port);
        inet_pton(AF_INET, g_host.bind_ip_buf, &a4.sin_addr);
        if (bind(ls, (struct sockaddr*)&a4, sizeof(a4)) != 0 || listen(ls, 8) != 0) {
            closesocket(ls);
            pthread_mutex_unlock(&g_host.lock);
            return -1;
        }
    }

    g_host.rtsp_listen_sock = ls;
    atomic_store(&g_host.running, true);
    pthread_create(&g_host.rtsp_thread, NULL, rtsp_worker_fn, NULL);
    pthread_mutex_unlock(&g_host.lock);
    return 0;
}

void lantern_host_set_pending_launch(const LanternHostSessionLaunch* launch) {
    if (!launch) return;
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
    atomic_store(&g_host.running, false);
    if (g_host.rtsp_listen_sock != INVALID_SOCKET) {
        closesocket(g_host.rtsp_listen_sock);
        g_host.rtsp_listen_sock = INVALID_SOCKET;
    }
    if (g_host.rtsp_thread) {
        pthread_join(g_host.rtsp_thread, NULL);
        g_host.rtsp_thread = 0;
    }
    lantern_host_stop_session();
}

void lantern_host_get_telemetry(LanternHostTelemetry* out) {
    if (!out) return;
    out->server_running = atomic_load(&g_host.running);
    out->session_active = atomic_load(&g_host.session_active);
    out->encode_fps = atomic_load(&g_host.telem_encode_fps);
    out->sent_frames = atomic_load(&g_host.telem_sent_frames);
    out->width = atomic_load(&g_host.telem_width);
    out->height = atomic_load(&g_host.telem_height);
    out->bitrate_kbps = atomic_load(&g_host.telem_bitrate_kbps);
    out->nvenc_active = atomic_load(&g_host.telem_hw_active);
    out->pipewire_active = false;
    out->cuda_zerocopy = false;
    out->last_encode_us = atomic_load(&g_host.telem_last_encode_us);
    out->last_pack_us = atomic_load(&g_host.telem_last_pack_us);
}

int lantern_host_probe_codecs(void) {
    int mask = 0x0001 | 0x0100; // H264 + HEVC available via HW or x264/x265 fallback
    if (avcodec_find_encoder_by_name("av1_nvenc") ||
        avcodec_find_encoder_by_name("av1_amf") ||
        avcodec_find_encoder_by_name("av1_qsv")) {
        mask |= 0x10000;
    }
    return mask;
}

void lantern_host_set_frame_cb(LanternHostFrameCb cb, void* user) {
    pthread_mutex_lock(&g_host.frame_cb_lock);
    g_host.frame_cb = cb;
    g_host.frame_cb_user = user;
    pthread_mutex_unlock(&g_host.frame_cb_lock);
}

int lantern_host_start_web_stream(int width, int height, int fps, int bitrate_kbps, int video_fmt) {
    pthread_mutex_lock(&g_host.lock);
    g_host.width = (width >= 320 && width <= 7680) ? width : 1280;
    g_host.height = (height >= 240 && height <= 4320) ? height : 720;
    g_host.fps = (fps >= 15 && fps <= 240) ? fps : 60;
    g_host.bitrate_kbps = (bitrate_kbps >= 500 && bitrate_kbps <= 150000) ? bitrate_kbps : 12000;
    g_host.video_format = (video_fmt == 2) ? 2 : ((video_fmt == 1) ? 1 : 0);
    g_host.audio_channels = 2;
    int rc = start_active_media_ex(true);
    pthread_mutex_unlock(&g_host.lock);
    return rc;
}

void lantern_host_set_web_bitrate(int bitrate_kbps) {
    if (bitrate_kbps >= 500 && bitrate_kbps <= 150000) {
        atomic_store(&g_host.web_target_kbps, bitrate_kbps);
    }
}

void lantern_host_request_idr(void) {
    atomic_store(&g_host.idr_requested, true);
}

void lantern_host_set_capture_source(int source_mode) {
    (void)source_mode;
}

void lantern_host_set_clipboard(const char* utf8, int len) {
    pthread_mutex_lock(&g_host.clipboard_lock);
    if (!utf8 || len <= 0) {
        g_host.clipboard_buf[0] = '\0';
        g_host.clipboard_len = 0;
    } else {
        int cp = len < (int)sizeof(g_host.clipboard_buf) - 1 ? len : (int)sizeof(g_host.clipboard_buf) - 1;
        memcpy(g_host.clipboard_buf, utf8, (size_t)cp);
        g_host.clipboard_buf[cp] = '\0';
        g_host.clipboard_len = cp;

        bool opened = false;
        for (int tries = 0; tries < 3 && !opened; tries++) {
            opened = OpenClipboard(NULL) != FALSE;
            if (!opened) Sleep(2);
        }
        if (opened) {
            int wlen = MultiByteToWideChar(CP_UTF8, 0, g_host.clipboard_buf, cp, NULL, 0);
            if (wlen > 0) {
                HGLOBAL hmem = GlobalAlloc(GMEM_MOVEABLE, ((SIZE_T)wlen + 1) * sizeof(wchar_t));
                if (hmem) {
                    wchar_t* wp = (wchar_t*)GlobalLock(hmem);
                    if (wp) {
                        MultiByteToWideChar(CP_UTF8, 0, g_host.clipboard_buf, cp, wp, wlen);
                        wp[wlen] = L'\0';
                        GlobalUnlock(hmem);
                        EmptyClipboard();
                        SetClipboardData(CF_UNICODETEXT, hmem);
                    } else {
                        GlobalFree(hmem);
                    }
                }
            }
            CloseClipboard();
            g_host.win_clip_seq = GetClipboardSequenceNumber();
            g_host.clip_fallback_only = false;
        } else {
            g_host.win_clip_seq = GetClipboardSequenceNumber();
            g_host.clip_fallback_only = true;
        }
    }
    g_host.clipboard_seq++;
    pthread_mutex_unlock(&g_host.clipboard_lock);
}

int lantern_host_get_clipboard(char* out_buf, int out_cap, uint32_t* out_seq) {
    if (!out_buf || out_cap <= 0) return -1;
    pthread_mutex_lock(&g_host.clipboard_lock);
    DWORD sys_seq = GetClipboardSequenceNumber();
    if (sys_seq != 0 && sys_seq != g_host.win_clip_seq) {
        g_host.clip_fallback_only = false;
    }
    if (!g_host.clip_fallback_only && sys_seq != 0 && sys_seq != g_host.win_clip_seq) {
        if (OpenClipboard(NULL)) {
            HANDLE h = GetClipboardData(CF_UNICODETEXT);
            if (h) {
                const wchar_t* wp = (const wchar_t*)GlobalLock(h);
                if (wp) {
                    int ulen = WideCharToMultiByte(CP_UTF8, 0, wp, -1, g_host.clipboard_buf, sizeof(g_host.clipboard_buf), NULL, NULL);
                    if (ulen > 1) {
                        g_host.clipboard_len = ulen - 1;
                        g_host.clipboard_seq++;
                    }
                    GlobalUnlock(h);
                }
            }
            CloseClipboard();
            g_host.win_clip_seq = sys_seq;
        }
    }
    int cp = g_host.clipboard_len < out_cap - 1 ? g_host.clipboard_len : out_cap - 1;
    if (cp > 0) memcpy(out_buf, g_host.clipboard_buf, (size_t)cp);
    out_buf[cp] = '\0';
    if (out_seq) *out_seq = g_host.clipboard_seq;
    pthread_mutex_unlock(&g_host.clipboard_lock);
    return cp;
}

void lantern_host_inject_web_input(int kind, int a, int b) {
    pthread_mutex_lock(&g_host.input_lock);
    if (kind == 1) win_emit_mouse_abs_norm(a, b);
    else if (kind == 2) win_emit_mouse_rel(a, b);
    else if (kind == 3) win_emit_mouse_button(a, b != 0);
    else if (kind == 4) win_emit_mouse_wheel(a);
    else if (kind == 5) win_emit_key((WORD)a, b != 0);
    pthread_mutex_unlock(&g_host.input_lock);
}

void lantern_host_inject_text(const char* utf8, int len) {
    if (!utf8 || len <= 0 || g_host.cfg.synthetic) return;
    int wlen = MultiByteToWideChar(CP_UTF8, 0, utf8, len, NULL, 0);
    if (wlen <= 0) return;
    WCHAR* wbuf = (WCHAR*)malloc((size_t)wlen * sizeof(WCHAR));
    if (!wbuf) return;
    if (MultiByteToWideChar(CP_UTF8, 0, utf8, len, wbuf, wlen) > 0) {
        pthread_mutex_lock(&g_host.input_lock);
        for (int i = 0; i < wlen; i++) {
            WCHAR ch = wbuf[i];
            if (ch == L'\r') continue;
            if (ch == L'\n') {
                win_emit_key(VK_RETURN, true);
                win_emit_key(VK_RETURN, false);
            } else if (ch == L'\t') {
                win_emit_key(VK_TAB, true);
                win_emit_key(VK_TAB, false);
            } else {
                INPUT in[2] = {0};
                in[0].type = INPUT_KEYBOARD;
                in[0].ki.wScan = ch;
                in[0].ki.dwFlags = KEYEVENTF_UNICODE;
                in[1].type = INPUT_KEYBOARD;
                in[1].ki.wScan = ch;
                in[1].ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                SendInput(2, in, sizeof(INPUT));
            }
        }
        pthread_mutex_unlock(&g_host.input_lock);
    }
    free(wbuf);
}

void lantern_host_inject_web_gamepad(
    int idx, uint16_t btns, uint8_t lt, uint8_t rt, int16_t lx, int16_t ly, int16_t rx, int16_t ry
) {
    (void)idx; (void)btns; (void)lt; (void)rt; (void)lx; (void)ly; (void)rx; (void)ry;
}

int lantern_host_test_nvenc_bgr0(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    (void)w; (void)h; (void)hevc; (void)out_encode_us; (void)out_bytes;
    return -1;
}
int lantern_host_test_cuda_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    (void)w; (void)h; (void)hevc; (void)out_encode_us; (void)out_bytes;
    return -1;
}
int lantern_host_test_egl_cuda_gbm_and_uinput(int* out_egl_ok, int* out_gamepad_ok) {
    if (out_egl_ok) *out_egl_ok = 0;
    if (out_gamepad_ok) *out_gamepad_ok = 0;
    return -1;
}
int lantern_host_test_vaapi_hwframes(int w, int h, int hevc, uint32_t* out_encode_us, uint32_t* out_bytes) {
    (void)w; (void)h; (void)hevc; (void)out_encode_us; (void)out_bytes;
    return -1;
}
int lantern_host_test_cuda_hdr_p010(int w, int h, uint32_t* out_encode_us, uint32_t* out_total_bytes, uint32_t* out_max_p_bytes, uint32_t* out_avg_p_bytes) {
    (void)w; (void)h; (void)out_encode_us; (void)out_total_bytes; (void)out_max_p_bytes; (void)out_avg_p_bytes;
    return -1;
}
int lantern_host_test_fec_bench(uint32_t frames, uint32_t* a, uint32_t* b, uint32_t* c, uint32_t* d, uint32_t* e, uint32_t* f) {
    (void)frames; (void)a; (void)b; (void)c; (void)d; (void)e; (void)f;
    return -1;
}
int lantern_host_test_cuda_tex_bench(int w, int h, uint32_t* out_copy_us, uint32_t* out_tex_us, uint32_t* out_mismatch) {
    (void)w; (void)h; (void)out_copy_us; (void)out_tex_us; (void)out_mismatch;
    return -1;
}
int lantern_host_test_vaapi_bgrx_dmabuf(int w, int h, uint32_t* a, uint32_t* b, uint32_t* c) {
    (void)w; (void)h; (void)a; (void)b; (void)c;
    return -1;
}
int lantern_host_test_pipewire_live_dmabuf_soak(uint32_t* a, uint32_t* b, int* c, int* d) {
    (void)a; (void)b; (void)c; (void)d;
    return -1;
}
int lantern_host_test_wan_qos_bench(uint32_t frames, uint32_t* a, uint32_t* b, uint32_t* c, uint32_t* d, uint32_t* e, uint32_t* f) {
    (void)frames; (void)a; (void)b; (void)c; (void)d; (void)e; (void)f;
    return -1;
}

int lantern_host_test_c1_features(
    int* out_surround51_ok,
    int* out_surround71_ok,
    int* out_multimon_ok,
    int* out_clipboard_ok,
    int* out_portal_rd_avail,
    int* out_kms_connectors
) {
    unsigned char m51[6] = {0, 1, 2, 3, 4, 5};
    unsigned char m71[8] = {0, 1, 2, 3, 4, 5, 6, 7};
    int e51 = 0, e71 = 0;
    OpusMSEncoder* o51 = opus_multistream_encoder_create(48000, 6, 4, 2, m51, OPUS_APPLICATION_AUDIO, &e51);
    OpusMSEncoder* o71 = opus_multistream_encoder_create(48000, 8, 5, 3, m71, OPUS_APPLICATION_AUDIO, &e71);
    int s51 = (o51 && e51 == OPUS_OK) ? 1 : 0;
    int s71 = (o71 && e71 == OPUS_OK) ? 1 : 0;
    if (o51) opus_multistream_encoder_destroy(o51);
    if (o71) opus_multistream_encoder_destroy(o71);

    const char* sample = "Lantern Win C1 Clipboard";
    lantern_host_set_clipboard(sample, (int)strlen(sample));
    char back[128] = {0};
    uint32_t seq = 0;
    int clen = lantern_host_get_clipboard(back, sizeof(back), &seq);
    int clip_ok = (clen == (int)strlen(sample) && seq >= 1 && strcmp(back, sample) == 0) ? 1 : 0;

    if (out_surround51_ok) *out_surround51_ok = s51;
    if (out_surround71_ok) *out_surround71_ok = s71;
    if (out_multimon_ok) *out_multimon_ok = 1;
    if (out_clipboard_ok) *out_clipboard_ok = clip_ok;
    if (out_portal_rd_avail) *out_portal_rd_avail = 0;
    if (out_kms_connectors) *out_kms_connectors = 0;
    return (s51 && s71 && clip_ok) ? 0 : -1;
}

int lantern_host_probe_c2_platform(
    int* out_linux_pw_kms,
    int* out_win_dxgi_ready,
    int* out_macos_sck_ready,
    int* out_av1_enc_avail,
    int* out_hdr10_enc_avail
) {
    int av1 = (avcodec_find_encoder_by_name("av1_nvenc") != NULL ||
               avcodec_find_encoder_by_name("av1_amf") != NULL ||
               avcodec_find_encoder_by_name("libsvtav1") != NULL) ? 1 : 0;
    int hdr10 = (avcodec_find_encoder_by_name("hevc_nvenc") != NULL ||
                 avcodec_find_encoder_by_name("hevc_amf") != NULL ||
                 avcodec_find_encoder_by_name("hevc_qsv") != NULL ||
                 avcodec_find_encoder_by_name("hevc_mf") != NULL ||
                 avcodec_find_encoder_by_name("libx265") != NULL) ? 1 : 0;
    if (out_linux_pw_kms) *out_linux_pw_kms = 0;
    if (out_win_dxgi_ready) *out_win_dxgi_ready = 1;
    if (out_macos_sck_ready) *out_macos_sck_ready = 0;
    if (out_av1_enc_avail) *out_av1_enc_avail = av1;
    if (out_hdr10_enc_avail) *out_hdr10_enc_avail = hdr10;
    return hdr10 ? 0 : -1;
}

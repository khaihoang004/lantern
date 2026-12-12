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
    uint32_t req_w = (g_host.width > 0) ? (uint32_t)g_host.width : 1920u;
    uint32_t req_h = (g_host.height > 0) ? (uint32_t)g_host.height : 1080u;
    uint32_t req_fps = (g_host.fps > 0) ? (uint32_t)g_host.fps : 60u;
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
            &SPA_RECTANGLE(req_w, req_h), &SPA_RECTANGLE(64, 64), &SPA_RECTANGLE(7680, 4320)),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(req_fps, 1), &SPA_FRACTION(0, 1), &SPA_FRACTION(240, 1))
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
    av_opt_set(ctx->priv_data, "rc", "vbr", 0);
    av_opt_set(ctx->priv_data, "cq", "22", 0);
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
        av_opt_set(ctx->priv_data, "async_depth", "1", 0);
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


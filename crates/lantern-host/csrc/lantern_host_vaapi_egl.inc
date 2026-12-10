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


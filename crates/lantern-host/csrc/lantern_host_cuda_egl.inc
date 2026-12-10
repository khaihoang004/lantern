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


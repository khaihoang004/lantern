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


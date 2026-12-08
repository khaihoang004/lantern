#include "Limelight-internal.h"

#include <stdatomic.h>
#ifdef __linux__
#include <errno.h>
#include <poll.h>
#include <sys/socket.h>
#ifndef SO_RXQ_OVFL
#define SO_RXQ_OVFL 40
#endif
#ifndef SO_RCVBUFFORCE
#define SO_RCVBUFFORCE 33
#endif
#endif

#define FIRST_FRAME_MAX 1500
#define FIRST_FRAME_TIMEOUT_SEC 10
#define FIRST_FRAME_PORT 47996
#define RX_BATCH_MAX 32
#define RX_SO_RCVBUF_BYTES (4 * 1024 * 1024)

static RTP_VIDEO_QUEUE rtpQueue;

static SOCKET rtpSocket = INVALID_SOCKET;
static SOCKET firstFrameSocket = INVALID_SOCKET;

static PPLT_CRYPTO_CONTEXT decryptionCtx;

static PLT_THREAD udpPingThread;
static PLT_THREAD receiveThread;
static PLT_THREAD decoderThread;

static bool receivedDataFromPeer;
static uint64_t firstDataTimeMs;
static bool receivedFullFrame;

static atomic_uint g_rx_kernel_drops = 0;

uint32_t lantern_client_get_rx_kernel_drops(void) {
    return atomic_load(&g_rx_kernel_drops);
}

#define RTP_RECV_PACKETS_BUFFERED 2048

void initializeVideoStream(void) {
    initializeVideoDepacketizer(StreamConfig.packetSize);
    RtpvInitializeQueue(&rtpQueue);
    decryptionCtx = PltCreateCryptoContext();
    receivedDataFromPeer = false;
    firstDataTimeMs = 0;
    receivedFullFrame = false;
    atomic_store(&g_rx_kernel_drops, 0);
}

void destroyVideoStream(void) {
    PltDestroyCryptoContext(decryptionCtx);
    destroyVideoDepacketizer();
    RtpvCleanupQueue(&rtpQueue);
}

static void VideoPingThreadProc(void* context) {
    (void)context;
    char legacyPingData[] = { 0x50, 0x49, 0x4E, 0x47 };
    LC_SOCKADDR saddr;

    LC_ASSERT(VideoPortNumber != 0);

    memcpy(&saddr, &RemoteAddr, sizeof(saddr));
    SET_PORT(&saddr, VideoPortNumber);

    int pingCount = 0;
    while (!PltIsThreadInterrupted(&udpPingThread)) {
        if (VideoPingPayload.payload[0] != 0) {
            pingCount++;
            VideoPingPayload.sequenceNumber = BE32(pingCount);
            sendto(rtpSocket, (char*)&VideoPingPayload, sizeof(VideoPingPayload), 0, (struct sockaddr*)&saddr, AddrLen);
        } else {
            sendto(rtpSocket, legacyPingData, sizeof(legacyPingData), 0, (struct sockaddr*)&saddr, AddrLen);
        }

        PltSleepMsInterruptible(&udpPingThread, 500);
    }
}

static void VideoReceiveThreadProc(void* context) {
    (void)context;
    int bufferSize, receiveSize, decryptedSize, minSize;
    char* buffer = NULL;
    int waitingForVideoMs = 0;
    bool encrypted = !!(EncryptionFeaturesEnabled & SS_ENC_VIDEO);

    decryptedSize = StreamConfig.packetSize + MAX_RTP_HEADER_SIZE;
    minSize = (int)sizeof(RTP_PACKET) + (encrypted ? (int)sizeof(ENC_VIDEO_HEADER) : 0);
    receiveSize = decryptedSize + (encrypted ? (int)sizeof(ENC_VIDEO_HEADER) : 0);
    bufferSize = decryptedSize + (int)sizeof(RTPV_QUEUE_ENTRY);

#ifdef __linux__
    char* rx_raw = (char*)malloc((size_t)RX_BATCH_MAX * (size_t)receiveSize);
    struct mmsghdr* msgs = (struct mmsghdr*)calloc(RX_BATCH_MAX, sizeof(struct mmsghdr));
    struct iovec* iovs = (struct iovec*)calloc(RX_BATCH_MAX, sizeof(struct iovec));
    uint8_t (*cmsgs)[CMSG_SPACE(sizeof(uint32_t))] = calloc(RX_BATCH_MAX, CMSG_SPACE(sizeof(uint32_t)));
    if (!rx_raw || !msgs || !iovs || !cmsgs) {
        free(rx_raw);
        free(msgs);
        free(iovs);
        free(cmsgs);
        Limelog("Video Receive: batch malloc() failed\n");
        ListenerCallbacks.connectionTerminated(-1);
        return;
    }

    for (int i = 0; i < RX_BATCH_MAX; i++) {
        iovs[i].iov_base = rx_raw + (size_t)i * (size_t)receiveSize;
        iovs[i].iov_len = (size_t)receiveSize;
    }

    bool terminate = false;
    while (!PltIsThreadInterrupted(&receiveThread) && !terminate) {
        struct pollfd pfd = { .fd = rtpSocket, .events = POLLIN, .revents = 0 };
        int prc = poll(&pfd, 1, UDP_RECV_POLL_TIMEOUT_MS);
        if (prc < 0) {
            if (errno == EINTR) continue;
            Limelog("Video Receive: poll() failed: %d\n", (int)LastSocketError());
            ListenerCallbacks.connectionTerminated(LastSocketFail());
            break;
        }
        if (prc == 0) {
            if (!receivedDataFromPeer) {
                waitingForVideoMs += UDP_RECV_POLL_TIMEOUT_MS;
                if (waitingForVideoMs >= FIRST_FRAME_TIMEOUT_SEC * 1000) {
                    Limelog("Terminating connection due to lack of video traffic\n");
                    ListenerCallbacks.connectionTerminated(ML_ERROR_NO_VIDEO_TRAFFIC);
                    break;
                }
            }
            continue;
        }

        while (!PltIsThreadInterrupted(&receiveThread)) {
            for (int i = 0; i < RX_BATCH_MAX; i++) {
                memset(&msgs[i], 0, sizeof(struct mmsghdr));
                msgs[i].msg_hdr.msg_iov = &iovs[i];
                msgs[i].msg_hdr.msg_iovlen = 1;
                msgs[i].msg_hdr.msg_control = cmsgs[i];
                msgs[i].msg_hdr.msg_controllen = sizeof(cmsgs[i]);
            }

            int n = recvmmsg(rtpSocket, msgs, RX_BATCH_MAX, MSG_DONTWAIT, NULL);
            if (n < 0) {
                int err_no = errno;
                if (err_no == EINTR) continue;
                if (err_no == EAGAIN || err_no == EWOULDBLOCK || err_no == ECONNREFUSED) {
                    break;
                }
                Limelog("Video Receive: recvmmsg() failed: %d\n", err_no);
                ListenerCallbacks.connectionTerminated(LastSocketFail());
                terminate = true;
                break;
            }
            if (n == 0) break;

            for (int i = 0; i < n; i++) {
                for (struct cmsghdr* cm = CMSG_FIRSTHDR(&msgs[i].msg_hdr); cm != NULL; cm = CMSG_NXTHDR(&msgs[i].msg_hdr, cm)) {
                    if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SO_RXQ_OVFL && cm->cmsg_len >= CMSG_LEN(sizeof(uint32_t))) {
                        uint32_t ovfl = 0;
                        memcpy(&ovfl, CMSG_DATA(cm), sizeof(ovfl));
                        atomic_store(&g_rx_kernel_drops, ovfl);
                    }
                }

                if (!receivedDataFromPeer) {
                    receivedDataFromPeer = true;
                    Limelog("Received first video packet after %d ms\n", waitingForVideoMs);
                    firstDataTimeMs = PltGetMillis();
                }

#ifndef LC_FUZZING
                if (!receivedFullFrame) {
                    if (PltGetMillis() - firstDataTimeMs >= FIRST_FRAME_TIMEOUT_SEC * 1000) {
                        Limelog("Terminating connection due to lack of a successful video frame\n");
                        ListenerCallbacks.connectionTerminated(ML_ERROR_NO_VIDEO_FRAME);
                        terminate = true;
                        break;
                    }
                }
#endif

                int pkt_len = (int)msgs[i].msg_len;
                if (pkt_len < minSize) {
                    continue;
                }

                const char* src_pkt = rx_raw + (size_t)i * (size_t)receiveSize;
                if (encrypted) {
                    const PENC_VIDEO_HEADER encHeader = (const PENC_VIDEO_HEADER)src_pkt;
                    if (encHeader->frameNumber && LE32(encHeader->frameNumber) < RtpvGetCurrentFrameNumber(&rtpQueue)) {
                        continue;
                    }
                }

                if (buffer == NULL) {
                    buffer = (char*)malloc((size_t)bufferSize);
                    if (buffer == NULL) {
                        Limelog("Video Receive: malloc() failed\n");
                        ListenerCallbacks.connectionTerminated(-1);
                        terminate = true;
                        break;
                    }
                }

                int dec_len = pkt_len;
                if (encrypted) {
                    const PENC_VIDEO_HEADER encHeader = (const PENC_VIDEO_HEADER)src_pkt;
                    if (!PltDecryptMessage(decryptionCtx, ALGORITHM_AES_GCM, 0,
                                           (unsigned char*)StreamConfig.remoteInputAesKey, sizeof(StreamConfig.remoteInputAesKey),
                                           encHeader->iv, sizeof(encHeader->iv),
                                           encHeader->tag, sizeof(encHeader->tag),
                                           ((unsigned char*)(encHeader + 1)), pkt_len - (int)sizeof(ENC_VIDEO_HEADER),
                                           (unsigned char*)buffer, &dec_len)) {
                        Limelog("Failed to decrypt video packet!\n");
                        continue;
                    }
                } else {
                    memcpy(buffer, src_pkt, (size_t)pkt_len);
                }

                PRTP_PACKET packet = (PRTP_PACKET)&buffer[0];
                packet->sequenceNumber = BE16(packet->sequenceNumber);
                packet->timestamp = BE32(packet->timestamp);
                packet->ssrc = BE32(packet->ssrc);

                int queueStatus = RtpvAddPacket(&rtpQueue, packet, dec_len, (PRTPV_QUEUE_ENTRY)&buffer[decryptedSize]);
                if (queueStatus == RTPF_RET_QUEUED) {
                    buffer = NULL;
                }
            }
            if (terminate || n < RX_BATCH_MAX) {
                break;
            }
        }
    }

    free(rx_raw);
    free(msgs);
    free(iovs);
    free(cmsgs);
    if (buffer != NULL) {
        free(buffer);
    }
#else
    char* encryptedBuffer = encrypted ? (char*)malloc((size_t)receiveSize) : NULL;
    if (encrypted && encryptedBuffer == NULL) {
        Limelog("Video Receive: malloc() failed\n");
        ListenerCallbacks.connectionTerminated(-1);
        return;
    }

    bool useSelect = setNonFatalRecvTimeoutMs(rtpSocket, UDP_RECV_POLL_TIMEOUT_MS) < 0;
    while (!PltIsThreadInterrupted(&receiveThread)) {
        if (buffer == NULL) {
            buffer = (char*)malloc((size_t)bufferSize);
            if (buffer == NULL) {
                Limelog("Video Receive: malloc() failed\n");
                ListenerCallbacks.connectionTerminated(-1);
                break;
            }
        }

        int err = recvUdpSocket(rtpSocket, encrypted ? encryptedBuffer : buffer, receiveSize, useSelect);
        if (err < 0) {
            Limelog("Video Receive: recvUdpSocket() failed: %d\n", (int)LastSocketError());
            ListenerCallbacks.connectionTerminated(LastSocketFail());
            break;
        } else if (err == 0) {
            if (!receivedDataFromPeer) {
                waitingForVideoMs += UDP_RECV_POLL_TIMEOUT_MS;
                if (waitingForVideoMs >= FIRST_FRAME_TIMEOUT_SEC * 1000) {
                    Limelog("Terminating connection due to lack of video traffic\n");
                    ListenerCallbacks.connectionTerminated(ML_ERROR_NO_VIDEO_TRAFFIC);
                    break;
                }
            }
            continue;
        }

        if (!receivedDataFromPeer) {
            receivedDataFromPeer = true;
            Limelog("Received first video packet after %d ms\n", waitingForVideoMs);
            firstDataTimeMs = PltGetMillis();
        }

#ifndef LC_FUZZING
        if (!receivedFullFrame) {
            if (PltGetMillis() - firstDataTimeMs >= FIRST_FRAME_TIMEOUT_SEC * 1000) {
                Limelog("Terminating connection due to lack of a successful video frame\n");
                ListenerCallbacks.connectionTerminated(ML_ERROR_NO_VIDEO_FRAME);
                break;
            }
        }
#endif

        if (err < minSize) {
            continue;
        }

        if (encrypted) {
            PENC_VIDEO_HEADER encHeader = (PENC_VIDEO_HEADER)encryptedBuffer;
            if (encHeader->frameNumber && LE32(encHeader->frameNumber) < RtpvGetCurrentFrameNumber(&rtpQueue)) {
                continue;
            }
            if (!PltDecryptMessage(decryptionCtx, ALGORITHM_AES_GCM, 0,
                                   (unsigned char*)StreamConfig.remoteInputAesKey, sizeof(StreamConfig.remoteInputAesKey),
                                   encHeader->iv, sizeof(encHeader->iv),
                                   encHeader->tag, sizeof(encHeader->tag),
                                   ((unsigned char*)(encHeader + 1)), err - (int)sizeof(ENC_VIDEO_HEADER),
                                   (unsigned char*)buffer, &err)) {
                Limelog("Failed to decrypt video packet!\n");
                continue;
            }
        }

        PRTP_PACKET packet = (PRTP_PACKET)&buffer[0];
        packet->sequenceNumber = BE16(packet->sequenceNumber);
        packet->timestamp = BE32(packet->timestamp);
        packet->ssrc = BE32(packet->ssrc);

        if (RtpvAddPacket(&rtpQueue, packet, err, (PRTPV_QUEUE_ENTRY)&buffer[decryptedSize]) == RTPF_RET_QUEUED) {
            buffer = NULL;
        }
    }

    free(buffer);
    free(encryptedBuffer);
#endif
}

void notifyKeyFrameReceived(void) {
    receivedFullFrame = true;
}

static void VideoDecoderThreadProc(void* context) {
    (void)context;
    while (!PltIsThreadInterrupted(&decoderThread)) {
        VIDEO_FRAME_HANDLE frameHandle;
        PDECODE_UNIT decodeUnit;

        if (!LiWaitForNextVideoFrame(&frameHandle, &decodeUnit)) {
            return;
        }

        LiCompleteVideoFrame(frameHandle, VideoCallbacks.submitDecodeUnit(decodeUnit));
    }
}

int readFirstFrame(void) {
    closeSocket(firstFrameSocket);
    firstFrameSocket = INVALID_SOCKET;
    return 0;
}

void stopVideoStream(void) {
    if (!receivedDataFromPeer) {
        Limelog("No video traffic was ever received from the host!\n");
    }

    VideoCallbacks.stop();
    stopVideoDepacketizer();

    PltInterruptThread(&udpPingThread);
    PltInterruptThread(&receiveThread);
    if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
        PltInterruptThread(&decoderThread);
    }

    if (firstFrameSocket != INVALID_SOCKET) {
        shutdownTcpSocket(firstFrameSocket);
    }

    PltJoinThread(&udpPingThread);
    PltJoinThread(&receiveThread);
    if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
        PltJoinThread(&decoderThread);
    }

    if (firstFrameSocket != INVALID_SOCKET) {
        closeSocket(firstFrameSocket);
        firstFrameSocket = INVALID_SOCKET;
    }
    if (rtpSocket != INVALID_SOCKET) {
        closeSocket(rtpSocket);
        rtpSocket = INVALID_SOCKET;
    }

    VideoCallbacks.cleanup();
}

int startVideoStream(void* rendererContext, int drFlags) {
    int err;

    firstFrameSocket = INVALID_SOCKET;

    LC_ASSERT(NegotiatedVideoFormat != 0);
    err = VideoCallbacks.setup(NegotiatedVideoFormat, StreamConfig.width,
        StreamConfig.height, StreamConfig.fps, rendererContext, drFlags);
    if (err != 0) {
        return err;
    }

    int desired_rcv = RTP_RECV_PACKETS_BUFFERED * (StreamConfig.packetSize + MAX_RTP_HEADER_SIZE);
    if (desired_rcv < RX_SO_RCVBUF_BYTES) {
        desired_rcv = RX_SO_RCVBUF_BYTES;
    }
    rtpSocket = bindUdpSocket(RemoteAddr.ss_family, &LocalAddr, AddrLen, desired_rcv, SOCK_QOS_TYPE_VIDEO);
    if (rtpSocket == INVALID_SOCKET) {
        VideoCallbacks.cleanup();
        return LastSocketError();
    }

#ifdef __linux__
    {
        int force_sz = 7 * 1024 * 1024;
        (void)setsockopt(rtpSocket, SOL_SOCKET, SO_RCVBUFFORCE, &force_sz, sizeof(force_sz));
        int one = 1;
        (void)setsockopt(rtpSocket, SOL_SOCKET, SO_RXQ_OVFL, &one, sizeof(one));
    }
#endif

    VideoCallbacks.start();

    err = PltCreateThread("VideoRecv", VideoReceiveThreadProc, NULL, &receiveThread);
    if (err != 0) {
        VideoCallbacks.stop();
        closeSocket(rtpSocket);
        VideoCallbacks.cleanup();
        return err;
    }

    if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
        err = PltCreateThread("VideoDec", VideoDecoderThreadProc, NULL, &decoderThread);
        if (err != 0) {
            VideoCallbacks.stop();
            PltInterruptThread(&receiveThread);
            PltJoinThread(&receiveThread);
            closeSocket(rtpSocket);
            VideoCallbacks.cleanup();
            return err;
        }
    }

    if (AppVersionQuad[0] == 3) {
        firstFrameSocket = connectTcpSocket(&RemoteAddr, AddrLen,
                                            FIRST_FRAME_PORT, FIRST_FRAME_TIMEOUT_SEC);
        if (firstFrameSocket == INVALID_SOCKET) {
            VideoCallbacks.stop();
            stopVideoDepacketizer();
            PltInterruptThread(&receiveThread);
            if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
                PltInterruptThread(&decoderThread);
            }
            PltJoinThread(&receiveThread);
            if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
                PltJoinThread(&decoderThread);
            }
            closeSocket(rtpSocket);
            VideoCallbacks.cleanup();
            return LastSocketError();
        }
    }

    err = PltCreateThread("VideoPing", VideoPingThreadProc, NULL, &udpPingThread);
    if (err != 0) {
        VideoCallbacks.stop();
        stopVideoDepacketizer();
        PltInterruptThread(&receiveThread);
        if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
            PltInterruptThread(&decoderThread);
        }
        PltJoinThread(&receiveThread);
        if ((VideoCallbacks.capabilities & (CAPABILITY_DIRECT_SUBMIT | CAPABILITY_PULL_RENDERER)) == 0) {
            PltJoinThread(&decoderThread);
        }
        closeSocket(rtpSocket);
        if (firstFrameSocket != INVALID_SOCKET) {
            closeSocket(firstFrameSocket);
            firstFrameSocket = INVALID_SOCKET;
        }
        VideoCallbacks.cleanup();
        return err;
    }

    if (AppVersionQuad[0] == 3) {
        err = readFirstFrame();
        if (err != 0) {
            stopVideoStream();
            return err;
        }
    }

    return 0;
}

const RTP_VIDEO_STATS* LiGetRTPVideoStats(void) {
    return &rtpQueue.stats;
}

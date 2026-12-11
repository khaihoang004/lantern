package com.lanternstream.android

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

class HardwareVideoDecoder(
    private val onStats: (fps: Int, width: Int, height: Int) -> Unit,
    private val onRequestIdr: () -> Unit = {},
) {
    private data class EncodedPacket(
        val codecId: Int,
        val isKey: Boolean,
        val tsUs: Long,
        val data: ByteArray,
    )

    private val queue = LinkedBlockingQueue<EncodedPacket>(90)
    private val running = AtomicBoolean(false)
    private val surfaceLock = Any()

    @Volatile
    private var activeSurface: Surface? = null

    @Volatile
    private var codecInstance: MediaCodec? = null

    @Volatile
    private var configuredCodecId: Int = -1

    private val awaitingKey = AtomicBoolean(true)
    private val curWidth = AtomicInteger(1280)
    private val curHeight = AtomicInteger(720)
    private var worker: Thread? = null
    private val lastFrameAt = AtomicLong(0)

    fun hasRecentFrame(): Boolean {
        val lastFrame = lastFrameAt.get()
        return lastFrame != 0L && SystemClock.elapsedRealtime() - lastFrame < 5_000L
    }

    fun resetVideoSource() {
        synchronized(surfaceLock) {
            resetKeyWait()
            releaseCodecLocked()
            lastFrameAt.set(0)
        }
    }

    fun attachSurface(surface: Surface?) {
        var needIdr = false
        synchronized(surfaceLock) {
            activeSurface = surface
            if (surface == null) {
                releaseCodecLocked()
                awaitingKey.set(true)
            } else if (codecInstance != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                try {
                    codecInstance?.setOutputSurface(surface)
                } catch (_: Throwable) {
                    releaseCodecLocked()
                    awaitingKey.set(true)
                    needIdr = running.get()
                }
            } else if (running.get() && codecInstance == null) {
                awaitingKey.set(true)
                needIdr = true
            }
        }
        if (needIdr) {
            onRequestIdr()
        }
    }

    fun start() {
        if (running.getAndSet(true)) return
        lastFrameAt.set(0)
        awaitingKey.set(true)
        worker = Thread({ decodeLoop() }, "LanternVideoDec").apply { start() }
    }

    fun stop() {
        running.set(false)
        queue.clear()
        try {
            worker?.join(600)
        } catch (_: InterruptedException) {
        }
        worker = null
        synchronized(surfaceLock) {
            releaseCodecLocked()
        }
    }

    fun resetKeyWait() {
        awaitingKey.set(true)
        queue.clear()
    }

    fun pushPacket(codecId: Int, flags: Int, tsUs: Long, data: ByteArray) {
        if (!running.get() || data.isEmpty()) return
        val isKey = (flags and 1) != 0
        if (queue.remainingCapacity() == 0) {
            queue.poll()
            awaitingKey.set(true)
        }
        queue.offer(EncodedPacket(codecId, isKey, tsUs, data))
    }

    private fun releaseCodecLocked() {
        try {
            codecInstance?.stop()
        } catch (_: Throwable) {
        }
        try {
            codecInstance?.release()
        } catch (_: Throwable) {
        }
        codecInstance = null
        configuredCodecId = -1
    }

    private fun ensureCodecLocked(codecId: Int, surface: Surface): MediaCodec? {
        if (codecInstance != null && configuredCodecId == codecId) {
            return codecInstance
        }
        releaseCodecLocked()
        val mime = if (codecId == 1) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        return try {
            val mc = MediaCodec.createDecoderByType(mime)
            val fmt = MediaFormat.createVideoFormat(mime, curWidth.get(), curHeight.get())
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            mc.configure(fmt, surface, null, 0)
            mc.start()
            codecInstance = mc
            configuredCodecId = codecId
            mc
        } catch (t: Throwable) {
            Log.w("LanternVideoDec", "MediaCodec init error: ${t.message}")
            null
        }
    }

    private fun decodeLoop() {
        val info = MediaCodec.BufferInfo()
        var fpsCount = 0
        var lastStatsMs = System.currentTimeMillis()

        while (running.get()) {
            val pkt = try {
                queue.poll(20, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                continue
            }

            var needIdr = false
            synchronized(surfaceLock) {
                val surface = activeSurface
                if (pkt != null && surface != null && surface.isValid) {
                    if (!awaitingKey.get() || pkt.isKey) {
                        val mc = ensureCodecLocked(pkt.codecId, surface)
                        if (mc != null) {
                            try {
                                val inIdx = mc.dequeueInputBuffer(1_000)
                                if (inIdx >= 0) {
                                    val buf = mc.getInputBuffer(inIdx)
                                    if (buf != null && buf.capacity() >= pkt.data.size) {
                                        buf.clear()
                                        buf.put(pkt.data)
                                        val bufFlags = if (pkt.isKey) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                                        mc.queueInputBuffer(inIdx, 0, pkt.data.size, pkt.tsUs, bufFlags)
                                        if (pkt.isKey) {
                                            awaitingKey.set(false)
                                        }
                                    } else {
                                        mc.queueInputBuffer(inIdx, 0, 0, pkt.tsUs, 0)
                                    }
                                }
                            } catch (t: Throwable) {
                                Log.w("LanternVideoDec", "Input error: ${t.message}")
                                releaseCodecLocked()
                                awaitingKey.set(true)
                                needIdr = true
                            }
                        }
                    }
                }

                val mc = codecInstance
                if (mc != null && activeSurface != null && activeSurface?.isValid == true) {
                    try {
                        while (running.get()) {
                            val outIdx = mc.dequeueOutputBuffer(info, 0)
                            when {
                                outIdx >= 0 -> {
                                    mc.releaseOutputBuffer(outIdx, true)
                                    lastFrameAt.set(SystemClock.elapsedRealtime())
                                    fpsCount++
                                }
                                outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                                    val ofmt = mc.outputFormat
                                    val w = ofmt.getInteger(MediaFormat.KEY_WIDTH)
                                    val h = ofmt.getInteger(MediaFormat.KEY_HEIGHT)
                                    if (w > 0 && h > 0) {
                                        curWidth.set(w)
                                        curHeight.set(h)
                                        Log.i("LanternVideoDec", "Output format: ${w}x${h}")
                                        onStats(fpsCount, w, h)
                                    }
                                }
                                else -> break
                            }
                        }
                    } catch (t: Throwable) {
                        Log.w("LanternVideoDec", "Output error: ${t.message}")
                        releaseCodecLocked()
                        awaitingKey.set(true)
                        needIdr = true
                    }
                }
            }
            if (needIdr) {
                onRequestIdr()
            }

            val now = System.currentTimeMillis()
            if (now - lastStatsMs >= 1000) {
                onStats(fpsCount, curWidth.get(), curHeight.get())
                fpsCount = 0
                lastStatsMs = now
            }
        }
    }
}

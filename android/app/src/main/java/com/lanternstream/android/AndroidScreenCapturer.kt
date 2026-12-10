package com.lanternstream.android

import android.content.Context
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.util.Log
import android.view.Surface
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Encodes Android screen via MediaProjection + VirtualDisplay into hardware H.264 Annex-B frames
 * and sends them as kind=1 codec=0 presenter packets over P2P UDP.
 */
class AndroidScreenCapturer {
    private val running = AtomicBoolean(false)

    @Volatile
    private var projection: MediaProjection? = null

    @Volatile
    private var virtualDisplay: VirtualDisplay? = null

    @Volatile
    private var encoder: MediaCodec? = null

    @Volatile
    private var inputSurface: Surface? = null

    private var drainThread: Thread? = null

    fun isRunning(): Boolean = running.get()

    fun start(context: Context, mp: MediaProjection, bitrateKbps: Int = 3_000): Boolean {
        stop()
        return try {
            val dm = context.resources.displayMetrics
            val rawW = dm.widthPixels.coerceAtLeast(360)
            val rawH = dm.heightPixels.coerceAtLeast(360)
            val maxEdge = 1280
            val scale = minOf(1f, maxEdge.toFloat() / maxOf(rawW, rawH).toFloat())
            val w = (((rawW * scale).toInt()) / 2) * 2
            val h = (((rawH * scale).toInt()) / 2) * 2
            val density = dm.densityDpi.coerceAtLeast(160)

            val fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps.coerceIn(500, 15_000) * 1_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, 30)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
            }
            val mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            val surf = mc.createInputSurface()
            mc.start()

            val vd = mp.createVirtualDisplay(
                "LanternScreenShare",
                w,
                h,
                density,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                surf,
                null,
                null,
            )

            projection = mp
            encoder = mc
            inputSurface = surf
            virtualDisplay = vd
            running.set(true)

            drainThread = Thread({
                drainLoop(mc)
            }, "LanternScreenDrain").apply {
                isDaemon = true
                start()
            }
            Log.i("LanternScreen", "Screen share started (${w}x$h @ 30fps)")
            true
        } catch (t: Throwable) {
            Log.w("LanternScreen", "Screen share failed: ${t.message}")
            stop()
            false
        }
    }

    private fun drainLoop(mc: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        var csd: ByteArray? = null
        while (running.get()) {
            try {
                val outIdx = mc.dequeueOutputBuffer(info, 25_000)
                if (outIdx >= 0) {
                    val outBuf = mc.getOutputBuffer(outIdx)
                    if (outBuf != null && info.size > 0) {
                        outBuf.position(info.offset)
                        outBuf.limit(info.offset + info.size)
                        val chunk = ByteArray(info.size)
                        outBuf.get(chunk)
                        if ((info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                            csd = chunk
                        } else {
                            val isKey = (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                            val payload = if (isKey && csd != null) {
                                ByteArray(csd!!.size + chunk.size).also {
                                    System.arraycopy(csd!!, 0, it, 0, csd!!.size)
                                    System.arraycopy(chunk, 0, it, csd!!.size, chunk.size)
                                }
                            } else {
                                chunk
                            }
                            LanternNative.sendMediaFrame(
                                1,
                                if (isKey) 1 else 0,
                                0,
                                info.presentationTimeUs,
                                payload,
                            )
                        }
                    }
                    mc.releaseOutputBuffer(outIdx, false)
                }
            } catch (_: Throwable) {
                if (!running.get()) break
            }
        }
    }

    fun stop() {
        running.set(false)
        drainThread?.interrupt()
        drainThread = null
        try { virtualDisplay?.release() } catch (_: Throwable) {}
        virtualDisplay = null
        try { encoder?.signalEndOfInputStream() } catch (_: Throwable) {}
        try { encoder?.stop() } catch (_: Throwable) {}
        try { encoder?.release() } catch (_: Throwable) {}
        encoder = null
        try { inputSurface?.release() } catch (_: Throwable) {}
        inputSurface = null
        try { projection?.stop() } catch (_: Throwable) {}
        projection = null
    }
}

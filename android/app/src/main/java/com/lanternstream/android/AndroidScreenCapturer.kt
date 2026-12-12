package com.lanternstream.android

import android.content.Context
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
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
    private var projectionCallback: MediaProjection.Callback? = null

    @Volatile
    private var virtualDisplay: VirtualDisplay? = null

    @Volatile
    private var encoder: MediaCodec? = null

    @Volatile
    private var inputSurface: Surface? = null

    private var drainThread: Thread? = null

    fun isRunning(): Boolean = running.get()

    fun setBitrate(kbps: Int) {
        val mc = encoder ?: return
        val clamped = kbps.coerceIn(400, 30_000)
        try {
            val b = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, clamped * 1_000)
            }
            mc.setParameters(b)
        } catch (_: Throwable) {
        }
    }

    fun requestIdr() {
        val mc = encoder ?: return
        try {
            val b = Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            }
            mc.setParameters(b)
        } catch (_: Throwable) {
        }
    }

    internal fun start(
        context: Context,
        mp: MediaProjection,
        quality: QualityPreset,
        bitrateKbps: Int,
        onProjectionStopped: () -> Unit,
    ): Boolean {
        stop()
        return try {
            val dm = context.resources.displayMetrics
            val rawW = dm.widthPixels.coerceAtLeast(2)
            val rawH = dm.heightPixels.coerceAtLeast(2)
            val scale = minOf(
                1f,
                quality.w.toFloat() / maxOf(rawW, rawH),
                quality.h.toFloat() / minOf(rawW, rawH),
            )
            val w = (((rawW * scale).toInt()) / 2) * 2
            val h = (((rawH * scale).toInt()) / 2) * 2
            val density = dm.densityDpi.coerceAtLeast(160)

            fun createCoreFormat() = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateKbps.coerceIn(500, 30_000) * 1_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, quality.fps)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, quality.fps.toFloat())
                }
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 1_000_000L)
            }
            val fmt = createCoreFormat().apply {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    setInteger(MediaFormat.KEY_LATENCY, 0)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
            }
            val callback = object : MediaProjection.Callback() {
                override fun onStop() {
                    if (projectionCallback === this) onProjectionStopped()
                }
            }
            projection = mp
            projectionCallback = callback
            mp.registerCallback(callback, Handler(Looper.getMainLooper()))

            val mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            encoder = mc
            try {
                mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            } catch (_: Throwable) {
                mc.reset()
                mc.configure(createCoreFormat(), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            }
            val surf = mc.createInputSurface()
            inputSurface = surf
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

            virtualDisplay = vd
            running.set(true)

            drainThread = Thread({
                drainLoop(mc)
            }, "LanternScreenDrain").apply {
                isDaemon = true
                start()
            }
            Log.i("LanternScreen", "Screen share started (${w}x$h @ ${quality.fps}fps, target $bitrateKbps kbps)")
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
        val activeProjection = projection
        val callback = projectionCallback
        projection = null
        projectionCallback = null
        if (callback != null) activeProjection?.unregisterCallback(callback)
        try { activeProjection?.stop() } catch (_: Throwable) {}
    }
}

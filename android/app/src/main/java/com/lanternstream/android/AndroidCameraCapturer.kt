package com.lanternstream.android

import android.annotation.SuppressLint
import android.content.Context
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.util.Range
import android.view.Surface
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Captures Camera2 video into a hardware H.264 MediaCodec Surface encoder (640x480 @ 24fps)
 * and sends kind=3 codec=1 frames matching Desktop room_mesh camera packets.
 */
class AndroidCameraCapturer {
    private val running = AtomicBoolean(false)
    private var useFront = true

    @Volatile
    private var cameraDevice: CameraDevice? = null

    @Volatile
    private var captureSession: CameraCaptureSession? = null

    @Volatile
    private var encoder: MediaCodec? = null

    @Volatile
    private var inputSurface: Surface? = null

    private var camThread: HandlerThread? = null
    private var camHandler: Handler? = null
    private var drainThread: Thread? = null

    fun isRunning(): Boolean = running.get()
    fun isFront(): Boolean = useFront

    fun setBitrate(kbps: Int) {
        val mc = encoder ?: return
        val clamped = kbps.coerceIn(200, 4_000)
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

    @SuppressLint("MissingPermission")
    fun start(context: Context, front: Boolean = useFront): Boolean {
        stop()
        useFront = front
        val mgr = context.getSystemService(Context.CAMERA_SERVICE) as? CameraManager ?: return false
        val camId = chooseCameraId(mgr, front) ?: return false

        return try {
            val w = 640
            val h = 480
            fun createCoreFormat() = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h).apply {
                setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
                setInteger(MediaFormat.KEY_BIT_RATE, 550_000)
                setInteger(MediaFormat.KEY_FRAME_RATE, 24)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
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
            val mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            try {
                mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            } catch (_: Throwable) {
                mc.reset()
                mc.configure(createCoreFormat(), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            }
            val surf = mc.createInputSurface()
            mc.start()

            val targetFpsRange = chooseTargetFpsRange(mgr, camId)

            val ht = HandlerThread("LanternCam2").apply { start() }
            val handler = Handler(ht.looper)

            encoder = mc
            inputSurface = surf
            camThread = ht
            camHandler = handler
            running.set(true)

            drainThread = Thread({
                drainH264Loop(mc)
            }, "LanternCamEncDrain").apply {
                isDaemon = true
                start()
            }

            mgr.openCamera(
                camId,
                object : CameraDevice.StateCallback() {
                    override fun onOpened(cam: CameraDevice) {
                        if (!running.get()) {
                            cam.close()
                            return
                        }
                        cameraDevice = cam
                        try {
                            val reqBuilder = cam.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
                                addTarget(surf)
                                set(CaptureRequest.CONTROL_MODE, CaptureRequest.CONTROL_MODE_AUTO)
                                set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, targetFpsRange)
                            }
                            @Suppress("DEPRECATION")
                            cam.createCaptureSession(
                                listOf(surf),
                                object : CameraCaptureSession.StateCallback() {
                                    override fun onConfigured(session: CameraCaptureSession) {
                                        if (!running.get()) {
                                            session.close()
                                            return
                                        }
                                        captureSession = session
                                        try {
                                            session.setRepeatingRequest(reqBuilder.build(), null, handler)
                                        } catch (t: Throwable) {
                                            Log.w("LanternCam", "setRepeatingRequest failed: ${t.message}")
                                        }
                                    }

                                    override fun onConfigureFailed(session: CameraCaptureSession) {
                                        Log.w("LanternCam", "Camera capture session configure failed")
                                    }
                                },
                                handler,
                            )
                        } catch (t: Throwable) {
                            Log.w("LanternCam", "Camera session setup error: ${t.message}")
                        }
                    }

                    override fun onDisconnected(cam: CameraDevice) {
                        cam.close()
                    }

                    override fun onError(cam: CameraDevice, error: Int) {
                        Log.w("LanternCam", "CameraDevice onError=$error")
                        cam.close()
                    }
                },
                handler,
            )
            true
        } catch (t: Throwable) {
            Log.w("LanternCam", "Camera start failed: ${t.message}")
            stop()
            false
        }
    }

    fun switchCamera(context: Context): Boolean {
        return start(context, !useFront)
    }

    private fun chooseTargetFpsRange(mgr: CameraManager, camId: String): Range<Int> {
        val desired = Range(15, 24)
        val ranges = mgr.getCameraCharacteristics(camId)
            .get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: return desired
        ranges.firstOrNull { it.lower == 15 && it.upper == 24 }?.let { return it }
        ranges.firstOrNull { it.lower == 24 && it.upper == 24 }?.let { return it }
        ranges.filter { it.lower <= 24 && it.upper == 24 }
            .maxByOrNull { it.lower }?.let { return it }
        ranges.filter { it.upper <= 30 }
            .minByOrNull { kotlin.math.abs(it.upper - 24) }?.let { return it }
        return desired
    }

    private fun chooseCameraId(mgr: CameraManager, preferFront: Boolean): String? {
        val wanted = if (preferFront) {
            CameraCharacteristics.LENS_FACING_FRONT
        } else {
            CameraCharacteristics.LENS_FACING_BACK
        }
        var fallback: String? = null
        for (id in mgr.cameraIdList) {
            if (fallback == null) fallback = id
            val facing = mgr.getCameraCharacteristics(id).get(CameraCharacteristics.LENS_FACING)
            if (facing == wanted) return id
        }
        return fallback
    }

    private fun drainH264Loop(mc: MediaCodec) {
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
                                3,
                                if (isKey) 1 else 0,
                                1,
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
        try { captureSession?.close() } catch (_: Throwable) {}
        captureSession = null
        try { cameraDevice?.close() } catch (_: Throwable) {}
        cameraDevice = null
        drainThread?.interrupt()
        drainThread = null
        try { encoder?.signalEndOfInputStream() } catch (_: Throwable) {}
        try { encoder?.stop() } catch (_: Throwable) {}
        try { encoder?.release() } catch (_: Throwable) {}
        encoder = null
        try { inputSurface?.release() } catch (_: Throwable) {}
        inputSurface = null
        try { camThread?.quitSafely() } catch (_: Throwable) {}
        camThread = null
        camHandler = null
    }
}

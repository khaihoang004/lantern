package com.lanternstream.android

import android.annotation.SuppressLint
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.SystemClock
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Captures 48kHz mono PCM16 from the Android microphone with hardware AEC & NoiseSuppressor,
 * encodes to VoIP Opus frames (20ms / 960 samples), and emits kind=4 room mesh packets.
 */
class AndroidMicCapturer {
    private val running = AtomicBoolean(false)
    private var workerThread: Thread? = null

    @Volatile
    private var audioRecord: AudioRecord? = null

    @Volatile
    private var encoder: MediaCodec? = null

    private var aec: AcousticEchoCanceler? = null
    private var ns: NoiseSuppressor? = null

    fun isRunning(): Boolean = running.get()

    @SuppressLint("MissingPermission")
    fun start(): Boolean {
        if (running.get()) return true
        val sampleRate = 48000
        val frameSamples = 960 // 20ms @ 48kHz mono
        val frameBytes = frameSamples * 2
        val minBuf = AudioRecord.getMinBufferSize(
            sampleRate,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        ).coerceAtLeast(frameBytes)

        return try {
            val ar = AudioRecord(
                MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                sampleRate,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                minBuf,
            )
            if (ar.state != AudioRecord.STATE_INITIALIZED) {
                ar.release()
                Log.w("LanternMic", "AudioRecord failed to initialize")
                return false
            }

            if (AcousticEchoCanceler.isAvailable()) {
                aec = AcousticEchoCanceler.create(ar.audioSessionId)?.apply { enabled = true }
            }
            if (NoiseSuppressor.isAvailable()) {
                ns = NoiseSuppressor.create(ar.audioSessionId)?.apply { enabled = true }
            }

            val fmt = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, sampleRate, 1).apply {
                setInteger(MediaFormat.KEY_BIT_RATE, 32_000)
                setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, frameBytes * 2)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    setInteger(MediaFormat.KEY_COMPLEXITY, 5)
                }
            }
            val mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
            mc.configure(fmt, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            mc.start()
            ar.startRecording()

            audioRecord = ar
            encoder = mc
            running.set(true)

            val t = Thread({
                runCaptureLoop(ar, mc, frameBytes)
            }, "LanternMicThread").apply {
                isDaemon = true
                priority = Thread.MAX_PRIORITY
                start()
            }
            workerThread = t
            Log.i("LanternMic", "Android mic Opus capture started")
            true
        } catch (t: Throwable) {
            Log.w("LanternMic", "Mic start failed: ${t.message}")
            stop()
            false
        }
    }

    private fun runCaptureLoop(ar: AudioRecord, mc: MediaCodec, frameBytes: Int) {
        val pcm = ByteArray(frameBytes)
        val info = MediaCodec.BufferInfo()
        val startNs = System.nanoTime()
        var speaking: Boolean
        var lastVoiceMs = 0L
        var lastSentMs = 0L

        while (running.get()) {
            var readTotal = 0
            while (readTotal < frameBytes && running.get()) {
                val n = ar.read(pcm, readTotal, frameBytes - readTotal)
                if (n <= 0) break
                readTotal += n
            }
            if (!running.get() || readTotal < frameBytes) break

            // Software VAD gate with 350 ms hangover and 1 keepalive/sec during silence
            val bb = ByteBuffer.wrap(pcm).order(ByteOrder.LITTLE_ENDIAN)
            var sumSq = 0.0
            for (i in 0 until frameBytes / 2) {
                val s = bb.short.toDouble()
                sumSq += s * s
            }
            val rms = kotlin.math.sqrt(sumSq / (frameBytes / 2))
            val nowMs = SystemClock.elapsedRealtime()
            if (rms > 350.0) {
                lastVoiceMs = nowMs
            }
            val activeVoice = lastVoiceMs > 0L && (nowMs - lastVoiceMs) <= 350L
            val keepaliveDue = (nowMs - lastSentMs) >= 1_000L
            speaking = activeVoice
            if (!activeVoice && !keepaliveDue) {
                continue
            }

            val tsUs = (System.nanoTime() - startNs) / 1000L
            try {
                val inIdx = mc.dequeueInputBuffer(10_000)
                if (inIdx >= 0) {
                    val inBuf = mc.getInputBuffer(inIdx)
                    inBuf?.clear()
                    inBuf?.put(pcm)
                    mc.queueInputBuffer(inIdx, 0, frameBytes, tsUs, 0)
                }
                while (running.get()) {
                    val outIdx = mc.dequeueOutputBuffer(info, 0)
                    when {
                        outIdx >= 0 -> {
                            val outBuf = mc.getOutputBuffer(outIdx)
                            if (outBuf != null && info.size > 0 && (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0) {
                                outBuf.position(info.offset)
                                outBuf.limit(info.offset + info.size)
                                val encoded = ByteArray(info.size)
                                outBuf.get(encoded)
                                LanternNative.sendMediaFrame(
                                    4,
                                    if (speaking) 1 else 0,
                                    0,
                                    info.presentationTimeUs,
                                    encoded,
                                )
                                lastSentMs = nowMs
                            }
                            mc.releaseOutputBuffer(outIdx, false)
                        }
                        outIdx == MediaCodec.INFO_TRY_AGAIN_LATER -> break
                        else -> {}
                    }
                }
            } catch (_: Throwable) {
                if (!running.get()) break
            }
        }
    }

    fun stop() {
        running.set(false)
        workerThread?.interrupt()
        workerThread = null
        try { aec?.release() } catch (_: Throwable) {}
        aec = null
        try { ns?.release() } catch (_: Throwable) {}
        ns = null
        try { audioRecord?.stop() } catch (_: Throwable) {}
        try { audioRecord?.release() } catch (_: Throwable) {}
        audioRecord = null
        try { encoder?.stop() } catch (_: Throwable) {}
        try { encoder?.release() } catch (_: Throwable) {}
        encoder = null
    }
}

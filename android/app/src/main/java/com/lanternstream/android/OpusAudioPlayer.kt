package com.lanternstream.android

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean

class OpusAudioPlayer {
    @Volatile
    private var codec: MediaCodec? = null

    @Volatile
    private var track: AudioTrack? = null

    private val muted = AtomicBoolean(false)
    private val info = MediaCodec.BufferInfo()
    private val lock = Any()

    fun setMuted(mute: Boolean) {
        muted.set(mute)
    }

    fun start() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
        synchronized(lock) {
            if (codec != null) return
            try {
                val sampleRate = 48000
                val channels = 2
                val minBuf = AudioTrack.getMinBufferSize(
                    sampleRate,
                    AudioFormat.CHANNEL_OUT_STEREO,
                    AudioFormat.ENCODING_PCM_16BIT,
                ).coerceAtLeast(4096)

                val at = AudioTrack.Builder()
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                            .build(),
                    )
                    .setAudioFormat(
                        AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(sampleRate)
                            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                            .build(),
                    )
                    .setBufferSizeInBytes(minBuf * 2)
                    .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                    .build()
                at.play()

                val fmt = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, sampleRate, channels)
                val opusHead = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
                    put("OpusHead".toByteArray(Charsets.US_ASCII))
                    put(1.toByte()) // version
                    put(channels.toByte())
                    putShort(312.toShort()) // pre-skip
                    putInt(sampleRate)
                    putShort(0.toShort()) // gain
                    put(0.toByte()) // mapping family
                    flip()
                }
                val zero8a = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(0L).apply { flip() }
                val zero8b = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(0L).apply { flip() }
                fmt.setByteBuffer("csd-0", opusHead)
                fmt.setByteBuffer("csd-1", zero8a)
                fmt.setByteBuffer("csd-2", zero8b)

                val mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
                mc.configure(fmt, null, null, 0)
                mc.start()
                track = at
                codec = mc
            } catch (t: Throwable) {
                Log.w("LanternAudio", "Opus Audio init unavailable: ${t.message}")
                stopLocked()
            }
        }
    }

    fun pushPacket(tsUs: Long, data: ByteArray) {
        if (muted.get() || data.isEmpty()) return
        synchronized(lock) {
            val mc = codec ?: return
            val at = track ?: return
            try {
                val inIdx = mc.dequeueInputBuffer(2000)
                if (inIdx >= 0) {
                    val buf = mc.getInputBuffer(inIdx)
                    if (buf != null && buf.capacity() >= data.size) {
                        buf.clear()
                        buf.put(data)
                        mc.queueInputBuffer(inIdx, 0, data.size, tsUs, 0)
                    } else {
                        mc.queueInputBuffer(inIdx, 0, 0, tsUs, 0)
                    }
                }
                while (true) {
                    val outIdx = mc.dequeueOutputBuffer(info, 0)
                    if (outIdx >= 0) {
                        val outBuf = mc.getOutputBuffer(outIdx)
                        if (outBuf != null && info.size > 0) {
                            val pcm = ByteArray(info.size)
                            outBuf.position(info.offset)
                            outBuf.limit(info.offset + info.size)
                            outBuf.get(pcm)
                            at.write(pcm, 0, pcm.size, AudioTrack.WRITE_NON_BLOCKING)
                        }
                        mc.releaseOutputBuffer(outIdx, false)
                    } else {
                        break
                    }
                }
            } catch (t: Throwable) {
                Log.w("LanternAudio", "Opus decode drop: ${t.message}")
            }
        }
    }

    fun stop() {
        synchronized(lock) { stopLocked() }
    }

    private fun stopLocked() {
        try { codec?.stop() } catch (_: Throwable) {}
        try { codec?.release() } catch (_: Throwable) {}
        codec = null
        try { track?.pause(); track?.flush(); track?.release() } catch (_: Throwable) {}
        track = null
    }
}

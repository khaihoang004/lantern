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
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

class OpusAudioPlayer(private val channels: Int = 2) {
    @Volatile
    private var codec: MediaCodec? = null

    @Volatile
    private var track: AudioTrack? = null

    private val running = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
    private val queue = ArrayBlockingQueue<Pair<Long, ByteArray>>(6)
    private val info = MediaCodec.BufferInfo()
    private val lock = Any()
    private var workerThread: Thread? = null

    fun setMuted(mute: Boolean) {
        muted.set(mute)
    }

    fun start() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return
        synchronized(lock) {
            if (running.get()) return
            try {
                val sampleRate = 48000
                val chMask = if (channels == 1) AudioFormat.CHANNEL_OUT_MONO else AudioFormat.CHANNEL_OUT_STEREO
                val minBuf = AudioTrack.getMinBufferSize(
                    sampleRate,
                    chMask,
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
                            .setChannelMask(chMask)
                            .build(),
                    )
                    .setBufferSizeInBytes(minBuf)
                    .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                    .build()
                at.play()

                val fmt = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, sampleRate, channels)
                fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 4096)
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
                // 312 samples @ 48kHz = 6.5 ms pre-skip in ns; 80 ms seek pre-roll in ns
                val preSkipNs = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(6_500_000L).apply { flip() }
                val preRollNs = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(80_000_000L).apply { flip() }
                fmt.setByteBuffer("csd-0", opusHead)
                fmt.setByteBuffer("csd-1", preSkipNs)
                fmt.setByteBuffer("csd-2", preRollNs)

                val mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
                mc.configure(fmt, null, null, 0)
                mc.start()
                track = at
                codec = mc
                queue.clear()
                running.set(true)

                val worker = Thread({
                    runDecodeLoop(mc, at)
                }, "LanternAudioWorker").apply {
                    isDaemon = true
                    priority = Thread.MAX_PRIORITY
                    start()
                }
                workerThread = worker
                Log.i("LanternAudio", "Opus audio started (minBuf=$minBuf, rate=$sampleRate, ch=$channels)")
            } catch (t: Throwable) {
                Log.w("LanternAudio", "Opus Audio init unavailable: ${t.message}")
                stopLocked()
            }
        }
    }

    fun pushPacket(tsUs: Long, data: ByteArray) {
        if (!running.get() || data.isEmpty()) return
        val pkt = tsUs to data
        if (!queue.offer(pkt)) {
            queue.poll()
            queue.offer(pkt)
        }
    }

    private fun runDecodeLoop(mc: MediaCodec, at: AudioTrack) {
        var baseTsUs = -1L
        var lastPtsUs = -5000L
        var loggedFirstPacket = false
        var loggedFirstPcm = false
        while (running.get() && !Thread.currentThread().isInterrupted) {
            val pkt = try {
                queue.poll(20, TimeUnit.MILLISECONDS)
            } catch (_: InterruptedException) {
                break
            } ?: continue

            val (rawTsUs, data) = pkt
            if (baseTsUs < 0L) {
                baseTsUs = rawTsUs
            }
            val ptsUs = if (!loggedFirstPacket) {
                0L
            } else {
                (rawTsUs - baseTsUs).coerceAtLeast(lastPtsUs + 5000L)
            }
            lastPtsUs = ptsUs
            if (!loggedFirstPacket) {
                loggedFirstPacket = true
                Log.i("LanternAudio", "First Opus packet queued (bytes=${data.size}, rawTs=$rawTsUs)")
            }

            try {
                val inIdx = mc.dequeueInputBuffer(5000)
                if (inIdx >= 0) {
                    val buf = mc.getInputBuffer(inIdx)
                    if (buf != null && buf.capacity() >= data.size) {
                        buf.clear()
                        buf.put(data)
                        mc.queueInputBuffer(inIdx, 0, data.size, ptsUs, 0)
                    } else {
                        mc.queueInputBuffer(inIdx, 0, 0, ptsUs, 0)
                    }
                }
                while (running.get()) {
                    val outIdx = mc.dequeueOutputBuffer(info, 0)
                    if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                        Log.i("LanternAudio", "Opus output format changed: ${mc.outputFormat}")
                        continue
                    } else if (outIdx < 0) {
                        break
                    }

                    val outBuf = mc.getOutputBuffer(outIdx)
                    if (outBuf != null && info.size > 0) {
                        outBuf.position(info.offset)
                        outBuf.limit(info.offset + info.size)
                        if (!loggedFirstPcm) {
                            loggedFirstPcm = true
                            val peak = computePeakPcm16(outBuf, info.offset, info.size)
                            Log.i("LanternAudio", "First decoded PCM frame (bytes=${info.size}, peak=$peak)")
                            outBuf.position(info.offset)
                        }
                        if (!muted.get()) {
                            at.write(outBuf, info.size, AudioTrack.WRITE_BLOCKING)
                        }
                    }
                    mc.releaseOutputBuffer(outIdx, false)
                }
            } catch (t: Throwable) {
                if (running.get()) {
                    Log.w("LanternAudio", "Opus decode drop: ${t.message}")
                }
            }
        }
    }

    private fun computePeakPcm16(buf: ByteBuffer, offset: Int, size: Int): Int {
        var peak = 0
        var i = 0
        while (i + 1 < size) {
            val lo = buf.get(offset + i).toInt() and 0xFF
            val hi = buf.get(offset + i + 1).toInt()
            val sample = (hi shl 8) or lo
            val a = abs(sample)
            if (a > peak) peak = a
            i += 2
        }
        return peak
    }

    fun stop() {
        val threadToJoin: Thread?
        synchronized(lock) {
            running.set(false)
            threadToJoin = workerThread
            workerThread = null
        }
        threadToJoin?.interrupt()
        try {
            threadToJoin?.join(400)
        } catch (_: InterruptedException) {
        }
        synchronized(lock) {
            stopLocked()
        }
    }

    private fun stopLocked() {
        running.set(false)
        queue.clear()
        try { codec?.stop() } catch (_: Throwable) {}
        try { codec?.release() } catch (_: Throwable) {}
        codec = null
        try { track?.pause(); track?.flush(); track?.release() } catch (_: Throwable) {}
        track = null
        Log.i("LanternAudio", "Opus audio stopped")
    }
}

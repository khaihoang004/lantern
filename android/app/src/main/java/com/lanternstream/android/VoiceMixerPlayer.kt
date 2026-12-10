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
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.math.abs

/**
 * Multi-peer 48 kHz mono VoIP Opus mixer for Android meeting rooms.
 * Maintains an isolated MediaCodec Opus decoder + jitter ring buffer per peerTag,
 * then additively mixes all active speakers with soft-clipping into one AudioTrack.
 */
class VoiceMixerPlayer {
    companion object {
        private const val SAMPLE_RATE = 48000
        private const val CHANNELS = 1
        private const val MIX_FRAME_SAMPLES = 960 // 20 ms @ 48 kHz
        private const val RING_CAP_SAMPLES = 9600 // 200 ms
        private const val MAX_BACKLOG_SAMPLES = 3840 // 80 ms latency cap
        private const val MAX_PEERS = 16
        private const val IDLE_EVICT_MS = 15_000L
        private const val SOFT_CLIP_KNEE = 28_000
    }

    private class PeerSlot {
        val queue = ArrayBlockingQueue<Pair<Long, ByteArray>>(32)
        var codec: MediaCodec? = null
        val ring = ShortArray(RING_CAP_SAMPLES)
        var rPos = 0
        var wPos = 0
        var buffered = 0
        var baseTsUs = -1L
        var lastPtsUs = -5000L
        var loggedFirst = false

        @Volatile
        var lastActiveMs = System.currentTimeMillis()

        fun ensureCodec(): MediaCodec? {
            codec?.let { return it }
            return try {
                val fmt = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, SAMPLE_RATE, CHANNELS)
                fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 4096)
                val opusHead = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
                    put("OpusHead".toByteArray(Charsets.US_ASCII))
                    put(1.toByte())
                    put(CHANNELS.toByte())
                    putShort(312.toShort())
                    putInt(SAMPLE_RATE)
                    putShort(0.toShort())
                    put(0.toByte())
                    flip()
                }
                val preSkipNs = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(6_500_000L).apply { flip() }
                val preRollNs = ByteBuffer.allocate(8).order(ByteOrder.LITTLE_ENDIAN).putLong(80_000_000L).apply { flip() }
                fmt.setByteBuffer("csd-0", opusHead)
                fmt.setByteBuffer("csd-1", preSkipNs)
                fmt.setByteBuffer("csd-2", preRollNs)

                MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS).apply {
                    configure(fmt, null, null, 0)
                    start()
                    codec = this
                }
            } catch (t: Throwable) {
                Log.w("LanternVoiceMixer", "Peer Opus decoder init failed: ${t.message}")
                null
            }
        }

        fun pushSamples(pcm: ByteArray) {
            val count = pcm.size / 2
            var i = 0
            while (i < count) {
                val lo = pcm[i * 2].toInt() and 0xFF
                val hi = pcm[i * 2 + 1].toInt()
                ring[wPos] = ((hi shl 8) or lo).toShort()
                wPos = (wPos + 1) % RING_CAP_SAMPLES
                if (buffered < RING_CAP_SAMPLES) {
                    buffered++
                } else {
                    rPos = (rPos + 1) % RING_CAP_SAMPLES
                }
                i++
            }
            if (buffered > MAX_BACKLOG_SAMPLES) {
                val trim = buffered - MAX_BACKLOG_SAMPLES
                rPos = (rPos + trim) % RING_CAP_SAMPLES
                buffered -= trim
            }
        }

        fun popSample(): Int {
            if (buffered <= 0) return 0
            val s = ring[rPos].toInt()
            rPos = (rPos + 1) % RING_CAP_SAMPLES
            buffered--
            return s
        }

        fun release() {
            try {
                codec?.stop()
            } catch (_: Throwable) {
            }
            try {
                codec?.release()
            } catch (_: Throwable) {
            }
            codec = null
            queue.clear()
        }
    }

    @Volatile
    private var track: AudioTrack? = null

    private val peers = ConcurrentHashMap<Int, PeerSlot>()
    private val running = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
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
                val minBuf = AudioTrack.getMinBufferSize(
                    SAMPLE_RATE,
                    AudioFormat.CHANNEL_OUT_MONO,
                    AudioFormat.ENCODING_PCM_16BIT,
                ).coerceAtLeast(3840)

                val at = AudioTrack.Builder()
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                            .build(),
                    )
                    .setAudioFormat(
                        AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(SAMPLE_RATE)
                            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                            .build(),
                    )
                    .setBufferSizeInBytes(minBuf * 2)
                    .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                    .build()
                at.play()
                track = at
                peers.clear()
                running.set(true)

                val worker = Thread({
                    runMixLoop(at)
                }, "LanternVoiceMixer").apply {
                    isDaemon = true
                    priority = Thread.MAX_PRIORITY
                    start()
                }
                workerThread = worker
                Log.i("LanternVoiceMixer", "Multi-peer VoiceMixer started (minBuf=$minBuf)")
            } catch (t: Throwable) {
                Log.w("LanternVoiceMixer", "VoiceMixer init failed: ${t.message}")
                stopLocked()
            }
        }
    }

    fun pushPacket(peerTag: Int, tsUs: Long, data: ByteArray) {
        if (!running.get() || data.isEmpty()) return
        var slot = peers[peerTag]
        if (slot == null) {
            if (peers.size >= MAX_PEERS) return
            slot = peers.computeIfAbsent(peerTag) { PeerSlot() }
        }
        slot.lastActiveMs = System.currentTimeMillis()
        val pkt = tsUs to data
        if (!slot.queue.offer(pkt)) {
            slot.queue.poll()
            slot.queue.offer(pkt)
        }
    }

    private fun runMixLoop(at: AudioTrack) {
        val info = MediaCodec.BufferInfo()
        val mixBuf = IntArray(MIX_FRAME_SAMPLES)
        val pcmBytes = ByteArray(MIX_FRAME_SAMPLES * 2)

        while (running.get() && !Thread.currentThread().isInterrupted) {
            val nowMs = System.currentTimeMillis()
            val it = peers.entries.iterator()
            while (it.hasNext()) {
                val (tag, slot) = it.next()
                if (nowMs - slot.lastActiveMs > IDLE_EVICT_MS) {
                    slot.release()
                    it.remove()
                    Log.i("LanternVoiceMixer", "Evicted idle voice slot peer=$tag")
                    continue
                }
                decodePeerQueue(slot, info)
            }

            if (!peers.values.any { it.buffered >= MIX_FRAME_SAMPLES }) {
                try {
                    Thread.sleep(10)
                } catch (_: InterruptedException) {
                    break
                }
                continue
            }

            while (running.get() && peers.values.any { it.buffered >= MIX_FRAME_SAMPLES }) {
                mixBuf.fill(0)
                for (slot in peers.values) {
                    val take = minOf(MIX_FRAME_SAMPLES, slot.buffered)
                    for (i in 0 until take) {
                        mixBuf[i] += slot.popSample()
                    }
                }
                for (i in 0 until MIX_FRAME_SAMPLES) {
                    val s = mixBuf[i]
                    val a = abs(s)
                    val clipped = if (a <= SOFT_CLIP_KNEE) {
                        s
                    } else {
                        val compressed = (SOFT_CLIP_KNEE + (a - SOFT_CLIP_KNEE) / 3).coerceAtMost(32_767)
                        if (s > 0) compressed else -compressed
                    }
                    pcmBytes[i * 2] = (clipped and 0xFF).toByte()
                    pcmBytes[i * 2 + 1] = ((clipped shr 8) and 0xFF).toByte()
                }
                if (!muted.get()) {
                    at.write(pcmBytes, 0, pcmBytes.size, AudioTrack.WRITE_BLOCKING)
                }
            }
        }
    }

    private fun decodePeerQueue(slot: PeerSlot, info: MediaCodec.BufferInfo) {
        var fed = 0
        while (fed < 4 && running.get()) {
            val pkt = slot.queue.poll() ?: break
            fed++
            val mc = slot.ensureCodec() ?: break
            val (rawTsUs, data) = pkt
            if (slot.baseTsUs < 0L) slot.baseTsUs = rawTsUs
            val ptsUs = if (!slot.loggedFirst) {
                slot.loggedFirst = true
                0L
            } else {
                (rawTsUs - slot.baseTsUs).coerceAtLeast(slot.lastPtsUs + 5000L)
            }
            slot.lastPtsUs = ptsUs
            try {
                val inIdx = mc.dequeueInputBuffer(0)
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
            } catch (t: Throwable) {
                if (running.get()) {
                    Log.w("LanternVoiceMixer", "Opus queue error: ${t.message}")
                }
            }
        }

        val mc = slot.codec ?: return
        try {
            while (running.get()) {
                val outIdx = mc.dequeueOutputBuffer(info, 0)
                if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    continue
                } else if (outIdx < 0) {
                    break
                }
                val outBuf = mc.getOutputBuffer(outIdx)
                if (outBuf != null && info.size > 0) {
                    val pcm = ByteArray(info.size)
                    outBuf.position(info.offset)
                    outBuf.limit(info.offset + info.size)
                    outBuf.get(pcm)
                    slot.pushSamples(pcm)
                }
                mc.releaseOutputBuffer(outIdx, false)
            }
        } catch (t: Throwable) {
            if (running.get()) {
                Log.w("LanternVoiceMixer", "Opus output drain error: ${t.message}")
            }
        }
    }

    fun stop() {
        synchronized(lock) {
            stopLocked()
        }
    }

    private fun stopLocked() {
        running.set(false)
        workerThread?.interrupt()
        try {
            workerThread?.join(300)
        } catch (_: Throwable) {
        }
        workerThread = null
        for (slot in peers.values) {
            slot.release()
        }
        peers.clear()
        try {
            track?.pause()
            track?.flush()
            track?.stop()
        } catch (_: Throwable) {
        }
        try {
            track?.release()
        } catch (_: Throwable) {
        }
        track = null
    }
}

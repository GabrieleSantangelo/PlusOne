package io.github.gabrielesantangelo.plusone

import java.nio.ByteBuffer

/** The microphone over the link (docs/MIC-LINK.md): the pure parts. */
object MicPacket {
    const val HEADER = 12  // seq u32 BE | captured i64 BE

    /** One media-channel message: seq (wraps at 2^32), captured (the tablet's
     * SystemClock.elapsedRealtimeNanos() at the frame's start), then the
     * Opus packet at data[offset, offset + length). */
    fun pack(seq: Int, captured: Long, data: ByteArray, offset: Int = 0, length: Int = data.size - offset): ByteArray =
        ByteBuffer.allocate(HEADER + length).putInt(seq).putLong(captured).put(data, offset, length).array()
}

/** The Opus bitrate as the link's budget moves: 5 % of the budget (the sound is a
 * small share of what the link carries), within MIN and MOST, changed at most once
 * a second. Times are the caller's, in ms. */
class MicBitrate(start: Int = START) {
    var current = clamp(start.toLong())
        private set
    private var lastAt = Long.MIN_VALUE / 2

    /** The bit/s to set for a budget of kbps (the core's event) at nowMs, or null to leave it. */
    @Synchronized
    fun budget(kbps: Long, nowMs: Long): Int? {
        if (nowMs - lastAt < EVERY_MS) return null
        val next = clamp(kbps * SHARE_PER_KBPS)
        if (next == current) return null
        current = next
        lastAt = nowMs
        return next
    }

    companion object {
        const val START = 32_000  // bit/s
        const val MIN = 12_000
        const val MOST = 64_000
        const val SHARE_PER_KBPS = 50L  // bit/s for each kbit/s of budget: 0.05 kbit/s
        const val EVERY_MS = 1_000L

        /** Where the encoder starts: the budget the core told last for the PC, else START. */
        fun start(lastKbps: Long?): Int = lastKbps?.let { clamp(it * SHARE_PER_KBPS) } ?: START

        private fun clamp(bps: Long) = bps.coerceIn(MIN.toLong(), MOST.toLong()).toInt()
    }
}

/** Audio is never waited for: a packet the channel has no room for is dropped.
 * Its seq is used all the same, so the PC sees a gap and conceals it. */
class MicSendPolicy {
    var sent = 0L
        private set
    var dropped = 0L
        private set

    /** Records one packet's fate; returns true on every DROP_LOG-th drop (worth a log line). */
    @Synchronized
    fun result(wasSent: Boolean): Boolean {
        if (wasSent) {
            sent++
            return false
        }
        dropped++
        return dropped % DROP_LOG == 1L
    }

    companion object {
        const val DROP_LOG = 50L
    }
}

/** PCM16 mono cut into frames of FRAME_MS, whatever the sizes AudioRecord
 * reads come in: [push] gives each whole frame with its presentation time in µs
 * since the first sample (the running count of samples: steady, whatever the
 * thread's timing). A frame is one 20 ms of rate samples. */
class PcmFramer(private val rate: Int = RATE, private val frameMs: Int = FRAME_MS) {
    class Frame(val pcm: ByteArray, val ptsUs: Long)

    val frameBytes = rate * frameMs / 1000 * 2
    private var held = ByteArray(0)
    private var frames = 0L

    fun push(data: ByteArray, length: Int = data.size): List<Frame> {
        held += data.copyOf(length)
        val out = ArrayList<Frame>(1)
        var at = 0
        while (held.size - at >= frameBytes) {
            out.add(Frame(held.copyOfRange(at, at + frameBytes), frames * frameMs * 1000L))
            frames++
            at += frameBytes
        }
        if (at > 0) held = held.copyOfRange(at, held.size)
        return out
    }

    companion object {
        const val RATE = 48_000
        const val FRAME_MS = 20
    }
}

/** When a frame was captured, on the tablet's SystemClock.elapsedRealtimeNanos():
 * one anchor (the first sample's time) plus the samples' own count, so that the
 * spacing is the sound's, not the reading thread's. */
object MicClock {
    /** The time of the first sample: if AudioRecord's timestamp (a frame position at a
     * boottime nanoTime) is known, from it; else the time the first read came back
     * minus the duration of what it read. */
    fun anchor(readAtNs: Long, readFrames: Long, rate: Int, stampFrame: Long?, stampNs: Long?): Long =
        if (stampFrame != null && stampNs != null) stampNs - stampFrame * 1_000_000_000L / rate
        else readAtNs - readFrames * 1_000_000_000L / rate

    /** captured for the packet whose presentation time is ptsUs (from the first sample). */
    fun captured(anchorNs: Long, ptsUs: Long): Long = anchorNs + ptsUs * 1000L
}

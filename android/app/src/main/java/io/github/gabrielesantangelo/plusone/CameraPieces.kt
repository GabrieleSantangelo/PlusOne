package io.github.gabrielesantangelo.plusone

import java.nio.ByteBuffer

/** A camera frame cut into the pieces of docs/CAMERA-LINK.md: each one a
 * message of the media channel, with the Video head the link's core takes off
 * (session/grouped.rs) and the piece's own header, before at most PIECE bytes
 * of the frame. */
object CameraPieces {
    const val PIECE = 1200  // bytes of a frame per message: under any path's datagram
    const val HEAD = 5  // the link's: flags u8, group u32
    const val HEADER = 17  // the PC's: flags u8, frame u32, index u16, count u16, captured i64
    const val IN_GROUP = 1
    const val LAST = 2
    const val KEY = 4

    /** The messages of frame number (the group: wraps at 2^32), whole by
     * itself if key; captured the tablet's SystemClock.elapsedRealtimeNanos()
     * at capture. None for an empty frame. */
    fun pack(number: Int, key: Boolean, captured: Long, frame: ByteArray): List<ByteArray> {
        val count = (frame.size + PIECE - 1) / PIECE
        require(count <= 0xFFFF) { "a frame of ${frame.size} bytes" }
        return List(count) { index ->
            val start = index * PIECE
            val length = minOf(PIECE, frame.size - start)
            val last = index == count - 1
            ByteBuffer.allocate(HEAD + HEADER + length).apply {  // big-endian, as the wire
                put((IN_GROUP or (if (last) LAST else 0) or (if (key) KEY else 0)).toByte())
                putInt(number)
                put((if (key) 1 else 0).toByte())
                putInt(number)
                putShort(index.toShort())
                putShort(count.toShort())
                putLong(captured)
                put(frame, start, length)
            }.array()
        }
    }
}

/** H.264 as the encoder gives it (Annex B). */
object AnnexB {
    /** The key frame whole by itself: the codec's parameter sets (config:
     * SPS and PPS, for HEVC VPS too, with their start codes) ahead of the IDR,
     * unless the encoder put them there already. */
    fun forKey(config: ByteArray?, frame: ByteArray, hevc: Boolean = false): ByteArray =
        if (config == null || config.isEmpty() || hasParameterSets(frame, hevc)) frame else config + frame

    /** Whether the parameter sets come before the frame's first slice. */
    fun hasParameterSets(frame: ByteArray, hevc: Boolean): Boolean = if (hevc) hasHevcSets(frame) else hasSps(frame)

    /** HEVC: a VPS (32) or an SPS (33) before the first slice (a VCL NAL, type under 32: IDR is 19 and 20). */
    private fun hasHevcSets(frame: ByteArray): Boolean {
        var i = 0
        while (i + 3 < frame.size) {
            if (frame[i].toInt() == 0 && frame[i + 1].toInt() == 0 && frame[i + 2].toInt() == 1) {
                when ((frame[i + 3].toInt() shr 1) and 0x3F) {
                    32, 33 -> return true
                    in 0..31 -> return false
                }
                i += 3
            } else {
                i++
            }
        }
        return false
    }

    /** H.264: whether an SPS comes before the frame's first slice. */
    fun hasSps(frame: ByteArray): Boolean {
        var i = 0
        while (i + 3 < frame.size) {
            if (frame[i].toInt() == 0 && frame[i + 1].toInt() == 0 && frame[i + 2].toInt() == 1) {
                when (frame[i + 3].toInt() and 0x1F) {
                    7 -> return true
                    1, 5 -> return false  // a slice: its parameter sets would have come before
                }
                i += 3
            } else {
                i++
            }
        }
        return false
    }
}

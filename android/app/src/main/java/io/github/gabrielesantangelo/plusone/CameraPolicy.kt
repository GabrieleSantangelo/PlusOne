package io.github.gabrielesantangelo.plusone

/** The encoder's bitrate as the link's budget moves (docs/CAMERA-LINK.md):
 * 80 % of what the congestion controller allows, within MIN and what the PC
 * asked for, set at most twice a second and never raised more than a quarter
 * at a time (a burst the path is not yet ready for is a loss). */
class BitratePolicy(private val requested: Int, start: Int) {
    var current = clamp(start.toLong())
        private set
    private var lastAt = Long.MIN_VALUE / 2

    private fun clamp(bps: Long) = bps.coerceIn(minOf(MIN, requested).toLong(), requested.toLong()).toInt()

    /** The bitrate to set for a budget of kbps (the core's event) at nowMs, or null to leave it. */
    @Synchronized
    fun budget(kbps: Long, nowMs: Long): Int? {
        if (nowMs - lastAt < EVERY_MS) return null
        val target = clamp(kbps * 800)  // 80 % of kbit/s, in bit/s
        val next = if (target > current) minOf(target, current + current / 4) else target
        if (next == current) return null
        current = next
        lastAt = nowMs
        return next
    }

    companion object {
        const val MIN = 300_000  // bit/s: below it the picture is not one
        const val EVERY_MS = 500L

        /** Where the encoder starts: the budget the core told last for the
         * PC, else half of what was asked (it climbs from there). */
        fun start(requested: Int, lastKbps: Long?): Int =
            if (lastKbps != null) (lastKbps * 800).coerceIn(0, requested.toLong()).toInt() else requested / 2
    }
}

/** Which frames go and when a key frame is made (docs/CAMERA-LINK.md): a
 * frame the channel has no room for is dropped, and every one after it until
 * a key frame (a missing P frame breaks the rest); key frames asked for at
 * most once each GAP_MS, whoever asks. Times are the caller's, in ms. */
class SendPolicy(private val gapMs: Long = KEYFRAME_MIN_MS) {
    enum class Verdict { SEND, SKIP, SKIP_AND_ASK }

    private var needKey = true  // the stream begins with one
    private var askedAt = Long.MIN_VALUE / 2

    /** What to do with a frame the encoder made, before anything of it is written. */
    @Synchronized
    fun accept(key: Boolean, nowMs: Long): Verdict {
        if (key || !needKey) return Verdict.SEND
        return if (ask(nowMs)) Verdict.SKIP_AND_ASK else Verdict.SKIP
    }

    /** The frame could not go (the channel full, or stuck in its middle): true if a key frame is to be asked now. */
    @Synchronized
    fun dropped(nowMs: Long): Boolean {
        needKey = true
        return ask(nowMs)
    }

    /** The frame went whole. */
    @Synchronized
    fun sent(key: Boolean, nowMs: Long) {
        if (!key) return
        needKey = false
        askedAt = nowMs  // one on its way is as good as one asked
    }

    /** The PC asks for a key frame: true if one is to be made. */
    @Synchronized
    fun asked(nowMs: Long): Boolean = ask(nowMs)

    private fun ask(nowMs: Long): Boolean {
        if (nowMs - askedAt < gapMs) return false
        askedAt = nowMs
        return true
    }

    companion object {
        const val KEYFRAME_MIN_MS = 300L
    }
}

/** The camera's configuration nearest to what the PC asked for. */
object CameraPicks {
    data class Dim(val width: Int, val height: Int) {
        val area get() = width.toLong() * height
    }

    /** The size the camera has for the encoder: the one asked, else the one
     * of the same shape (within 2 %) nearest in pixels, else the nearest. Null if it has none. */
    fun size(sizes: List<Dim>, width: Int, height: Int): Dim? {
        val wanted = Dim(width, height)
        if (wanted in sizes) return wanted
        fun distance(size: Dim) = kotlin.math.abs(size.area - wanted.area)
        val shape = width.toDouble() / height
        val same = sizes.filter { kotlin.math.abs(it.width.toDouble() / it.height - shape) < 0.02 * shape }
        return (same.ifEmpty { sizes }).minByOrNull(::distance)
    }

    /** Degrees clockwise the decoded picture is turned to be upright, as
     * libwebrtc's Camera2 session does: the sensor's orientation plus the
     * display's rotation (a front camera's, the other way for a back one's). */
    fun rotation(sensorOrientation: Int, front: Boolean, displayDegrees: Int): Int {
        val display = if (front) displayDegrees else 360 - displayDegrees
        return (sensorOrientation + display) % 360
    }

    /** The target frame rate range for fps: one that reaches it, ending nearest
     * to it, the steadiest (highest start) of those; else the one that gets nearest. */
    fun fps(ranges: List<IntRange>, fps: Int): IntRange? =
        ranges.sortedWith(compareBy({ if (it.last >= fps) 0 else 1 }, { kotlin.math.abs(it.last - fps) }, { -it.first }))
            .firstOrNull()
}

/** The codec of the camera over the link: the PC offers what it decodes, in
 * its order ("codecs"; none: a PC of before, H.264), the tablet takes the first
 * it can encode. */
object CameraCodecs {
    const val HEVC = "hevc"
    const val H264 = "h264"

    /** HEVC's share of the bitrate the PC asked for (it asks as for H.264): the same picture in about
     * 60 % of the bits, which is what choosing it is for. */
    const val HEVC_SHARE = 0.6

    /** The most the encoder may be given for codec, of the bit/s the PC asked for. */
    fun target(codec: String, requested: Int): Int =
        if (codec == HEVC) (requested * HEVC_SHARE).toInt().coerceAtLeast(1) else requested

    fun offered(codecs: org.json.JSONArray?): List<String> =
        if (codecs == null) listOf(H264) else List(codecs.length()) { codecs.optString(it) }

    /** The first of offered the tablet can do (HEVC only with a hardware encoder); else H.264. */
    fun choose(offered: List<String>, hevcEncoder: Boolean): String =
        offered.firstOrNull { it == H264 || (it == HEVC && hevcEncoder) } ?: H264

    /** The name of this tablet's hardware HEVC encoder (c2.exynos.hevc.encoder), if it has one. */
    fun hevcEncoderName(): String? = try {
        android.media.MediaCodecList(android.media.MediaCodecList.REGULAR_CODECS).codecInfos
            .firstOrNull { it.isEncoder && it.isHardwareAccelerated &&
                it.supportedTypes.any { type -> type.equals(android.media.MediaFormat.MIMETYPE_VIDEO_HEVC, true) } }?.name
    } catch (e: Exception) {
        null
    }
}

/** What this tablet can encode for the link's own transports (CameraLinkCapture, MicLinkCapture): a
 * feature is advertised at version 2 only if its encoder is there. Without it the PC would ask for the
 * link, be refused "unavailable" each time, and never get the device; at 1 it asks over WebRTC, which
 * every tablet has (plusone/devices.py: over_link). */
object LinkEncoders {
    const val AVC = "video/avc"
    const val HEVC = "video/hevc"
    const val OPUS = "audio/opus"

    /** The version of the feature type (CaptureHandler's "camera" and "microphone"): 2 if the encoders
     * it needs are in encoders (the mime types of all the tablet's encoders), else 1. */
    fun version(type: String, encoders: Set<String>): Int = when (type) {
        "camera" -> if (AVC in encoders || HEVC in encoders) 2 else 1
        "microphone" -> if (OPUS in encoders) 2 else 1
        else -> 1
    }

    /** The mime types of every encoder the tablet has, lower case; none if it cannot be listed. */
    fun installed(): Set<String> = try {
        android.media.MediaCodecList(android.media.MediaCodecList.REGULAR_CODECS).codecInfos
            .filter { it.isEncoder }.flatMap { it.supportedTypes.toList() }.map { it.lowercase() }.toSet()
    } catch (e: Exception) {
        emptySet()
    }
}

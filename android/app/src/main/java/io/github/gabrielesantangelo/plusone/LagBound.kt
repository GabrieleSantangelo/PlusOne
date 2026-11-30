package io.github.gabrielesantangelo.plusone

/**
 * The desktop's delay is bounded, as the camera's is (plusone/camlink.py): a
 * frame later than the freshest ones lately were by more than LAG_MAX (its
 * age by the PC's capture clock against ours, less the least age seen in the
 * last LAG_WINDOW: the clocks' own offset and the path's shortest time), or
 * more than FLIGHT_MAX frames in the decoder, is not decoded: the frames are
 * dropped until a key frame, taken only if no older than LAG_OK. The picture
 * waits (the last one stays) and comes back live, not seconds late after a
 * stall of the Wi-Fi or a decoder that fell behind. A path too slow for a key
 * frame to be under LAG_OK would never resume: after RESUME_AFTER the
 * bound for it is LAG_MAX again.
 */
class LagBound(private val lagMax: Long = LAG_MAX, private val lagOk: Long = LAG_OK,
               private val flightMax: Int = FLIGHT_MAX) {
    private var current = Long.MAX_VALUE  // the least age of this window and of the one before
    private var previous = Long.MAX_VALUE
    private var epoch = Long.MIN_VALUE
    /** Frames are being dropped, until a fresh key frame. */
    var behind = false
        private set
    private var behindSince = 0L

    /** Whether to decode a frame whose age by the clocks is age (ns; null:
     * clocks not measured yet), now (ns, ours), with inFlight frames in the decoder. */
    fun admit(age: Long?, now: Long, inFlight: Int): Boolean {
        val lag = if (age == null) 0L else {
            if (epoch == Long.MIN_VALUE || now - epoch >= LAG_WINDOW) {
                previous = current
                current = age
                epoch = now
            } else {
                current = minOf(current, age)
            }
            age - minOf(current, previous)
        }
        val allowed = if (behind && now - behindSince < RESUME_AFTER) lagOk else lagMax
        if (inFlight > flightMax || lag > allowed) {
            if (!behind) behindSince = now
            behind = true
            return false
        }
        behind = false
        return true
    }

    companion object {
        const val LAG_MAX = 500_000_000L   // ns
        const val LAG_OK = 250_000_000L    // ns
        const val FLIGHT_MAX = 10          // frames in the decoder
        const val RESUME_AFTER = 2_000_000_000L  // ns
        const val LAG_WINDOW = 20_000_000_000L  // ns
    }
}

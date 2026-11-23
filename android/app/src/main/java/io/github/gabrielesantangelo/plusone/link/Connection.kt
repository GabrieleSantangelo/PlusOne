package io.github.gabrielesantangelo.plusone.link

/**
 * What the tablet says of its PC (docs/CONNECTION.md): connected, being looked for, or not connected.
 * The same words as the PC's window, from the same acks (the core's, which hears each path: one that is
 * silent is suspect after a few seconds).
 */
enum class Connection { CONNECTED, SEARCHING, DISCONNECTED }

object ConnectionJudge {
    /** The tablet is taken as searching for this long after a session was lost, the network changed, or the
     * service began; then it is not connected, and it says so. */
    const val SEARCH_MS = 30_000L

    /**
     * pc: the PC's session as the core last told it, or null; paths: the paths the core keeps for it (their
     * state "active", "standby", "suspect"); searchingUntil: when the search window ends, in the same clock as
     * now (SystemClock.elapsedRealtime: it runs while the tablet sleeps).
     *
     * - A session with a path in use that was heard lately: connected. A core that reports no path states
     *   (older) is believed.
     * - A session waiting for a path, or whose paths are all suspect: the PC is being looked for again.
     * - No session: searching inside the window, else not connected.
     */
    fun judge(pc: LinkStatus.Pc?, paths: Collection<LinkStatus.Path>, searchingUntil: Long, now: Long): Connection {
        if (pc != null) {
            if (pc.path == null) return Connection.SEARCHING
            if (paths.isEmpty() || paths.any { it.state == "active" || it.state == "standby" }) return Connection.CONNECTED
            return Connection.SEARCHING
        }
        return if (now < searchingUntil) Connection.SEARCHING else Connection.DISCONNECTED
    }
}

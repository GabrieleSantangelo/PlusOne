package io.github.gabrielesantangelo.plusone.link

import org.junit.Assert.assertEquals
import org.junit.Test

/** What the tablet says of its PC: connected, searching, not connected (docs/CONNECTION.md). */
class ConnectionTest {
    private fun pc(path: String?) = LinkStatus.Pc("a", "PC", path, "quic")
    private fun path(id: Long, state: String) = LinkStatus.Path(id, "lan", "quic", state, 8.0, 0, null, null)

    @Test
    fun aSessionWithAPathInUseIsConnected() {
        assertEquals(Connection.CONNECTED, ConnectionJudge.judge(pc("lan"), listOf(path(1, "active")), 0, 100))
    }

    @Test
    fun aReserveHeardIsEnough() {
        assertEquals(Connection.CONNECTED,
            ConnectionJudge.judge(pc("lan"), listOf(path(1, "suspect"), path(2, "standby")), 0, 100))
    }

    @Test
    fun aCoreThatTellsNoPathStatesIsBelieved() {
        assertEquals(Connection.CONNECTED, ConnectionJudge.judge(pc("usb"), emptyList(), 0, 100))
    }

    @Test
    fun aSessionWithOnlySuspectPathsIsNotConnectedItIsBeingLookedFor() {
        assertEquals(Connection.SEARCHING, ConnectionJudge.judge(pc("lan"), listOf(path(1, "suspect")), 0, 100))
    }

    @Test
    fun aSessionWaitingForAPathIsSearching() {
        assertEquals(Connection.SEARCHING, ConnectionJudge.judge(pc(null), emptyList(), 0, 100))
    }

    @Test
    fun noSessionSearchesInsideTheWindowThenIsNotConnected() {
        assertEquals(Connection.SEARCHING, ConnectionJudge.judge(null, emptyList(), 1_000, 999))
        assertEquals(Connection.DISCONNECTED, ConnectionJudge.judge(null, emptyList(), 1_000, 1_000))
        assertEquals(Connection.DISCONNECTED, ConnectionJudge.judge(null, emptyList(), 0, 5))
    }
}

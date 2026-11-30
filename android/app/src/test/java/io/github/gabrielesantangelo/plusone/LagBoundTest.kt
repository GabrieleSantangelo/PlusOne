package io.github.gabrielesantangelo.plusone

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** The desktop's delay bounded (DisplaySession), as the camera's (plusone/camlink.py). */
class LagBoundTest {
    private val ms = 1_000_000L

    @Test
    fun framesAsFreshAsTheFreshestPass() {
        val bound = LagBound()
        // Whatever the clocks' offset: the age is its own least plus the lag.
        assertTrue(bound.admit(7_000 * ms, 0, 0))
        assertTrue(bound.admit(7_030 * ms, 33 * ms, 1))
        assertTrue(bound.admit(7_450 * ms, 66 * ms, 2))
        assertFalse(bound.behind)
    }

    @Test
    fun aFrameMoreThanHalfASecondLateIsDroppedAndOnlyAFreshOneResumes() {
        val bound = LagBound()
        assertTrue(bound.admit(7_000 * ms, 0, 0))
        assertFalse(bound.admit(7_600 * ms, 100 * ms, 0))  // a stall: 600 ms late
        assertTrue(bound.behind)
        assertFalse(bound.admit(7_300 * ms, 200 * ms, 0))  // better, not yet fresh: still dropped
        assertTrue(bound.admit(7_100 * ms, 300 * ms, 0))   // a fresh one: back
        assertFalse(bound.behind)
        assertTrue(bound.admit(7_400 * ms, 400 * ms, 0))   // 400 ms is allowed again (under LAG_MAX)
    }

    @Test
    fun aPathTooSlowForAKeyFrameUnderLagOkResumesAfterAWhileUnderLagMax() {
        val bound = LagBound()
        assertTrue(bound.admit(7_000 * ms, 0, 0))
        assertFalse(bound.admit(7_600 * ms, 100 * ms, 0))
        assertFalse(bound.admit(7_400 * ms, 1_000 * ms, 0))  // 400 ms: not under LAG_OK yet
        assertTrue(bound.admit(7_400 * ms, 2_200 * ms, 0))   // two seconds on: under LAG_MAX is enough
        assertFalse(bound.behind)
    }

    @Test
    fun tooManyFramesInTheDecoderDropsToo() {
        val bound = LagBound()
        assertTrue(bound.admit(0, 0, LagBound.FLIGHT_MAX))
        assertFalse(bound.admit(0, 10 * ms, LagBound.FLIGHT_MAX + 1))
        assertTrue(bound.behind)
        assertTrue(bound.admit(0, 20 * ms, 2))
    }

    @Test
    fun withTheClocksNotMeasuredOnlyTheDecoderCounts() {
        val bound = LagBound()
        assertTrue(bound.admit(null, 0, 3))
        assertFalse(bound.admit(null, 10 * ms, 11))
    }

    @Test
    fun theLeastAgeIsOfTheLastTwentySecondsAndTheWindowBefore() {
        val bound = LagBound()
        assertTrue(bound.admit(7_000 * ms, 0, 0))
        // A slower path from here on (its shortest time grew by 700 ms): late
        // against the window's least, until that window is gone.
        assertFalse(bound.admit(7_700 * ms, 5_000 * ms, 0))
        assertFalse(bound.admit(7_700 * ms, 19_000 * ms, 0))
        assertFalse(bound.admit(7_700 * ms, 25_000 * ms, 0))  // the window rolled: the one before still holds the old least
        assertTrue(bound.admit(7_700 * ms, 46_000 * ms, 0))  // a second roll: the new normal
        assertEquals(false, bound.behind)
    }
}

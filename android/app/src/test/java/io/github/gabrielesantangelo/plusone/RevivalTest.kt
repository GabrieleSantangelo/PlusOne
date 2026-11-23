package io.github.gabrielesantangelo.plusone

import org.junit.Assert.assertEquals
import org.junit.Test

class RevivalTest {
    @Test fun aServiceThatIsGoneIsStartedAgain() {
        assertEquals(Revival.Do.START, Revival.decide(alwaysReady = true, running = false))
    }

    @Test fun aServiceThatRunsIsToldToLookAtItsNetworksAgain() {
        // Frozen for days by Android, the callbacks it wanted may never have come.
        assertEquals(Revival.Do.REARM, Revival.decide(alwaysReady = true, running = true))
    }

    @Test fun notAlwaysReadyMeansNothingIsStartedByAlarm() {
        assertEquals(Revival.Do.NOTHING, Revival.decide(alwaysReady = false, running = false))
        assertEquals(Revival.Do.NOTHING, Revival.decide(alwaysReady = false, running = true))
    }
}

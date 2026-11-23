package io.github.gabrielesantangelo.plusone

import org.junit.Assert.assertEquals
import org.junit.Test

/** What the PC's answer to "show your screen here" means. */
class MirrorAskTest {
    @Test
    fun anAckIsShown() = assertEquals(MirrorAsk.Result.SHOWN, MirrorAsk.parse("""{"type":"mirror-ack"}"""))

    @Test
    fun refusedSaysWhy() {
        assertEquals(MirrorAsk.Result.NOT_ALLOWED, MirrorAsk.parse("""{"type":"refused","reason":"off"}"""))
        assertEquals(MirrorAsk.Result.BUSY, MirrorAsk.parse("""{"type":"refused","reason":"busy"}"""))
        assertEquals(MirrorAsk.Result.OTHER, MirrorAsk.parse("""{"type":"refused","reason":"other"}"""))
        assertEquals(MirrorAsk.Result.UNAVAILABLE, MirrorAsk.parse("""{"type":"refused","reason":"unavailable"}"""))
    }

    @Test
    fun anythingElseIsNoAnswer() {
        assertEquals(MirrorAsk.Result.NO_ANSWER, MirrorAsk.parse(null))
        assertEquals(MirrorAsk.Result.NO_ANSWER, MirrorAsk.parse("not json"))
        assertEquals(MirrorAsk.Result.NO_ANSWER, MirrorAsk.parse("""{"type":"other"}"""))
        assertEquals(MirrorAsk.Result.NO_ANSWER, MirrorAsk.parse("""{"type":"refused","reason":"strange"}"""))
    }
}

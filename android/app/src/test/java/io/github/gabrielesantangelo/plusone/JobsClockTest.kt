package io.github.gabrielesantangelo.plusone

import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import java.io.File

/** A PDF whose PC went away is kept for a while, by the clock that runs through sleep and does not jump. */
class JobsClockTest {
    private val saved = Jobs.clock
    private var now = 5_000_000L
    private val ids = mutableListOf<String>()

    @After fun restore() {
        Jobs.clock = saved
        for (id in ids) { Jobs.finish(id, null); Jobs.acknowledge(id, "fp") }
    }

    private fun job(id: String, link: Any): Jobs.Job {
        ids += id
        val job = Jobs.Job(id, File.createTempFile("job", ".pdf").apply { deleteOnExit() }, "t", "pc", null, peer = "fp")
        Jobs.start(job, link) { true }
        return job
    }

    @Test fun aJobWaitsForItsPcUntilThePcHasBeenAwayLongEnough() {
        Jobs.clock = { now }
        val link = Any()
        job("clock-1", link)
        Jobs.detach(link)
        now += Jobs.EXPIRE
        assertEquals(emptyList<String>(), Jobs.expire().map { it.id })
        now += 1
        assertEquals(listOf("clock-1"), Jobs.expire().map { it.id })
        assertNull(Jobs.get("clock-1"))
    }

    @Test fun aClockSetBackBySomeNetworkDoesNotKeepAJobForEver() {
        // The elapsed clock only goes forward: what a time server sets on waking somewhere else is not on it.
        Jobs.clock = { now }
        val link = Any()
        job("clock-2", link)
        Jobs.detach(link)
        now += 3L * 24 * 3600 * 1000  // days asleep
        assertEquals(listOf("clock-2"), Jobs.expire().map { it.id })
    }

    @Test fun aJobWhosePcCameBackIsKept() {
        Jobs.clock = { now }
        val link = Any()
        job("clock-3", link)
        Jobs.detach(link)
        now += 1_000
        Jobs.resume("clock-3", "fp", Any()) { true }
        now += Jobs.EXPIRE * 2
        assertEquals(emptyList<String>(), Jobs.expire().map { it.id })
        assertNotNull(Jobs.get("clock-3"))
    }
}

package io.github.gabrielesantangelo.plusone.link

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** A scheduler of the test's own: tasks wait for their time, as Handler.postDelayed's do. */
private class FakeClock {
    var now = 0L
    private val tasks = mutableListOf<Pair<Long, Runnable>>()
    fun post(task: Runnable, delay: Long) { tasks += now + delay to task }
    fun cancel(task: Runnable) { tasks.removeAll { it.second === task } }
    fun advance(ms: Long) {
        val until = now + ms
        while (true) {
            val next = tasks.filter { it.first <= until }.minByOrNull { it.first } ?: break
            tasks.remove(next)
            now = next.first
            next.second.run()
        }
        now = until
    }
}

class RearmTest {
    @Test fun aBurstOfNetworkCallbacksIsOneRunTwoSecondsAfterTheLast() {
        val clock = FakeClock()
        var runs = 0
        val debounce = Debounce(2_000, clock::post, clock::cancel) { runs++ }
        debounce.poke()           // the Wi-Fi comes up: a callback,
        clock.advance(500)
        debounce.poke()           // its addresses,
        clock.advance(1_500)
        debounce.poke()           // and its IPv4 address after the IPv6 one
        clock.advance(1_999)
        assertEquals(0, runs)
        clock.advance(1)
        assertEquals(1, runs)
        clock.advance(10_000)
        assertEquals(1, runs)
        debounce.poke()           // the next change is another run
        clock.advance(2_000)
        assertEquals(2, runs)
    }

    @Test fun aStoppedDebounceRunsNothing() {
        val clock = FakeClock()
        var runs = 0
        val debounce = Debounce(2_000, clock::post, clock::cancel) { runs++ }
        debounce.poke()
        debounce.stop()  // the service ended
        clock.advance(5_000)
        assertEquals(0, runs)
    }

    @Test fun eachStepRunsInOrderWhateverAnotherDoes() {
        val done = mutableListOf<String>()
        Rearm(listOf(
            "listen" to { done += "listen" },
            "addresses" to { throw java.io.IOException("the core is closed") },
            "mdns" to { done += "mdns" },
            "ble" to { done += "ble" },
        )).run()
        assertEquals(listOf("listen", "mdns", "ble"), done)
    }

    @Test fun anErrorInAStepDoesNotEndTheOthersEither() {
        val done = mutableListOf<String>()
        Rearm(listOf("a" to { throw UnsatisfiedLinkError("no core") }, "b" to { done += "b" })).run()
        assertEquals(listOf("b"), done)
    }

    @Test fun ticksOnTimeAreNotASleep() {
        var now = 1_000_000L
        val thaw = ThawDetector(15_000, { now })
        repeat(10) {
            now += 15_000
            assertFalse(thaw.tick())
        }
        now += 29_000  // late, as a busy device is: not a sleep
        assertFalse(thaw.tick())
    }

    @Test fun aTickDaysLateIsASleepOnceAndOnlyOnce() {
        var now = 1_000_000L
        val thaw = ThawDetector(15_000, { now })
        now += 15_000
        assertFalse(thaw.tick())
        now += 3L * 24 * 3600 * 1000  // the tablet suspended for three days (uptime stood still, the clock did not)
        assertTrue(thaw.tick())
        now += 15_000
        assertFalse(thaw.tick())
    }
}

class NetworkAddressesTest {
    @Test fun eachNetworkIsPartOfTheListAndLeavesWithIt() {
        val addresses = NetworkAddresses<Int>()
        assertEquals(listOf("192.168.1.5"), addresses.put(1, listOf("192.168.1.5")))
        assertEquals(listOf("192.168.1.5", "10.0.0.7"), addresses.put(2, listOf("10.0.0.7")))
        assertEquals(listOf("10.0.0.7"), addresses.remove(1))
        assertEquals(emptyList<String>(), addresses.remove(2))
    }

    @Test fun theNetworksReadFromAndroidReplaceWhatWasThoughtOfThem() {
        val addresses = NetworkAddresses<Int>()
        addresses.put(1, listOf("192.168.1.5"))  // the old Wi-Fi: its onLost came while the app was frozen, and never arrived
        // Woken on another one: only what Android says exists now is told.
        assertEquals(listOf("172.16.4.9"), addresses.replace(mapOf(7 to listOf("172.16.4.9"))))
        assertEquals(emptyList<String>(), addresses.replace(emptyMap()))  // no network at all: nothing to dial
    }

    @Test fun ipv4StaysFirstWhateverTheNetworksOrder() {
        val addresses = NetworkAddresses<String>()
        addresses.put("wifi", listOf("2001:db8::1"))
        assertEquals(listOf("10.1.1.1", "2001:db8::1"), addresses.put("eth", listOf("10.1.1.1")))
    }
}

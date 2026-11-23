package io.github.gabrielesantangelo.plusone.link

import android.util.Log

/**
 * What has to be done again when the tablet's world changed under a service
 * that kept running: a network left and another came (the tablet carried
 * somewhere else, new addresses), Bluetooth went off and on, the app was
 * frozen or asleep for hours and everything it announced is stale. Android
 * delivers each of these as an event, which a frozen process may have
 * missed, so the actions read the world as it is now instead of trusting
 * what they were told last. The tablet is the listener: if it does not
 * announce itself on the new network, nobody dials it.
 */
class Rearm(private val steps: List<Pair<String, () -> Unit>>) {
    /** Each step in turn, none stopped by another's failure. */
    fun run() {
        for ((name, step) in steps) {
            try { step() } catch (e: Throwable) { Log.w(LinkCore.TAG, "link: re-arming $name: $e") }
        }
    }
}

/** A burst of pokes (a network coming up gives several callbacks) is one run, [delayMs] after the last. The
 * scheduler is Handler.postDelayed and removeCallbacks on the device, a fake clock in the tests. */
class Debounce(private val delayMs: Long, private val post: (Runnable, Long) -> Unit,
               private val cancel: (Runnable) -> Unit, private val run: () -> Unit) {
    private val task = Runnable { run() }

    fun poke() {
        cancel(task)
        post(task, delayMs)
    }

    fun stop() = cancel(task)
}

/** Tells that the process was not running for a while, from a tick that should come every [everyMs]
 * of its own running time (Handler.postDelayed counts uptime, which stops in deep sleep) and a clock that
 * does not stop (SystemClock.elapsedRealtime): ticks much further apart than that mean the tablet slept, or
 * Android froze the app (One UI's FreecessHandler), and the callbacks that came meanwhile may be lost. */
class ThawDetector(private val everyMs: Long, private val now: () -> Long, private val slackMs: Long = everyMs) {
    private var last = now()

    /** Whether more time than a tick's own passed since the last one. */
    @Synchronized
    fun tick(): Boolean {
        val at = now()
        val gap = at - last
        last = at
        return gap > everyMs + slackMs
    }
}

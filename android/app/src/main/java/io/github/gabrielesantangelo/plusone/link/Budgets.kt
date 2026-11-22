package io.github.gabrielesantangelo.plusone.link

import org.json.JSONObject
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList

/** The sending rate the core's congestion controller allows toward each PC
 * ({"event":"budget","device","kbps"}): LinkCore.onEvent is one callback,
 * owned by the service, which passes each event here for whoever sends at
 * that rate (the camera's encoder) to follow. */
object Budgets {
    private val listeners = CopyOnWriteArrayList<(String, Long) -> Unit>()
    private val last = ConcurrentHashMap<String, Long>()

    /** listener(device, kbps) on the core's events thread: it must not wait. */
    fun listen(listener: (String, Long) -> Unit) = listeners.add(listener)
    fun unlisten(listener: (String, Long) -> Unit) = listeners.remove(listener)

    /** What the core told last for device (kbit/s), if it still has a session. */
    fun last(device: String): Long? = last[device]

    /** From the core's events thread. */
    fun event(event: JSONObject) {
        val device = event.optString("device")
        when (event.optString("event")) {
            "budget" -> {
                if (device.isEmpty() || !event.has("kbps")) return
                val kbps = event.optLong("kbps")
                last[device] = kbps
                for (listener in listeners) listener(device, kbps)
            }
            "gone", "detached" -> last.remove(device)  // its rate was that session's
        }
    }
}

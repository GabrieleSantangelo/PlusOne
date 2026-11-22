package io.github.gabrielesantangelo.plusone.link

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** The core's budget events, to whoever listens: the camera's encoder, beside the service's own. */
class BudgetsTest {
    private fun budget(device: String, kbps: Long) = JSONObject().put("event", "budget").put("device", device).put("kbps", kbps)

    @Test
    fun everyListenerGetsEachBudgetAndTheLastIsKept() {
        val a = mutableListOf<Pair<String, Long>>()
        val b = mutableListOf<Pair<String, Long>>()
        val one: (String, Long) -> Unit = { d, k -> a += d to k }
        val two: (String, Long) -> Unit = { d, k -> b += d to k }
        Budgets.listen(one)
        Budgets.listen(two)
        Budgets.event(budget("pc-a", 8_000))
        Budgets.unlisten(one)
        Budgets.event(budget("pc-a", 6_000))
        Budgets.unlisten(two)
        assertEquals(listOf("pc-a" to 8_000L), a)
        assertEquals(listOf("pc-a" to 8_000L, "pc-a" to 6_000L), b)
        assertEquals(6_000L, Budgets.last("pc-a"))
    }

    @Test
    fun otherEventsAreNotBudgetsAndAGoneSessionHasNone() {
        val seen = mutableListOf<Long>()
        val listener: (String, Long) -> Unit = { _, k -> seen += k }
        Budgets.listen(listener)
        Budgets.event(JSONObject().put("event", "up").put("device", "pc-b").put("kbps", 1))
        Budgets.event(JSONObject().put("event", "budget").put("device", "pc-b"))  // no rate
        Budgets.event(budget("pc-b", 500))
        assertEquals(500L, Budgets.last("pc-b"))
        Budgets.event(JSONObject().put("event", "gone").put("device", "pc-b"))
        Budgets.unlisten(listener)
        assertEquals(listOf(500L), seen)
        assertNull(Budgets.last("pc-b"))
    }
}

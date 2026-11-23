package io.github.gabrielesantangelo.plusone

import io.github.gabrielesantangelo.plusone.link.LinkCore
import org.json.JSONObject

/**
 * The tablet asks the PC to show its screen here (docs/MIRROR.md): a channel of the feature "mirror" toward the PC,
 * {"type":"mirror"}, and the PC answers {"type":"mirror-ack"} (and then asks for the desktop, as for a second
 * screen, with "mirror": true: DisplayHandler) or {"type":"refused","reason":...}. A PC that does not serve the
 * feature (the user did not allow it, or an older Plus One) fails the open.
 */
object MirrorAsk {
    enum class Result { SHOWN, NOT_ALLOWED, BUSY, OTHER, UNAVAILABLE, NO_ANSWER, NOT_CONNECTED }

    const val FEATURE = "mirror"
    const val WAIT_MS = 8_000

    /** What the PC answered, as a result. */
    fun parse(answer: String?): Result {
        val reply = try { JSONObject(answer ?: return Result.NO_ANSWER) } catch (e: Exception) { return Result.NO_ANSWER }
        return when (reply.optString("type")) {
            "mirror-ack" -> Result.SHOWN
            "refused" -> when (reply.optString("reason")) {
                "off" -> Result.NOT_ALLOWED
                "busy" -> Result.BUSY
                "other" -> Result.OTHER
                "unavailable" -> Result.UNAVAILABLE
                else -> Result.NO_ANSWER
            }
            else -> Result.NO_ANSWER
        }
    }

    /** Asks pc (its id); blocks up to WAIT_MS: not on the main thread. */
    fun ask(core: LinkCore, pc: String): Result {
        val channel = try {
            core.open(pc, FEATURE, "ask", LinkCore.CONTROL)
        } catch (e: java.io.IOException) {
            return Result.NOT_ALLOWED  // not served: the user did not allow it there, or an older Plus One
        } catch (e: Exception) {
            return Result.NO_ANSWER
        }
        return try {
            channel.send(JSONObject().put("type", FEATURE).toString().toByteArray())
            val buffer = ByteArray(1024)
            val n = channel.receive(buffer, WAIT_MS)
            parse(if (n > 0) String(buffer, 0, n) else null)
        } catch (e: Exception) {
            Result.NO_ANSWER
        } finally {
            channel.close()
        }
    }
}

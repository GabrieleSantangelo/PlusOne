package io.github.gabrielesantangelo.plusone

import android.Manifest
import android.content.pm.PackageManager
import android.util.Log
import io.github.gabrielesantangelo.plusone.link.Handler
import io.github.gabrielesantangelo.plusone.link.Link
import io.github.gabrielesantangelo.plusone.link.LinkChannel
import org.json.JSONObject
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException

/** A program on the PC uses the camera or the microphone: sent over WebRTC
 * (RtcCapture) to the PC that offered on the link, until it hangs up; either, if the
 * PC asks for "transport":"link", over the link's core (CameraLinkCapture,
 * docs/CAMERA-LINK.md; MicLinkCapture, docs/MIC-LINK.md). Only if the user lets the PC
 * have it, here. */
class CaptureHandler(private val service: CompanionService) : Handler {
    override val types = setOf("camera", "microphone")

    private val asked = ConcurrentHashMap<String, Long>()  // kind -> when the user was

    /** The camera and the microphone at 2: over the link's core, besides WebRTC (the PC's choice, per
     * request), if this tablet has the encoders for it (an Opus one, an AVC or HEVC one: LinkEncoders);
     * else at 1, and the PC uses WebRTC. Looked up once. */
    private val encoders by lazy { LinkEncoders.installed() }

    override fun linkVersion(type: String) = LinkEncoders.version(type, encoders)

    override fun handle(link: Link, request: JSONObject, size: Long): Boolean {
        val kind = request.optString("type")
        val camera = kind == "camera"
        // Not let, or Android not asked yet: the user is asked here and now
        // (a notification, once a minute at most: the PC asks again every 10 s).
        fun ask(reason: String): Boolean {
            val now = android.os.SystemClock.elapsedRealtime()
            val before = asked[kind]
            if (before == null || now - before > ASK_AGAIN) {
                asked[kind] = now
                Notifications.askDevice(service, kind, link.pc, link.fingerprint)
            }
            link.refuse(reason)
            return false
        }
        if (!(if (camera) Options.camera(service) else Options.microphone(service))) return ask("off")
        if (!PcOptions.device(service, link.fingerprint, kind)) return ask("off")  // not this PC (yet)
        // Stopped here (Interrompi): not again for this use; the PC's next one, yes.
        val use = request.optString("use")
        if (isStopped(kind, link.fingerprint, use)) {
            link.refuse("stopped")
            return false
        }
        val permission = if (camera) Manifest.permission.CAMERA else Manifest.permission.RECORD_AUDIO
        if (service.checkSelfPermission(permission) != PackageManager.PERMISSION_GRANTED) return ask("permission")
        Notifications.cancelDevice(service, kind)  // allowed now
        if (request.optString("transport") == "link") {
            return if (camera) overLink(link, request, kind, use) else micOverLink(link, request, kind, use)
        }
        val offer = request.optString("sdp")
        if (offer.isEmpty()) {
            link.refuse("unavailable")  // a PC of before WebRTC
            return false
        }
        // The PC says whether libwebrtc takes the noise out: not when it does
        // itself (a neural network there), nor when its user wants none. A
        // camera or microphone that fails ends the session (the PC tries
        // again), not an empty stream.
        val capture = RtcCapture(service, request, request.optBoolean("noise_reduction", true)) { link.close() }
        service.began(capture, CompanionService.Session(kind, link, use))
        try {
            if (!service.allowedTypes(kind) && !service.foreground(kind)) {
                link.refuse("background")
                return false
            }
            val answer = try {
                capture.answer(offer)
            } catch (e: Exception) {
                Log.w(CompanionService.TAG, "$kind not available: $e")
                link.refuse("unavailable")
                return false
            }
            link.send(JSONObject().put("type", "answer").put("sdp", answer))
            service.showSessions()
            Notifications.inUse(service, kind, link.pc)  // seen, with Stop
            service.lowLatency()
            // The PC holds it as long as its program uses the device, and pings.
            link.hold()
        } finally {
            capture.stop()
            service.ended(capture)
            Notifications.cancelInUse(service, kind)
        }
        return false
    }

    /** The camera over the link's core: the checks above passed. The tablet opens
     * the media channel (a Video one, toward the PC), runs the camera into the
     * encoder, then answers on the control channel; the PC may ask for key frames. */
    private fun overLink(link: Link, request: JSONObject, kind: String, use: String): Boolean {
        val capture = CameraLinkCapture(service, request) { link.close() }
        service.began(capture, CompanionService.Session(kind, link, use))
        try {
            if (!service.allowedTypes(kind) && !service.foreground(kind)) {
                link.refuse("background")
                return false
            }
            val started = try {
                capture.start(openMedia(link, use, "camera-media", "video")
                    ?: throw java.io.IOException("the media channel did not open"))
            } catch (e: Exception) {
                Log.w(CompanionService.TAG, "$kind not available: $e")
                link.refuse("unavailable")
                return false
            }
            link.onMessage = { if (it.optString("type") == "keyframe") capture.keyframe() }
            link.send(JSONObject().put("type", "camera-link").put("codec", started.codec).put("width", started.width)
                .put("height", started.height).put("fps", started.fps).put("rotation", started.rotation))
            capture.begin()
            service.showSessions()
            Notifications.inUse(service, kind, link.pc)  // seen, with Stop
            service.lowLatency()
            // The PC holds it as long as its program uses the device, and pings.
            link.hold()
        } finally {
            capture.stop()
            service.ended(capture)
            Notifications.cancelInUse(service, kind)
        }
        return false
    }

    /** The microphone over the link's core (docs/MIC-LINK.md): as the camera's, with a
     * realtime channel and Opus from AudioRecord. */
    private fun micOverLink(link: Link, request: JSONObject, kind: String, use: String): Boolean {
        val capture = MicLinkCapture(service, request) { link.close() }
        service.began(capture, CompanionService.Session(kind, link, use))
        try {
            if (!service.allowedTypes(kind) && !service.foreground(kind)) {
                link.refuse("background")
                return false
            }
            val started = try {
                capture.start(openMedia(link, use, "mic-media", "realtime")
                    ?: throw java.io.IOException("the media channel did not open"))
            } catch (e: Exception) {  // no microphone, no channel, the encoder refused: "unavailable" (the PC's next sessions use WebRTC)
                Log.w(CompanionService.TAG, "$kind not available: $e")
                link.refuse("unavailable")
                return false
            }
            link.send(JSONObject().put("type", "microphone-link").put("codec", started.codec).put("rate", started.rate)
                .put("channels", started.channels).put("frame_ms", started.frameMs))
            capture.begin()
            service.showSessions()
            Notifications.inUse(service, kind, link.pc)  // seen, with Stop
            service.lowLatency()
            // The PC holds it as long as its program uses the device, and pings.
            link.hold()
        } finally {
            capture.stop()
            service.ended(capture)
            Notifications.cancelInUse(service, kind)
        }
        return false
    }

    /** The media channel toward the PC (feature, class), within CameraLinkCapture.OPEN_WAIT; null if it does not come. */
    private fun openMedia(link: Link, use: String, feature: String, kind: String): LinkChannel? {
        val core = service.link ?: return null
        val opened = CompletableFuture<LinkChannel>()
        Thread({
            try {
                val channel = core.open(link.fingerprint, feature, use, kind)
                if (!opened.complete(channel)) channel.close()  // too late: nobody waits for it
            } catch (e: Exception) {
                opened.completeExceptionally(e)
            }
        }, "plusone-$feature-open").start()
        return try {
            opened.get(CameraLinkCapture.OPEN_WAIT, TimeUnit.SECONDS)
        } catch (e: TimeoutException) {
            opened.cancel(true)
            null
        } catch (e: ExecutionException) {
            Log.w(CompanionService.TAG, "$feature: media channel: ${e.cause}")
            null
        }
    }

    companion object {
        const val ASK_AGAIN = 60_000L  // ms between notifications asking for the camera or microphone
        const val STOP_HOLD = 60_000L  // ms a stop holds for a PC that does not say its use

        /** What the user stopped (the notification's Interrompi, the switch):
         * that PC's use of the device, refused until a new one comes (a use:
         * one program taking it on the PC, its requests again and again
         * until it lets go). Before, the PC asked again in seconds and had it. */
        private val stopped = ConcurrentHashMap<String, Triple<String, String, Long>>()  // kind -> (PC, use, when)

        fun stop(kind: String, pc: String, use: String) {
            stopped[kind] = Triple(pc, use, android.os.SystemClock.elapsedRealtime())
        }

        fun isStopped(kind: String, pc: String, use: String): Boolean {
            val (who, which, at) = stopped[kind] ?: return false
            return who == pc && if (use.isEmpty()) android.os.SystemClock.elapsedRealtime() - at < STOP_HOLD else which == use
        }
    }
}

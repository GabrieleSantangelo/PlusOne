package io.github.gabrielesantangelo.plusone

import android.content.Context
import android.hardware.display.DisplayManager
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.util.Range
import android.view.Display
import android.view.Surface
import io.github.gabrielesantangelo.plusone.link.Budgets
import io.github.gabrielesantangelo.plusone.link.LinkChannel
import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicBoolean

/**
 * The tablet's camera for the PC over the link's core (docs/CAMERA-LINK.md):
 * Camera2 into a hardware H.264 or HEVC encoder through its input surface, each frame
 * cut into pieces (CameraPieces) onto the media channel, a Video channel, which
 * the core's one congestion controller paces. The encoder follows the budget it
 * tells (Budgets); a frame the channel has no room for is dropped, not waited
 * for (SendPolicy), and key frames come only at the start and when asked for.
 * The camera runs from start() until stop(); a camera, an encoder or a channel
 * that fails ends the session (onFailure), as the WebRTC capture's does.
 */
class CameraLinkCapture(private val context: Context, private val request: JSONObject,
                        private val onFailure: () -> Unit) {
    /** What the encoder runs at: the size the camera had nearest to the request's;
     * codec: "hevc" or "h264", the one really used; rotation: degrees clockwise
     * the PC turns the decoded picture to make it upright. */
    class Started(val width: Int, val height: Int, val fps: Int, val rotation: Int, val codec: String)

    private val requested = request.optInt("bitrate", 2_500_000).coerceIn(100_000, 50_000_000)
    private var thread: HandlerThread? = null
    private var camera: CameraDevice? = null
    private var session: CameraCaptureSession? = null
    private var codec: MediaCodec? = null
    private var surface: Surface? = null
    private var channel: LinkChannel? = null
    private var drain: Thread? = null
    private var reader: Thread? = null
    private var bitrate: BitratePolicy? = null
    private var codecName = MediaFormat.MIMETYPE_VIDEO_AVC
    private var hevc = false  // the encoder's codec: its key frames' parameter sets differ
    private var realtime = true  // the camera's timestamps are SystemClock.elapsedRealtimeNanos()'s
    private val policy = SendPolicy()
    private val sync = AtomicBoolean()  // a key frame wanted, asked from any thread, made by the drain's
    @Volatile private var pending = 0  // the bitrate to set, by the drain's thread too
    @Volatile private var stopped = false
    @Volatile private var live = false  // frames go from begin() on: not before the PC has its answer
    private val budget: (String, Long) -> Unit = { device, kbps ->
        if (device == channel?.device) bitrate?.budget(kbps, SystemClock.elapsedRealtime())?.let { pending = it }
    }

    /** The camera and the encoder run, the frames wait for begin(); channel
     * is this capture's from here (closed by stop()). Throws if it cannot. */
    fun start(channel: LinkChannel): Started {
        this.channel = channel
        val manager = context.getSystemService(CameraManager::class.java)
        val front = request.optString("facing") != "back"
        val id = manager.cameraIdList.firstOrNull {
            (manager.getCameraCharacteristics(it).get(CameraCharacteristics.LENS_FACING) ==
                CameraCharacteristics.LENS_FACING_FRONT) == front
        } ?: manager.cameraIdList.firstOrNull() ?: throw IOException("no camera")
        val characteristics = manager.getCameraCharacteristics(id)
        val sizes = characteristics.get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?.getOutputSizes(MediaCodec::class.java).orEmpty().map { CameraPicks.Dim(it.width, it.height) }
        val size = CameraPicks.size(sizes, request.optInt("width", 1280).coerceIn(320, 1920),
            request.optInt("height", 720).coerceIn(240, 1080)) ?: throw IOException("no size for the encoder")
        val fps = request.optInt("fps", 30).coerceIn(10, 30)
        val range = CameraPicks.fps(characteristics.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            .orEmpty().map { it.lower..it.upper }, fps)
        val sensor = characteristics.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
        val display = when (context.getSystemService(DisplayManager::class.java)
            .getDisplay(Display.DEFAULT_DISPLAY)?.rotation) {
            Surface.ROTATION_90 -> 90
            Surface.ROTATION_180 -> 180
            Surface.ROTATION_270 -> 270
            else -> 0
        }
        val rotation = CameraPicks.rotation(sensor, characteristics.get(CameraCharacteristics.LENS_FACING) ==
            CameraCharacteristics.LENS_FACING_FRONT, display)
        realtime = characteristics.get(CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE) ==
            CameraCharacteristics.SENSOR_INFO_TIMESTAMP_SOURCE_REALTIME
        val offered = CameraCodecs.offered(request.optJSONArray("codecs"))
        val chosen = CameraCodecs.choose(offered, CameraCodecs.hevcEncoderName() != null)
        // The PC's bitrate is for H.264; HEVC makes as good a picture with less of it (CameraCodecs.target).
        fun ratesFor(codec: String): BitratePolicy {
            val most = CameraCodecs.target(codec, requested)
            return BitratePolicy(most, BitratePolicy.start(most, Budgets.last(channel.device))).also { bitrate = it }
        }
        var rates = ratesFor(chosen)
        // An HEVC encoder that will not configure: H.264, if the PC offered it; else it throws (unavailable).
        val encoder = try {
            encoder(chosen, size, fps, rates.current)
        } catch (e: Exception) {
            if (chosen != CameraCodecs.HEVC || CameraCodecs.H264 !in offered) throw e
            Log.w(CompanionService.TAG, "camera: no HEVC encoder: $e")
            rates = ratesFor(CameraCodecs.H264)
            encoder(CameraCodecs.H264, size, fps, rates.current)
        }
        hevc = codecName == MediaFormat.MIMETYPE_VIDEO_HEVC
        val input = encoder.createInputSurface().also { surface = it }
        encoder.start()
        val handler = Handler(HandlerThread("plusone-camera").also { thread = it; it.start() }.looper)
        openCamera(manager, id, handler)
        val device = camera ?: throw IOException("no camera")
        val configured = CompletableFuture<CameraCaptureSession>()
        device.createCaptureSession(SessionConfiguration(SessionConfiguration.SESSION_REGULAR,
            listOf(OutputConfiguration(input)), { handler.post(it) }, object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(session: CameraCaptureSession) {
                    if (!configured.complete(session)) session.close()
                }
                override fun onConfigureFailed(session: CameraCaptureSession) {
                    configured.completeExceptionally(IOException("the camera did not take the encoder"))
                }
            }))
        session = await(configured)
        val capture = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD).apply {
            addTarget(input)
            if (range != null) set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, Range(range.first, range.last))
        }
        session!!.setRepeatingRequest(capture.build(), null, handler)

        drain = Thread({ drain(encoder) }, "plusone-camera-out").also { it.start() }
        // The PC closing the channel ends the session; writes find it out only with a frame to send.
        reader = Thread({ watch(channel) }, "plusone-camera-in").also { it.start() }
        Budgets.listen(budget)
        return Started(size.width, size.height, fps, rotation, if (hevc) CameraCodecs.HEVC else CameraCodecs.H264)
    }

    /** The frames go to the PC from now: its answer is sent, a key frame is made. */
    fun begin() {
        live = true
        sync.set(true)
    }

    /** The PC lost sync or its picture stalled: a key frame, at most one each KEYFRAME_MIN_MS. */
    fun keyframe() {
        if (policy.asked(SystemClock.elapsedRealtime())) sync.set(true)
    }

    /** Everything let go (idempotent): the camera, the encoder, the surface, the threads, the channel. */
    fun stop() {
        stopped = true
        Budgets.unlisten(budget)
        channel?.shutdown()  // wakes the reader, and a write waiting for room
        val here = Thread.currentThread()
        for (worker in listOf(drain, reader)) if (worker !== here) runCatching { worker?.join(2_000) }
        runCatching { session?.close() }
        runCatching { camera?.close() }
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        runCatching { surface?.release() }
        runCatching { thread?.quitSafely() }
        runCatching { channel?.close() }
        session = null; camera = null; codec = null; surface = null; thread = null
    }

    private fun fail(why: String) {
        if (stopped) return
        Log.w(CompanionService.TAG, "camera: $why")
        onFailure()
    }

    private fun <T> await(future: CompletableFuture<T>): T = try {
        future.get(OPEN_WAIT, TimeUnit.SECONDS)
    } catch (e: TimeoutException) {
        future.cancel(true)  // a late one is let go of, not left open
        throw IOException("the camera did not answer in $OPEN_WAIT s")
    } catch (e: java.util.concurrent.ExecutionException) {
        throw IOException(e.cause?.message ?: "camera")
    }

    @android.annotation.SuppressLint("MissingPermission")  // CaptureHandler checked it
    private fun openCamera(manager: CameraManager, id: String, handler: Handler) {
        val opened = CompletableFuture<CameraDevice>()
        manager.openCamera(id, object : CameraDevice.StateCallback() {
            override fun onOpened(device: CameraDevice) {
                if (stopped || !opened.complete(device)) device.close()
            }
            // Taken by another app, or gone: the session ends, the PC asks again.
            override fun onDisconnected(device: CameraDevice) {
                device.close()
                if (!opened.completeExceptionally(IOException("camera disconnected"))) fail("disconnected")
            }
            override fun onError(device: CameraDevice, error: Int) {
                device.close()
                if (!opened.completeExceptionally(IOException("camera error $error"))) fail("error $error")
            }
        }, handler)
        camera = await(opened)
    }

    /** The hardware encoder, low latency and CBR, no B-frames, a key frame only
     * when asked for (an interval of an hour); a device that refuses an option
     * gets the encoder without the ones that are not essential. Throws if neither configures. */
    private fun encoder(codecChoice: String, size: CameraPicks.Dim, fps: Int, bps: Int): MediaCodec {
        val mime = if (codecChoice == CameraCodecs.HEVC) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        fun format(extras: Boolean) = MediaFormat.createVideoFormat(mime, size.width, size.height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            setInteger(MediaFormat.KEY_BIT_RATE, bps)
            setInteger(MediaFormat.KEY_FRAME_RATE, fps)
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 3600)
            if (extras) {
                setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                setInteger(MediaFormat.KEY_PRIORITY, 0)
            }
        }
        for (extras in listOf(true, false)) {
            // HEVC by the hardware one's name: the first of its type might not be it.
            val encoder = CameraCodecs.hevcEncoderName().takeIf { mime == MediaFormat.MIMETYPE_VIDEO_HEVC }
                ?.let { MediaCodec.createByCodecName(it) } ?: MediaCodec.createEncoderByType(mime)
            try {
                encoder.configure(format(extras), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                codec = encoder
                codecName = mime
                return encoder
            } catch (e: Exception) {
                encoder.release()
                if (!extras) throw e
                Log.w(CompanionService.TAG, "camera: encoder without its options: $e")
            }
        }
        throw IOException("no encoder")
    }

    /** The encoder's frames to the channel, until stop(). The codec is only
     * touched here (bitrate, key frames), the others leave a note. */
    private fun drain(encoder: MediaCodec) {
        val info = MediaCodec.BufferInfo()
        var config: ByteArray? = null
        var number = 0
        try {
            while (!stopped) {
                apply(encoder)
                val index = encoder.dequeueOutputBuffer(info, POLL_US)
                if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    val format = encoder.outputFormat
                    // The parameter sets, if the config buffer did not come first.
                    if (config == null) {
                        config = listOf("csd-0", "csd-1").mapNotNull { format.getByteBuffer(it) }
                            .fold(ByteArray(0)) { all, set -> all + ByteArray(set.remaining()).also { set.duplicate().get(it) } }
                    }
                }
                if (index < 0) continue
                try {
                    val buffer = encoder.getOutputBuffer(index) ?: continue
                    if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                        config = ByteArray(info.size).also { buffer.position(info.offset); buffer.get(it) }
                        continue
                    }
                    if (info.size == 0 || !live) continue
                    val data = ByteArray(info.size).also { buffer.position(info.offset); buffer.get(it) }
                    val key = info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
                    val captured = if (realtime) info.presentationTimeUs * 1000 else SystemClock.elapsedRealtimeNanos()
                    if (send(encoder, number, key, captured, if (key) AnnexB.forKey(config, data, hevc) else data)) number++
                } finally {
                    encoder.releaseOutputBuffer(index, false)
                }
                if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) break
            }
        } catch (e: Exception) {  // the encoder, or the channel (the PC closed it)
            fail("$e")
        }
    }

    /** One frame onto the channel: false if it was left (a frame waiting for a
     * key one, a channel without room: dropped, a key frame made for the next). */
    private fun send(encoder: MediaCodec, number: Int, key: Boolean, captured: Long, frame: ByteArray): Boolean {
        val now = SystemClock.elapsedRealtime()
        when (policy.accept(key, now)) {
            SendPolicy.Verdict.SEND -> {}
            SendPolicy.Verdict.SKIP -> return false
            SendPolicy.Verdict.SKIP_AND_ASK -> { requestSync(encoder); return false }
        }
        val out = channel ?: return false
        val pieces = CameraPieces.pack(number, key, captured, frame)
        // Not waited for: a late picture is worse than none.
        for ((i, piece) in pieces.withIndex()) {
            if (!out.send(piece, 0, piece.size, if (i == 0) 0 else PIECE_WAIT)) {
                if (policy.dropped(SystemClock.elapsedRealtime())) requestSync(encoder)
                return i > 0  // a frame begun is a number used
            }
        }
        policy.sent(key, now)
        return true
    }

    private fun requestSync(encoder: MediaCodec) {
        encoder.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
    }

    /** What other threads asked of the encoder. */
    private fun apply(encoder: MediaCodec) {
        if (sync.getAndSet(false)) requestSync(encoder)
        val bps = pending
        if (bps > 0) {
            pending = 0
            encoder.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, bps) })
        }
    }

    /** Nothing comes on the media channel: it returns 0 when the PC closed it. */
    private fun watch(channel: LinkChannel) {
        val buffer = ByteArray(64)
        try {
            while (!stopped) {
                if (channel.receive(buffer) <= 0) return fail("the PC closed the media channel")
            }
        } catch (e: Exception) {
            if (!stopped) Log.w(CompanionService.TAG, "camera: media channel read: $e")
        }
    }

    companion object {
        const val OPEN_WAIT = 5L  // s for the camera, and for the channel (CaptureHandler)
        private const val POLL_US = 100_000L  // the drain looks at the notes it was left each 100 ms
        private const val PIECE_WAIT = 1_000  // ms for room for a frame's next piece: else the frame is given up
    }
}

package io.github.gabrielesantangelo.plusone

import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTimestamp
import android.media.MediaCodec
import android.media.MediaFormat
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.AudioEffect
import android.media.audiofx.AutomaticGainControl
import android.media.audiofx.NoiseSuppressor
import android.os.Bundle
import android.os.SystemClock
import android.util.Log
import io.github.gabrielesantangelo.plusone.link.Budgets
import io.github.gabrielesantangelo.plusone.link.LinkChannel
import org.json.JSONObject
import java.io.IOException

/**
 * The tablet's microphone for the PC over the link's core (docs/MIC-LINK.md):
 * AudioRecord (48 kHz mono PCM16) into the platform's Opus encoder (MediaCodec
 * "audio/opus", 20 ms frames), each packet one message of the media channel, a
 * realtime one: a packet the channel has no room for is dropped, never waited for
 * (MicSendPolicy). The bitrate follows the budget the core tells (Budgets, MicBitrate).
 * Runs from start() until stop(); a recorder, an encoder or a channel that fails
 * ends the session (onFailure), as the camera's does.
 *
 * Capture time: AudioRecord's own timestamp (boottime, the clock of
 * SystemClock.elapsedRealtimeNanos) gives the first sample's time once; every
 * packet's is then that plus its presentation time, which the encoder takes from the
 * running count of samples fed in: the spacing is the sound's. If the platform gives
 * no timestamp, the first read's return time minus its duration is the anchor.
 */
class MicLinkCapture(private val context: android.content.Context, private val request: JSONObject,
                     private val onFailure: () -> Unit) {
    private var record: AudioRecord? = null
    private var effects = listOf<AudioEffect>()
    private var codec: MediaCodec? = null
    private var channel: LinkChannel? = null
    private var worker: Thread? = null
    private var reader: Thread? = null
    private var rates = MicBitrate()
    private val policy = MicSendPolicy()
    @Volatile private var pending = 0  // the bitrate to set, by the worker's thread (the codec's only user)
    @Volatile private var stopped = false
    @Volatile private var live = false  // packets go from begin() on: not before the PC has its answer
    private val budget: (String, Long) -> Unit = { device, kbps ->
        if (device == channel?.device) rates.budget(kbps, SystemClock.elapsedRealtime())?.let { pending = it }
    }

    /** What the answer says (MIC-LINK.md). */
    class Started(val codec: String = "opus", val rate: Int = PcmFramer.RATE, val channels: Int = 1,
                  val frameMs: Int = PcmFramer.FRAME_MS)

    /** The recorder and the encoder run, the packets wait for begin(); channel is
     * this capture's from here (closed by stop()). Throws if it cannot. */
    fun start(channel: LinkChannel): Started {
        this.channel = channel
        val noise = request.optBoolean("noise_reduction", true)
        val recorder = recorder(noise).also { record = it }
        if (noise) effects = attachEffects(recorder.audioSessionId)
        rates = MicBitrate(MicBitrate.start(Budgets.last(channel.device)))
        val encoder = encoder(rates.current).also { codec = it }
        encoder.start()
        tune(encoder)
        recorder.startRecording()
        if (recorder.recordingState != AudioRecord.RECORDSTATE_RECORDING) throw IOException("the microphone did not start")
        worker = Thread({ run(recorder, encoder) }, "plusone-mic").also { it.start() }
        // The PC closing the channel ends the session; writes find it out only with a packet to send.
        reader = Thread({ watch(channel) }, "plusone-mic-in").also { it.start() }
        Budgets.listen(budget)
        return Started()
    }

    /** The packets go to the PC from now: its answer is sent. */
    fun begin() {
        live = true
    }

    /** Everything let go (idempotent): the recorder, the effects, the encoder, the threads, the channel. */
    fun stop() {
        stopped = true
        Budgets.unlisten(budget)
        channel?.shutdown()  // wakes the reader, and a write waiting for room
        runCatching { record?.stop() }  // wakes a read in progress
        val here = Thread.currentThread()
        for (thread in listOf(worker, reader)) if (thread !== here) runCatching { thread?.join(2_000) }
        for (effect in effects) runCatching { effect.release() }
        runCatching { record?.release() }
        runCatching { codec?.stop() }
        runCatching { codec?.release() }
        runCatching { channel?.close() }
        effects = emptyList(); record = null; codec = null
    }

    private fun fail(why: String) {
        if (stopped) return
        Log.w(CompanionService.TAG, "microphone: $why")
        onFailure()
    }

    /** With the noise reduction asked: the voice-call source (the platform's processing is
     * on it, and the effects below); else the raw microphone, as RtcCapture's source is
     * (Rtc.SOURCE: VOICE_COMMUNICATION is quiet on a Galaxy Tab, and nothing is to touch the sound). */
    @android.annotation.SuppressLint("MissingPermission")  // CaptureHandler checked it
    private fun recorder(noise: Boolean): AudioRecord {
        val format = AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(PcmFramer.RATE).setChannelMask(AudioFormat.CHANNEL_IN_MONO).build()
        val wanted = AudioRecord.getMinBufferSize(PcmFramer.RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
        if (wanted <= 0) throw IOException("no microphone buffer ($wanted)")
        val frame = PcmFramer().frameBytes
        val source = if (noise) MediaRecorder.AudioSource.VOICE_COMMUNICATION else Rtc.SOURCE
        val recorder = AudioRecord.Builder().setAudioSource(source).setAudioFormat(format)
            .setBufferSizeInBytes(maxOf(wanted, frame * BUFFER_FRAMES)).build()
        if (recorder.state != AudioRecord.STATE_INITIALIZED) {
            recorder.release()
            throw IOException("the microphone did not initialize")
        }
        return recorder
    }

    /** The platform's noise suppressor, gain control and echo canceler, those it has. */
    private fun attachEffects(session: Int): List<AudioEffect> = listOfNotNull(
        make(NoiseSuppressor.isAvailable()) { NoiseSuppressor.create(session) },
        make(AutomaticGainControl.isAvailable()) { AutomaticGainControl.create(session) },
        make(AcousticEchoCanceler.isAvailable()) { AcousticEchoCanceler.create(session) },
    )

    private fun make(available: Boolean, create: () -> AudioEffect?): AudioEffect? {
        if (!available) return null
        return try {
            create()?.also { it.enabled = true }
        } catch (e: Exception) {
            Log.w(CompanionService.TAG, "microphone: effect: $e")
            null
        }
    }

    /** The platform's Opus encoder, CBR and a middling complexity; a device that refuses
     * the options gets the encoder without them. Throws if there is none or neither configures. */
    private fun encoder(bps: Int): MediaCodec {
        for (extras in listOf(true, false)) {
            val encoder = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)  // throws: none
            try {
                val format = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, PcmFramer.RATE, 1).apply {
                    setInteger(MediaFormat.KEY_BIT_RATE, bps)
                    setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, PcmFramer().frameBytes)
                    if (extras) {
                        setInteger(MediaFormat.KEY_BITRATE_MODE, android.media.MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR)
                        setInteger(MediaFormat.KEY_COMPLEXITY, COMPLEXITY)
                    }
                }
                encoder.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                return encoder
            } catch (e: Exception) {
                encoder.release()
                if (!extras) throw e
                Log.w(CompanionService.TAG, "microphone: encoder without its options: $e")
            }
        }
        throw IOException("no encoder")
    }

    /** In-band FEC and an expected loss of 10 %, where the encoder takes them: Android
     * documents no key for them, so these are the names a codec might know, and an
     * encoder that does not know them leaves them (nothing fails). */
    private fun tune(encoder: MediaCodec) {
        for ((key, value) in listOf("opus-fec" to 1, "inband-fec" to 1, "opus-packet-loss-perc" to LOSS_PERCENT,
            "expected-loss" to LOSS_PERCENT)) {
            try {
                encoder.setParameters(Bundle().apply { putInt(key, value) })
            } catch (e: Exception) {
                Log.i(CompanionService.TAG, "microphone: encoder ignores $key: $e")
            }
        }
    }

    /** Read, encode, send: this thread alone touches the recorder's reads and the codec. */
    private fun run(recorder: AudioRecord, encoder: MediaCodec) {
        val framer = PcmFramer()
        val buffer = ByteArray(framer.frameBytes)
        val info = MediaCodec.BufferInfo()
        var anchor = Long.MIN_VALUE
        try {
            while (!stopped) {
                val read = recorder.read(buffer, 0, buffer.size)
                if (stopped) break
                if (read < 0) return fail("read error $read")
                if (anchor == Long.MIN_VALUE) {
                    anchor = firstSample(recorder, SystemClock.elapsedRealtimeNanos(), read / 2L)
                }
                for (frame in framer.push(buffer, maxOf(read, 0))) {
                    val bps = pending
                    if (bps > 0) {
                        pending = 0
                        encoder.setParameters(Bundle().apply { putInt(MediaFormat.KEY_BIT_RATE, bps) })
                    }
                    val input = encoder.dequeueInputBuffer(INPUT_WAIT_US)
                    if (input < 0) continue  // the encoder is behind: this frame is given up
                    encoder.getInputBuffer(input)!!.apply { clear(); put(frame.pcm) }
                    encoder.queueInputBuffer(input, 0, frame.pcm.size, frame.ptsUs, 0)
                    drain(encoder, info, anchor)
                }
                drain(encoder, info, anchor)
            }
        } catch (e: Exception) {  // the recorder, the encoder, or the channel (the PC closed it)
            fail("$e")
        }
    }

    /** The time of the first sample: from AudioRecord's timestamp if it has one by now. */
    private fun firstSample(recorder: AudioRecord, readAt: Long, frames: Long): Long {
        val stamp = AudioTimestamp()
        val ok = try {
            recorder.getTimestamp(stamp, AudioTimestamp.TIMEBASE_BOOTTIME) == AudioRecord.SUCCESS
        } catch (e: Exception) {
            false
        }
        return MicClock.anchor(readAt, frames, PcmFramer.RATE, if (ok) stamp.framePosition else null,
            if (ok) stamp.nanoTime else null)
    }

    private var seq = 0

    /** What the encoder has made, to the channel (the parameter-set buffers are not audio)*/
    private fun drain(encoder: MediaCodec, info: MediaCodec.BufferInfo, anchor: Long) {
        while (!stopped) {
            val index = encoder.dequeueOutputBuffer(info, 0)
            if (index < 0) break  // nothing (yet), or its format: nothing to do with either
            try {
                if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0 || info.size == 0) continue
                val out = encoder.getOutputBuffer(index) ?: continue
                val data = ByteArray(info.size).also { out.position(info.offset); out.get(it) }
                if (!live) continue  // the PC has no answer yet
                val packet = MicPacket.pack(seq++, MicClock.captured(anchor, info.presentationTimeUs), data)
                // Not waited for: a late sound is worse than a gap, which the PC conceals.
                val sent = channel?.send(packet, 0, packet.size, 0) ?: false
                if (policy.result(sent)) Log.w(CompanionService.TAG, "microphone: ${policy.dropped} packets dropped (channel full)")
            } finally {
                encoder.releaseOutputBuffer(index, false)
            }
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
            if (!stopped) Log.w(CompanionService.TAG, "microphone: media channel read: $e")
        }
    }

    companion object {
        const val OPEN_WAIT = 5L  // s for the channel (CaptureHandler)
        private const val BUFFER_FRAMES = 8  // AudioRecord's buffer, in 20 ms frames
        private const val COMPLEXITY = 5  // Opus 0..10
        private const val LOSS_PERCENT = 10
        private const val INPUT_WAIT_US = 5_000L
    }
}

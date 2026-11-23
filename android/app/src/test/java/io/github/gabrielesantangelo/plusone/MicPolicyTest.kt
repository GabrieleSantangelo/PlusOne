package io.github.gabrielesantangelo.plusone

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

/** The microphone over the link: packets, bitrate, drops, frames, capture times (docs/MIC-LINK.md). */
class MicPolicyTest {
    @Test
    fun aPacketIsSeqThenCapturedThenOpusBigEndian() {
        val opus = byteArrayOf(1, 2, 3)
        val packet = MicPacket.pack(0x01020304, 0x1112131415161718L, opus)
        assertEquals(MicPacket.HEADER + 3, packet.size)
        assertArrayEquals(byteArrayOf(1, 2, 3, 4, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 1, 2, 3), packet)
    }

    @Test
    fun aSeqThatWrapsStaysAnUnsigned32() {
        val packet = MicPacket.pack(-1, 5, ByteArray(0))
        assertEquals(0xFFFFFFFFL, ByteBuffer.wrap(packet).int.toLong() and 0xFFFFFFFFL)
        assertEquals(5L, ByteBuffer.wrap(packet).getLong(4))
    }

    @Test
    fun theOpusPacketIsTakenFromItsOffset() {
        val packet = MicPacket.pack(1, 2, byteArrayOf(9, 8, 7, 6), 1, 2)
        assertArrayEquals(byteArrayOf(8, 7), packet.copyOfRange(MicPacket.HEADER, packet.size))
    }

    @Test
    fun theBitrateIs5PercentOfTheBudgetWithin12And64() {
        val rates = MicBitrate()
        assertEquals(32_000, rates.current)
        assertEquals(12_000, rates.budget(100, 0))  // 5 kbit/s: not under 12
        assertEquals(40_000, rates.budget(800, 1_000))
        assertEquals(64_000, rates.budget(1_000_000, 2_000))  // not over 64
        assertNull(rates.budget(1_000_000, 3_000))  // changes nothing
    }

    @Test
    fun itChangesAtMostOnceASecond() {
        val rates = MicBitrate()
        assertEquals(40_000, rates.budget(800, 10_000))
        assertNull(rates.budget(400, 10_500))
        assertNull(rates.budget(400, 10_999))
        assertEquals(20_000, rates.budget(400, 11_000))
    }

    @Test
    fun itStartsFromTheBudgetTheCoreToldLastElseAt32() {
        assertEquals(32_000, MicBitrate.start(null))
        assertEquals(20_000, MicBitrate.start(400))
        assertEquals(12_000, MicBitrate.start(0))
    }

    @Test
    fun aPacketTheChannelHasNoRoomForIsCountedAndDropped() {
        val policy = MicSendPolicy()
        assertFalse(policy.result(true))
        assertTrue(policy.result(false))  // the first drop is worth a line
        for (i in 2..MicSendPolicy.DROP_LOG) assertFalse(policy.result(false))
        assertTrue(policy.result(false))  // and then each DROP_LOG-th
        assertEquals(1L, policy.sent)
        assertEquals(MicSendPolicy.DROP_LOG + 1, policy.dropped)
    }

    @Test
    fun pcmIsCutInto20MsFramesWhateverTheReadsSizes() {
        val framer = PcmFramer()
        assertEquals(1920, framer.frameBytes)
        assertTrue(framer.push(ByteArray(1000)).isEmpty())
        val two = framer.push(ByteArray(3000))  // 4000 held: two frames, 160 left
        assertEquals(listOf(0L, 20_000L), two.map { it.ptsUs })
        assertTrue(two.all { it.pcm.size == 1920 })
        val next = framer.push(ByteArray(1760))
        assertEquals(1, next.size)
        assertEquals(40_000L, next[0].ptsUs)
    }

    @Test
    fun theFramesKeepTheSamplesInOrder() {
        val framer = PcmFramer()
        val data = ByteArray(3840) { (it / 100).toByte() }
        val frames = framer.push(data, 3840)
        assertArrayEquals(data.copyOfRange(1920, 3840), frames[1].pcm)
    }

    @Test
    fun aReadsLengthLimitsWhatIsTaken() {
        val framer = PcmFramer()
        assertTrue(framer.push(ByteArray(1920), 1000).isEmpty())
        assertEquals(1, framer.push(ByteArray(1920), 920).size)
    }

    @Test
    fun theFirstSampleIsAnchoredOnAudioRecordsTimestampElseOnTheFirstRead() {
        // 4800 frames (100 ms) recorded by the timestamp's nanoTime 1 s: the first sample was at 0.9 s.
        assertEquals(900_000_000L, MicClock.anchor(5_000_000_000L, 960, 48_000, 4_800, 1_000_000_000L))
        // No timestamp: the read of 960 frames (20 ms) returned at 1 s.
        assertEquals(980_000_000L, MicClock.anchor(1_000_000_000L, 960, 48_000, null, null))
    }

    @Test
    fun aPacketsCaptureTimeIsTheAnchorPlusItsPresentationTime() {
        assertEquals(1_040_000_000L, MicClock.captured(1_000_000_000L, 40_000))
    }
}

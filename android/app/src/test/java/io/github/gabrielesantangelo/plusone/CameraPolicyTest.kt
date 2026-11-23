package io.github.gabrielesantangelo.plusone

import io.github.gabrielesantangelo.plusone.CameraPicks.Dim
import io.github.gabrielesantangelo.plusone.SendPolicy.Verdict
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** What the camera's encoder does with the link's budget and the channel's room. */
class CameraPolicyTest {
    @Test
    fun theBitrateIs80PercentOfTheBudgetWithinMinAndTheRequest() {
        val rates = BitratePolicy(requested = 5_000_000, start = 4_000_000)
        assertEquals(3_200_000, rates.budget(4_000, 0))  // down at once
        assertEquals(300_000, rates.budget(10, 1_000))  // not under MIN
        val up = BitratePolicy(5_000_000, 5_000_000)
        assertNull(up.budget(100_000, 0))  // at the request already: nothing above it
    }

    @Test
    fun itIsNeverRaisedMoreThanAQuarterAtATime() {
        val rates = BitratePolicy(5_000_000, 1_000_000)
        assertEquals(1_250_000, rates.budget(20_000, 0))
        assertEquals(1_562_500, rates.budget(20_000, 500))
    }

    @Test
    fun itChangesAtMostTwiceASecond() {
        val rates = BitratePolicy(5_000_000, 1_000_000)
        assertEquals(1_250_000, rates.budget(20_000, 10_000))
        assertNull(rates.budget(20_000, 10_200))
        assertNull(rates.budget(20_000, 10_499))
        assertEquals(1_562_500, rates.budget(20_000, 10_500))
    }

    @Test
    fun aBudgetThatChangesNothingSetsNothing() {
        val rates = BitratePolicy(5_000_000, 2_000_000)
        assertNull(rates.budget(2_500, 0))  // 80 % of it is where it is
        assertEquals(2_000_000, rates.current)
    }

    @Test
    fun aRequestUnderMinStaysThere() {
        val rates = BitratePolicy(200_000, 100_000)
        assertEquals(200_000, rates.current)  // the start is held to it too
        assertNull(rates.budget(50_000, 0))
    }

    @Test
    fun itStartsAtTheBudgetTheCoreToldOrHalfTheRequest() {
        assertEquals(2_000_000, BitratePolicy.start(5_000_000, 2_500))
        assertEquals(5_000_000, BitratePolicy.start(5_000_000, 100_000))
        assertEquals(2_500_000, BitratePolicy.start(5_000_000, null))
    }

    @Test
    fun theStreamBeginsWithAKeyFrame() {
        val policy = SendPolicy()
        assertEquals(Verdict.SKIP_AND_ASK, policy.accept(key = false, nowMs = 0))
        assertEquals(Verdict.SEND, policy.accept(key = true, nowMs = 10))
        policy.sent(key = true, nowMs = 10)
        assertEquals(Verdict.SEND, policy.accept(key = false, nowMs = 40))
    }

    @Test
    fun afterADropOnlyAKeyFrameGoes() {
        val policy = SendPolicy()
        policy.sent(key = true, nowMs = 1_000)
        assertEquals(Verdict.SEND, policy.accept(false, 1_033))
        assertTrue(policy.dropped(2_000))  // no room: a key frame is asked
        assertEquals(Verdict.SKIP, policy.accept(false, 2_033))  // within the 300 ms
        assertEquals(Verdict.SKIP, policy.accept(false, 2_100))
        assertEquals(Verdict.SKIP_AND_ASK, policy.accept(false, 2_300))  // asked again, still none
        assertEquals(Verdict.SEND, policy.accept(true, 2_333))
        policy.sent(true, 2_333)
        assertEquals(Verdict.SEND, policy.accept(false, 2_366))
    }

    @Test
    fun aKeyFrameThatCouldNotGoKeepsTheNextOneAKeyFrame() {
        val policy = SendPolicy()
        policy.sent(true, 0)
        assertTrue(policy.dropped(1_000))
        assertFalse(policy.dropped(1_100))  // the key frame found no room either: asked within the gap
        assertEquals(Verdict.SKIP, policy.accept(false, 1_150))
        assertEquals(Verdict.SKIP_AND_ASK, policy.accept(false, 1_300))
    }

    @Test
    fun theKeyFramesAskedForAreAtMostOneEach300Ms() {
        val policy = SendPolicy()
        policy.sent(true, 1_000)  // the one made at the start counts
        assertFalse(policy.asked(1_100))
        assertTrue(policy.asked(1_300))
        assertFalse(policy.asked(1_400))
        assertFalse(policy.asked(1_599))
        assertTrue(policy.asked(1_600))
    }

    @Test
    fun aDropAskedForAKeyFrameCountsAsTheAsk() {
        val policy = SendPolicy()
        policy.sent(true, 0)
        assertTrue(policy.dropped(5_000))
        assertFalse(policy.asked(5_100))  // the PC's one while ours is on its way
    }

    @Test
    fun theSizeAskedForIsTakenIfTheCameraHasIt() {
        val sizes = listOf(Dim(640, 480), Dim(1280, 720), Dim(1920, 1080))
        assertEquals(Dim(1280, 720), CameraPicks.size(sizes, 1280, 720))
    }

    @Test
    fun elseTheNearestOfTheSameShape() {
        val sizes = listOf(Dim(640, 480), Dim(1280, 720), Dim(1600, 1200), Dim(1920, 1080))
        assertEquals(Dim(1280, 720), CameraPicks.size(sizes, 1366, 768))
        assertEquals(Dim(1600, 1200), CameraPicks.size(sizes, 1400, 1050))
    }

    @Test
    fun elseTheNearestInPixels() {
        assertEquals(Dim(1000, 1000), CameraPicks.size(listOf(Dim(100, 100), Dim(1000, 1000)), 1280, 720))
        assertNull(CameraPicks.size(emptyList(), 1280, 720))
    }

    @Test
    fun theFrameRateRangeEndsAtTheFpsAndIsTheSteadiest() {
        val ranges = listOf(7..30, 15..30, 30..30, 15..60)
        assertEquals(30..30, CameraPicks.fps(ranges, 30))
        assertEquals(15..30, CameraPicks.fps(listOf(7..30, 15..30), 30))
        assertEquals(15..60, CameraPicks.fps(listOf(15..60, 7..15), 30))
        assertNull(CameraPicks.fps(emptyList(), 30))
    }

    @Test
    fun thePictureIsTurnedAsLibwebrtcDoes() {
        // (sensor, front, display) -> clockwise degrees
        val table = listOf(
            listOf(270, 1, 0, 270), listOf(270, 1, 90, 0), listOf(270, 1, 180, 90), listOf(270, 1, 270, 180),
            listOf(90, 1, 0, 90), listOf(90, 1, 90, 180), listOf(90, 1, 180, 270), listOf(90, 1, 270, 0),
            listOf(90, 0, 0, 90), listOf(90, 0, 90, 0), listOf(90, 0, 180, 270), listOf(90, 0, 270, 180),
            listOf(270, 0, 0, 270), listOf(270, 0, 90, 180), listOf(270, 0, 180, 90), listOf(270, 0, 270, 0),
            listOf(0, 1, 0, 0), listOf(0, 1, 90, 90), listOf(0, 0, 90, 270), listOf(180, 0, 270, 270))
        for ((sensor, front, display, want) in table) {
            assertEquals("$sensor $front $display", want, CameraPicks.rotation(sensor, front == 1, display))
        }
    }

    @Test
    fun theCodecIsTheFirstOfThePcsOffersTheTabletCanDo() {
        val hevc = listOf("hevc", "h264")
        assertEquals("hevc", CameraCodecs.choose(hevc, hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(hevc, hevcEncoder = false))
        assertEquals("h264", CameraCodecs.choose(listOf("h264", "hevc"), hevcEncoder = true))  // the PC's order
        assertEquals("h264", CameraCodecs.choose(listOf("h264"), hevcEncoder = true))
        assertEquals("hevc", CameraCodecs.choose(listOf("hevc"), hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(listOf("hevc"), hevcEncoder = false))
    }

    @Test
    fun unknownNamesAreSkippedAndNothingKnownIsH264() {
        assertEquals("hevc", CameraCodecs.choose(listOf("av1", "vp9", "hevc", "h264"), hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(listOf("av1", "vp9", "h264"), hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(listOf("av1"), hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(emptyList(), hevcEncoder = true))
        assertEquals("h264", CameraCodecs.choose(listOf("HEVC"), hevcEncoder = true))  // names as the PC writes them
    }

    @Test
    fun aPcOfBeforeOffersOnlyH264() {
        assertEquals(listOf("h264"), CameraCodecs.offered(null))
        assertEquals("h264", CameraCodecs.choose(CameraCodecs.offered(null), hevcEncoder = true))
        assertEquals(listOf("hevc", "h264"), CameraCodecs.offered(org.json.JSONArray(listOf("hevc", "h264"))))
    }

    @Test
    fun hevcIsGivenSixtyPercentOfTheBitrateAskedForH264() {
        assertEquals(3_000_000, CameraCodecs.target(CameraCodecs.HEVC, 5_000_000))
        assertEquals(5_000_000, CameraCodecs.target(CameraCodecs.H264, 5_000_000))
        assertEquals(1_500_000, CameraCodecs.target(CameraCodecs.HEVC, 2_500_000))
    }

    @Test
    fun aFeatureIsAdvertisedAtTwoOnlyWithItsEncoder() {
        val all = setOf("video/avc", "video/hevc", "audio/opus", "audio/mp4a-latm")
        assertEquals(2, LinkEncoders.version("camera", all))
        assertEquals(2, LinkEncoders.version("microphone", all))
        assertEquals(2, LinkEncoders.version("camera", setOf("video/avc")))
        assertEquals(2, LinkEncoders.version("camera", setOf("video/hevc")))  // either one
        assertEquals(1, LinkEncoders.version("camera", setOf("audio/opus", "video/x-vnd.on2.vp8")))
        assertEquals(1, LinkEncoders.version("microphone", setOf("video/avc", "audio/mp4a-latm")))  // no Opus encoder
        assertEquals(1, LinkEncoders.version("camera", emptySet()))  // the list is not known: WebRTC
        assertEquals(1, LinkEncoders.version("microphone", emptySet()))
        assertEquals(1, LinkEncoders.version("speakers", all))  // the others stay at 1
    }
}

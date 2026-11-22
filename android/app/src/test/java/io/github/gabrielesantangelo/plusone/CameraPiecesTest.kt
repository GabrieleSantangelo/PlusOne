package io.github.gabrielesantangelo.plusone

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

/** A camera frame's pieces as docs/CAMERA-LINK.md lays them out: what the PC reads. */
class CameraPiecesTest {
    private fun frame(size: Int) = ByteArray(size) { (it * 7).toByte() }

    @Test
    fun aSmallFrameIsOnePieceWithBothHeads() {
        val data = frame(100)
        val pieces = CameraPieces.pack(0x01020304, key = false, captured = 0x1122334455667788L, frame = data)
        assertEquals(1, pieces.size)
        val message = ByteBuffer.wrap(pieces[0])  // big-endian
        assertEquals(5 + 17 + 100, pieces[0].size)
        assertEquals(1 or 2, message.get().toInt())  // IN_GROUP | LAST
        assertEquals(0x01020304, message.getInt())  // the group
        assertEquals(0, message.get().toInt())  // not a key frame
        assertEquals(0x01020304, message.getInt())
        assertEquals(0, message.getShort().toInt())  // index
        assertEquals(1, message.getShort().toInt())  // count
        assertEquals(0x1122334455667788L, message.getLong())
        assertArrayEquals(data, pieces[0].copyOfRange(22, pieces[0].size))
    }

    @Test
    fun aKeyFrameIsCutAt1200BytesWithLastOnTheLastPiece() {
        val data = frame(1200 * 2 + 5)
        val pieces = CameraPieces.pack(7, key = true, captured = 42, frame = data)
        assertEquals(3, pieces.size)
        val sizes = pieces.map { it.size - 22 }
        assertEquals(listOf(1200, 1200, 5), sizes)
        for ((i, piece) in pieces.withIndex()) {
            val message = ByteBuffer.wrap(piece)
            assertEquals(1 or 4 or (if (i == 2) 2 else 0), message.get().toInt())  // IN_GROUP | KEY (| LAST)
            assertEquals(7, message.getInt())
            assertEquals(1, message.get().toInt())  // key, in the piece header too
            assertEquals(7, message.getInt())
            assertEquals(i, message.getShort().toInt())
            assertEquals(3, message.getShort().toInt())
            assertEquals(42L, message.getLong())
        }
        assertArrayEquals(data, pieces.map { it.copyOfRange(22, it.size) }.reduce { a, b -> a + b })
    }

    @Test
    fun aFrameOfExactPiecesHasNoEmptyOne() {
        assertEquals(2, CameraPieces.pack(1, false, 0, frame(2400)).size)
    }

    @Test
    fun anEmptyFrameIsNothing() {
        assertTrue(CameraPieces.pack(1, false, 0, ByteArray(0)).isEmpty())
    }

    @Test
    fun theFrameNumberWrapsAt2To32() {
        val message = ByteBuffer.wrap(CameraPieces.pack(-1, false, 0, frame(1))[0])
        message.get()
        assertEquals(0xFFFFFFFFL, message.getInt().toLong() and 0xFFFFFFFFL)
    }

    private val start = byteArrayOf(0, 0, 0, 1)
    private val sps = start + byteArrayOf(0x67, 1, 2)
    private val pps = start + byteArrayOf(0x68, 3)
    private val idr = start + byteArrayOf(0x65, 9, 9, 9)

    @Test
    fun aKeyFrameGetsTheParameterSetsAheadOfTheIdr() {
        assertArrayEquals(sps + pps + idr, AnnexB.forKey(sps + pps, idr))
    }

    @Test
    fun aKeyFrameThatHasThemKeepsThemOnce() {
        val whole = sps + pps + idr
        assertArrayEquals(whole, AnnexB.forKey(sps + pps, whole))
        // three-byte start codes too, and an access unit delimiter first
        val shortCodes = byteArrayOf(0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x67, 1) + byteArrayOf(0, 0, 1, 0x65, 2)
        assertTrue(AnnexB.hasSps(shortCodes))
    }

    @Test
    fun noConfigYetLeavesTheFrameAsItIs() {
        assertArrayEquals(idr, AnnexB.forKey(null, idr))
        assertArrayEquals(idr, AnnexB.forKey(ByteArray(0), idr))
    }

    @Test
    fun aSliceBeforeAnSpsMeansNone() {
        assertTrue(!AnnexB.hasSps(idr + sps))
    }
}

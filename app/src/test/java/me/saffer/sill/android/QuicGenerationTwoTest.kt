package me.saffer.sill.android

import me.saffer.sill.android.protocol.*
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.nio.ByteBuffer

class QuicGenerationTwoTest {
    private fun message(json: String, kind: Int = Kind.INPUT) = Wire.encode(kind, json.toByteArray(), timestamp = 10.0)
    private fun key(n: Int) = message(Input.key(n, true, 0))
    private fun pointer(action: PointerAction) = message(Input.pointer(action, 0.25, 0.5))
    private fun entries(copy: ByteArray): List<ByteArray> {
        val b = ByteBuffer.wrap(copy)
        assertEquals(5, b.get().toInt()); b.int
        val count = b.get().toInt()
        return List(count) { ByteArray(b.short.toInt() and 65535).also { b.get(it) } }.also { assertFalse(b.hasRemaining()) }
    }
    @Test fun generationDefaultsOverrideAndFirstWindowListOnly() {
        assertEquals(3, QuicGeneration.advertised(null))
        assertEquals(1, QuicGeneration.advertised(1))
        assertEquals(2, QuicGeneration.advertised(2))
        assertEquals(3, QuicGeneration.advertised(3))
        assertEquals(3, QuicGeneration.advertised(0))
        assertEquals(3, QuicGeneration.advertised(4))
        val g = QuicGeneration()
        assertEquals(1, g.value); assertFalse(g.negotiated)
        g.windowList(2); assertEquals(2, g.value); assertTrue(g.negotiated)
        g.windowList(1); assertEquals(2, g.value)
        val three = QuicGeneration(); three.windowList(3); assertEquals(3, three.value)
        val lowered = QuicGeneration(2); lowered.windowList(3); assertEquals(2, lowered.value)
        assertEquals(3, JSONObject(Payloads.hello("v", "1", "device", quic = QuicGeneration.advertised(null))).getInt("quic"))
        for (offer in listOf(null, 1)) {
            val old = QuicGeneration(); old.windowList(offer); old.windowList(2); assertEquals(1, old.value)
        }
        val forced = QuicGeneration(1); forced.windowList(2); assertEquals(1, forced.value)
    }
    @Test fun seqPrefixIsBigEndianAndMessageIsUnchanged() {
        val m = key(1)
        assertArrayEquals(byteArrayOf(1,2,3,4) + m, QuicInput.prefix(0x01020304, m))
        val input = QuicInput()
        repeat(10000) { i ->
            val record = input.record(m, 2)
            assertFalse(record.datagram)
            assertEquals(i+1, ByteBuffer.wrap(record.bytes).int)
            assertArrayEquals(m, record.bytes.copyOfRange(4, record.bytes.size))
        }
    }
    @Test fun copiesOldestFirstWithOneTwoThenThreeEntries() {
        val input = QuicInput()
        val ms = (1..5).map(::key)
        ms.forEachIndexed { i, m ->
            val copy = input.record(m,2).copy!!
            assertEquals(i+1, ByteBuffer.wrap(copy,1,4).int)
            val actual = entries(copy)
            val expected = ms.subList(maxOf(0,i-2),i+1)
            assertEquals(expected.size,actual.size)
            expected.zip(actual).forEach { (a,b) -> assertArrayEquals(a,b) }
        }
    }
    @Test fun scrollCopiesOnlyItselfButRemainsInNextRecordsHistory() {
        val input = QuicInput(); val first = key(1); input.record(first,2)
        val scroll = message(Input.scroll(0.0,0.0,0.0,1.0))
        assertArrayEquals(scroll, entries(input.record(scroll,2).copy!!).single())
        val next = key(2)
        val copies = entries(input.record(next,2).copy!!)
        listOf(first,scroll,next).zip(copies).forEach { (a,b) -> assertArrayEquals(a,b) }
        val gesture = message(Input.scrollGesture(ScrollPhase.ENDED,0.0,0.0))
        assertEquals(1,entries(input.record(gesture,2).copy!!).size)
    }
    @Test fun copyCapIncludesAllHeadersAndDoesNotTruncateHistory() {
        assertEquals(1100, QuicInput.copy(1,listOf(ByteArray(1092)))!!.size)
        assertNull(QuicInput.copy(1,listOf(ByteArray(1093))))
        assertEquals(1100,QuicInput.copy(3,List(3) { ByteArray(if (it == 2) 364 else 362) })!!.size)
        val input = QuicInput()
        val long = message(Input.text("x".repeat(2000)))
        assertNull(input.record(long,2).copy)
        repeat(2) { assertNull(input.record(key(it),2).copy) }
        assertNotNull(input.record(key(3),2).copy)
    }
    @Test fun movesCarryIndependentSequenceAndLastReliableSequence() {
        val input = QuicInput(); val move = pointer(PointerAction.MOVE)
        val first = input.record(move,2)
        assertTrue(first.datagram); assertNull(first.copy)
        assertArrayEquals(byteArrayOf(6,0,0,0,1,0,0,0,0)+move,first.bytes)
        input.record(key(1),2)
        assertArrayEquals(byteArrayOf(6,0,0,0,2,0,0,0,1)+move,input.record(move,2).bytes)
        assertEquals(2,ByteBuffer.wrap(input.record(key(2),2).bytes).int)
    }
    @Test fun pressDragReleaseAndBothButtonsStayReliable() {
        val input = QuicInput()
        val actions = listOf(PointerAction.LEFT_DOWN,PointerAction.MOVE,PointerAction.RIGHT_DOWN,
            PointerAction.LEFT_UP,PointerAction.MOVE,PointerAction.RIGHT_UP)
        actions.forEachIndexed { i,a ->
            val m = pointer(a); val record = input.record(m,2)
            assertFalse(record.datagram); assertEquals(i+1,ByteBuffer.wrap(record.bytes).int)
            assertArrayEquals(m,record.bytes.copyOfRange(4,record.bytes.size))
        }
        val move = input.record(pointer(PointerAction.MOVE),2)
        assertTrue(move.datagram); assertEquals(6,ByteBuffer.wrap(move.bytes,5,4).int)
    }
    @Test fun allInputKindsShareSequenceAndCopies() {
        val input = QuicInput()
        listOf(Kind.INPUT,Kind.NEXT_DISPLAY,Kind.GESTURE).forEachIndexed { i,k ->
            val m = message("{}",k); val record = input.record(m,2)
            assertEquals(i+1,ByteBuffer.wrap(record.bytes).int)
            assertArrayEquals(m,entries(record.copy!!).last())
        }
    }
    @Test fun generationOneIsByteIdenticalToStepOneForEveryRecord() {
        val input = QuicInput()
        val messages = listOf(key(1),pointer(PointerAction.MOVE),pointer(PointerAction.LEFT_DOWN),
            pointer(PointerAction.MOVE),pointer(PointerAction.LEFT_UP),message(Input.text("x".repeat(2000))),
            message(Input.scroll(0.0,0.0,1.0,2.0)),message("{}",Kind.GESTURE),message("",Kind.NEXT_DISPLAY))
        messages.forEach { m ->
            val r = input.record(m,1)
            assertArrayEquals(m,r.bytes); assertFalse(r.datagram); assertNull(r.copy)
        }
        val hello = JSONObject(Payloads.hello("v","1","device",quic=QuicGeneration.advertised(1)))
        assertEquals(1,hello.getInt("quic"))
    }
    @Test fun videoLossIsOptionalAndAdditive() {
        val old = Payloads.clientStats(60,1,2,"d",3,4)
        assertFalse(JSONObject(old).has("videoLoss"))
        val current = JSONObject(Payloads.clientStats(60,1,2,"d",3,4,videoLoss=2.5))
        assertEquals(2.5,current.getDouble("videoLoss"),0.0)
        current.remove("videoLoss")
        assertEquals(old,current.toString())
    }
}

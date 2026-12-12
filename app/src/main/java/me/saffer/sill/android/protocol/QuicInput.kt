package me.saffer.sill.android.protocol

import java.nio.ByteBuffer
import org.json.JSONObject

/** The first window list is authoritative for the lifetime of a connection. */
class QuicGeneration(val advertised: Int = advertised(null)) {
    var negotiated = false; private set
    var value = 1; private set
    fun windowList(offered: Int?) {
        if (negotiated) return
        value = (offered ?: 1).coerceIn(1, advertised)
        negotiated = true
    }
    companion object {
        /** The test extra lowers the generation (1, 2 or 3) so each step can be measured on one build. */
        fun advertised(testExtra: Int?): Int =
            if (testExtra != null && testExtra in 1..QuicChannels.GENERATION) testExtra else QuicChannels.GENERATION
    }
}

/** One session's input ordering. Called under Session's queue lock, never from the writer.
 * The writer sends copy exactly 4ms after writing reliableBytes; moves share its queue so
 * their `after` record has already been written. All payloads remain unchanged StreamMessages. */
class QuicInput {
    data class Record(val bytes: ByteArray, val datagram: Boolean = false, val copy: ByteArray? = null)
    private var seq = 0
    private var moveSeq = 0
    private val history = ArrayDeque<ByteArray>()
    private val buttons = mutableSetOf<String>()

    fun record(message: ByteArray, generation: Int): Record {
        if (generation < 2) return Record(message)
        val kind = message[0].toInt() and 255
        val json = if (kind == Kind.INPUT) runCatching { JSONObject(String(message, Wire.HEADER_LENGTH, message.size - Wire.HEADER_LENGTH, Charsets.UTF_8)) }.getOrNull() else null
        val action = json?.optJSONObject("pointer")?.optString("_0")
        when (action) {
            "leftDown" -> buttons.add("left")
            "rightDown" -> buttons.add("right")
            "leftUp" -> buttons.remove("left")
            "rightUp" -> buttons.remove("right")
        }
        if (action == "move" && buttons.isEmpty()) {
            moveSeq++
            return Record(move(moveSeq, seq, message), datagram = true)
        }
        seq++
        history.addLast(message)
        while (history.size > 3) history.removeFirst()
        val entries = if (json?.has("scroll") == true || json?.has("scrollGesture") == true) listOf(message) else history.toList()
        return Record(prefix(seq, message), copy = copy(seq, entries))
    }

    companion object {
        const val MAX_DATAGRAM = 1100
        fun prefix(seq: Int, message: ByteArray): ByteArray = ByteBuffer.allocate(4 + message.size).putInt(seq).put(message).array()
        fun copy(seq: Int, entries: List<ByteArray>): ByteArray? {
            require(entries.size in 1..3)
            val size = 6L + entries.sumOf { 2L + it.size }
            if (size > MAX_DATAGRAM) return null
            return ByteBuffer.allocate(size.toInt()).put(5).putInt(seq).put(entries.size.toByte()).apply {
                entries.forEach { putShort(it.size.toShort()); put(it) }
            }.array()
        }
        fun move(moveSeq: Int, after: Int, message: ByteArray): ByteArray =
            ByteBuffer.allocate(9 + message.size).put(6).putInt(moveSeq).putInt(after).put(message).array()
    }
}

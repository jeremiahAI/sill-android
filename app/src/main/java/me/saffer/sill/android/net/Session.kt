package me.saffer.sill.android.net

import android.os.SystemClock
import android.util.Log
import me.saffer.sill.android.BuildConfig
import java.io.ByteArrayInputStream
import me.saffer.sill.android.protocol.QuicInput
import me.saffer.sill.android.protocol.QuicGeneration
import me.saffer.sill.android.protocol.Input
import me.saffer.sill.android.protocol.QuicChannels
import me.saffer.sill.android.protocol.ConnectionMode
import me.saffer.sill.android.protocol.FirstPicture
import me.saffer.sill.android.protocol.WindowVideoOrder
import me.saffer.sill.android.protocol.WindowList
import java.io.InputStream
import me.saffer.sill.android.protocol.Kind
import me.saffer.sill.android.protocol.Message
import me.saffer.sill.android.protocol.MessageReader
import me.saffer.sill.android.protocol.Payloads
import me.saffer.sill.android.protocol.Wire
import java.io.EOFException
import java.nio.ByteBuffer
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

/** One second of what this device saw, for the Mac's log (ClientStats) and the HUD. */
data class LinkStats(val fps: Int, val frameAgeMs: Int, val frameAgeMaxMs: Int, val rttMs: Int, val rttMaxMs: Int)

/**
 * One session connection to a Mac (StreamClient's connection half): the hello first, a writer
 * thread so nobody else waits on the socket, a reader thread, pings every 0.25 s on the monotonic
 * clock, a report every second, and liveness: no byte for max(6 s, 4 × the worst recent round trip)
 * ends it (a payload's every 256 KB counts, so a slow keyframe is not silence).
 */
class Session(
    val conn: SessionLink,
    private val deviceLabel: String,
    private val hello: String,
    private val listener: Listener,
    val dialStartedAt: Long = SystemClock.elapsedRealtime(),
    val routeKind: String = "internet",
    val connectionMode: ConnectionMode.Mode = ConnectionMode.Mode.AUTO,
    /** ClientStats' sound fields for the second just ended (SoundPlayer.takeSecond); nil: none played. */
    private val soundStats: () -> Pair<Int, Int>? = { null },
    advertisedQuic: Int = QuicChannels.GENERATION,
    private val inputScript: Int = 0,
    private val inputIntervalMs: Int = 5,
) {
    interface Listener {
        /** On the reader thread. Frames go straight to the decoder from here. */
        fun onMessage(session: Session, msg: Message)
        /** Once, on whichever thread noticed the end. */
        fun onEnded(session: Session, why: String?)
        fun onStats(session: Session, stats: LinkStats) {}
    }

    private val outbox = LinkedBlockingQueue<QuicInput.Record>()
    private val inputbox = LinkedBlockingQueue<QuicInput.Record>()
    private val quicGeneration = QuicGeneration(advertisedQuic)
    private val quicInput = QuicInput()
    @Volatile private var datagramVideo = false
    private val decodedFirst = AtomicBoolean(false)
    private val firstPicture = FirstPicture()
    /** Used on the main thread, per session so a replaced decoder cannot dismiss a new cover. */
    val windowVideoOrder = WindowVideoOrder()
    fun noteParameters(stamp: Double) = firstPicture.parameters(stamp, SystemClock.elapsedRealtime())
    fun noteWindowList(list: WindowList, stamp: Double) {
        firstPicture.window(list, stamp, SystemClock.elapsedRealtime())
        synchronized(lock) {
            if (conn.isQuic && !quicGeneration.negotiated) {
                quicGeneration.windowList(list.quic)
                if (quicGeneration.value >= 2) {
                    conn.setVideoGeneration(quicGeneration.value)
                    datagramVideo = true
                    Thread({ videoLoop() }, "sill-quic-video").apply { isDaemon = true; priority = Thread.MAX_PRIORITY }.start()
                }
            }
        }
    }
    fun noteDecodedFrame(): Boolean {
        if (ended.get() || !decodedFirst.compareAndSet(false, true)) return false
        firstPicture.decoded()
        if (BuildConfig.DEBUG && inputScript > 0) {
            Thread({
                // Exactly N events; an odd N starts with a harmless key-up, then balanced pairs.
                for (i in 0 until inputScript) {
                    if (ended.get()) break
                    sendInput(Input.key(0x6a, (i + inputScript % 2) % 2 == 0, 0)) // USB HID F15
                    Thread.sleep(inputIntervalMs.toLong())
                }
            }, "sill-input-script").apply { isDaemon = true }.start()
        }
        Log.i(TAG, "first frame in ${SystemClock.elapsedRealtime() - dialStartedAt} ms")
        return true
    }
    val hasDecodedFrame get() = decodedFirst.get()
    val transport get() = if (conn.isQuic) "QUIC" else "TCP"
    private fun queue(bytes: ByteArray) {
        // Called under lock except the hello before threads start. Pre-negotiation traffic
        // remains unprefixed on control, as required by the generation 2 contract.
        val input = conn.isQuic && quicGeneration.negotiated &&
            QuicChannels.toHost(bytes[0].toInt() and 255) == QuicChannels.INPUT
        if (input) inputbox.put(quicInput.record(bytes, quicGeneration.value))
        else outbox.put(QuicInput.Record(bytes))
    }
    private val ended = AtomicBoolean(false)
    private val timer = Executors.newSingleThreadScheduledExecutor { r -> Thread(r, "sill-timer").apply { isDaemon = true } }
    private val lock = Object()

    @Volatile var lastReceivedAt = SystemClock.elapsedRealtime()
        private set

    /** Kind 8 messages sent on this connection: a kind 26 whose `seen` is lower is stale. */
    @Volatile var inputsOnSession = 0
        private set

    // This second's samples.
    private var frames = 0
    private val ages = ArrayList<Int>()
    private var lastFrameAt: Long? = null
    private var maxFrameGapMs = 0L
    private val stall = StallMeter()
    private val rtts = ArrayList<Int>()
    /** The worst round trip of the last second that had a pong; 0 until one does. */
    @Volatile var worstRecentRttMs = 0
        private set
    @Volatile var lastStats: LinkStats? = null
        private set

    private var pendingMove: String? = null
    private var moveFlush: ScheduledFuture<*>? = null
    private var lastMoveAt = 0L

    val host get() = conn.host

    fun start() {
        // The hello is the first message on the connection, before anything else (Compatibility.swift).
        queue(Wire.encodeJson(Kind.HELLO, hello))
        // The timers first: a reader that meets an end at once shuts the timer down after them.
        timer.scheduleWithFixedDelay({ tick() }, 0, 250, TimeUnit.MILLISECONDS)
        timer.scheduleWithFixedDelay({ closeSecond() }, 1, 1, TimeUnit.SECONDS)
        Thread({ writeLoop(outbox, QuicChannels.CONTROL) }, "sill-writer").apply { isDaemon = true }.start()
        Thread({ readLoop(conn.control, required = true) }, "sill-reader").apply { isDaemon = true; priority = Thread.MAX_PRIORITY }.start()
        if (conn.isQuic) {
            Thread({ writeLoop(inputbox, QuicChannels.INPUT) }, "sill-input-writer").apply { isDaemon = true }.start()
            Thread({ acceptLoop() }, "sill-quic-accept").apply { isDaemon = true }.start()
        }
    }

    fun send(kind: Int, payload: ByteArray = Wire.EMPTY) {
        synchronized(lock) {
            if (ended.get()) return
            if (kind == Kind.INPUT || kind == Kind.NEXT_DISPLAY || conn.isQuic && kind == Kind.GESTURE) flushMoveLocked()
            queue(Wire.encode(kind, payload))
            if (kind == Kind.INPUT) inputsOnSession++
        }
    }

    fun sendJson(kind: Int, json: String) = send(kind, json.toByteArray(Charsets.UTF_8))

    /** Input (kind 8). Pointer moves go out at most every 8 ms, the newest one; any other input first flushes a waiting move. */
    fun sendInput(json: String, isMove: Boolean = false) {
        synchronized(lock) {
            if (ended.get()) return
            if (!isMove) {
                flushMoveLocked()
                queue(Wire.encodeJson(Kind.INPUT, json)); inputsOnSession++
                return
            }
            val now = SystemClock.uptimeMillis()
            if (pendingMove == null && now - lastMoveAt >= 8) {
                queue(Wire.encodeJson(Kind.INPUT, json)); inputsOnSession++
                lastMoveAt = now
                return
            }
            pendingMove = json
            if (moveFlush == null) {
                val delay = maxOf(0L, 8 - (now - lastMoveAt))
                moveFlush = try {
                    timer.schedule({ synchronized(lock) { flushMoveLocked() } }, delay, TimeUnit.MILLISECONDS)
                } catch (e: java.util.concurrent.RejectedExecutionException) {
                    null   // the session is ending
                }
            }
        }
    }

    /** Whether a coalesced move still waits (a kind 26 is stale then). */
    val moveWaiting: Boolean get() = synchronized(lock) { pendingMove != null }

    private fun flushMoveLocked() {
        moveFlush?.cancel(false); moveFlush = null
        val m = pendingMove ?: return
        pendingMove = null
        queue(Wire.encodeJson(Kind.INPUT, m)); inputsOnSession++
        lastMoveAt = SystemClock.uptimeMillis()
    }

    /** A frame arrived: its age (host clock to this one, approximate across devices). */
    fun noteFrame(hostTimestamp: Double) {
        val age = ((Wire.now() - hostTimestamp) * 1000).toInt().coerceAtLeast(0)
        synchronized(lock) {
            val now = SystemClock.elapsedRealtime()
            lastFrameAt?.let { maxFrameGapMs = maxOf(maxFrameGapMs, now - it) }
            lastFrameAt = now
            stall.frame(now)
            frames++; ages.add(age)
        }
    }

    fun close(why: String? = null) = end(why, closeSocket = true)

    private fun end(why: String?, closeSocket: Boolean) {
        synchronized(lock) {
            if (!ended.compareAndSet(false, true)) return
            timer.shutdownNow()
        }
        outbox.put(POISON)
        inputbox.put(POISON)
        if (closeSocket) runCatching { conn.close() }
        Log.i(TAG, "session to ${conn.host} ended: ${why ?: "closed"}")
        val reason = if (conn.isQuic && why?.contains("timed out", ignoreCase = true) == true)
            "connection silent: QUIC idle timeout" else why
        listener.onEnded(this, reason)
    }

    val isEnded get() = ended.get()

    private fun writeLoop(box: LinkedBlockingQueue<QuicInput.Record>, channel: Int) {
        try {
            val out = conn.output(channel)
            while (true) {
                var m = box.take()
                while (true) {
                    if (m === POISON) { out.flush(); return }
                    if (m.datagram) {
                        if (m.bytes.size <= QuicInput.MAX_DATAGRAM) conn.sendDatagram(m.bytes)
                    } else {
                        out.write(m.bytes)
                        m.copy?.let { copy ->
                            try { timer.schedule({ if (!ended.get()) conn.sendDatagram(copy) }, 4, TimeUnit.MILLISECONDS) }
                            catch (_: java.util.concurrent.RejectedExecutionException) { /* session closed */ }
                        }
                    }
                    m = box.poll() ?: break
                }
                out.flush()
            }
        } catch (e: Exception) {
            end("write failed: ${e.message}", closeSocket = true)
        }
    }

    private fun readLoop(input: InputStream, required: Boolean) {
        val reader = MessageReader(input) { lastReceivedAt = SystemClock.elapsedRealtime() }
        try {
            while (!ended.get()) {
                val m = reader.next()
                when (m.kind) {
                    Kind.PONG -> if (m.payload.size == 8) {
                        val sent = java.lang.Double.longBitsToDouble(ByteBuffer.wrap(m.payload).long)
                        val rtt = ((monotonic() - sent) * 1000).toInt().coerceAtLeast(0)
                        synchronized(lock) { rtts.add(rtt) }
                    } else {
                        listener.onMessage(this, m)     // a clipboard Paste's receipt (16 random bytes)
                    }
                    Kind.TICK -> Unit
                    else -> listener.onMessage(this, m)
                }
            }
        } catch (e: EOFException) {
            if (required) end(null, closeSocket = true)
        } catch (e: Exception) {
            end(if (ended.get()) null else "read failed: ${e.message}", closeSocket = true)
        }
    }

    private fun videoLoop() {
        try {
            while (!ended.get()) {
                val unit = conn.readVideo() ?: continue
                if (unit.isEmpty()) { send(Kind.KEYFRAME_REQUEST); continue }
                lastReceivedAt = SystemClock.elapsedRealtime()
                if (unit.size < 8) continue
                // The existing stream parser and listener are shared verbatim. The preamble's
                // token/ref are reserved for step 3; they aren't StreamMessage bytes.
                val bytes = ByteArrayInputStream(unit, 8, unit.size - 8)
                val reader = MessageReader(bytes) { lastReceivedAt = SystemClock.elapsedRealtime() }
                while (bytes.available() > 0) listener.onMessage(this, reader.next())
            }
        } catch (e: Exception) {
            if (!ended.get()) end("QUIC video failed: ${e.message}", closeSocket = true)
        }
    }

    private fun acceptLoop() {
        try {
            while (!ended.get()) {
                val stream = conn.accept()
                Thread({
                    try {
                        // Consume exactly one channel byte. Be liberal: route every message by kind.
                        if (stream.channel < 0) return@Thread
                        lastReceivedAt = SystemClock.elapsedRealtime()
                        readLoop(stream.input, required = false)
                    } catch (e: Exception) {
                        if (!ended.get()) end("read failed: ${e.message}", closeSocket = true)
                    } finally { stream.release() }
                }, "sill-quic-reader").apply { isDaemon = true; priority = Thread.MAX_PRIORITY }.start()
            }
        } catch (e: Exception) {
            if (!ended.get()) end("QUIC connection ended: ${e.message}", closeSocket = true)
        }
    }

    private fun tick() {
        if (ended.get()) return
        if (conn.isQuic && !decodedFirst.get() && firstPicture.expired(SystemClock.elapsedRealtime())) {
            end(NO_QUIC_FRAME, closeSocket = true)
            return
        }
        send(Kind.PING, Payloads.ping(monotonic()))
        val limit = maxOf(6_000L, 4L * worstRecentRttMs)
        val silent = SystemClock.elapsedRealtime() - lastReceivedAt
        if (silent > limit) end("connection silent for ${silent / 1000} s", closeSocket = true)
    }

    /** Coming back to the foreground: the silence while away (no reads) is not the Mac's. */
    fun resetLiveness() { lastReceivedAt = SystemClock.elapsedRealtime() }

    private fun closeSecond() {
        if (ended.get()) return
        val stats: LinkStats
        val maxGap: Long
        val stallMs: Long
        synchronized(lock) {
            val a = ages.sorted(); val r = rtts.sorted()
            stats = LinkStats(
                fps = frames,
                frameAgeMs = if (a.isEmpty()) -1 else a[a.size / 2],
                frameAgeMaxMs = a.lastOrNull() ?: -1,
                rttMs = if (r.isEmpty()) -1 else r[r.size / 2],
                rttMaxMs = r.lastOrNull() ?: -1,
            )
            if (r.isNotEmpty()) worstRecentRttMs = r.last()
            maxGap = maxFrameGapMs; maxFrameGapMs = 0
            stallMs = stall.second(SystemClock.elapsedRealtime())
            frames = 0; ages.clear(); rtts.clear()
        }
        lastStats = stats
        val video = if (datagramVideo) runCatching { conn.videoCounters() }.getOrNull() else null
        if (video != null) {
            val gen3 = if (video.size >= 11) " nacks ${video[7]} recov ${video[8]} keyEnd ${video[9]} waitMs ${video[10]}" else ""
            Log.i("SillQuic", "video: completed ${video[0]} parity ${video[1]} lost ${video[2]} expected ${video[3]} received ${video[4]} maxGapMs $maxGap stallMs $stallMs reports ${video[5]} fbBytes ${video[6]}$gen3")
        } else if (BuildConfig.DEBUG) {
            // TEST ONLY: the same device-side stall measure on TCP or QUIC generation 1, for comparison.
            Log.i("SillQuic", "video: ${transport.lowercase()} maxGapMs $maxGap stallMs $stallMs")
        }
        // TEST ONLY (debug builds): one line per generation 3 wait that ended.
        if (BuildConfig.DEBUG && datagramVideo) runCatching { conn.videoWaits() }.getOrNull()?.let { w ->
            for (i in 0 until w.size / 3) Log.i("SillQuic", "wait: loss ${w[3 * i]} ended ${if (w[3 * i + 1] == 1L) "recovery" else "keyframe"} after ${w[3 * i + 2]} ms")
        }
        val loss = video?.let { if (it[3] == 0L) 0.0 else (100.0 * (it[3] - it[4]) / it[3]).coerceIn(0.0, 100.0) }
        val sound = runCatching(soundStats).getOrNull()
        sendJson(Kind.CLIENT_STATS, Payloads.clientStats(
            stats.fps, stats.frameAgeMs, stats.rttMs, deviceLabel, stats.frameAgeMaxMs, stats.rttMaxMs,
            audioBehindMs = sound?.first, audioLate = sound?.second, videoLoss = loss,
        ))
        listener.onStats(this, stats)
    }

    companion object {
        const val NO_QUIC_FRAME = "QUIC: no video frame completed in 3 s"
        private const val TAG = "Sill"
        private val POISON = QuicInput.Record(ByteArray(0))
        fun monotonic(): Double = SystemClock.elapsedRealtimeNanos() / 1e9
    }
}

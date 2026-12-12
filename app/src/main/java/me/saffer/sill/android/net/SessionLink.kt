package me.saffer.sill.android.net

import android.os.SystemClock
import me.saffer.sill.android.crypto.DeviceIdentity
import me.saffer.sill.android.crypto.TlsConnection
import me.saffer.sill.android.protocol.QuicChannels
import java.io.BufferedOutputStream
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.atomic.AtomicBoolean

/** The session's byte streams. TCP retains its one buffered writer and its exact wire bytes. */
interface SessionLink {
    val host: String
    /** TCP address (also for lastWorked), even when QUIC uses a different UDP port. */
    val port: Int
    val macFingerprint: ByteArray
    val isQuic: Boolean
    val control: InputStream
    fun output(channel: Int): OutputStream
    fun accept(): HostStream
    fun close()
    fun stats(): LongArray? = null
    fun readVideo(): ByteArray? = null
    fun videoCounters(): LongArray? = null
    fun setVideoGeneration(generation: Int) {}
    fun videoWaits(): LongArray? = null
    fun sendDatagram(bytes: ByteArray) {}
}

class HostStream(val input: InputStream, val release: () -> Unit) {
    /** Read on this stream's own reader; a slow preface never stalls the acceptor. */
    val channel: Int by lazy { input.read() }
}

class TcpLink(private val tls: TlsConnection) : SessionLink {
    override val host get() = tls.host
    override val port get() = tls.port
    override val macFingerprint get() = tls.macFingerprint
    override val isQuic = false
    override val control get() = tls.socket.inputStream
    override fun output(channel: Int) = BufferedOutputStream(tls.socket.outputStream, 64 * 1024)
    override fun accept(): HostStream = error("TCP has one reader")
    override fun close() = tls.socket.close()
}

class QuicLink private constructor(
    private val handle: Long, override val host: String, override val port: Int,
    override val macFingerprint: ByteArray, private val controlID: Long, private val inputID: Long,
) : SessionLink {
    private val closed = AtomicBoolean(false)
    override val isQuic = true
    override val control = input(controlID)
    private fun input(stream: Long) = object : InputStream() {
        override fun read(): Int {
            val b = ByteArray(1)
            return if (read(b, 0, 1) < 0) -1 else b[0].toInt() and 255
        }
        override fun read(b: ByteArray, off: Int, len: Int): Int {
            if (len == 0) return 0
            val bytes = QuicNative.read(handle, stream, len) ?: return -1
            bytes.copyInto(b, off)
            return bytes.size
        }
    }
    override fun output(channel: Int) = object : OutputStream() {
        val stream = if (channel == QuicChannels.INPUT) inputID else controlID
        override fun write(b: Int) = write(byteArrayOf(b.toByte()))
        override fun write(b: ByteArray, off: Int, len: Int) {
            QuicNative.write(handle, stream, if (off == 0 && len == b.size) b else b.copyOfRange(off, off + len))
        }
    }
    override fun accept(): HostStream {
        val stream = QuicNative.accept(handle)
        // Session runs this on a new reader, so even a delayed channel byte cannot hold up accepts.
        return HostStream(input(stream)) { QuicNative.releaseStream(handle, stream) }
    }
    override fun stats(): LongArray = QuicNative.stats(handle)
    override fun readVideo(): ByteArray? = QuicNative.readVideo(handle)
    override fun videoCounters(): LongArray = QuicNative.videoCounters(handle)
    override fun setVideoGeneration(generation: Int) = QuicNative.setVideoGeneration(handle, generation)
    override fun videoWaits(): LongArray = QuicNative.videoWaits(handle)
    override fun sendDatagram(bytes: ByteArray) = QuicNative.sendDatagram(handle, bytes)
    override fun close() { if (closed.compareAndSet(false, true)) QuicNative.close(handle) }

    companion object {
        fun dial(endpoint: Endpoint, udpPort: Int, pin: ByteArray, timeoutMs: Int, cancellation: DialCancellation): QuicLink {
            val deadline = SystemClock.elapsedRealtime() + timeoutMs
            fun remaining(): Int {
                val ms = deadline - SystemClock.elapsedRealtime()
                if (ms <= 0) throw QuicException("timeout: QUIC dial")
                return ms.toInt()
            }
            val handle = QuicNative.create()
            val cancel = cancellation.register { QuicNative.close(handle) }
            try {
                val identity = DeviceIdentity.get()
                QuicNative.connect(handle, endpoint.host, udpPort, QuicNative.ALPN, pin,
                    identity.certificate.encoded, QuicSigner(identity), remaining(), 6_000)
                val control = QuicNative.open(handle, QuicChannels.CONTROL, remaining())
                val input = QuicNative.open(handle, QuicChannels.INPUT, remaining())
                cancellation.check()
                return QuicLink(handle, endpoint.host, endpoint.port, pin, control, input)
            } catch (e: Throwable) {
                QuicNative.close(handle)
                throw e
            } finally { cancel() }
        }
    }
}

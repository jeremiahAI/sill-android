package me.saffer.sill.android.net

import me.saffer.sill.android.crypto.DeviceIdentity
import java.io.IOException
import java.security.Signature

/** Native failures keep their category across JNI; no reflection-based object construction. */
class QuicException(message: String) : IOException(message) {
    enum class Reason { TIMEOUT, REFUSED, PIN_MISMATCH, OTHER }
    val reason = when (message.substringBefore(':')) {
        "timeout" -> Reason.TIMEOUT
        "refused" -> Reason.REFUSED
        "pin" -> Reason.PIN_MISMATCH
        else -> Reason.OTHER
    }
}

/** Held globally by rustls until its connection closes. The private key stays in Android Keystore. */
class QuicSigner(private val identity: DeviceIdentity) {
    fun sign(message: ByteArray): ByteArray = Signature.getInstance("SHA256withECDSA").run {
        initSign(identity.privateKey); update(message); sign()
    }
}

/** All I/O blocks the calling app thread, never the UI. close is safe concurrently with every call. */
object QuicNative {
    const val ALPN = "sill-quic/1"
    init { System.loadLibrary("sillquic") }
    @JvmStatic external fun create(): Long
    @JvmStatic external fun connect(handle: Long, host: String, port: Int, alpn: String, pin: ByteArray,
        certDer: ByteArray, signer: QuicSigner, timeoutMs: Int, idleMs: Int)
    @JvmStatic external fun open(handle: Long, channel: Int, timeoutMs: Int): Long
    /** Returns a stream handle. Its first byte is consumed on its reader thread, not the acceptor. */
    @JvmStatic external fun accept(handle: Long): Long
    /** Up to max bytes; null is a clean FIN. MessageReader builds read-exact with byte liveness. */
    @JvmStatic external fun read(handle: Long, stream: Long, max: Int): ByteArray?
    @JvmStatic external fun write(handle: Long, stream: Long, bytes: ByteArray)
    /** RTT ms, UDP bytes sent/received, packets lost/sent. No per-second logging. */
    @JvmStatic external fun stats(handle: Long): LongArray
    /** null = 5ms poll timeout, empty = keyframe request, otherwise token/ref + StreamMessages. */
    @JvmStatic external fun readVideo(handle: Long): ByteArray?
    /** Completed, rebuilt by parity, lost, data expected, data received, feedback reports, feedback bytes; resets the interval. */
    @JvmStatic external fun videoCounters(handle: Long): LongArray
    /** The negotiated generation; 3 turns on nacks, the version 2 report and recovery frames. */
    @JvmStatic external fun setVideoGeneration(handle: Long, generation: Int)
    /** Generation 3 waits ended since the last call: [loss frame, 1 recovery / 0 keyframe, wait ms] each. */
    @JvmStatic external fun videoWaits(handle: Long): LongArray
    @JvmStatic external fun sendDatagram(handle: Long, bytes: ByteArray)
    @JvmStatic external fun releaseStream(handle: Long, stream: Long)
    @JvmStatic external fun close(handle: Long)
}

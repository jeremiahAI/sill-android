package me.saffer.sill.android.net

import me.saffer.sill.android.crypto.DialException
import me.saffer.sill.android.protocol.ConnectionMode

/** Pure error policy shared by the transport race and its caller. */
object TransportErrors {
    fun normalize(error: Throwable, host: String): Throwable = when {
        error is LinkageError -> QuicException("other: QUIC native library unavailable").apply { initCause(error) }
        error is QuicException && error.reason == QuicException.Reason.PIN_MISMATCH ->
            DialException(DialException.Reason.WRONG_MAC, "The Mac at $host isn’t the one this device paired with.", error)
        else -> error
    }

    fun prefer(previous: Throwable?, next: Throwable): Throwable = when {
        previous is DialException && previous.reason == DialException.Reason.WRONG_MAC -> previous
        next is DialException -> next
        previous == null -> next
        else -> previous
    }
}

/** One forced TCP reconnect after a broken QUIC session, then Automatic may try QUIC again. */
class TcpFallback {
    private var mac: String? = null
    fun force(macID: String) { mac = macID }
    fun clear() { mac = null }
    fun consume(macID: String, reconnecting: Boolean, mode: ConnectionMode.Mode): ConnectionMode.Mode {
        val forced = mac == macID
        if (forced) clear()
        return if (forced && reconnecting && mode == ConnectionMode.Mode.AUTO) ConnectionMode.Mode.TCP else mode
    }
}

/** A route starts its transport offsets together, including when advanced before its 1 s slot. */
class RouteSchedule(attempts: List<List<ConnectionMode.Attempt>>, started: Long) {
    data class Pending(val route: Int, val attempt: ConnectionMode.Attempt, var at: Long)
    private val pending = attempts.flatMapIndexed { route, jobs ->
        jobs.map { Pending(route, it, started + route * 1_000L + it.afterMs) }
    }.toMutableList()
    fun due(now: Long): List<Pending> = pending.filter { it.at <= now }.also { pending.removeAll(it.toSet()) }
    val nextAt get() = pending.minOfOrNull { it.at }
    fun failed(route: Int, transport: ConnectionMode.Transport, activeRoutes: Set<Int>, now: Long) {
        // A known QUIC failure offers no reason to defer the same address's TCP attempt.
        if (transport == ConnectionMode.Transport.QUIC) {
            pending.filter { it.route == route && it.attempt.transport == ConnectionMode.Transport.TCP }.forEach { it.at = now }
        }
        if (activeRoutes.isNotEmpty() || pending.any { it.route == route }) return
        val next = pending.minByOrNull { it.at } ?: return
        val base = pending.filter { it.route == next.route }.minOf { it.at - it.attempt.afterMs }
        // Later addresses keep their one-second spacing from the newly advanced route too.
        if (base > now) pending.filter { it.route >= next.route }.forEach { it.at -= base - now }
    }
}

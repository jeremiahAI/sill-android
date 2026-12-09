package me.saffer.sill.android.net

import android.os.SystemClock
import android.util.Log
import me.saffer.sill.android.crypto.DialException
import me.saffer.sill.android.crypto.Tls
import me.saffer.sill.android.protocol.ConnectionMode
import java.io.InterruptedIOException
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/** A dial owns every socket/endpoint until ownership passes to the session. Registration and
 * cancellation share a lock: a late resource is closed too, including a late successful handshake. */
class DialCancellation {
    private val lock = Any()
    private var cancelled = false
    private val actions = LinkedHashSet<() -> Unit>()
    fun register(close: () -> Unit): () -> Unit {
        synchronized(lock) { if (cancelled) runCatching(close) else actions.add(close) }
        return { synchronized(lock) { actions.remove(close); Unit } }
    }
    fun check() { synchronized(lock) { if (cancelled) throw InterruptedIOException("dial cancelled") } }
    fun cancel() {
        val close = synchronized(lock) { cancelled = true; actions.toList().also { actions.clear() } }
        close.forEach { runCatching(it) }
    }
}

data class DialRoute(val endpoint: Endpoint, val kind: String, val quicPort: Int?, val home: Boolean)
data class TransportReady(val link: SessionLink, val route: String, val startedAt: Long)

/** Session dials only; pairing still calls Dialer.dial. One race covers addresses and transports.
 * A route's cancelled QUIC attempt when TCP wins counts once as a failure: UDP-blocked networks
 * incur the race delay twice, then use TCP directly until that route's retry is due. */
object TransportDialer {
    private data class Job(val index: Int, val route: DialRoute, val attempt: ConnectionMode.Attempt)
    private data class Answer(val job: Job, val result: Result<SessionLink>, val release: (() -> Unit)?)

    fun dial(routes: List<DialRoute>, mode: ConnectionMode.Mode, pin: ByteArray?, memory: Map<String, ConnectionMode.Memory>,
        cancellation: DialCancellation, outcome: (String, Boolean) -> Unit): TransportReady {
        require(routes.isNotEmpty())
        val started = SystemClock.elapsedRealtime()
        val wall = System.currentTimeMillis()
        val plans = routes.map { route ->
            ConnectionMode.plan(mode, ConnectionMode.Hint(route.quicPort.takeIf { pin != null }, route.kind, route.home),
                memory[route.kind] ?: ConnectionMode.Memory(), wall).attempts
        }
        val schedule = RouteSchedule(plans, started)
        if (plans.all { it.isEmpty() }) throw QuicException("other: no QUIC offer")
        if (plans.flatten().all { it.transport == ConnectionMode.Transport.TCP }) {
            try {
                val tcp = Dialer.dial(routes.map { it.endpoint }, Tls.SESSION_ALPN, pin, cancellation = cancellation)
                Log.i("Sill", "transport: tcp ready in ${SystemClock.elapsedRealtime() - started} ms (race: TCP only)")
                return TransportReady(TcpLink(tcp), routes.first { it.endpoint.host == tcp.host && it.endpoint.port == tcp.port }.kind, started)
            } finally { cancellation.cancel() }
        }
        val answers = LinkedBlockingQueue<Answer>()
        val active = LinkedHashMap<Job, DialCancellation>()
        val observed = HashMap<String, Boolean>()
        val detach = ArrayList<() -> Unit>()
        var best: Throwable? = null
        var race = ""
        fun record(route: String, success: Boolean) {
            if (observed[route] == null || success && observed[route] == false) {
                observed[route] = success
                outcome(route, success)
            }
        }
        fun start(job: Job) {
            val child = DialCancellation()
            active[job] = child
            detach += cancellation.register { child.cancel() }
            Thread({
                var release: (() -> Unit)? = null
                val result = runCatching {
                    child.check()
                    val link: SessionLink = when (job.attempt.transport) {
                        ConnectionMode.Transport.TCP -> TcpLink(Tls.dial(job.route.endpoint.host, job.route.endpoint.port,
                            Tls.SESSION_ALPN, pin, job.attempt.timeoutMs, cancellation = child))
                        ConnectionMode.Transport.QUIC -> QuicLink.dial(job.route.endpoint, job.route.quicPort!!, pin!!,
                            job.attempt.timeoutMs, child)
                    }
                    release = child.register { link.close() }
                    child.check()
                    link
                }
                answers.offer(Answer(job, result.recoverCatching { throw TransportErrors.normalize(it, job.route.endpoint.host) }, release))
            }, "sill-${job.attempt.transport.raw}-dial").apply { isDaemon = true }.start()
        }
        try {
            while (true) {
                cancellation.check()
                val now = SystemClock.elapsedRealtime()
                if (now - started >= 20_000) throw best ?: DialException(DialException.Reason.TIMEOUT, "The Mac didn’t answer.")
                schedule.due(now).forEach { start(Job(it.route, routes[it.route], it.attempt)) }
                if (active.isEmpty() && schedule.nextAt == null) throw best ?: QuicException("other: no connection")
                val delay = minOf(50L, (schedule.nextAt ?: (now + 50)) - now).coerceAtLeast(1)
                val answer = answers.poll(delay, TimeUnit.MILLISECONDS) ?: continue
                active.remove(answer.job)
                val job = answer.job
                val link = answer.result.getOrNull()
                val elapsed = SystemClock.elapsedRealtime() - started
                race += "${job.attempt.transport.raw}@${job.route.kind} ${if (link == null) "failed" else "ready"} ${elapsed}ms; "
                if (link != null) {
                    // Keep winner ownership registered until this point; cancellation closes every
                    // other attempt now, rather than waiting for their dial timeouts to finish.
                    cancellation.check()
                    answer.release?.invoke()
                    if (link.isQuic) record(job.route.kind, true)
                    active.keys.filter { !link.isQuic && it.attempt.transport == ConnectionMode.Transport.QUIC }.forEach {
                        record(it.route.kind, false)
                        race += "quic@${it.route.kind} cancelled; "
                    }
                    Log.i("Sill", "transport: ${if (link.isQuic) "quic" else "tcp"} ready in $elapsed ms (race: ${race.trim()})")
                    return TransportReady(link, job.route.kind, started)
                }
                val error = answer.result.exceptionOrNull()!!
                if (job.attempt.transport == ConnectionMode.Transport.QUIC) record(job.route.kind, false)
                best = TransportErrors.prefer(best, error)
                schedule.failed(job.index, job.attempt.transport, active.keys.map { it.index }.toSet(), SystemClock.elapsedRealtime())
            }
        } finally {
            // Includes jobs whose result is queued and no longer read. The winner alone detached.
            cancellation.cancel()
            detach.forEach { it() }
        }
    }
}

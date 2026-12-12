package me.saffer.sill.android.net

/** Device-side stall time: ms during which the gap since the last frame handed to the decoder
 * exceeded [thresholdMs], counted from [thresholdMs] on, read once a second. Times are
 * elapsedRealtime ms. Not thread-safe (Session holds its lock). */
class StallMeter(private val thresholdMs: Long = 100) {
    private var last: Long? = null
    private var accountedTo = 0L
    private var acc = 0L
    private fun accrue(now: Long) {
        val l = last ?: return
        val from = maxOf(l + thresholdMs, accountedTo)
        if (now > from) acc += now - from
        accountedTo = maxOf(accountedTo, now)
    }
    fun frame(now: Long) { accrue(now); last = now; accountedTo = now }
    /** The stall ms since the previous read. */
    fun second(now: Long): Long { accrue(now); return acc.also { acc = 0 } }
}

package me.saffer.sill.android.protocol

/** First-picture deadline, armed by this session's parameter sets, never by connecting or selecting.
 * Control and video have no delivery order. Keep a newer video offer across a delayed idle list,
 * but do not time out while the host says it is locked/idle. All times are supplied by the caller. */
class FirstPicture {
    private var parameters: Double? = null
    private var stoppedAt = Double.NEGATIVE_INFINITY
    private var allowed = true
    private var armedAt: Long? = null
    private var decoded = false

    @Synchronized fun parameters(stamp: Double, now: Long) {
        if (!stamp.isFinite()) return
        parameters = maxOf(parameters ?: Double.NEGATIVE_INFINITY, stamp)
        arm(now)
    }
    @Synchronized fun window(list: WindowList, stamp: Double, now: Long) {
        allowed = list.locked != true && list.active != StreamSource.None
        if (!allowed) {
            if (stamp.isFinite()) stoppedAt = maxOf(stoppedAt, stamp)
            armedAt = null
        } else arm(now)
    }
    private fun arm(now: Long) {
        if (!decoded && allowed && (parameters ?: Double.NEGATIVE_INFINITY) > stoppedAt && armedAt == null) armedAt = now
    }
    @Synchronized fun decoded() { decoded = true; armedAt = null }
    @Synchronized fun expired(now: Long): Boolean = armedAt?.let { now - it >= ConnectionMode.FIRST_FRAME_MS } == true
}

/** A keyframe may beat the unlock WindowList on QUIC. Compare host timestamps against the last
 * covered list so a previous picture cannot dismiss the next cover. Owned by one session. */
class WindowVideoOrder {
    private var coveredAt = Double.NEGATIVE_INFINITY
    private var keyframeAt = Double.NEGATIVE_INFINITY
    fun keyframe(stamp: Double) { if (stamp.isFinite()) keyframeAt = maxOf(keyframeAt, stamp) }
    fun window(was: LockedMac.Shade?, list: WindowList, stamp: Double): LockedMac.Shade? {
        val why = LockedMac.why(list)
        val view = LockedMac.view(list)
        if (LockedMac.covers(why, view) && stamp.isFinite()) coveredAt = maxOf(coveredAt, stamp)
        val next = LockedMac.shade(was, why, view)
        return afterFrame(next)
    }
    fun afterFrame(was: LockedMac.Shade?): LockedMac.Shade? =
        LockedMac.shadeAfterFrame(was, keyframeAt > coveredAt)
}

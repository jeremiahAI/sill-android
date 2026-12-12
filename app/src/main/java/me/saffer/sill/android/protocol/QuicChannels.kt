package me.saffer.sill.android.protocol

/** Mirrors the host's QUICChannels.swift: ONE channel byte per stream. Generation 1
 * keeps unchanged StreamMessages; generation 2 adds datagram video and sequenced input;
 * generation 3 adds nacks, decoded acks and LTR recovery frames.
 * A receiver routes by message kind, accepting any kind on any host stream. */
object QuicChannels {
    const val GENERATION = 3
    const val CONTROL = 1
    const val INPUT = 2
    const val AUDIO = 3
    const val BULK = 4
    const val VIDEO = 5
    fun toHost(kind: Int): Int = when (kind) {
        Kind.INPUT, Kind.GESTURE, Kind.NEXT_DISPLAY -> INPUT
        else -> CONTROL
    }
    fun toDevice(kind: Int, audioType: Int? = null): Int = when (kind) {
        Kind.PARAMETER_SETS, Kind.FRAME -> VIDEO
        Kind.THUMBNAIL, Kind.APP_ICON, Kind.APP_LIST -> BULK
        Kind.AUDIO -> if (audioType == 2) AUDIO else CONTROL
        else -> CONTROL
    }
}

package me.saffer.sill.android

import me.saffer.sill.android.net.StallMeter
import org.junit.Assert.assertEquals
import org.junit.Test

class StallMeterTest {
    @Test fun countsOnlyTheGapPastOneHundredMsSplitAcrossSeconds() {
        val m = StallMeter()
        assertEquals(0, m.second(500)) // nothing handed on yet
        m.frame(1000); m.frame(1016); m.frame(1116) // 100 ms gap: not over
        assertEquals(0, m.second(1200))
        m.frame(1500) // a 384 ms gap: 284 ms over the 100
        assertEquals(284, m.second(1600))
        m.frame(1700)
        assertEquals(100, m.second(1750)) // 1500 to 1700: 100 ms over
        assertEquals(250, m.second(2050)) // still stalled at the read: counted to the read
        m.frame(2100)
        assertEquals(50, m.second(2200))
    }
}

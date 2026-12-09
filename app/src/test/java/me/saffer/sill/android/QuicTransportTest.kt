package me.saffer.sill.android

import me.saffer.sill.android.crypto.MacId
import me.saffer.sill.android.net.DialCancellation
import me.saffer.sill.android.net.SavedMac
import me.saffer.sill.android.net.QuicException
import me.saffer.sill.android.net.TransportErrors
import me.saffer.sill.android.net.TcpFallback
import me.saffer.sill.android.net.RouteSchedule
import me.saffer.sill.android.crypto.DialException
import me.saffer.sill.android.client.KeyframeRecovery
import me.saffer.sill.android.protocol.FirstPicture
import me.saffer.sill.android.protocol.WindowVideoOrder
import me.saffer.sill.android.protocol.LockedMac
import me.saffer.sill.android.protocol.ConnectionMode
import me.saffer.sill.android.protocol.ConnectionMode.Mode
import me.saffer.sill.android.protocol.ConnectionMode.Transport
import me.saffer.sill.android.protocol.Kind
import me.saffer.sill.android.protocol.MacAddress
import me.saffer.sill.android.protocol.MacInfo
import me.saffer.sill.android.protocol.Payloads
import me.saffer.sill.android.protocol.QuicChannels
import me.saffer.sill.android.protocol.WindowList
import me.saffer.sill.android.protocol.Wire
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import java.io.InterruptedIOException

class QuicTransportTest {
    private val away = ConnectionMode.Hint(7455, "vpn")
    private val empty = ConnectionMode.Memory()
    private fun plan(mode: Mode = Mode.AUTO, hint: ConnectionMode.Hint = away,
        memory: ConnectionMode.Memory = empty, now: Long = 0) = ConnectionMode.plan(mode, hint, memory, now).attempts

    @Test fun oldHostAndFirstAwayConnectUseTcpWithoutDelay() {
        val attempts = plan(hint = away.copy(port = null))
        assertEquals(listOf(Transport.TCP), attempts.map { it.transport })
        assertEquals(0L, attempts.single().afterMs)
    }
    @Test fun hostWithQuicOffUsesTcp() {
        assertEquals(Transport.TCP, plan(hint = ConnectionMode.Hint(null, "lan")).single().transport)
    }
    @Test fun udpBlockedAndStaleHintsStartTcpAt250AndBoundQuic() {
        assertEquals(listOf(Transport.QUIC, Transport.TCP), plan().map { it.transport })
        assertEquals(listOf(0L, 250L), plan().map { it.afterMs })
        assertEquals(1500, plan().first().timeoutMs)
    }
    @Test fun homeRaceUses100ms() {
        assertEquals(100L, plan(hint = ConnectionMode.Hint(7455, "lan")).last().afterMs)
        // A saved LAN address without a current home listing is still an away dial.
        assertEquals(250L, plan(hint = ConnectionMode.Hint(7455, "lan", home = false)).last().afterMs)
    }
    @Test fun tcpModeNeverTriesUdpEvenWithHint() {
        assertEquals(listOf(Transport.TCP), plan(Mode.TCP).map { it.transport })
    }
    @Test fun quicModeNeverFallsBackEvenInBackoff() {
        val failed = ConnectionMode.failed(ConnectionMode.failed(empty, 0), 1)
        assertEquals(listOf(Transport.QUIC), plan(Mode.QUIC, memory = failed).map { it.transport })
        assertTrue(plan(Mode.QUIC, hint = away.copy(port = null)).isEmpty())
    }
    @Test fun invalidPortsDoNotCreateUdpAttempts() {
        listOf(-1, 0, 65536).forEach { p -> assertEquals(Transport.TCP, plan(hint = away.copy(port = p)).single().transport) }
    }
    @Test fun twoFailuresSuppressRetryForTenMinutes() {
        val one = ConnectionMode.failed(empty, 100)
        assertEquals(2, plan(memory = one, now = 101).size)
        val two = ConnectionMode.failed(one, 200)
        assertEquals(2, two.failures)
        assertEquals(600_200L, two.retryAt)
        assertEquals(Transport.TCP, plan(memory = two, now = two.retryAt - 1).single().transport)
        assertEquals(Transport.QUIC, plan(memory = two, now = two.retryAt).first().transport)
    }
    @Test fun backoffDoublesAndCapsAt24Hours() {
        var memory = ConnectionMode.failed(ConnectionMode.failed(empty, 0), 0)
        var expected = 600_000L
        repeat(20) {
            assertEquals(expected, memory.backoffMs)
            val now = memory.retryAt
            memory = ConnectionMode.failed(memory, now)
            expected = (expected * 2).coerceAtMost(86_400_000L)
            assertEquals(now + expected, memory.retryAt)
        }
        assertEquals(86_400_000L, memory.backoffMs)
    }
    @Test fun oneSuccessClearsAllBackoff() {
        assertEquals(empty, ConnectionMode.succeeded())
        assertEquals(2, plan(memory = ConnectionMode.succeeded()).size)
    }
    @Test fun memoryIsIndependentForEachRoute() {
        val failed = ConnectionMode.failed(ConnectionMode.failed(empty, 0), 0)
        val memories = mapOf("vpn" to failed)
        assertEquals(1, plan(memory = memories["vpn"]!!, now = 1).size)
        assertEquals(2, plan(hint = ConnectionMode.Hint(7455, "internet"), memory = memories["internet"] ?: empty, now = 1).size)
        assertEquals(2, plan(hint = ConnectionMode.Hint(7455, "lan"), memory = memories["lan"] ?: empty, now = 1).size)
    }
    @Test fun modeValuesAndExactCopy() {
        assertEquals(Mode.AUTO, ConnectionMode.stored(null))
        assertEquals(Mode.AUTO, ConnectionMode.stored("bad"))
        Mode.entries.forEach { assertEquals(it, ConnectionMode.stored(it.raw)) }
        assertEquals(listOf("Automatic", "QUIC", "TCP"), Mode.entries.map { it.title })
        assertEquals("Uses QUIC when it can, TCP when it can't", Mode.AUTO.helper)
        assertEquals("Recovers faster on weak Wi-Fi and mobile data", Mode.QUIC.helper)
        assertEquals("Works on networks that block QUIC", Mode.TCP.helper)
        assertEquals("Couldn’t reach Studio over QUIC. This network may block it.", ConnectionMode.failure("Studio"))
        assertEquals("Update Sill on Studio to use QUIC.", ConnectionMode.unavailable("Studio", false))
        assertEquals("QUIC is turned off on Studio.", ConnectionMode.unavailable("Studio", true))
        assertEquals("Applies the next time you connect.", ConnectionMode.NEXT_CONNECT)
    }
    @Test fun everyKindRoutesByTheGenerationOneContract() {
        for (kind in 0..255) {
            val device = if (kind in listOf(8, 28, 47)) 2 else 1
            val host = when (kind) { 0, 1 -> 5; 3, 4, 5 -> 4; else -> 1 }
            assertEquals("device kind $kind", device, QuicChannels.toHost(kind))
            assertEquals("host kind $kind", host, QuicChannels.toDevice(kind))
        }
        assertEquals(3, QuicChannels.toDevice(43, 2))
        assertEquals(1, QuicChannels.toDevice(43, 1))
        assertEquals(1, QuicChannels.toDevice(43, 99))
        assertEquals(listOf(1, 2, 3, 4, 5), listOf(QuicChannels.CONTROL, QuicChannels.INPUT, QuicChannels.AUDIO, QuicChannels.BULK, QuicChannels.VIDEO))
    }
    private fun mac() = SavedMac(MacId.make(ByteArray(32)), ByteArray(32), "Studio", null, 7455,
        listOf(MacAddress("studio.ts.net", 7455, "vpn", "tailscale")), listOf("studio.ts.net"), 1.0, null, 1.0, null)
    @Test fun oldSavedMacStillLoadsAndRoundTrips() {
        val json = mac().toJson().apply { remove("quicPort"); remove("quicMemory"); remove("quicGeneration") }
        val loaded = SavedMac.fromJson(json)!!
        assertEquals(mac(), loaded)
        assertNull(loaded.quicPort)
        assertTrue(loaded.quicMemory.isEmpty())
    }
    @Test fun savedPortAndAllRouteMemoriesRoundTrip() {
        val saved = mac().copy(quicPort = 47461, quicGeneration = 1, quicMemory = mapOf(
            "lan" to ConnectionMode.Memory(2, 600_100L, 600_000L),
            "vpn" to ConnectionMode.Memory(12, 86_400_100L, 86_400_000L), "internet" to empty))
        assertEquals(saved, SavedMac.fromJson(JSONObject(saved.toJson().toString())))
    }
    @Test fun signedInfoPortIsOptionalAndAnAbsentHintClearsIt() {
        val old = """{"macID":"0000000000000000","name":"Studio","remotePort":7455,"issuedAt":2}"""
        assertNull(MacInfo.parse(old.toByteArray())!!.quicPort)
        val fresh = JSONObject(old).put("quicPort", 47461).toString()
        assertEquals(47461, MacInfo.parse(fresh.toByteArray())!!.quicPort)
        val saved = mac().copy(quicPort = 47461)
        assertNull(saved.copy(quicPort = MacInfo.parse(old.toByteArray())!!.quicPort).quicPort)
    }
    @Test fun windowOfferIsOptional() {
        assertNull(WindowList.parse("{}".toByteArray())!!.quic)
        assertEquals(1, WindowList.parse("""{"quic":1}""".toByteArray())!!.quic)
    }
    @Test fun helloWithoutQuicIsByteIdenticalAndOptionalGenerationIsAdditive() {
        val baseline = JSONObject().put("appVersion", "0.6.2").put("build", "1").put("protocol", 1).put("device", "Tab").toString()
        val old = Payloads.hello("0.6.2", "1", "Tab")
        assertArrayEquals(baseline.toByteArray(), old.toByteArray())
        val current = Payloads.hello("0.6.2", "1", "Tab", quic = 1)
        val json = JSONObject(current)
        assertEquals(1, json.remove("quic"))
        assertEquals(baseline, json.toString())
        assertArrayEquals(Wire.encode(Kind.HELLO, baseline.toByteArray(), timestamp = 10.0),
            Wire.encode(Kind.HELLO, old.toByteArray(), timestamp = 10.0))
    }
    @Test fun cancellationClosesCurrentAndLateResourcesExactlyOnce() {
        val cancellation = DialCancellation()
        var closed = 0
        cancellation.register { closed++ }
        val winner = cancellation.register { closed += 100 }
        winner()
        cancellation.cancel(); cancellation.cancel()
        cancellation.register { closed++ }
        assertEquals(2, closed)
        try { cancellation.check(); fail("cancelled dial continued") } catch (_: InterruptedIOException) { }
    }

    private fun window(active: Boolean = true, locked: Boolean = false, otherUser: Boolean = false) =
        WindowList.parse("""{"active":${if (active) """{"desktop":{}}""" else """{"none":{}}"""},"locked":$locked,"offConsole":$otherUser}""".toByteArray())!!

    @Test fun connectingOrAnActiveCatalogAloneNeverStartsPictureDeadline() {
        val picture = FirstPicture()
        assertFalse(picture.expired(100_000))
        picture.window(window(), 1.0, 100_000)
        assertFalse(picture.expired(200_000))
        picture.parameters(2.0, 200_000)
        assertFalse(picture.expired(202_999))
        assertTrue(picture.expired(203_000))
    }
    @Test fun lockedAndIdleSessionsNeverTimeOutEvenWithDelayedParameters() {
        listOf(window(locked = true), window(active = false)).forEach { list ->
            val picture = FirstPicture()
            picture.window(list, 10.0, 0)
            picture.parameters(9.0, 100)
            picture.parameters(11.0, 200)
            assertFalse(picture.expired(100_000))
        }
    }
    @Test fun parameterSetsCanBeatTheInitialActiveWindowList() {
        val picture = FirstPicture()
        picture.parameters(2.0, 100)
        picture.window(window(), 1.0, 200)
        assertFalse(picture.expired(3_099))
        assertTrue(picture.expired(3_100))
    }
    @Test fun unlockOfferCanArriveOnEitherStreamFirst() {
        for (videoFirst in listOf(true, false)) {
            val picture = FirstPicture()
            picture.window(window(locked = true), 1.0, 0)
            if (videoFirst) picture.parameters(3.0, 100)
            picture.window(window(), 2.0, 200)
            if (!videoFirst) picture.parameters(3.0, 200)
            assertFalse(picture.expired(3_199))
            assertTrue(picture.expired(3_200))
        }
    }
    @Test fun idleCancelsDeadlineAndOldParametersCannotRearmIt() {
        val picture = FirstPicture()
        picture.parameters(1.0, 0)
        picture.window(window(active = false), 2.0, 100)
        picture.window(window(), 3.0, 200)
        picture.parameters(1.0, 300)
        assertFalse(picture.expired(100_000))
        picture.parameters(4.0, 100_000)
        assertTrue(picture.expired(103_000))
    }
    @Test fun repeatedParametersDoNotPostponeDeadlineAndDecodedPictureCancelsIt() {
        val picture = FirstPicture()
        picture.parameters(1.0, 0)
        picture.parameters(2.0, 2_999)
        assertTrue(picture.expired(3_000))
        picture.decoded()
        picture.parameters(3.0, 4_000)
        assertFalse(picture.expired(100_000))
    }
    @Test fun decodedPictureBeforeDelayedControlNeverArmsDeadline() {
        val picture = FirstPicture()
        picture.parameters(2.0, 0)
        picture.decoded()
        picture.window(window(active = false), 1.0, 100)
        picture.window(window(), 3.0, 200)
        assertFalse(picture.expired(100_000))
    }
    @Test fun tcpDialReasonsWinRegardlessOfWhichTransportFailsFirst() {
        for (reason in DialException.Reason.entries) {
            val tcp = DialException(reason, "tcp")
            val quic = QuicException("timeout: QUIC handshake")
            assertSame(tcp, TransportErrors.prefer(quic, tcp))
            assertSame(tcp, TransportErrors.prefer(tcp, quic))
        }
    }
    @Test fun quicPinMismatchUsesTcpWrongMacHandling() {
        val error = TransportErrors.normalize(QuicException("pin: mismatch"), "studio") as DialException
        assertEquals(DialException.Reason.WRONG_MAC, error.reason)
        assertEquals("The Mac at studio isn’t the one this device paired with.", error.message)
        assertSame(error, TransportErrors.prefer(error, DialException(DialException.Reason.TIMEOUT, "timeout")))
    }
    @Test fun missingNativeLibraryAndFailedInitializationBecomeQuicFailures() {
        listOf(UnsatisfiedLinkError("missing .so"), NoClassDefFoundError("QuicNative"), LinkageError("ABI")).forEach { native ->
            val error = TransportErrors.normalize(native, "studio")
            assertTrue(error is QuicException)
            assertSame(native, error.cause)
            val tcp = DialException(DialException.Reason.REFUSED, "tcp")
            assertSame(tcp, TransportErrors.prefer(error, tcp))
        }
    }
    @Test fun forcedTcpReconnectIsConsumedOnceAndDoesNotAffectOtherMacs() {
        val fallback = TcpFallback()
        fallback.force("studio")
        assertEquals(Mode.AUTO, fallback.consume("laptop", true, Mode.AUTO))
        assertEquals(Mode.TCP, fallback.consume("studio", true, Mode.AUTO))
        assertEquals(Mode.AUTO, fallback.consume("studio", true, Mode.AUTO))
        fallback.force("studio"); fallback.clear()
        assertEquals(Mode.AUTO, fallback.consume("studio", true, Mode.AUTO))
    }
    @Test fun explicitModeAlwaysWinsOverForcedTcp() {
        for (mode in listOf(Mode.TCP, Mode.QUIC)) {
            val fallback = TcpFallback()
            fallback.force("studio")
            assertEquals(mode, fallback.consume("studio", true, mode))
            assertEquals(Mode.AUTO, fallback.consume("studio", true, Mode.AUTO))
        }
    }
    @Test fun bonjourOfferAppliesOnlyToHomeAndNeverMutatesSignedSavedPort() {
        val saved = mac().copy(quicPort = 7455)
        assertEquals(47461, ConnectionMode.routePort(true, 47461, saved.quicPort))
        assertEquals(7455, ConnectionMode.routePort(false, 47461, saved.quicPort))
        assertNull(ConnectionMode.routePort(true, null, saved.quicPort))
        assertEquals(7455, saved.quicPort)
        assertNull(ConnectionMode.routePort(false, 47461, null))
    }
    @Test fun turnedOffNoteUsesLiveSessionEvenWhenSavedOfferIsStale() {
        val saved = mac().copy(quicPort = 47461, quicGeneration = 1)
        assertEquals("QUIC is turned off on Studio.", ConnectionMode.unavailableNote(saved.name, null, saved.quicGeneration))
        assertNull(ConnectionMode.unavailableNote(saved.name, 1, saved.quicGeneration))
        assertEquals("Update Sill on Studio to use QUIC.", ConnectionMode.unavailableNote(saved.name, null, null))
    }
    @Test fun earlyRouteAdvanceRebasesBothTransportOffsets() {
        val schedule = RouteSchedule(listOf(plan(), plan(), plan()), 0)
        assertEquals(Transport.QUIC, schedule.due(0).single().attempt.transport)
        assertEquals(Transport.TCP, schedule.due(250).single().attempt.transport)
        schedule.failed(0, Transport.TCP, emptySet(), 260)
        assertEquals(1, schedule.due(260).single().route)
        assertEquals(510L, schedule.nextAt)
        assertTrue(schedule.due(509).isEmpty())
        assertEquals(Transport.TCP, schedule.due(510).single().attempt.transport)
        assertEquals(1_260L, schedule.nextAt)
        assertEquals(2, schedule.due(1_260).single().route)
    }
    @Test fun immediateQuicFailureStartsSameRouteTcpImmediately() {
        val schedule = RouteSchedule(listOf(plan(), plan()), 0)
        schedule.due(0)
        schedule.failed(0, Transport.QUIC, emptySet(), 1)
        assertEquals(Transport.TCP, schedule.due(1).single().attempt.transport)
        assertEquals(1_000L, schedule.nextAt)
        schedule.failed(0, Transport.TCP, emptySet(), 2)
        assertEquals(1, schedule.due(2).single().route)
        assertEquals(252L, schedule.nextAt)
        schedule.failed(1, Transport.QUIC, emptySet(), 3)
        assertEquals(Transport.TCP, schedule.due(3).single().attempt.transport)
        assertNull(schedule.nextAt)
    }
    @Test fun earlyAdvanceKeepsHomeDelayAndDoesNotAdvanceWhileAnotherDialIsActive() {
        val schedule = RouteSchedule(listOf(plan(), plan(hint = ConnectionMode.Hint(7455, "lan"))), 100)
        schedule.due(100)
        schedule.due(350)
        schedule.failed(0, Transport.TCP, setOf(0), 360)
        assertEquals(1_100L, schedule.nextAt)
        schedule.failed(0, Transport.QUIC, emptySet(), 370)
        assertEquals(1, schedule.due(370).single().route)
        assertEquals(470L, schedule.nextAt)
    }
    @Test fun unlockingKeyframeAndWindowListWorkInBothOrders() {
        for (videoFirst in listOf(true, false)) {
            val order = WindowVideoOrder()
            var shade = order.window(null, window(locked = true, otherUser = true), 10.0)
            assertTrue(shade is LockedMac.Shade.Locked)
            if (videoFirst) order.keyframe(12.0)
            shade = order.window(shade, window(), 11.0)
            if (!videoFirst) {
                assertEquals(LockedMac.Shade.Unlocking, shade)
                order.keyframe(12.0)
                shade = order.afterFrame(shade)
            }
            assertNull(shade)
        }
    }
    @Test fun previousStreamKeyframeCannotDismissANewerCover() {
        val order = WindowVideoOrder()
        order.keyframe(9.0)
        var shade = order.window(null, window(locked = true, otherUser = true), 10.0)
        shade = order.window(shade, window(), 11.0)
        assertEquals(LockedMac.Shade.Unlocking, shade)
        order.keyframe(9.5)
        assertEquals(LockedMac.Shade.Unlocking, order.afterFrame(shade))
    }
    @Test fun unlockKeyframeCanEvenBeatDelayedCoveredWindowList() {
        val order = WindowVideoOrder()
        order.keyframe(12.0)
        val shade = order.window(null, window(locked = true, otherUser = true), 10.0)
        assertTrue(shade is LockedMac.Shade.Locked)
        assertNull(order.window(shade, window(), 11.0))
    }
    @Test fun decoderInterruptionCanPrecedeActiveSourceAnnouncement() {
        val recovery = KeyframeRecovery()
        recovery.interrupted(0.0)
        assertEquals(KeyframeRecovery.Decision.Nothing, recovery.consider(0.0, true, false, 4.0))
        // windowList reconsiders after publishing the active source.
        assertEquals(KeyframeRecovery.Decision.AskNow, recovery.consider(1.0, true, true, 4.0))
        recovery.pictureBack(2.0, true)
        assertEquals(KeyframeRecovery.Decision.Nothing, recovery.consider(3.0, true, true, 4.0))
    }
}

package app.myco.ble

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.UUID

class GattPsmTest {
    private var t = 1_000L
    private val g = GattPsm { t }

    @Test fun parseIsTwoBytesLittleEndianIgnoringTrailing() {
        assertEquals(0x0081, GattPsm.parse(byteArrayOf(0x81.toByte(), 0x00)))
        assertEquals(0x1234, GattPsm.parse(byteArrayOf(0x34, 0x12)))
        assertEquals(0xC0DE, GattPsm.parse(byteArrayOf(0xDE.toByte(), 0xC0.toByte(), 0x7F, 0x01)))
        assertEquals(0, GattPsm.parse(byteArrayOf(0x25)))
        assertEquals(0, GattPsm.parse(byteArrayOf()))
        assertEquals(0, GattPsm.parse(null))
    }

    @Test fun characteristicIsApplesL2capPsm() {
        assertEquals(UUID.fromString("abdd3056-28fa-441d-a470-55a75a52553a"), GattPsm.CHARACTERISTIC_UUID)
    }

    @Test fun readOnceThenKeepUntilStale() {
        assertTrue(g.claim("A"))
        assertFalse("one read per peer at a time", g.claim("A"))
        g.succeeded("A", 0x0081)
        assertEquals(0x0081, g.keptPsm("A"))
        assertFalse("fresh PSM is not re-read", g.claim("A"))
        t += GattPsm.FRESH_MS
        assertEquals(0, g.keptPsm("A"))
        assertTrue("stale PSM is read again", g.claim("A"))
    }

    @Test fun inFlightIsCapped() {
        repeat(GattPsm.MAX_IN_FLIGHT) { assertTrue(g.claim("P$it")) }
        assertFalse(g.claim("extra"))
        g.failed("P0", served = true)
        assertTrue(g.claim("extra"))
    }

    @Test fun transientFailureRetriesSoonMissingCharacteristicWaitsLong() {
        assertTrue(g.claim("busy")); g.failed("busy", served = true)
        assertTrue(g.claim("old")); g.failed("old", served = false)
        assertFalse(g.claim("busy"))
        t += GattPsm.RETRY_BACKOFF_MS
        assertTrue(g.claim("busy"))
        assertFalse("UUID-only node without the characteristic is not hammered", g.claim("old"))
        t += GattPsm.NO_PSM_BACKOFF_MS
        assertTrue(g.claim("old"))
    }

    @Test fun zeroPsmIsNotKept() {
        assertTrue(g.claim("Z")); g.succeeded("Z", 0)
        assertEquals(0, g.keptPsm("Z"))
        assertFalse(g.claim("Z"))
    }

    @Test fun failedDialDropsMatchingKeptPsmOnly() {
        assertTrue(g.claim("A")); g.succeeded("A", 0x0081)
        g.dialFailed("A", 0x0083)
        assertEquals("a dial at another PSM says nothing about this one", 0x0081, g.keptPsm("A"))
        g.dialFailed("A", 0x0081)
        assertEquals(0, g.keptPsm("A"))
        assertTrue("re-read straight away after the dead port", g.claim("A"))
    }

    @Test fun clearForgetsEverything() {
        assertTrue(g.claim("A")); g.succeeded("A", 0x0081)
        assertTrue(g.claim("B")); g.failed("B", served = false)
        assertTrue(g.claim("C"))
        g.clear()
        assertEquals(0, g.keptPsm("A"))
        assertTrue(g.claim("B"))
        assertTrue(g.claim("C"))
    }

    @Test fun mapsStayBoundedUnderRotatingAddresses() {
        repeat(GattPsm.MAX_ENTRIES * 3) {
            assertTrue(g.claim("R$it"))
            g.succeeded("R$it", 0x80 + (it % 64))
        }
        var kept = 0
        repeat(GattPsm.MAX_ENTRIES * 3) { if (g.keptPsm("R$it") > 0) kept++ }
        assertTrue("kept $kept", kept <= GattPsm.MAX_ENTRIES)
        assertTrue("newest survives", g.keptPsm("R${GattPsm.MAX_ENTRIES * 3 - 1}") > 0)
    }

    /** Ted's case (a1168dd7): a GATT read that fails, or answers with fewer than 2 bytes, leaves the peer
     *  with no PSM, so the scan path (`if (psm > 0)`) skips it and nothing ever dials PSM 0. */
    @Test fun failedOrShortReadSkipsPeerAndNeverYieldsPsmZero() {
        assertTrue(g.claim("fail")); g.failed("fail", served = true)
        assertEquals("a failed read keeps no PSM", 0, g.keptPsm("fail"))
        assertFalse("and is not re-read inside the backoff", g.claim("fail"))

        for ((addr, value) in listOf("one" to byteArrayOf(0x81.toByte()), "none" to byteArrayOf(), "null" to null)) {
            val psm = GattPsm.parse(value)
            assertEquals("short value $addr parses to no PSM", 0, psm)
            assertTrue(g.claim(addr))
            // BleRadio's onRead: psm > 0 -> succeeded, else failed(served = false).
            if (psm > 0) g.succeeded(addr, psm) else g.failed(addr, served = false)
            assertEquals("short value $addr keeps no PSM to dial", 0, g.keptPsm(addr))
            assertFalse(g.claim(addr))
        }
    }
}

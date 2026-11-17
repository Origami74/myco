package app.myco.ble

import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

class ScanBatchTest {
    @Before fun reset() { NativeCore.scans.clear(); NativeCore.names.clear() }

    private fun result(mac: String = "AA", psm: Int = 129, rssi: Int = -70,
                       name: String? = null, legacy: Boolean = false): ScanResult {
        val data = mutableMapOf<Int, ByteArray>()
        if (psm > 0) data[if (legacy) 2 else 1] = byteArrayOf(psm.toByte(), (psm shr 8).toByte())
        if (name != null) data[3] = byteArrayOf(1, 2, 3, 4, 5, 6) + name.toByteArray()
        return ScanResult(Device(mac), Record(data), rssi)
    }

    @Test fun duplicateRunKeepsImmediateDiscoveryAndLatestRssi() {
        val radio = ScanHarness()
        radio.onBatchScanResults(listOf(result(rssi = -30), result(rssi = -40), result(rssi = -90)))
        assertEquals(listOf(Delivery("ble0/AA", 129, -30), Delivery("ble0/AA", 129, -90)), NativeCore.scans)
        assertEquals(3, radio.scanWithPsm.get())
        assertEquals(0, radio.scanRetries)
    }

    @Test fun firstDiscoveryIsNotDeferredUntilBatchEnd() {
        val delivered = mutableListOf<Delivery>()
        val batch = ScanBatchDelivery { address, psm, rssi -> delivered.add(Delivery(address, psm, rssi)) }
        batch.offer("A", 129, -40)
        assertEquals(listOf(Delivery("A", 129, -40)), delivered)
        batch.offer("A", 129, -60)
        batch.offer("A", 129, 127)
        assertEquals(1, delivered.size)
        batch.flush()
        batch.flush()
        assertEquals(listOf(Delivery("A", 129, -40), Delivery("A", 129, 127)), delivered)
    }

    @Test fun distinctAddressAndPsmTransitionsPreserveDeliveryOrder() {
        val radio = ScanHarness()
        val input = listOf(result(rssi = -31), result(rssi = -41), result(rssi = -51),
            result(psm = 257, rssi = -61), result(psm = 257, rssi = -71),
            result("BB", rssi = -81), result(rssi = -91))
        radio.onBatchScanResults(input)
        assertEquals(listOf(Delivery("ble0/AA", 129, -31), Delivery("ble0/AA", 129, -51),
            Delivery("ble0/AA", 257, -61), Delivery("ble0/AA", 257, -71),
            Delivery("ble0/BB", 129, -81), Delivery("ble0/AA", 129, -91)), NativeCore.scans)
        assertEquals(input.size, radio.scanWithPsm.get())
        assertEquals(setOf("ble0/AA", "ble0/BB"), radio.scanPsmAddrs)
    }

    @Test fun coalescingDoesNotCrossBatchesOrAffectSingleResultPath() {
        val radio = ScanHarness()
        repeat(2) { radio.onBatchScanResults(listOf(result(), result(), result())) }
        repeat(3) { radio.single(result()) }
        assertEquals(7, NativeCore.scans.size)
        assertEquals(9, radio.scanWithPsm.get())
    }

    @Test fun emptyAndSingletonBatchesHaveNoExtraDeliveries() {
        val radio = ScanHarness()
        radio.onBatchScanResults(emptyList())
        assertEquals(4, radio.scanRetries)
        radio.onBatchScanResults(listOf(result()))
        assertEquals(listOf(Delivery("ble0/AA", 129, -70)), NativeCore.scans)
    }

    @Test fun missingPsmAndLegacyPsmKeepRawBookkeeping() {
        val radio = ScanHarness()
        radio.onBatchScanResults(listOf(result(psm = 0), result(legacy = true),
            result(psm = 0), result(legacy = true, rssi = -80), result(rssi = -90)))
        assertEquals(2, radio.scanWithoutPsm.get())
        assertEquals(3, radio.scanWithPsm.get())
        assertEquals(setOf("ble0/AA"), radio.scanNoPsmAddrs)
        assertEquals(setOf("ble0/AA"), radio.scanPsmAddrs)
        assertEquals(listOf(Delivery("ble0/AA", 129, -70), Delivery("ble0/AA", 129, -90)), NativeCore.scans)
    }

    @Test fun everyAdvertisedNameStillUpdatesPrefixAndNameState() {
        val radio = ScanHarness()
        radio.onBatchScanResults(listOf(result(name = "one"), result(name = "two"), result(name = "three")))
        assertEquals(listOf("010203040506" to "one", "010203040506" to "two", "010203040506" to "three"), NativeCore.names)
        assertEquals("three", radio.lastAdvertName["010203040506"])
        assertEquals("010203040506", radio.nodePrefixByMac["ble0/AA"]?.prefix)
        assertEquals(2, NativeCore.scans.size)
    }

    @Test fun unidentifiedAwareHoldbackCountsRawSightingsNotCoalescedDeliveries() {
        val radio = ScanHarness()
        radio.multipathCore = false
        radio.awarePrefixes.add("abcd")
        radio.onBatchScanResults(List(15) { result(rssi = -40 - it) })
        assertEquals(15, radio.scanWithPsm.get())
        // Existing holdback restarts after each push: sightings 5, 10 and 15 qualify.
        assertEquals(listOf(Delivery("ble0/AA", 129, -44), Delivery("ble0/AA", 129, -54)), NativeCore.scans)
        assertFalse(radio.unidentifiedSightings.containsKey("ble0/AA"))
    }

    @Test fun identifiedAwarePeerRemainsHeldBack() {
        val radio = ScanHarness()
        radio.multipathCore = false
        radio.awarePrefixes.add("010203040506")
        radio.onBatchScanResults(List(10) { result(name = "protected") })
        assertEquals(10, radio.scanWithPsm.get())
        assertTrue(NativeCore.scans.isEmpty())
        assertTrue(NativeCore.names.isEmpty())
    }

    @Test fun interleavedPeersAreNotGloballyReorderedOrSuppressed() {
        val radio = ScanHarness()
        radio.onBatchScanResults(listOf(result("AA", rssi = -31), result("BB", rssi = -41),
            result("AA", rssi = -51), result("BB", rssi = -61)))
        assertEquals(listOf(Delivery("ble0/AA", 129, -31), Delivery("ble0/BB", 129, -41),
            Delivery("ble0/AA", 129, -51), Delivery("ble0/BB", 129, -61)), NativeCore.scans)
    }

    @Test fun malformedOrMissingServiceDataCannotBecomeDiscoveries() {
        val radio = ScanHarness()
        radio.onBatchScanResults(listOf(ScanResult(Device("AA"), null, -50),
            ScanResult(Device("AA"), Record(mapOf(1 to byteArrayOf(1))), -60), result(psm = 0)))
        assertTrue(NativeCore.scans.isEmpty())
        assertEquals(3, radio.scanWithoutPsm.get())
        assertEquals(0, radio.scanWithPsm.get())
        assertEquals(0, radio.scanRetries)
    }

    @Test fun largeDuplicateBatchReducesOnlyNativeScanCalls() {
        val radio = ScanHarness()
        radio.onBatchScanResults(List(1000) { result(rssi = -30 - it % 60) })
        assertEquals(1000, radio.scanWithPsm.get())
        assertEquals(2, NativeCore.scans.size)
        assertEquals(-69, NativeCore.scans.last().rssi)
    }
}

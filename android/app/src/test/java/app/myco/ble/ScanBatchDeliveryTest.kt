package app.myco.ble

import org.junit.Assert.assertEquals
import org.junit.Test

class ScanBatchDeliveryTest {
    @Test fun firstIsImmediateAndLatestIsFlushedExactlyOnce() {
        val output = mutableListOf<Int>()
        val batch = ScanBatchDelivery { _, _, rssi -> output.add(rssi) }
        batch.offer("A", 129, -30)
        assertEquals(listOf(-30), output)
        batch.offer("A", 129, -90)
        batch.offer("A", 129, -50)
        assertEquals(listOf(-30), output)
        batch.flush()
        batch.flush()
        assertEquals(listOf(-30, -50), output)
    }

    @Test fun keyTransitionsFlushBeforeNextDiscoveryIncludingPsmChanges() {
        val output = mutableListOf<Triple<String, Int, Int>>()
        val batch = ScanBatchDelivery { address, psm, rssi -> output.add(Triple(address, psm, rssi)) }
        batch.offer("A", 129, -30)
        batch.offer("A", 129, -40)
        batch.offer("A", 257, -50)
        batch.offer("B", 257, -60)
        batch.offer("A", 129, -70)
        batch.flush()
        assertEquals(listOf(Triple("A", 129, -30), Triple("A", 129, -40),
            Triple("A", 257, -50), Triple("B", 257, -60), Triple("A", 129, -70)), output)
    }

    @Test fun emptyAndSingletonDoNotEmitExtraRefreshes() {
        val output = mutableListOf<Int>()
        val batch = ScanBatchDelivery { _, _, rssi -> output.add(rssi) }
        batch.flush()
        assertEquals(emptyList<Int>(), output)
        batch.offer("A", 129, -30)
        batch.flush()
        assertEquals(listOf(-30), output)
    }
}

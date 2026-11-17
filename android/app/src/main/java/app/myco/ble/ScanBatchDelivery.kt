package app.myco.ble

/**
 * Coalesce only consecutive eligible discoveries inside one already-delivered
 * scan batch. The first discovery is immediate; repeats retain the latest RSSI.
 * Flush before an address/PSM transition so discovery order is never reordered.
 * Raw scan bookkeeping, Aware gating and name processing must happen upstream
 * for every result, including results whose native delivery is coalesced.
 */
internal class ScanBatchDelivery(private val deliver: (String, Int, Int) -> Unit) {
    private var address: String? = null
    private var psm = 0
    private var pendingRssi: Int? = null

    fun offer(address: String, psm: Int, rssi: Int) {
        if (this.address == address && this.psm == psm) {
            pendingRssi = rssi
        } else {
            flush()
            this.address = address
            this.psm = psm
            deliver(address, psm, rssi)
        }
    }

    fun flush() {
        pendingRssi?.let { deliver(address!!, psm, it) }
        pendingRssi = null
    }
}

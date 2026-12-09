package app.myco.ble

import java.util.UUID

/**
 * The GATT PSM fallback: when a FIPS advert carries no PSM service data, read
 * the listener PSM from a GATT characteristic instead.
 *
 * Apple's CoreBluetooth cannot put service data in an advert (a peripheral
 * advertises a local name and service UUIDs, nothing else), so an iPhone or
 * Mac listener advertises the legacy UUID-only form and serves its PSM over
 * GATT (`docs/design/fips/ble-interop.md`, "and/or a readable GATT
 * characteristic"; fips `transport/ble/psm.rs`, "GATT PSM characteristic"):
 *
 * - service: the FIPS service UUID (the one the advert carries),
 * - characteristic: Apple's L2CAP PSM characteristic [CHARACTERISTIC_UUID],
 *   readable without encryption,
 * - value: the PSM as two bytes little-endian; trailing bytes are ignored.
 *
 * fips reads this at dial time. Here the core only dials a peer the radio has
 * reported with a real PSM, so the read happens when the scan first sees the
 * peer, the peer's next sighting carries the read PSM through the usual scan
 * path, and the answer is kept for [FRESH_MS] only: a restarted listener is
 * assigned a new PSM, and a failed dial at the kept PSM drops it at once.
 *
 * This class is the policy (what to read, when, what to keep). [BleRadio]
 * owns the GATT calls. Pure and clock-injected so it is unit-testable;
 * callers hold no lock, so every method is synchronized.
 */
class GattPsm(private val now: () -> Long) {
    private class Kept(val psm: Int, val atMs: Long)

    private val kept = HashMap<String, Kept>()
    private val inFlight = HashSet<String>()
    private val retryAfter = HashMap<String, Long>()

    /** The PSM read for [addr] within [FRESH_MS], else 0. */
    @Synchronized
    fun keptPsm(addr: String): Int {
        val k = kept[addr] ?: return 0
        if (now() - k.atMs >= FRESH_MS) {
            kept.remove(addr)
            return 0
        }
        return k.psm
    }

    /**
     * Claim a GATT read of [addr] if one is due: nothing fresh kept, no read
     * of it in flight, not inside a failure backoff, and fewer than
     * [MAX_IN_FLIGHT] reads running (each holds an LE connection slot).
     * A true return must be answered by [succeeded] or [failed].
     */
    @Synchronized
    fun claim(addr: String): Boolean {
        val t = now()
        if (keptPsm(addr) > 0) return false
        if (addr in inFlight || inFlight.size >= MAX_IN_FLIGHT) return false
        retryAfter[addr]?.let { if (t < it) return false else retryAfter.remove(addr) }
        prune(t)
        inFlight.add(addr)
        return true
    }

    /** A read of [addr] returned [psm] (already parsed; > 0). */
    @Synchronized
    fun succeeded(addr: String, psm: Int) {
        inFlight.remove(addr)
        if (psm <= 0) {
            backOff(addr, NO_PSM_BACKOFF_MS)
            return
        }
        kept[addr] = Kept(psm, now())
    }

    /**
     * A read of [addr] gave no PSM. [served] says whether the peer had the
     * FIPS service at all: a peer that has it but failed (busy, GATT 133) is
     * retried soon; one with no PSM characteristic (an old UUID-only fips
     * node) waits much longer before it is asked again.
     */
    @Synchronized
    fun failed(addr: String, served: Boolean) {
        inFlight.remove(addr)
        backOff(addr, if (served) RETRY_BACKOFF_MS else NO_PSM_BACKOFF_MS)
    }

    /** A dial of [addr] at [psm] failed: forget a kept PSM that matches it,
     *  so the next scan reads again instead of re-reporting a dead port. */
    @Synchronized
    fun dialFailed(addr: String, psm: Int) {
        if (kept[addr]?.psm == psm) kept.remove(addr)
    }

    @Synchronized
    fun clear() {
        kept.clear()
        inFlight.clear()
        retryAfter.clear()
    }

    private fun backOff(addr: String, ms: Long) {
        retryAfter[addr] = now() + ms
    }

    /** Bound the maps: a busy place shows many rotating addresses. */
    private fun prune(t: Long) {
        if (kept.size >= MAX_ENTRIES) kept.entries.removeIf { t - it.value.atMs >= FRESH_MS }
        if (retryAfter.size >= MAX_ENTRIES) retryAfter.entries.removeIf { t >= it.value }
        if (kept.size >= MAX_ENTRIES) kept.entries.minByOrNull { it.value.atMs }?.let { kept.remove(it.key) }
        if (retryAfter.size >= MAX_ENTRIES) retryAfter.entries.minByOrNull { it.value }?.let { retryAfter.remove(it.key) }
    }

    companion object {
        /** Apple's L2CAP PSM characteristic (CBUUIDL2CAPPSMCharacteristicString). */
        val CHARACTERISTIC_UUID: UUID = UUID.fromString("ABDD3056-28FA-441D-A470-55A75A52553A")

        /** How long a read PSM is reported without asking again. Short: the
         *  scan keeps seeing the peer, and a restarted listener moves port. */
        const val FRESH_MS = 60_000L

        /** After a failed read of a peer that serves the FIPS service. */
        const val RETRY_BACKOFF_MS = 15_000L

        /** After a peer with no PSM characteristic (or a zero PSM). */
        const val NO_PSM_BACKOFF_MS = 5 * 60_000L

        /** Concurrent reads; each holds an LE connection slot. */
        const val MAX_IN_FLIGHT = 2

        const val MAX_ENTRIES = 256

        /** Give up on a read that has not answered by now. */
        const val READ_TIMEOUT_MS = 8_000L

        /** The PSM in a characteristic value: two bytes little-endian,
         *  trailing bytes ignored; 0 when absent, short or zero. */
        fun parse(value: ByteArray?): Int {
            if (value == null || value.size < 2) return 0
            return (value[0].toInt() and 0xFF) or ((value[1].toInt() and 0xFF) shl 8)
        }
    }
}

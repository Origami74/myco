package app.myco.ap

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.nsd.NsdManager
import app.myco.core.MycoCore

private const val RETRY_MS = 5_000L

private class Fixture(npub: String = "") {
    val nsd = NsdManager()
    val connectivity = ConnectivityManager()
    private val radio: ApRadio
    val handler get() = connectivity.handler
    val network = Network(1)

    init {
        MycoCore.npub = npub
        MycoCore.stateReads = 0
        val constructor = ApRadio::class.java.getDeclaredConstructor(Context::class.java)
        constructor.isAccessible = true
        radio = constructor.newInstance(Context(connectivity, nsd))
        call("start")
    }
    private fun call(name: String) {
        ApRadio::class.java.getDeclaredMethod(name).apply { isAccessible = true }.invoke(radio)
    }
    fun enabled(on: Boolean) {
        ApRadio::class.java.getDeclaredMethod("applyEnabled", Boolean::class.javaPrimitiveType)
            .apply { isAccessible = true }.invoke(radio, on)
    }
    fun wifiUp() = connectivity.callback.onAvailable(network)
    fun wifiDown() = connectivity.callback.onLost(network)
}

private fun missingIdentityRetryStopsWhenDisabled() {
    val f = Fixture()
    f.wifiUp()
    check(f.handler.pendingAt(RETRY_MS) == 1)
    f.enabled(false)
    MycoCore.npub = "npub1-test-node"
    f.handler.advanceBy(RETRY_MS)
    check(f.nsd.registrations.isEmpty()) { "Disabled LAN discovery restarted advertising from an identity retry" }
    check(f.handler.pendingAt(RETRY_MS) == 0) { "Disabled advert kept polling identity" }
}

private fun obsoleteFailureCannotScheduleRetryForNewSession() {
    val f = Fixture("npub1-test-node")
    f.wifiUp()
    val old = f.nsd.registrations.single()
    // Delivery is queued before shutdown but handled after the next session starts.
    old.onRegistrationFailed(f.nsd.infos.single(), 1)
    f.enabled(false)
    f.enabled(true)
    val current = f.nsd.registrations.last()
    f.handler.advanceBy(0)
    check(f.handler.pendingAt(RETRY_MS) == 0) { "Obsolete registration failure scheduled a retry in the new session" }
    f.enabled(false)
    check(f.nsd.unregistrations.last() === current) { "Obsolete failure replaced the live registration" }
}

private fun obsoleteSuccessIsIgnored() {
    val f = Fixture("npub1-test-node")
    f.wifiUp()
    val old = f.nsd.registrations.single()
    android.util.Log.messages.clear()
    old.onServiceRegistered(f.nsd.infos.single())
    f.enabled(false)
    f.enabled(true)
    f.handler.advanceBy(0)
    check(android.util.Log.messages.none { it.startsWith("advert up:") }) {
        "Obsolete registration callback reported an advert as live"
    }
}

private fun enabledIdentityRecoveryStillRegisters() {
    val f = Fixture()
    f.wifiUp()
    f.handler.advanceBy(RETRY_MS)
    check(f.nsd.registrations.isEmpty())
    check(f.handler.pendingAt(RETRY_MS) == 1)
    MycoCore.npub = "npub1-test-node"
    f.handler.advanceBy(RETRY_MS - 1)
    check(f.nsd.registrations.isEmpty()) { "Retried before the 5-second cadence" }
    f.handler.advanceBy(1)
    check(f.nsd.registrations.size == 1)
    val info = f.nsd.infos.single()
    check(info.serviceType == "_fips._udp" && info.port == 4871)
    check(info.attributes["npub"]?.toString(Charsets.UTF_8) == MycoCore.npub)
    check(info.attributes["v"]?.toString(Charsets.UTF_8) == "1")
    check(info.attributes["scope"]?.toString(Charsets.UTF_8) == "fips-overlay-v1")
    check(f.handler.pendingAt(RETRY_MS) == 0)
}

private fun failureRetriesOnceWhileEnabled() {
    val f = Fixture("npub1-test-node")
    f.wifiUp()
    val failed = f.nsd.registrations.single()
    repeat(2) { failed.onRegistrationFailed(f.nsd.infos.first(), 1) }
    f.handler.advanceBy(0)
    check(f.handler.pendingAt(RETRY_MS) == 1) { "Duplicate failures stacked retries" }
    f.handler.advanceBy(RETRY_MS)
    check(f.nsd.registrations.size == 2)
    // An old listener may call back again even after its replacement is live.
    failed.onRegistrationFailed(f.nsd.infos.first(), 1)
    f.handler.advanceBy(0)
    check(f.handler.pendingAt(RETRY_MS) == 0)
    val current = f.nsd.registrations.last()
    android.util.Log.messages.clear()
    current.onServiceRegistered(f.nsd.infos.last())
    f.handler.advanceBy(0)
    check(android.util.Log.messages.count { it.startsWith("advert up:") } == 1)
    f.enabled(false)
    check(f.nsd.unregistrations.single() === current)
}

private fun thrownRegistrationRecoversWhileEnabled() {
    val f = Fixture("npub1-test-node")
    f.nsd.throwOnRegister = true
    f.wifiUp()
    check(f.handler.pendingAt(RETRY_MS) == 1)
    f.nsd.throwOnRegister = false
    f.handler.advanceBy(RETRY_MS)
    check(f.nsd.registrations.size == 2)
    check(f.handler.pendingAt(RETRY_MS) == 0)
}

private fun pendingRetriesAreCancelledAtTeardown() {
    for (identityReady in listOf(false, true)) {
        for (disable in listOf(false, true)) {
            val f = Fixture(if (identityReady) "npub1-test-node" else "")
            f.nsd.throwOnRegister = identityReady
            f.wifiUp()
            check(f.handler.pendingAt(RETRY_MS) == 1)
            if (disable) f.enabled(false) else f.wifiDown()
            check(f.handler.pendingAt(RETRY_MS) == 0) { "Teardown left a retry queued" }
            val reads = MycoCore.stateReads
            val attempts = f.nsd.registrations.size
            f.handler.advanceBy(3 * RETRY_MS)
            check(MycoCore.stateReads == reads && f.nsd.registrations.size == attempts)
            f.nsd.throwOnRegister = false
            MycoCore.npub = "npub1-test-node"
            if (disable) f.enabled(true) else f.wifiUp()
            check(f.nsd.registrations.size == attempts + 1) { "Discovery did not recover after teardown" }
        }
    }
}

private fun failureDeliveredAfterDisableDoesNotRetry() {
    val f = Fixture("npub1-test-node")
    f.wifiUp()
    val old = f.nsd.registrations.single()
    f.enabled(false)
    old.onRegistrationFailed(f.nsd.infos.single(), 1)
    f.handler.advanceBy(0)
    check(f.handler.pendingAt(RETRY_MS) == 0)
    f.handler.advanceBy(RETRY_MS)
    check(f.nsd.registrations.size == 1)
}

private fun rapidTogglesKeepOnlyOneIdentityRetry() {
    val f = Fixture()
    f.wifiUp()
    repeat(10) { f.enabled(false); f.enabled(true) }
    check(f.handler.pendingAt(RETRY_MS) == 1)
    f.handler.advanceBy(RETRY_MS)
    check(f.handler.pendingAt(RETRY_MS) == 1)
    f.enabled(false)
    check(f.handler.pendingAt(RETRY_MS) == 0)
}

private fun alreadyDequeuedRetryStillChecksEnabled() {
    val f = Fixture()
    f.wifiUp()
    val retry = f.handler.callbackAt(RETRY_MS)
    f.enabled(false)
    MycoCore.npub = "npub1-test-node"
    retry.run()
    check(f.nsd.registrations.isEmpty()) { "A retry bypassed the disabled-state entry guard" }
    check(f.handler.pendingAt(RETRY_MS) == 0)
}

private fun disabledWifiArrivalDoesNotAdvertise() {
    val f = Fixture("npub1-test-node")
    f.enabled(false)
    f.wifiUp()
    check(f.nsd.registrations.isEmpty())
    check(f.handler.pendingAt(RETRY_MS) == 0)
    f.enabled(true)
    check(f.nsd.registrations.size == 1)
    f.enabled(true)
    f.wifiUp()
    check(f.nsd.registrations.size == 1)
}

fun main(args: Array<String>) {
    val tests = linkedMapOf<String, () -> Unit>(
        "missingIdentityRetryStopsWhenDisabled" to ::missingIdentityRetryStopsWhenDisabled,
        "obsoleteFailureCannotScheduleRetryForNewSession" to ::obsoleteFailureCannotScheduleRetryForNewSession,
        "obsoleteSuccessIsIgnored" to ::obsoleteSuccessIsIgnored,
        "enabledIdentityRecoveryStillRegisters" to ::enabledIdentityRecoveryStillRegisters,
        "failureRetriesOnceWhileEnabled" to ::failureRetriesOnceWhileEnabled,
        "thrownRegistrationRecoversWhileEnabled" to ::thrownRegistrationRecoversWhileEnabled,
        "pendingRetriesAreCancelledAtTeardown" to ::pendingRetriesAreCancelledAtTeardown,
        "failureDeliveredAfterDisableDoesNotRetry" to ::failureDeliveredAfterDisableDoesNotRetry,
        "rapidTogglesKeepOnlyOneIdentityRetry" to ::rapidTogglesKeepOnlyOneIdentityRetry,
        "alreadyDequeuedRetryStillChecksEnabled" to ::alreadyDequeuedRetryStillChecksEnabled,
        "disabledWifiArrivalDoesNotAdvertise" to ::disabledWifiArrivalDoesNotAdvertise,
    )
    check(args.all { it in tests }) { "Unknown test selection: ${args.toList()}" }
    var failed = 0
    for ((name, test) in tests) {
        if (args.isNotEmpty() && name !in args) continue
        try {
            test()
            println("PASS $name")
        } catch (error: Throwable) {
            failed++
            println("FAIL $name: ${error.message}")
            error.printStackTrace()
        }
    }
    check(failed == 0) { "$failed test(s) failed" }
    println("All selected AP advert lifecycle tests passed")
}
